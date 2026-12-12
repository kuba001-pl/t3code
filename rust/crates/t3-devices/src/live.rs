//! Live screen frames for a viewer, produced only when the screen changes.
//!
//! - x86sim: reads the simulator's shared-memory frame ring (`/dev/shm/x86sim-*-simfb.ring`,
//!   layout in x86sim's `host/simfb/simfb.c`) with `pread`, so no subprocess runs per frame.
//! - Android emulators started with `-grpc`: the emulator's `streamScreenshot`, which pushes a
//!   frame only when the display changes.
//! - Anything else: a screenshot poll that forwards only changed images.
//!
//! Dropping the receiver stops the source.

use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;

use crate::{DeviceBackend, Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra,
    Rgb,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveFrame {
    Raw {
        width: u32,
        height: u32,
        /// Bytes per row.
        stride: u32,
        format: PixelFormat,
        data: Vec<u8>,
    },
    Png(Vec<u8>),
}

pub type LiveFrames = mpsc::Receiver<Result<LiveFrame>>;

/// Frames a viewer has not taken yet; a slow viewer skips frames instead of queueing them.
const QUEUE: usize = 2;

pub(crate) fn channel() -> (mpsc::Sender<Result<LiveFrame>>, LiveFrames) {
    mpsc::channel(QUEUE)
}

/// Sends unless the viewer is behind (the frame is dropped) or gone (returns false).
fn offer(tx: &mpsc::Sender<Result<LiveFrame>>, frame: Result<LiveFrame>) -> bool {
    !matches!(
        tx.try_send(frame),
        Err(mpsc::error::TrySendError::Closed(_))
    )
}

/// The fallback: a screenshot every `every`, forwarded when it differs from the last one.
pub(crate) fn poll_screenshots<B: DeviceBackend + ?Sized + 'static>(
    backend: std::sync::Arc<B>,
    id: String,
    every: Duration,
) -> LiveFrames {
    let (tx, rx) = channel();
    tokio::spawn(async move {
        let mut last: Option<Vec<u8>> = None;
        while !tx.is_closed() {
            match backend.screenshot(&id).await {
                Ok(frame) if last.as_ref() != Some(&frame.png) => {
                    last = Some(frame.png.clone());
                    if !offer(&tx, Ok(LiveFrame::Png(frame.png))) {
                        return;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
            }
            tokio::time::sleep(every).await;
        }
    });
    rx
}

// --- x86sim frame ring -------------------------------------------------------------------------

const RING_MAGIC: &[u8; 4] = b"SFBR";
const RING_HDR: u64 = 4096;
const SLOT_RECS: usize = 4;
/// How often the header is checked for a new frame: one 192-byte read.
const RING_POLL: Duration = Duration::from_millis(16);
/// Readers keep `want_ns` this far ahead so simfb publishes every present, not one a second.
const WANT_AHEAD: Duration = Duration::from_secs(3);

fn le_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn le_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

fn wall_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

struct Ring {
    file: File,
    ino: u64,
}

impl Ring {
    fn open(path: &PathBuf) -> Option<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .ok()?;
        let ino = file.metadata().ok()?.ino();
        Some(Self { file, ino })
    }

    /// The latest frame, if its sequence is not `seen`. A slot rewritten while it was copied is
    /// read again.
    fn latest(&self, seen: u64) -> std::io::Result<Option<(u64, LiveFrame)>> {
        let mut header = [0u8; 64 + 32 * SLOT_RECS];
        self.file.read_exact_at(&mut header, 0)?;
        if &header[0..4] != RING_MAGIC || le_u32(&header, 4) < 2 {
            return Ok(None);
        }
        let seq = le_u64(&header, 32);
        if seq == 0 || seq == seen {
            return Ok(None);
        }
        let slot_bytes = u64::from(le_u32(&header, 12));
        let latest = le_u32(&header, 40) as usize;
        if latest >= SLOT_RECS {
            return Ok(None);
        }
        let rec = 64 + 32 * latest;
        let slot_seq = le_u64(&header, rec);
        let (width, height, stride) = (
            le_u32(&header, rec + 16),
            le_u32(&header, rec + 20),
            le_u32(&header, rec + 24),
        );
        let len = u64::from(stride) * u64::from(height);
        if slot_seq == 0 || width == 0 || len > slot_bytes {
            return Ok(None);
        }
        let mut data = vec![0u8; len as usize];
        self.file
            .read_exact_at(&mut data, RING_HDR + latest as u64 * slot_bytes)?;
        let mut again = [0u8; 8];
        self.file.read_exact_at(&mut again, rec as u64)?;
        if u64::from_le_bytes(again) != slot_seq {
            return Ok(None);
        }
        let frame = LiveFrame::Raw {
            width,
            height,
            stride,
            format: PixelFormat::Bgra,
            data,
        };
        Ok(Some((seq, frame)))
    }

    fn want_frames(&self) {
        let until = wall_ns() + WANT_AHEAD.as_nanos() as u64;
        let _ = self.file.write_all_at(&until.to_le_bytes(), 48);
    }
}

/// The ring's current frame size.
pub(crate) fn ring_size(path: &std::path::Path) -> Option<(u32, u32)> {
    let file = File::open(path).ok()?;
    let mut header = [0u8; 32];
    file.read_exact_at(&mut header, 0).ok()?;
    (&header[0..4] == RING_MAGIC && le_u32(&header, 16) > 0)
        .then(|| (le_u32(&header, 16), le_u32(&header, 20)))
}

/// Follows a frame ring until the receiver is dropped. A ring replaced by a reboot (a new inode
/// at the same path) is reopened.
pub(crate) fn follow_ring(path: PathBuf) -> LiveFrames {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("t3-x86sim-ring".into())
        .spawn(move || {
            let mut ring: Option<Ring> = None;
            let mut seen = 0;
            let mut checked = Instant::now() - Duration::from_secs(10);
            let mut missing_since: Option<Instant> = None;
            while !tx.is_closed() {
                if checked.elapsed() >= Duration::from_secs(1) {
                    checked = Instant::now();
                    let current = std::fs::metadata(&path).ok().map(|m| m.ino());
                    if current.is_none() || ring.as_ref().map(|r| r.ino) != current {
                        ring = Ring::open(&path);
                        seen = 0;
                    }
                    match &ring {
                        Some(ring) => {
                            missing_since = None;
                            ring.want_frames();
                        }
                        None => {
                            let since = *missing_since.get_or_insert_with(Instant::now);
                            if since.elapsed() > Duration::from_secs(30) {
                                let _ = tx.blocking_send(Err(Error::Unavailable(format!(
                                    "no frame ring at {}: is the device running?",
                                    path.display()
                                ))));
                                return;
                            }
                        }
                    }
                }
                if let Some(current) = &ring {
                    match current.latest(seen) {
                        Ok(Some((seq, frame))) => {
                            seen = seq;
                            if !offer(&tx, Ok(frame)) {
                                return;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => ring = None,
                    }
                }
                std::thread::sleep(RING_POLL);
            }
        })
        .expect("ring thread");
    rx
}

// --- Android emulator gRPC ---------------------------------------------------------------------

/// The `grpc.port` and `grpc.token` an emulator publishes in its discovery file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EmulatorGrpc {
    pub port: u16,
    pub token: Option<String>,
}

fn discovery_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        dirs.push(PathBuf::from(runtime).join("avd/running"));
    }
    if let Some(home) = std::env::var_os("ANDROID_EMULATOR_HOME") {
        dirs.push(PathBuf::from(home).join("avd/running"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".android/avd/running"));
    }
    dirs
}

/// Finds the gRPC endpoint of the emulator whose console port is `console`.
pub(crate) fn find_emulator_grpc(console: u16) -> Option<EmulatorGrpc> {
    for dir in discovery_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            if let Some(found) = parse_discovery(&text, console) {
                return Some(found);
            }
        }
    }
    None
}

fn parse_discovery(text: &str, console: u16) -> Option<EmulatorGrpc> {
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .map(str::trim)
    };
    if field("port.serial")?.parse::<u16>().ok()? != console {
        return None;
    }
    Some(EmulatorGrpc {
        port: field("grpc.port")?.parse().ok()?,
        token: field("grpc.token")
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
    })
}

/// Hand-written messages from the SDK's `emulator/lib/emulator_controller.proto`, the fields this
/// uses only.
mod proto {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ImageFormat {
        /// 0 PNG, 1 RGBA8888, 2 RGB888.
        #[prost(int32, tag = "1")]
        pub format: i32,
        #[prost(uint32, tag = "3")]
        pub width: u32,
        #[prost(uint32, tag = "4")]
        pub height: u32,
        #[prost(uint32, tag = "5")]
        pub display: u32,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Image {
        #[prost(message, optional, tag = "1")]
        pub format: Option<ImageFormat>,
        #[prost(bytes = "vec", tag = "4")]
        pub image: Vec<u8>,
        #[prost(uint32, tag = "5")]
        pub seq: u32,
    }

    pub const RGB888: i32 = 2;
}

/// Streams the emulator's screen scaled to fit `max_side` pixels.
pub(crate) async fn stream_emulator(grpc: EmulatorGrpc, max_side: u32) -> Result<LiveFrames> {
    use tonic::codegen::http::uri::PathAndQuery;

    let unavailable = |e: &dyn std::fmt::Display| {
        Error::Unavailable(format!("emulator gRPC on port {}: {e}", grpc.port))
    };
    let transport =
        tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{}", grpc.port))
            .map_err(|e| unavailable(&e))?
            .connect_timeout(Duration::from_secs(3))
            .connect()
            .await
            .map_err(|e| unavailable(&e))?;
    let mut client = tonic::client::Grpc::new(transport);
    client.ready().await.map_err(|e| unavailable(&e))?;
    let mut request = tonic::Request::new(proto::ImageFormat {
        format: proto::RGB888,
        width: max_side,
        height: max_side,
        display: 0,
    });
    if let Some(token) = &grpc.token {
        let value = format!("Bearer {token}")
            .parse()
            .map_err(|_| unavailable(&"token is not a header value"))?;
        request.metadata_mut().insert("authorization", value);
    }
    let path =
        PathAndQuery::from_static("/android.emulation.control.EmulatorController/streamScreenshot");
    let codec = tonic_prost::ProstCodec::<proto::ImageFormat, proto::Image>::default();
    let mut stream = client
        .server_streaming(request, path, codec)
        .await
        .map_err(|e| unavailable(&e.message()))?
        .into_inner();
    let (tx, rx) = channel();
    tokio::spawn(async move {
        // The emulator also resends an unchanged screen every few seconds; those are dropped
        // here rather than re-encoded and re-sent to every viewer.
        let mut last: Vec<u8> = Vec::new();
        loop {
            let next = tokio::select! {
                next = stream.message() => next,
                () = tx.closed() => return,
            };
            let image = match next {
                Ok(Some(image)) => image,
                Ok(None) => return,
                Err(status) => {
                    let _ = tx
                        .send(Err(Error::Unavailable(format!(
                            "emulator screen stream ended: {}",
                            status.message()
                        ))))
                        .await;
                    return;
                }
            };
            let Some(format) = image.format else { continue };
            let (width, height) = (format.width, format.height);
            if width == 0 || image.image.len() < (width * height * 3) as usize {
                continue;
            }
            if image.image == last {
                continue;
            }
            last.clone_from(&image.image);
            let frame = LiveFrame::Raw {
                width,
                height,
                stride: width * 3,
                format: PixelFormat::Rgb,
                data: image.image,
            };
            if !offer(&tx, Ok(frame)) {
                return;
            }
        }
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_emulator_discovery() {
        let text = "grpc.port=8554\ngrpc.token=abc\nport.serial=5554\nport.adb=5555\n";
        assert_eq!(
            parse_discovery(text, 5554),
            Some(EmulatorGrpc {
                port: 8554,
                token: Some("abc".into())
            })
        );
        assert_eq!(parse_discovery(text, 5556), None);
        assert_eq!(
            parse_discovery("port.serial=5554\ngrpc.port=8600\n", 5554),
            Some(EmulatorGrpc {
                port: 8600,
                token: None
            })
        );
    }
}
