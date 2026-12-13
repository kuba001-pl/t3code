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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;

use crate::{DeviceBackend, Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra,
    Rgb,
}

/// A raw frame's pixels. A frame read from the x86sim ring hands its buffer back to the ring
/// when dropped, so following a screen does not allocate a new frame-sized buffer per frame.
pub struct FrameData {
    bytes: Vec<u8>,
    spare: Option<Arc<Mutex<Option<Vec<u8>>>>>,
}

impl FrameData {
    fn pooled(bytes: Vec<u8>, spare: &Arc<Mutex<Option<Vec<u8>>>>) -> Self {
        Self {
            bytes,
            spare: Some(spare.clone()),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl From<Vec<u8>> for FrameData {
    fn from(bytes: Vec<u8>) -> Self {
        Self { bytes, spare: None }
    }
}

impl std::ops::Deref for FrameData {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for FrameData {
    fn drop(&mut self) {
        if let Some(spare) = &self.spare {
            let mut slot = lock(spare);
            if slot.is_none() {
                *slot = Some(std::mem::take(&mut self.bytes));
            }
        }
    }
}

impl Clone for FrameData {
    fn clone(&self) -> Self {
        self.bytes.clone().into()
    }
}

impl PartialEq for FrameData {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for FrameData {}

impl std::fmt::Debug for FrameData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FrameData({} bytes)", self.bytes.len())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveFrame {
    Raw {
        width: u32,
        height: u32,
        /// Bytes per row.
        stride: u32,
        format: PixelFormat,
        data: FrameData,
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
    backend: Arc<B>,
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
    len: u64,
    /// The buffer the last frame handed back, reused for the next read.
    spare: Arc<Mutex<Option<Vec<u8>>>>,
}

/// Where the latest frame sits, from a header whose every field was checked against the file.
#[derive(Debug, PartialEq, Eq)]
struct Slot {
    seq: u64,
    slot_seq: u64,
    record: usize,
    offset: u64,
    width: u32,
    height: u32,
    stride: u32,
}

/// The header's latest frame, unless it is unready, unchanged since `seen`, or inconsistent with
/// itself or the file's length, in which case it is skipped rather than trusted.
fn latest_slot(header: &[u8], file_len: u64, seen: u64) -> Option<Slot> {
    if header.len() < 64 + 32 * SLOT_RECS || &header[0..4] != RING_MAGIC || le_u32(header, 4) < 2 {
        return None;
    }
    let seq = le_u64(header, 32);
    if seq == 0 || seq == seen {
        return None;
    }
    // The slot count (x86sim's rings have 3); a header that leaves it 0 means all four records.
    let slots = match le_u32(header, 8) as usize {
        0 => SLOT_RECS,
        n => n,
    };
    let slot_bytes = u64::from(le_u32(header, 12));
    let latest = le_u32(header, 40) as usize;
    if slot_bytes == 0 || slots > SLOT_RECS || latest >= slots {
        return None;
    }
    if RING_HDR + slot_bytes * slots as u64 > file_len {
        return None;
    }
    let record = 64 + 32 * latest;
    let slot_seq = le_u64(header, record);
    let (width, height, stride) = (
        le_u32(header, record + 16),
        le_u32(header, record + 20),
        le_u32(header, record + 24),
    );
    let row = u64::from(width) * 4;
    let len = u64::from(stride) * u64::from(height);
    if slot_seq == 0 || width == 0 || height == 0 || u64::from(stride) < row || len > slot_bytes {
        return None;
    }
    Some(Slot {
        seq,
        slot_seq,
        record,
        offset: RING_HDR + latest as u64 * slot_bytes,
        width,
        height,
        stride,
    })
}

impl Ring {
    fn open(path: &PathBuf) -> Option<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        Some(Self {
            file,
            ino: meta.ino(),
            len: meta.len(),
            spare: Arc::default(),
        })
    }

    /// The latest frame, if its sequence is not `seen`. A slot rewritten while it was copied is
    /// read again.
    fn latest(&self, seen: u64) -> std::io::Result<Option<(u64, LiveFrame)>> {
        let mut header = [0u8; 64 + 32 * SLOT_RECS];
        self.file.read_exact_at(&mut header, 0)?;
        let Some(slot) = latest_slot(&header, self.len, seen) else {
            return Ok(None);
        };
        let len = (u64::from(slot.stride) * u64::from(slot.height)) as usize;
        let mut data = lock(&self.spare).take().unwrap_or_default();
        // A same-size frame, the usual case, reuses the buffer without touching it.
        data.resize(len, 0);
        self.file.read_exact_at(&mut data, slot.offset)?;
        let mut again = [0u8; 8];
        self.file.read_exact_at(&mut again, slot.record as u64)?;
        if u64::from_le_bytes(again) != slot.slot_seq {
            *lock(&self.spare) = Some(data);
            return Ok(None);
        }
        let frame = LiveFrame::Raw {
            width: slot.width,
            height: slot.height,
            stride: slot.stride,
            format: PixelFormat::Bgra,
            data: FrameData::pooled(data, &self.spare),
        };
        Ok(Some((slot.seq, frame)))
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
    let (width, height) = (le_u32(&header, 16), le_u32(&header, 20));
    (&header[0..4] == RING_MAGIC && width > 0 && height > 0).then_some((width, height))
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
                    let meta = std::fs::metadata(&path).ok();
                    let current = meta.as_ref().map(MetadataExt::ino);
                    if current.is_none() || ring.as_ref().map(|r| r.ino) != current {
                        ring = Ring::open(&path);
                        seen = 0;
                    } else if let (Some(ring), Some(meta)) = (ring.as_mut(), meta) {
                        ring.len = meta.len();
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
                // While the viewer has not taken the queued frames, skip the read: `seen` stays
                // put, so the newest frame is read once there is room.
                if let Some(current) = ring.as_ref().filter(|_| tx.capacity() > 0) {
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
        /// Output only: how the emulator already turned the image (its sensor's rotation).
        #[prost(message, optional, tag = "2")]
        pub rotation: Option<Rotation>,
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

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Rotation {
        /// Quarter turns: 0 portrait, 1 landscape, 2 reverse portrait, 3 reverse landscape.
        #[prost(int32, tag = "1")]
        pub rotation: i32,
    }

    pub const RGB888: i32 = 2;
}

/// Turns an RGB888 image `quarters` quarter turns counter-clockwise. Returns the new size.
pub(crate) fn rotate_rgb(
    data: &[u8],
    width: u32,
    height: u32,
    quarters: u32,
) -> (u32, u32, Vec<u8>) {
    let (w, h) = (width as usize, height as usize);
    let quarters = quarters % 4;
    if quarters == 0 {
        return (width, height, data[..w * h * 3].to_vec());
    }
    let (nw, nh) = if quarters == 2 { (w, h) } else { (h, w) };
    let mut out = vec![0u8; w * h * 3];
    for ny in 0..nh {
        for nx in 0..nw {
            let (x, y) = match quarters {
                1 => (w - 1 - ny, nx),
                2 => (w - 1 - nx, h - 1 - ny),
                _ => (ny, h - 1 - nx),
            };
            let from = (y * w + x) * 3;
            let to = (ny * nw + nx) * 3;
            out[to..to + 3].copy_from_slice(&data[from..from + 3]);
        }
    }
    (nw as u32, nh as u32, out)
}

/// Streams the emulator's screen scaled to fit `max_side` pixels, upright.
///
/// The emulator turns its image by its sensor's rotation only. When Android rotates its display
/// on its own (an app locked to landscape, the rotation setting), the content lies sideways in
/// the image, so it is turned by `display` (Android's display rotation, in quarter turns) less
/// the sensor's. `activity` is notified on each new image, so whoever keeps `display` current
/// only reads it while the screen changes.
pub(crate) async fn stream_emulator(
    grpc: EmulatorGrpc,
    max_side: u32,
    mut display: tokio::sync::watch::Receiver<u32>,
    activity: Arc<tokio::sync::Notify>,
) -> Result<LiveFrames> {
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
        rotation: None,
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
        let mut last_size = (0, 0);
        let mut sensor = 0;
        let mut turned = 0;
        loop {
            let next = tokio::select! {
                next = stream.message() => next,
                () = tx.closed() => return,
                changed = display.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    // A rotation with nothing else changing still needs the image turned.
                    let quarters = (4 + *display.borrow_and_update() - sensor) % 4;
                    if quarters == turned || last.is_empty() {
                        continue;
                    }
                    turned = quarters;
                    let (width, height, data) = rotate_rgb(&last, last_size.0, last_size.1, quarters);
                    let frame = LiveFrame::Raw {
                        width,
                        height,
                        stride: width * 3,
                        format: PixelFormat::Rgb,
                        data: data.into(),
                    };
                    if !offer(&tx, Ok(frame)) {
                        return;
                    }
                    continue;
                }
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
            activity.notify_one();
            sensor = format
                .rotation
                .map_or(0, |r| u32::try_from(r.rotation).unwrap_or(0) % 4);
            let quarters = (4 + *display.borrow_and_update() - sensor) % 4;
            if image.image == last && quarters == turned {
                continue;
            }
            last.clone_from(&image.image);
            last_size = (width, height);
            turned = quarters;
            let (width, height, data) = if quarters == 0 {
                (width, height, image.image)
            } else {
                rotate_rgb(&image.image, width, height, quarters)
            };
            let frame = LiveFrame::Raw {
                width,
                height,
                stride: width * 3,
                format: PixelFormat::Rgb,
                data: data.into(),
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

    /// A header with one 4x2 frame (stride 16) in slot 1 of four 64-byte slots.
    fn header() -> Vec<u8> {
        let mut h = vec![0u8; 64 + 32 * SLOT_RECS];
        h[0..4].copy_from_slice(RING_MAGIC);
        h[4..8].copy_from_slice(&2u32.to_le_bytes());
        h[12..16].copy_from_slice(&64u32.to_le_bytes());
        h[32..40].copy_from_slice(&7u64.to_le_bytes());
        h[40..44].copy_from_slice(&1u32.to_le_bytes());
        let rec = 64 + 32;
        h[rec..rec + 8].copy_from_slice(&7u64.to_le_bytes());
        h[rec + 16..rec + 20].copy_from_slice(&4u32.to_le_bytes());
        h[rec + 20..rec + 24].copy_from_slice(&2u32.to_le_bytes());
        h[rec + 24..rec + 28].copy_from_slice(&16u32.to_le_bytes());
        h
    }

    const FILE_LEN: u64 = RING_HDR + 4 * 64;

    #[test]
    fn turns_sideways_frames_upright() {
        // 3x2, pixels numbered row by row (one byte each, repeated for RGB).
        let px = |v: &[u8]| v.iter().flat_map(|&b| [b, b, b]).collect::<Vec<_>>();
        let image = px(&[1, 2, 3, 4, 5, 6]);
        // Counter-clockwise: the right column becomes the top row.
        assert_eq!(rotate_rgb(&image, 3, 2, 1), (2, 3, px(&[3, 6, 2, 5, 1, 4])));
        assert_eq!(rotate_rgb(&image, 3, 2, 2), (3, 2, px(&[6, 5, 4, 3, 2, 1])));
        assert_eq!(rotate_rgb(&image, 3, 2, 3), (2, 3, px(&[4, 1, 5, 2, 6, 3])));
        assert_eq!(rotate_rgb(&image, 3, 2, 4), (3, 2, image.clone()));
    }

    #[test]
    fn reads_a_consistent_ring_header() {
        let slot = latest_slot(&header(), FILE_LEN, 0).unwrap();
        assert_eq!((slot.seq, slot.offset), (7, RING_HDR + 64));
        assert_eq!((slot.width, slot.height, slot.stride), (4, 2, 16));
        assert_eq!(latest_slot(&header(), FILE_LEN, 7), None, "already seen");
        // x86sim's three-slot ring is as long as its three slots.
        let mut three = header();
        three[8..12].copy_from_slice(&3u32.to_le_bytes());
        assert!(latest_slot(&three, RING_HDR + 3 * 64, 0).is_some());
        assert_eq!(latest_slot(&three, RING_HDR + 2 * 64, 0), None);
    }

    #[test]
    fn skips_ring_headers_that_disagree_with_the_file() {
        let set = |at: usize, v: u32| {
            let mut h = header();
            h[at..at + 4].copy_from_slice(&v.to_le_bytes());
            h
        };
        let rec = 64 + 32;
        // A stride narrower than a row would index past each row.
        assert_eq!(latest_slot(&set(rec + 24, 8), FILE_LEN, 0), None);
        // A frame larger than its slot.
        assert_eq!(latest_slot(&set(rec + 20, 5), FILE_LEN, 0), None);
        assert_eq!(latest_slot(&set(12, 0), FILE_LEN, 0), None);
        assert_eq!(latest_slot(&set(40, 4), FILE_LEN, 0), None);
        // Slots that run past the end of the file.
        assert_eq!(latest_slot(&header(), FILE_LEN - 1, 0), None);
        assert_eq!(latest_slot(&set(12, u32::MAX), FILE_LEN, 0), None);
        assert_eq!(latest_slot(&header()[..100], FILE_LEN, 0), None);
    }

    #[test]
    fn ring_buffers_come_back_for_the_next_frame() {
        let spare = Arc::default();
        let data = FrameData::pooled(vec![1, 2, 3], &spare);
        let copy = data.clone();
        drop(copy);
        assert!(lock(&spare).is_none(), "clones are not pooled");
        drop(data);
        assert_eq!(lock(&spare).take(), Some(vec![1, 2, 3]));
    }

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
