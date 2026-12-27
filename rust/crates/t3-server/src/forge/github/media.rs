//! Images and films a pull request's text points at (`gitHubMedia.ts`, `gitHubMediaFetch.ts`). A
//! private repository serves them only to a request that carries a credential, which goes to
//! GitHub's own media hosts and never past a redirect to another.

use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use regex::Regex;
use reqwest::Url;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use super::{Credential, Request, personal_credential, send};

const RAW_HOST: &str = "raw.githubusercontent.com";
const LFS_HOST: &str = "media.githubusercontent.com";
const MAX_REDIRECTS: usize = 3;
/// GitHub's signed upload links last about five minutes.
const SIGNED_URL_TTL_MS: i64 = 4 * 60_000;
const SIGNED_URL_MAX: usize = 64;

/// `SourceControlMediaUrl`.
#[derive(Debug, PartialEq, Eq)]
pub struct MediaUrl {
    pub fetch_url: String,
    pub file_name: String,
    /// The bytes at this address never change.
    pub immutable: bool,
}

fn is_web_host(host: &str) -> bool {
    matches!(host, "github.com" | "www.github.com")
}

fn is_word(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// `/<owner>/<name>/assets/<digits>/<id>`, giving `owner/name`.
fn legacy_attachment(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    let [owner, name, "assets", digits, id] = parts[..] else {
        return None;
    };
    let numbered = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    (!owner.is_empty() && !name.is_empty() && numbered && is_word(id))
        .then(|| format!("{owner}/{name}"))
}

fn is_attachment(path: &str) -> bool {
    path.strip_prefix("/user-attachments/assets/")
        .is_some_and(is_word)
}

fn media(fetch_url: String, immutable: bool) -> MediaUrl {
    let segment = Url::parse(&fetch_url)
        .ok()
        .and_then(|url| url.path().rsplit('/').next().map(str::to_owned))
        .unwrap_or_default();
    let name: String = crate::host::assets::decode_uri_component(&segment)
        .unwrap_or(segment)
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\\' | '/'))
        .collect();
    MediaUrl {
        fetch_url,
        file_name: if name.is_empty() {
            "github-media".into()
        } else {
            name
        },
        immutable,
    }
}

/// A branch or tag can move; a raw file is fixed only when read at a full commit.
fn raw_file(path_and_query: &str) -> MediaUrl {
    let sha = path_and_query.split('/').nth(3).unwrap_or_default();
    let fixed = sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    media(format!("https://{RAW_HOST}{path_and_query}"), fixed)
}

/// `gitHubMediaUrl`: where the bytes of a link are read, if it is media GitHub guards.
pub fn media_url(url: &str) -> Option<MediaUrl> {
    let url = Url::parse(url).ok().filter(|url| url.scheme() == "https")?;
    let path = url.path();
    let search = match url.query() {
        Some(query) if !query.is_empty() => format!("?{query}"),
        _ => String::new(),
    };
    match url.host_str()? {
        RAW_HOST => Some(raw_file(&format!("{path}{search}"))),
        LFS_HOST => Some(media(format!("https://{LFS_HOST}{path}{search}"), false)),
        host if is_web_host(host) => {
            if is_attachment(path) || legacy_attachment(path).is_some() {
                return Some(media(format!("https://github.com{path}"), true));
            }
            let mut parts = path.strip_prefix('/')?.splitn(4, '/');
            let (owner, name) = (parts.next()?, parts.next()?);
            let shown = matches!(parts.next()?, "raw" | "blob");
            let file = parts.next()?;
            (shown && !owner.is_empty() && !name.is_empty() && !file.is_empty())
                .then_some(file)
                .filter(|file| !file.ends_with('/'))
                .map(|file| raw_file(&format!("/{owner}/{name}/{file}")))
        }
        _ => None,
    }
}

/// Where GitHub keeps a Git LFS object; a raw read of such a file returns its pointer.
fn lfs_url(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("https://")?.strip_prefix(RAW_HOST)?;
    rest.starts_with('/')
        .then(|| format!("https://{LFS_HOST}/media{rest}"))
}

fn content_type(response: &reqwest::Response) -> String {
    response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// `MEDIA_CONTENT_TYPE_PATTERN`.
pub fn is_media_type(mime: &str) -> bool {
    mime.split_once('/').is_some_and(|(kind, name)| {
        ["image", "video", "audio"]
            .iter()
            .any(|known| kind.eq_ignore_ascii_case(known))
            && !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_!#$&^.+-".contains(&b))
    })
}

fn has_media(response: &reqwest::Response) -> bool {
    matches!(response.status().as_u16(), 200 | 206) && is_media_type(&content_type(response))
}

/// The presigned stores GitHub hands files off to authorize with their own signature, and some
/// refuse a request that also carries a token.
fn takes_credential(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url
            .host_str()
            .is_some_and(|host| is_web_host(host) || host == RAW_HOST || host == LFS_HOST)
}

pub(super) fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http_client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(300))
            .build()
            .expect("http client")
    })
}

/// `None` for a redirect that leads nowhere this server follows.
async fn follow(
    url: &str,
    headers: &HeaderMap,
    token: Option<&str>,
) -> reqwest::Result<Option<reqwest::Response>> {
    let Ok(mut target) = Url::parse(url) else {
        return Ok(None);
    };
    for hop in 0.. {
        let mut request = client()
            .get(target.clone())
            .headers(headers.clone())
            .header("user-agent", "t3code")
            // The bytes are passed straight on, so no encoding may come in between.
            .header("accept-encoding", "identity");
        if let Some(token) = token.filter(|_| takes_credential(&target)) {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = request.send().await?;
        if response.status().as_u16() == 304 || !response.status().is_redirection() {
            return Ok(Some(response));
        }
        let next = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .filter(|location| !location.is_empty() && hop < MAX_REDIRECTS)
            .and_then(|location| target.join(location).ok())
            .filter(|next| {
                next.scheme() == "https" && next.username().is_empty() && next.password().is_none()
            });
        match next {
            Some(next) => target = next,
            None => break,
        }
    }
    Ok(None)
}

/// The repository an upload has to be rendered in, if the URL is an upload.
fn upload_repository(url: &str, repository: Option<&str>) -> Option<String> {
    let target = Url::parse(url).ok()?;
    if target.scheme() != "https"
        || target.host_str() != Some("github.com")
        || target.port().is_some()
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return None;
    }
    // An older upload names its repository, and one the caller gives cannot override that.
    let repository = legacy_attachment(target.path()).or_else(|| {
        is_attachment(target.path())
            .then(|| repository.map(str::to_owned))
            .flatten()
    })?;
    let plain = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    repository
        .split_once('/')
        .is_some_and(|(owner, name)| plain(owner) && plain(name))
        .then_some(repository)
}

/// The signed link in what GitHub renders for an upload.
fn signed_link(html: &str) -> Option<String> {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)<img\b[^>]*\ssrc\s*=\s*(?:"(.*?)"|'(.*?)')"#).expect("valid pattern")
    });
    IMAGE.captures_iter(html).find_map(|found| {
        let source = found.get(1).or_else(|| found.get(2))?.as_str();
        let signed = Url::parse(&source.replace("&amp;", "&")).ok()?;
        (signed.scheme() == "https"
            && signed.host_str() == Some("private-user-images.githubusercontent.com")
            && signed.port().is_none()
            && signed.username().is_empty()
            && signed.password().is_none()
            && signed
                .query_pairs()
                .find(|(key, _)| key == "jwt")
                .is_some_and(|(_, value)| !value.is_empty()))
        .then(|| signed.to_string())
    })
}

/// An organization with single sign-on answers a token's request for an upload with its sign-in
/// page. Rendering the link as Markdown in its repository hands back a signed address.
async fn render_signed_url(settings: &Value, url: &str, repository: &str) -> Option<String> {
    let answer = send(
        settings,
        Request {
            host: "github.com",
            operation: "renderMarkdown",
            method: reqwest::Method::POST,
            url: "https://api.github.com/markdown".into(),
            body: Some(
                json!({"text": format!("![]({url})"), "mode": "gfm", "context": repository}),
            ),
            interactive: false,
            graphql: false,
            accept: Some("text/html"),
        },
    )
    .await
    .ok()?;
    (answer.status == 200)
        .then(|| signed_link(&answer.text))
        .flatten()
}

struct Signed {
    key: String,
    at: i64,
    url: String,
}

/// The oldest first.
static SIGNED: Mutex<Vec<Signed>> = Mutex::new(Vec::new());

fn signed_urls() -> std::sync::MutexGuard<'static, Vec<Signed>> {
    SIGNED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `GitHubMediaFetch.fetchMedia`: `None` when a redirect led nowhere it may follow.
pub async fn fetch(
    settings: &Value,
    url: &str,
    headers: &HeaderMap,
    repository: Option<&str>,
) -> reqwest::Result<Option<reqwest::Response>> {
    let signed_in: Option<Credential> = personal_credential(settings, "github.com").await.ok();
    let upload = signed_in
        .as_ref()
        .and_then(|held| Some((held, upload_repository(url, repository)?)))
        .map(|(held, repository)| {
            let key = [&held.fingerprint, &repository, url]
                .map(crate::auth::encode_uri_component)
                .join("|");
            (key, repository, held.fingerprint.clone())
        });
    let token = signed_in.as_ref().map(|held| held.token.as_str());
    let now = crate::time::now_ms();
    let cached = upload.as_ref().and_then(|(key, _, _)| {
        let mut signed = signed_urls();
        signed.retain(|one| one.key != *key || now - one.at < SIGNED_URL_TTL_MS);
        let found = signed.iter().find(|one| one.key == *key);
        found.map(|one| one.url.clone())
    });
    let response = if let Some(cached) = cached {
        let response = follow(&cached, headers, None).await?;
        let status = response.as_ref().map(|response| response.status().as_u16());
        if status.is_none_or(|status| status >= 400)
            && let Some((key, _, _)) = &upload
        {
            signed_urls().retain(|one| one.key != *key);
        }
        // A signed link can end early; only then is a fresh one worth rendering.
        if status != Some(403) {
            return Ok(response);
        }
        response
    } else {
        let response = follow(url, headers, token).await?;
        let kind = response.as_ref().map(content_type);
        if let Some(lfs) = lfs_url(url).filter(|_| kind.as_deref() == Some("text/plain")) {
            let found = follow(&lfs, headers, token).await?;
            if found
                .as_ref()
                .is_some_and(|found| found.status().as_u16() == 304 || has_media(found))
            {
                return Ok(found);
            }
        }
        if kind.as_deref() != Some("text/html") {
            return Ok(response);
        }
        response
    };
    let Some((key, repository, fingerprint)) = upload else {
        return Ok(response);
    };
    let Some(signed) = render_signed_url(settings, url, &repository).await else {
        return Ok(response);
    };
    let media = follow(&signed, headers, None).await?;
    // The render can run under another account when the user switched meanwhile.
    if media.as_ref().is_some_and(has_media)
        && personal_credential(settings, "github.com")
            .await
            .is_ok_and(|held| held.fingerprint == fingerprint)
    {
        let mut kept = signed_urls();
        kept.retain(|one| one.key != key);
        if kept.len() >= SIGNED_URL_MAX {
            kept.remove(0);
        }
        kept.push(Signed {
            key,
            at: now,
            url: signed,
        });
    }
    Ok(media)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_media_github_guards_is_read_for_a_client() {
        let read = |url: &str| media_url(url).map(|media| (media.fetch_url, media.immutable));
        let raw = |path: &str| format!("https://raw.githubusercontent.com/{path}");
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            read("https://www.github.com/user-attachments/assets/ab-1?x=1"),
            Some((
                "https://github.com/user-attachments/assets/ab-1".into(),
                true
            ))
        );
        assert_eq!(
            read("https://github.com/o/r/blob/main/a%20b/c.png"),
            Some((raw("o/r/main/a%20b/c.png"), false))
        );
        assert_eq!(
            read(&format!("https://github.com/o/r/raw/{sha}/c.png")),
            Some((raw(&format!("o/r/{sha}/c.png")), true))
        );
        assert_eq!(
            read("https://github.com:8443/o/r/assets/12/x"),
            Some(("https://github.com/o/r/assets/12/x".into(), true))
        );
        for other in [
            "http://github.com/user-attachments/assets/ab",
            "https://github.com/o/r/blob/main/dir/",
            "https://github.com/o/r/pull/1",
            "https://github.com.evil.test/user-attachments/assets/ab",
            "https://user-images.githubusercontent.com/1/x.png",
        ] {
            assert_eq!(read(other), None, "{other}");
        }
    }

    #[test]
    fn a_token_goes_to_githubs_media_hosts_alone() {
        let takes = |url: &str| takes_credential(&Url::parse(url).unwrap());
        assert!(takes("https://github.com/user-attachments/assets/a"));
        assert!(takes("https://media.githubusercontent.com/media/o/r/x"));
        for other in [
            "http://github.com/x",
            "https://github.com:8443/x",
            "https://objects.githubusercontent.com/x",
            "https://github.com.evil.test/x",
            "https://api.github.com/x",
        ] {
            assert!(!takes(other), "{other}");
        }
    }

    #[test]
    fn a_rendered_upload_gives_its_signed_link_only() {
        let page = |src: &str| format!("<p><a href=x><img alt='' src=\"{src}\"></a></p>");
        let signed = "https://private-user-images.githubusercontent.com/1/a.png?jwt=t&amp;v=1";
        assert_eq!(
            signed_link(&page(signed)).as_deref(),
            Some("https://private-user-images.githubusercontent.com/1/a.png?jwt=t&v=1")
        );
        assert_eq!(signed_link(&page("https://evil.test/a.png?jwt=t")), None);
        assert_eq!(
            signed_link(&page(
                "https://private-user-images.githubusercontent.com/1/a.png?jwt="
            )),
            None
        );
    }
}
