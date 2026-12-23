//! Drives a real Chromium named by `T3_TEST_BROWSER`; without one there is nothing to test.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::Path as Route;
use axum::http::header;
use axum::response::{Html, IntoResponse as _, Response};
use axum::routing::get;
use serde_json::json;

use super::connection::lock;
use super::*;

const SECOND: Duration = Duration::from_secs(1);
const LONG: Duration = Duration::from_secs(10);

const ACTIONS: &str = r#"<title>Actions</title>
<button id=late disabled onclick="done.textContent += 'late '">Late</button>
<button id=covered onclick="done.textContent += 'covered '">Covered</button>
<div id=cover style="position:fixed;inset:0;background:#fff8"></div>
<button id=hidden style="display:none">Hidden</button>
<label for=name>Name</label><input id=name oninput="done.textContent += this.value + ' '">
<select id=pick><option value=1>One<option value=2>Two</select>
<p class=same>a</p><p class=same>b</p>
<div id=source draggable=true>drag me</div>
<div id=target ondragover="event.preventDefault()" ondrop="done.textContent += 'dropped '">to here</div>
<a id=away href="/other">Away</a> <a id=pop href="/other" target=_blank>Pop</a>
<a id=load href="/file">File</a>
<button id=ask onclick="done.textContent += prompt('Who?', 'me') + ' '">Ask</button>
<iframe src="/inner"></iframe>
<input id=files type=file multiple onchange="done.textContent += [...this.files].map((f) => f.name + f.size) + ' '">
<output id=done></output>
<script>setTimeout(() => late.disabled = false, 300); setTimeout(() => cover.remove(), 700);
console.log("hello", 1, { a: 2 });</script>"#;

async fn page(Route(name): Route<String>) -> Response {
    match name.as_str() {
        "actions" => Html(ACTIONS).into_response(),
        "inner" => {
            Html("<button onclick=\"this.textContent='Pressed'\">Inner</button>").into_response()
        }
        "file" => (
            [(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"report.txt\"",
            )],
            "contents",
        )
            .into_response(),
        _ => Html("<title>Other</title><h1>Other</h1>").into_response(),
    }
}

async fn site() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route("/{name}", get(page));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_browser_waits_acts_and_reports_as_playwright_does() {
    let Some(executable) = std::env::var_os("T3_TEST_BROWSER") else {
        return;
    };
    let site = site().await;
    let options = LaunchOptions {
        executable: executable.into(),
        args: vec!["--disable-gpu".into()],
        env: None,
        sandbox: std::env::var_os("T3_TEST_BROWSER_NO_SANDBOX").is_none(),
        profile: None,
    };
    let browser = Browser::launch(&options).await.unwrap();
    let context = browser
        .new_context(ContextOptions {
            viewport: Some(Size {
                width: 1280,
                height: 800,
            }),
            scale: 2.0,
            fonts: true,
        })
        .await
        .unwrap();
    let page = context.new_page().await.unwrap();
    let console = Arc::new(Mutex::new(Vec::new()));
    let (popups, mut popped) = tokio::sync::mpsc::unbounded_channel();
    let (files, mut downloaded) = tokio::sync::mpsc::unbounded_channel();
    let said = console.clone();
    page.on_event(move |_, event| match event {
        PageEvent::Console(message) => lock(&said).push(message.text),
        PageEvent::Popup(page) => drop(popups.send(page)),
        PageEvent::Download(file) => drop(files.send(file)),
        PageEvent::Dialog(dialog) => {
            tokio::spawn(async move { dialog.accept(Some("you")).await.unwrap() });
        }
        _ => {}
    });
    page.goto(&format!("{site}/actions"), Lifecycle::Load, LONG)
        .await
        .unwrap();
    assert_eq!(page.title().await.unwrap(), "Actions");
    assert_eq!(*lock(&console), ["hello 1 {a: 2}"]);

    page.click("#late", Button::Left, 1, LONG).await.unwrap();
    page.click("text=Covered", Button::Left, 1, LONG)
        .await
        .unwrap();
    let failed = page
        .click("#hidden", Button::Left, 1, SECOND)
        .await
        .unwrap_err();
    assert!(failed.is_timeout());
    assert_eq!(failed.message, "locator.click: Timeout 1000ms exceeded.");
    assert_eq!(failed.reason.as_deref(), Some("element is not visible"));
    let failed = page
        .click(".same", Button::Left, 1, SECOND)
        .await
        .unwrap_err();
    assert_eq!(
        failed.first_line(),
        "locator.click: Error: strict mode violation: locator('.same') resolved to 2 elements:"
    );
    page.fill("#name", "Ann", LONG).await.unwrap();
    assert_eq!(
        page.select_options("#pick", &[json!({"value": "2"})], LONG)
            .await
            .unwrap(),
        ["2"]
    );
    page.click(
        "iframe >> internal:control=enter-frame >> button",
        Button::Left,
        1,
        LONG,
    )
    .await
    .unwrap();
    page.drag_to("#source", "#target", 5, LONG).await.unwrap();
    page.click("#ask", Button::Left, 1, LONG).await.unwrap();
    let folder = tempfile::tempdir().unwrap();
    let upload = folder.path().join("up.txt");
    std::fs::write(&upload, "12345").unwrap();
    page.set_input_files("#files", &[upload.display().to_string()], LONG)
        .await
        .unwrap();
    assert_eq!(
        page.evaluate("done.textContent").await.unwrap(),
        "late covered Ann dropped you up.txt5 "
    );
    let tree = page.aria_snapshot(LONG).await.unwrap();
    assert!(
        tree.contains("button \"Pressed\" [active] [ref=f"),
        "{tree}"
    );
    assert!(tree.contains("textbox \"Name\" [ref=e"), "{tree}");

    page.click("#load", Button::Left, 1, LONG).await.unwrap();
    let file = downloaded.recv().await.unwrap();
    assert_eq!(file.suggested_filename(), "report.txt");
    assert_eq!(file.failure().await, None);
    let saved = folder.path().join("saved/report.txt");
    file.save_as(&saved).await.unwrap();
    assert_eq!(std::fs::read_to_string(saved).unwrap(), "contents");

    page.click("#pop", Button::Left, 1, LONG).await.unwrap();
    let popup = popped.recv().await.unwrap();
    popup
        .wait_for_load_state(Lifecycle::Load, LONG)
        .await
        .unwrap();
    assert_eq!(popup.title().await.unwrap(), "Other");
    popup.close().await.unwrap();

    page.click("#away", Button::Left, 1, LONG).await.unwrap();
    assert_eq!(page.url(), format!("{site}/other"));
    assert!(page.go_back(Lifecycle::Load, LONG).await.unwrap());
    assert_eq!(page.url(), format!("{site}/actions"));
    assert!(!page.go_back(Lifecycle::Commit, LONG).await.unwrap() || page.url() == "about:blank");
    let refused = page
        .goto("http://127.0.0.1:1/", Lifecycle::Load, LONG)
        .await
        .unwrap_err();
    assert_eq!(
        refused.message,
        "page.goto: net::ERR_UNSAFE_PORT at http://127.0.0.1:1/"
    );

    let crashed = page
        .goto("chrome://crash", Lifecycle::Load, LONG)
        .await
        .unwrap_err();
    assert!(crashed.message.contains("crashed"), "{crashed}");
    page.close().await.unwrap();
    context.close().await.unwrap();
    assert_eq!(browser.context_count(), 0);
    browser.close().await;
    assert!(!browser.is_connected());
}
