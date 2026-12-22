//! What the Device panel asks expo-device-hub about a device besides its screen: the accessibility
//! frames it draws over the screen, and an Android foldable's posture. The answers have the shapes
//! and texts of the hub's serve-emu (`accessibility.js`, `fold.js`) and serve-sim (`ax`).

use std::process::Output;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::android::AndroidBackend;
use crate::ax::{AxNode, Snapshot};
use crate::process::{output_any, stdout};
use crate::{Error, Result};

const DUMP_ATTEMPTS: u64 = 3;
const DUMP_TIMEOUT: Duration = Duration::from_secs(8);
const FOLD_TIMEOUT: Duration = Duration::from_secs(5);
const FOLD_SETTLE: Duration = Duration::from_secs(2);

/// One adb call. Like the hub's `execText` it reports failure instead of failing.
async fn adb(backend: &AndroidBackend, serial: &str, args: &[&str], timeout: Duration) -> Run {
    let result = match backend.adb() {
        Ok(mut cmd) => output_any(cmd.args(["-s", serial]).args(args), timeout).await,
        Err(error) => Err(error),
    };
    match result {
        Ok(output) => Run::from(&output),
        Err(error) => Run {
            ok: false,
            code: None,
            stdout: String::new(),
            stderr: String::new(),
            error: Some(error.to_string()),
        },
    }
}

struct Run {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
    error: Option<String>,
}

impl From<&Output> for Run {
    fn from(output: &Output) -> Self {
        Self {
            ok: output.status.success(),
            code: output.status.code(),
            stdout: stdout(output),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            error: None,
        }
    }
}

impl Run {
    /// The first of stderr, the spawn error and stdout that says something.
    fn detail(&self, fallback: impl FnOnce() -> String) -> String {
        [
            Some(self.stderr.trim()),
            self.error.as_deref(),
            Some(self.stdout.trim()),
        ]
        .into_iter()
        .flatten()
        .find(|text| !text.is_empty())
        .map_or_else(fallback, str::to_owned)
    }
}

/// `getAccessibilitySnapshot`.
pub(crate) async fn android_accessibility(
    backend: &AndroidBackend,
    serial: &str,
    captured_at: &str,
) -> Result<Value> {
    let size = async {
        let run = adb(backend, serial, &["shell", "wm", "size"], FOLD_TIMEOUT).await;
        run.ok.then(|| display_size(&run.stdout)).flatten()
    };
    let (xml, size) = tokio::join!(dump_xml(backend, serial), size);
    Ok(accessibility_from_dump(&xml?, size, captured_at))
}

async fn dump_xml(backend: &AndroidBackend, serial: &str) -> Result<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let path = format!("/sdcard/window-{now}.xml");
    let mut last = "uiautomator dump failed".to_owned();
    for attempt in 1..=DUMP_ATTEMPTS {
        let dump = ["shell", "uiautomator", "dump", &path];
        let dumped = adb(backend, serial, &dump, DUMP_TIMEOUT).await;
        if dumped.ok {
            let read = adb(backend, serial, &["shell", "cat", &path], DUMP_TIMEOUT).await;
            if read.ok {
                remove(backend, serial, &path).await;
                return Ok(read.stdout);
            }
            last = read.detail(|| "uiautomator dump read failed".into());
        } else {
            last = dumped.detail(|| {
                let code = dumped.code.map_or("null".into(), |c| c.to_string());
                format!("uiautomator dump failed with status {code}")
            });
        }
        tokio::time::sleep(Duration::from_millis(150 * attempt)).await;
    }
    remove(backend, serial, &path).await;
    Err(Error::Invalid(last))
}

async fn remove(backend: &AndroidBackend, serial: &str, path: &str) {
    adb(backend, serial, &["shell", "rm", path], FOLD_TIMEOUT).await;
}

/// `Override size:` when set, else `Physical size:`.
fn display_size(wm: &str) -> Option<(u32, u32)> {
    ["Override size:", "Physical size:"]
        .into_iter()
        .find_map(|label| {
            let (width, rest) = wm.split_once(label)?.1.trim_start().split_once('x')?;
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            Some((width.parse().ok()?, rest[..digits].parse().ok()?))
        })
        .filter(|(width, height)| *width > 0 && *height > 0)
}

/// `snapshotFromDump`.
fn accessibility_from_dump(xml: &str, size: Option<(u32, u32)>, captured_at: &str) -> Value {
    let mut nodes = Vec::new();
    let mut extent = (0, 0);
    let mut rotated = false;
    for tag in xml.split('<').skip(1) {
        let tag = tag.split('>').next().unwrap_or_default();
        let (name, attributes) = tag.split_at(
            tag.find(|c: char| !c.is_ascii_alphanumeric())
                .unwrap_or(tag.len()),
        );
        let attr = |key: &str| attribute(attributes, key);
        if name == "hierarchy" {
            // Rotated a quarter turn, bounds have the axes of the natural size swapped.
            rotated = matches!(attr("rotation").as_deref(), Some("1" | "3"));
        }
        if name != "node" {
            continue;
        }
        let Some([left, top, right, bottom]) = attr("bounds").as_deref().and_then(bounds) else {
            continue;
        };
        if right <= left || bottom <= top {
            continue;
        }
        extent = (extent.0.max(right), extent.1.max(bottom));
        let text = |key: &str| attr(key).unwrap_or_default();
        nodes.push(json!({
            "id": nodes.len().to_string(),
            "text": text("text"),
            "contentDescription": text("content-desc"),
            "resourceId": text("resource-id"),
            "className": text("class"),
            "packageName": text("package"),
            "clickable": text("clickable") == "true",
            "enabled": text("enabled") == "true",
            "bounds": {"left": left, "top": top, "right": right, "bottom": bottom},
        }));
    }
    let (width, height) = match size {
        Some((width, height)) if rotated => (height, width),
        Some(size) => size,
        None => extent,
    };
    json!({
        "ok": true,
        "capturedAt": captured_at,
        "screen": {"width": width, "height": height},
        "nodes": nodes,
    })
}

fn attribute(attributes: &str, key: &str) -> Option<String> {
    let start = attributes.match_indices(key).map(|(at, _)| at).find(|at| {
        attributes[..*at].ends_with(|c: char| c.is_ascii_whitespace())
            && attributes[at + key.len()..].starts_with("=\"")
    })? + key.len()
        + 2;
    let value = &attributes[start..];
    Some(
        value[..value.find('"')?]
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

/// `[left,top][right,bottom]`; a node that starts off the screen (a negative number) has none.
fn bounds(value: &str) -> Option<[u32; 4]> {
    let inner = value.strip_prefix('[')?.strip_suffix(']')?;
    let (from, to) = inner.split_once("][")?;
    let point = |text: &str| -> Option<(u32, u32)> {
        let (x, y) = text.split_once(',')?;
        Some((x.parse().ok()?, y.parse().ok()?))
    };
    let ((left, top), (right, bottom)) = (point(from)?, point(to)?);
    Some([left, top, right, bottom])
}

/// The tree serve-sim's `ax` answers, whose first frame is the screen.
pub(crate) fn apple_accessibility(snapshot: &Snapshot, (width, height): (u32, u32)) -> Value {
    fn element(node: &AxNode) -> Value {
        let mut out = json!({
            "type": node.role,
            "children": node.children.iter().map(element).collect::<Vec<_>>(),
        });
        if let Some(label) = &node.label {
            out["AXLabel"] = json!(label);
        }
        if let Some(id) = &node.id {
            out["AXUniqueId"] = json!(id);
        }
        if let Some(frame) = &node.frame {
            out["frame"] = json!(frame);
        }
        out
    }
    json!([{
        "type": "Application",
        "AXLabel": snapshot.app,
        "frame": {"x": 0, "y": 0, "width": width, "height": height},
        "children": snapshot.nodes.iter().map(element).collect::<Vec<_>>(),
    }])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldPosture {
    Closed,
    Opened,
}

impl FoldPosture {
    fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Opened => "opened",
        }
    }
}

struct Fold {
    posture: Option<&'static str>,
    angle: f64,
}

/// `getFoldStatus`, after `setFoldPosture` when a posture is given.
pub(crate) async fn fold(
    backend: &AndroidBackend,
    serial: &str,
    posture: Option<FoldPosture>,
) -> Result<Value> {
    let current = read_fold(backend, serial).await?;
    let Some(mut current) = current else {
        if posture.is_some() {
            return Err(Error::Invalid(
                "Selected emulator does not support folding".into(),
            ));
        }
        return Ok(json!({
            "supported": false, "posture": null, "hingeAngle": null, "hingeRange": null,
        }));
    };
    let range = hinge_range(backend, serial).await;
    if let Some(posture) = posture {
        let command = match posture {
            FoldPosture::Closed => "fold",
            FoldPosture::Opened => "unfold",
        };
        let run = adb(backend, serial, &["emu", command], FOLD_TIMEOUT).await;
        if !run.ok || run.stdout.contains("KO:") {
            let detail = [run.stderr.trim(), run.stdout.trim()]
                .into_iter()
                .find(|text| !text.is_empty())
                .map(str::to_owned)
                .or(run.error)
                .unwrap_or_else(|| "unknown error".into());
            return Err(Error::Invalid(format!(
                "Emulator {command} failed: {detail}"
            )));
        }
        let wanted = posture.as_str();
        let deadline = Instant::now() + FOLD_SETTLE;
        let unsupported = Fold {
            posture: None,
            angle: 0.0,
        };
        current = read_fold(backend, serial).await?.unwrap_or(unsupported);
        while current.posture != Some(wanted) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(next) = read_fold(backend, serial).await? {
                current = next;
            }
        }
        if current.posture != Some(wanted) {
            return Err(Error::Invalid(format!(
                "Emulator did not confirm {wanted} posture"
            )));
        }
    }
    Ok(json!({
        "supported": true,
        "posture": current.posture,
        "hingeAngle": number(current.angle),
        "hingeRange": range.map(|(min, max)| json!({"min": number(min), "max": number(max)})),
    }))
}

/// A whole number without a fraction, as JavaScript prints it.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// `readFoldState`: `None` for a device without a hinge.
async fn read_fold(backend: &AndroidBackend, serial: &str) -> Result<Option<Fold>> {
    let is_emulator = serial
        .strip_prefix("emulator-")
        .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    if !is_emulator {
        return Ok(None);
    }
    let get = ["emu", "sensor", "get", "hinge-angle0"];
    let sensor = adb(backend, serial, &get, FOLD_TIMEOUT).await;
    if !sensor.ok {
        return Err(Error::Invalid(format!(
            "Emulator hinge sensor read failed: {}",
            sensor.detail(|| "unknown error".into())
        )));
    }
    // Older emulators do not know the sensor; newer ones disable it on profiles without a hinge.
    let refused = sensor.stdout.split("KO:").skip(1).any(|answer| {
        let answer = answer.trim_start();
        answer.starts_with("'hinge-angle0' sensor is disabled")
            || answer
                .strip_prefix("unknown sensor name:")
                .is_some_and(|name| name.trim_start().starts_with("hinge-angle0"))
    });
    if refused {
        return Ok(None);
    }
    let angle = sensor
        .stdout
        .split("hinge-angle0")
        .skip(1)
        .find_map(|rest| leading_number(rest.trim_start().strip_prefix('=')?.trim_start()))
        .ok_or_else(|| {
            Error::Invalid(format!(
                "Emulator hinge sensor returned an unexpected response: {}",
                sensor.stdout.trim()
            ))
        })?;
    let base_state = ["shell", "cmd", "device_state", "base-state"];
    let state = adb(backend, serial, &base_state, FOLD_TIMEOUT).await;
    let posture = state
        .ok
        .then(|| device_state_posture(&state.stdout))
        .flatten();
    Ok(Some(Fold {
        posture: posture.or(if angle <= 5.0 {
            Some("closed")
        } else if angle >= 175.0 {
            Some("opened")
        } else {
            None
        }),
        angle,
    }))
}

/// The posture on "Base state:", which an app's override of the state does not change, else the
/// first one named.
fn device_state_posture(text: &str) -> Option<&'static str> {
    let named = |text: &str| -> Option<String> {
        text.split("name='").skip(1).find_map(|rest| {
            let name = rest.split_once('\'')?.0;
            (!name.is_empty() && name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
                .then(|| name.to_owned())
        })
    };
    let base = text
        .lines()
        .find_map(|line| named(line.split_once("Base state:")?.1));
    match base.or_else(|| named(text))?.as_str() {
        "CLOSED" => Some("closed"),
        "HALF_OPENED" => Some("half_opened"),
        "OPENED" => Some("opened"),
        "REAR_DISPLAY_MODE" | "FLIPPED" => Some("flipped"),
        "TENT" => Some("tent"),
        _ => None,
    }
}

fn leading_number(text: &str) -> Option<f64> {
    let end = text
        .find(|c: char| !matches!(c, '0'..='9' | '.' | '-' | '+' | 'e' | 'E'))
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

/// `readHingeRange`: the first hinge's range in the config the emulator wrote when it started.
async fn hinge_range(backend: &AndroidBackend, serial: &str) -> Option<(f64, f64)> {
    let run = adb(backend, serial, &["emu", "avd", "path"], FOLD_TIMEOUT).await;
    let avd = run
        .ok
        .then_some(run.stdout.as_str())?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && *line != "OK" && !line.starts_with("KO:"))?;
    let config = tokio::fs::read_to_string(std::path::Path::new(avd).join("hardware-qemu.ini"))
        .await
        .ok()?;
    let ranges = config.lines().find_map(|line| {
        let rest = line.strip_prefix("hw.sensor.hinge.ranges")?;
        rest.trim_start().strip_prefix('=')
    })?;
    let (min, max) = ranges.split(',').next()?.split_once('-')?;
    let (min, max) = (min.trim().parse().ok()?, max.trim().parse().ok()?);
    (min < max).then_some((min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dump_keeps_every_node_on_the_screen() {
        let xml = r#"<?xml version='1.0'?><hierarchy rotation="1"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="a.b" content-desc="" clickable="false" enabled="true" bounds="[0,0][2400,1080]"><node text="A &amp;lt; &quot;B&quot;" hint-text="no" clickable="true" enabled="true" bounds="[10,20][30,40]" /><node text="off" bounds="[-5,0][30,40]" /><node text="empty" bounds="[5,5][5,9]" /></node></hierarchy>"#;
        let snapshot = accessibility_from_dump(xml, Some((1080, 2400)), "now");
        assert_eq!(snapshot["screen"], json!({"width": 2400, "height": 1080}));
        assert_eq!(snapshot["nodes"].as_array().unwrap().len(), 2);
        assert_eq!(snapshot["nodes"][1]["text"], "A &lt; \"B\"");
        assert_eq!(snapshot["nodes"][1]["id"], "1");
        assert_eq!(snapshot["nodes"][1]["clickable"], true);
        let extent = accessibility_from_dump(xml, None, "now");
        assert_eq!(extent["screen"], json!({"width": 2400, "height": 1080}));
    }

    #[test]
    fn an_app_override_does_not_change_the_posture() {
        let text = "Committed state: DeviceState{identifier=3, name='REAR_DISPLAY_MODE'}\nBase state: DeviceState{identifier=2, name='OPENED', app_accessible=true}\n";
        assert_eq!(device_state_posture(text), Some("opened"));
        assert_eq!(device_state_posture("name='CLOSED'"), Some("closed"));
        assert_eq!(device_state_posture("name='CONCURRENT_INNER'"), None);
    }
}
