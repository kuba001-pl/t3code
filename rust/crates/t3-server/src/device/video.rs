//! H.264 for remote viewers, the way serve-sim and serve-emu stream it: one `ffmpeg` encoder per
//! viewer (so each starts on a key frame), fed only the newest frame, at the device's resolution.
//! NVENC is used when this machine has it (the GPU does the colour conversion and encoding),
//! otherwise libx264. Without ffmpeg there is no video and callers fall back to JPEG.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use t3_devices::PixelFormat;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{OnceCell, mpsc, watch};

use super::live::LiveFrame;

/// The encoder writes a frame in one go; output quiet this long ends the access unit.
const UNIT_QUIET: Duration = Duration::from_millis(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Nvenc,
    X264,
}

/// The H.264 encoder this machine has, probed once.
pub async fn codec() -> Option<Codec> {
    static CODEC: OnceCell<Option<Codec>> = OnceCell::const_new();
    *CODEC
        .get_or_init(|| async {
            for (codec, name) in [(Codec::Nvenc, "h264_nvenc"), (Codec::X264, "libx264")] {
                let probe = Command::new("ffmpeg")
                    .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
                    .args([
                        "-f",
                        "lavfi",
                        "-i",
                        "color=c=black:s=256x256",
                        "-frames:v",
                        "1",
                    ])
                    .args(["-c:v", name, "-f", "null", "-"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status();
                if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(10), probe).await
                    && status.success()
                {
                    return Some(codec);
                }
            }
            None
        })
        .await
}

/// A running encoder for frames of one size and layout.
pub struct Encoder {
    key: (u32, u32, u32, PixelFormat),
    frames: watch::Sender<Option<Arc<LiveFrame>>>,
    units: mpsc::Receiver<Vec<u8>>,
    _child: Child,
}

impl Encoder {
    /// Starts an encoder for frames shaped like `frame`.
    pub fn start(frame: &LiveFrame, codec: Codec) -> std::io::Result<Self> {
        let (pix_fmt, bpp) = match frame.format {
            // The ring's alpha is opaque; reading it as padding lets NVENC take it directly.
            PixelFormat::Bgra => ("bgr0", 4),
            PixelFormat::Rgb => ("rgb24", 3),
        };
        let columns = frame.stride / bpp;
        // H.264 wants even sizes; a padded row is read as a wider image and cropped back.
        let crop = format!("crop={}:{}:0:0", frame.width & !1, frame.height & !1);
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-s"])
            .arg(format!("{columns}x{}", frame.height))
            .args(["-framerate", "60", "-i", "pipe:0", "-vf", &crop]);
        match codec {
            Codec::Nvenc => cmd
                .args(["-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ull"])
                .args(["-zerolatency", "1", "-delay", "0", "-bf", "0", "-g", "600"])
                .args([
                    "-rc",
                    "constqp",
                    "-qp",
                    "20",
                    "-profile:v",
                    "high",
                    "-aud",
                    "1",
                ])
                .args(["-pix_fmt", if bpp == 4 { "bgr0" } else { "yuv420p" }]),
            Codec::X264 => cmd
                .args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                ])
                .args([
                    "-crf",
                    "18",
                    "-profile:v",
                    "baseline",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .args(["-g", "600", "-x264-params", "aud=1:repeat-headers=1"]),
        };
        let mut child = cmd
            .args(["-f", "h264", "-flush_packets", "1", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let (frames, mut latest) = watch::channel::<Option<Arc<LiveFrame>>>(None);
        let len = (frame.stride * frame.height) as usize;
        tokio::spawn(async move {
            while latest.changed().await.is_ok() {
                let frame = latest.borrow_and_update().clone();
                if let Some(frame) = frame
                    && stdin.write_all(&frame.data[..len]).await.is_err()
                {
                    return;
                }
            }
        });
        let (tx, units) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut splitter = AccessUnits::default();
            let mut chunk = vec![0u8; 256 * 1024];
            loop {
                let read = tokio::time::timeout(UNIT_QUIET, stdout.read(&mut chunk)).await;
                let ready = match read {
                    Ok(Ok(0) | Err(_)) => return,
                    Ok(Ok(n)) => splitter.push(&chunk[..n]),
                    Err(_) => splitter.flush().into_iter().collect(),
                };
                for unit in ready {
                    if tx.send(unit).await.is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Self {
            key: shape(frame),
            frames,
            units,
            _child: child,
        })
    }

    /// Whether `frame` can go to this encoder (same size and layout).
    pub fn fits(&self, frame: &LiveFrame) -> bool {
        self.key == shape(frame)
    }

    /// Queues `frame`, replacing one the encoder has not taken yet.
    pub fn feed(&self, frame: Arc<LiveFrame>) {
        self.frames.send_replace(Some(frame));
    }

    /// The next access unit, Annex B; `None` once the encoder has ended.
    pub async fn next(&mut self) -> Option<Vec<u8>> {
        self.units.recv().await
    }
}

fn shape(frame: &LiveFrame) -> (u32, u32, u32, PixelFormat) {
    (frame.width, frame.height, frame.stride, frame.format)
}

/// The next unit of an optional encoder; never resolves without one.
pub async fn next_unit(encoder: &mut Option<Encoder>) -> Option<Vec<u8>> {
    match encoder {
        Some(encoder) => encoder.next().await,
        None => std::future::pending().await,
    }
}

/// Splits the encoder's Annex B output into access units at each access unit delimiter.
#[derive(Default)]
pub struct AccessUnits {
    buf: Vec<u8>,
}

impl AccessUnits {
    const AUD: [u8; 4] = [0, 0, 1, 9];

    /// The units `chunk` completes.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        let mut units = Vec::new();
        while let Some(start) = find(&self.buf, &Self::AUD, 0)
            && let Some(next) = find(&self.buf, &Self::AUD, start + Self::AUD.len())
        {
            let end = if next > 0 && self.buf[next - 1] == 0 {
                next - 1
            } else {
                next
            };
            units.push(self.buf[..end].to_vec());
            self.buf.drain(..end);
        }
        units
    }

    /// The unit in progress, once the encoder has gone quiet.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        find(&self.buf, &Self::AUD, 0)?;
        Some(std::mem::take(&mut self.buf))
    }
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// The NAL units of an Annex B buffer, without start codes.
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let mut end = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            &data[start..end]
        })
        .collect()
}

pub fn is_key(unit: &[u8]) -> bool {
    nal_units(unit)
        .iter()
        .any(|n| n.first().is_some_and(|b| b & 0x1f == 5))
}

/// Turns Annex B access units into serve-sim's AVCC records: a decoder configuration
/// (`avcC`, tag 1) whenever the parameter sets change, then each frame as length-prefixed NAL
/// units (tag 2 key frame, tag 3 delta).
#[derive(Default)]
pub struct AvccPackets {
    config: Option<Vec<u8>>,
}

pub const TAG_DESCRIPTION: u8 = 1;
pub const TAG_KEYFRAME: u8 = 2;
pub const TAG_DELTA: u8 = 3;

impl AvccPackets {
    /// The `(tag, payload)` records for one access unit.
    pub fn push(&mut self, unit: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let (mut sps, mut pps) = (None, None);
        let mut key = false;
        let mut frame = Vec::with_capacity(unit.len());
        for nal in nal_units(unit) {
            let Some(&head) = nal.first() else { continue };
            match head & 0x1f {
                7 => sps = Some(nal),
                8 => pps = Some(nal),
                // Delimiters and SEI carry nothing a decoder configured from avcC needs.
                6 | 9 => {}
                kind => {
                    key |= kind == 5;
                    frame.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    frame.extend_from_slice(nal);
                }
            }
        }
        if let (Some(sps), Some(pps)) = (sps, pps)
            && sps.len() >= 4
        {
            let config = avcc_config(sps, pps);
            if self.config.as_ref() != Some(&config) {
                self.config = Some(config.clone());
                out.push((TAG_DESCRIPTION, config));
            }
        }
        if !frame.is_empty() && self.config.is_some() {
            out.push((if key { TAG_KEYFRAME } else { TAG_DELTA }, frame));
        }
        out
    }
}

/// An `AVCDecoderConfigurationRecord` with one SPS and one PPS and 4-byte NAL lengths.
fn avcc_config(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUD: [u8; 6] = [0, 0, 0, 1, 9, 0xf0];

    #[test]
    fn splits_the_stream_at_access_unit_delimiters() {
        let mut units = AccessUnits::default();
        let first = [
            0, 0, 0, 1, 9, 0x10, 0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 2,
        ];
        let second = [0, 0, 0, 1, 9, 0x30, 0, 0, 0, 1, 0x41, 3];
        assert!(units.push(&first[..7]).is_empty());
        assert!(units.push(&first[7..]).is_empty());
        assert_eq!(units.push(&second), vec![first.to_vec()]);
        assert_eq!(units.flush(), Some(second.to_vec()));
        assert_eq!(units.flush(), None);
    }

    #[test]
    fn packs_access_units_as_avcc_records() {
        let sps = [0x67, 0x64, 0x00, 0x1f, 0xac];
        let pps = [0x68, 0xee, 0x3c];
        let idr = [0x65, 0x88, 0x84];
        let unit = [
            &AUD[..],
            &[0, 0, 0, 1],
            &sps,
            &[0, 0, 0, 1],
            &pps,
            &[0, 0, 1],
            &idr,
        ]
        .concat();
        assert!(is_key(&unit));
        let mut packets = AvccPackets::default();
        let records = packets.push(&unit);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, TAG_DESCRIPTION);
        assert_eq!(&records[0].1[..6], &[1, 0x64, 0x00, 0x1f, 0xff, 0xe1]);
        assert_eq!(
            records[1],
            (TAG_KEYFRAME, [&[0, 0, 0, 3][..], &idr].concat())
        );
        // The same parameter sets are not described again; a delta follows.
        let delta = [&AUD[..], &[0, 0, 0, 1, 0x41, 7]].concat();
        assert_eq!(packets.push(&unit)[0].0, TAG_KEYFRAME);
        assert_eq!(
            packets.push(&delta),
            vec![(TAG_DELTA, vec![0, 0, 0, 2, 0x41, 7])]
        );
    }
}
