//! X86SimBackend against a stand-in `x86sim` script (tests/fixtures/x86sim).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use t3_devices::{Button, DeviceBackend, Input, Level, Swipe, Target, X86SimBackend};

/// A 1x1 PNG.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\0\0\0\rIDATx\x9cc\0\x01\0\0\x05\0\x01\r\n-\xb4\0\0\0\0IEND\xaeB`\x82";

/// Tests run on parallel threads: a stub script still open for writing in one test is inherited
/// by another test's forked child, and exec then fails with ETXTBSY. One stub at a time.
static STUBS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Stub {
    dir: tempfile::TempDir,
    backend: X86SimBackend,
    _serial: tokio::sync::MutexGuard<'static, ()>,
}

impl Stub {
    async fn new() -> Self {
        let serial = STUBS.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/x86sim");
        for entry in std::fs::read_dir(fixtures).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
        }
        std::fs::write(dir.path().join("tiny.png"), PNG).unwrap();
        // The iOS runtime is installed; watchOS, tvOS and visionOS are not.
        std::fs::create_dir_all(dir.path().join("runtimes/ios-27.2-24B8117-arm64")).unwrap();
        let bin = dir.path().join("x86sim");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            backend: X86SimBackend::with_binary(bin),
            dir,
            _serial: serial,
        }
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

#[tokio::test]
async fn readiness_reports_missing_xcode_parts() {
    let stub = Stub::new().await;
    let readiness = stub.backend.readiness().await;
    assert!(!readiness.ready);
    let failed: Vec<_> = readiness
        .checks
        .iter()
        .filter(|c| c.level == Level::Fail)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(failed, ["Apple's simulator parts", "Runtimes"]);
}

#[tokio::test]
async fn boot_creates_a_preset_then_waits_for_home() {
    let stub = Stub::new().await;
    // Nothing is made yet: every preset is listed, off, ready to be created by its first start.
    let listed = stub.backend.list().await.unwrap();
    assert_eq!(listed.len(), t3_devices::PRESETS.len());
    assert!(listed.iter().all(|d| !d.booted));
    let device = stub.backend.boot("iphone-18-pro").await.unwrap();
    assert!(device.booted);
    assert_eq!(device.model.as_deref(), Some("iPhone 18 Pro"));
    assert_eq!(device.os_version.as_deref(), Some("27.2"));
    assert_eq!(
        stub.calls(),
        [
            "device list --json",
            "device list --json",
            "device create --model iPhone 18 Pro iphone-18-pro",
            "start iphone-18-pro",
            "--phone iphone-18-pro wait home 600",
            "device list --json",
        ]
    );
    // Booting a running device only waits for its home screen.
    stub.backend.boot("iphone-18-pro").await.unwrap();
    assert!(!stub.calls().iter().skip(6).any(|c| c.starts_with("start")));

    stub.backend.shutdown("iphone-18-pro").await.unwrap();
    assert!(!stub.backend.list().await.unwrap()[0].booted);
}

#[tokio::test]
async fn boot_rejects_unknown_names() {
    let stub = Stub::new().await;
    let err = stub.backend.boot("my-phone").await.unwrap_err();
    assert!(err.to_string().contains("iphone-18-pro"), "{err}");
    let err = stub.backend.boot("--help").await.unwrap_err();
    assert_eq!(err.kind(), "invalid_request");
}

#[tokio::test]
async fn snapshot_keeps_x86sim_refs() {
    let stub = Stub::new().await;
    let snapshot = stub.backend.snapshot("iphone-18-pro").await.unwrap();
    // snapshot.json is real output from an iPhone 18 Pro on its home screen.
    assert_eq!(snapshot.app.as_deref(), Some("com.apple.springboard"));
    assert_eq!(snapshot.nodes.len(), 15);
    let settings = snapshot.find("@e14").unwrap();
    assert_eq!(settings.label.as_deref(), Some("Settings"));
    let text = snapshot.to_text();
    assert!(
        text.contains("\n@e14 [icon] \"Settings\" id=Settings (340,234)\n"),
        "{text}"
    );
    assert!(
        text.contains("@e19 [text] \"1:34\u{202f}PM\" (82,33)"),
        "{text}"
    );
}

#[tokio::test]
async fn input_maps_to_x86sim_verbs() {
    let stub = Stub::new().await;
    let id = "iphone-18-pro";
    let inputs = [
        Input::Tap {
            target: Target::Ref("@e3".into()),
        },
        Input::Tap {
            target: Target::Point { x: 10.4, y: 20.6 },
        },
        Input::Type {
            text: "-hello world".into(),
            into: Some(Target::Ref("@e2".into())),
        },
        Input::Swipe { swipe: Swipe::Up },
        Input::Swipe {
            swipe: Swipe::Line {
                from: (1.0, 2.0),
                to: (3.0, 4.0),
                ms: 250,
            },
        },
        Input::Press {
            button: Button::Home,
        },
        Input::Press {
            button: Button::Back,
        },
    ];
    for input in &inputs {
        stub.backend.input(id, input).await.unwrap();
    }
    stub.backend
        .launch(id, "com.apple.Preferences")
        .await
        .unwrap();
    let p = "--phone iphone-18-pro";
    assert_eq!(
        stub.calls(),
        [
            format!("{p} tap @e3"),
            format!("{p} tap 10 21"),
            format!("{p} type --into @e2 -- -hello world"),
            format!("{p} swipe up"),
            format!("{p} swipe 1 2 3 4 250"),
            format!("{p} button home"),
            format!("{p} swipe back"),
            format!("{p} launch com.apple.Preferences"),
        ]
    );
}

#[tokio::test]
async fn screenshot_and_record_write_files() {
    let stub = Stub::new().await;
    let frame = stub.backend.screenshot("iphone-18-pro").await.unwrap();
    assert_eq!((frame.width, frame.height), (1, 1));

    let out = stub.path("run.mp4");
    stub.backend.record("iphone-18-pro", &out, 1).await.unwrap();
    assert!(out.exists());
    let calls = stub.calls();
    assert!(calls[0].starts_with("--phone iphone-18-pro screenshot "));
    assert_eq!(
        calls[1..],
        [
            format!("record iphone-18-pro start {} --max 1", out.display()),
            "record iphone-18-pro stop".to_owned(),
        ]
    );
}

#[tokio::test]
async fn failures_carry_x86sim_stderr() {
    let stub = Stub::new().await;
    let err = stub
        .backend
        .launch("other", "com.example")
        .await
        .unwrap_err();
    assert_eq!(err.kind(), "command_failed");
    assert!(err.to_string().contains("x86sim: no device"), "{err}");
}
