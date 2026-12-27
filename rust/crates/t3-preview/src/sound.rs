//! Sound files, decoded a piece at a time as they play.

use std::io::{Cursor, Read};
use std::sync::Arc;

use opus_decoder::OpusDecoder;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSourceStream, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Time, TimeBase};

use crate::protocol::{Failure, Reply, Request};
use crate::{Answer, Document};

/// How much one answer holds, in seconds.
const PIECE: f64 = 1.;
/// Opus always decodes at this rate.
const OPUS_RATE: u32 = 48_000;
/// Packets in a row that decode to nothing before the file counts as broken.
const BAD_PACKETS: usize = 2_000;

enum Decoder {
    Symphonia(Box<dyn AudioDecoder>),
    Opus(Box<OpusDecoder>, Vec<i16>),
}

impl Decoder {
    fn new(params: &AudioCodecParameters) -> Option<Self> {
        if params.codec == CODEC_ID_OPUS {
            let channels = params
                .channels
                .as_ref()
                .map_or(2, symphonia::core::audio::Channels::count);
            let decoder = OpusDecoder::new(OPUS_RATE, channels).ok()?;
            let room = decoder.max_frame_size_per_channel() * channels;
            return Some(Self::Opus(Box::new(decoder), vec![0; room]));
        }
        symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .ok()
            .map(Self::Symphonia)
    }

    fn reset(&mut self) {
        match self {
            Self::Symphonia(decoder) => decoder.reset(),
            Self::Opus(decoder, _) => decoder.reset(),
        }
    }

    /// The packet's samples, with their rate and channels; `None` for one that can't be read.
    fn decode(&mut self, packet: &Packet, into: &mut Vec<i16>) -> Option<(u32, usize)> {
        match self {
            Self::Symphonia(decoder) => {
                let buffer = decoder.decode(packet).ok()?;
                let spec = buffer.spec();
                let shape = (spec.rate(), spec.channels().count());
                buffer.copy_to_vec_interleaved(into);
                Some(shape)
            }
            Self::Opus(decoder, room) => {
                let channels = room.len() / decoder.max_frame_size_per_channel().max(1);
                let frames = decoder.decode(&packet.data, room, false).ok()?;
                into.clear();
                into.extend_from_slice(room.get(..frames * channels)?);
                Some((OPUS_RATE, channels))
            }
        }
    }
}

pub(crate) struct Sound {
    bytes: Arc<[u8]>,
    name: String,
    reader: Box<dyn FormatReader>,
    decoder: Decoder,
    track: u32,
    time_base: TimeBase,
    start: f64,
    /// In seconds.
    duration: f64,
    rate: u32,
    channels: usize,
    /// Where the next piece starts, and samples decoded past the last one.
    at: f64,
    rest: Vec<i16>,
    ended: bool,
}

fn reader(bytes: &Arc<[u8]>, name: &str) -> Option<Box<dyn FormatReader>> {
    let source = Box::new(Cursor::new(bytes.clone()));
    let mut hint = Hint::new();
    if let Some((_, extension)) = name.rsplit_once('.') {
        hint.with_extension(extension);
    }
    symphonia::default::get_probe()
        .probe(
            &hint,
            MediaSourceStream::new(source, Default::default()),
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .ok()
}

/// The end of the track's last packet, for files that don't say how long they are.
fn measured(reader: &mut dyn FormatReader, track: u32, time_base: TimeBase, start: f64) -> f64 {
    let mut end = start;
    while let Ok(Some(packet)) = reader.next_packet() {
        if packet.track_id == track {
            let from = time_base.calc_time_saturating(packet.pts).as_secs_f64();
            let length = time_base.calc_duration_saturating(packet.dur).as_secs_f64();
            end = end.max(from + length);
        }
    }
    end - start
}

impl Sound {
    fn new(bytes: &Arc<[u8]>, name: &str) -> Option<Self> {
        let reader = reader(bytes, name)?;
        let track = reader.default_track(TrackType::Audio)?;
        let params = track.codec_params.as_ref()?.audio()?;
        let decoder = Decoder::new(params)?;
        let rate = params.sample_rate.unwrap_or(OPUS_RATE);
        let time_base = track.time_base.or_else(|| TimeBase::try_from_recip(rate))?;
        let start = time_base.calc_time_saturating(track.start_ts).as_secs_f64();
        let id = track.id;
        let known = match (track.num_frames, track.duration) {
            (Some(frames), _) if frames > 0 => Some(frames as f64 / f64::from(rate)),
            (_, Some(duration)) => Some(time_base.calc_duration_saturating(duration).as_secs_f64()),
            _ => None,
        };
        let duration = known.filter(|duration| *duration > 0.).or_else(|| {
            let mut again = self::reader(bytes, name)?;
            Some(measured(again.as_mut(), id, time_base, start))
        })?;
        let mut sound = Self {
            bytes: bytes.clone(),
            name: name.to_owned(),
            reader,
            decoder,
            track: id,
            time_base,
            start,
            duration,
            rate,
            channels: 0,
            at: 0.,
            rest: Vec::new(),
            ended: false,
        };
        // A file that names a sound it does not hold has to fail now, like one the browser
        // can't load, not when someone presses play.
        sound.fill(1);
        (sound.channels > 0).then_some(sound)
    }

    /// Decodes until this many samples wait, or the file ends.
    fn fill(&mut self, wanted: usize) {
        let mut decoded = Vec::new();
        let mut bad = 0;
        while !self.ended && self.rest.len() < wanted {
            let packet = match self.reader.next_packet() {
                Ok(Some(packet)) => packet,
                Err(Error::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Ok(None) | Err(_) => {
                    self.ended = true;
                    break;
                }
            };
            if packet.track_id != self.track {
                continue;
            }
            let Some((rate, channels)) = self.decoder.decode(&packet, &mut decoded) else {
                bad += 1;
                self.ended = bad > BAD_PACKETS;
                continue;
            };
            if channels == 0 || rate == 0 {
                continue;
            }
            bad = 0;
            if self.channels == 0 {
                self.rate = rate;
                self.channels = channels.min(2);
            }
            mix(&decoded, channels, self.channels, &mut self.rest);
        }
    }

    fn seek(&mut self, to: f64) {
        let to = to.clamp(0., self.duration);
        self.rest.clear();
        // An MP4 reader that came to the end reads nothing more, wherever it is sent.
        if self.ended
            && let Some(again) = reader(&self.bytes, &self.name)
        {
            self.reader = again;
        }
        self.ended = false;
        self.at = to;
        let Some(time) = Time::try_from_secs_f64(self.start + to) else {
            return;
        };
        let place = SeekTo::Time {
            time,
            track_id: Some(self.track),
        };
        match self.reader.seek(SeekMode::Accurate, place) {
            Ok(found) => {
                self.decoder.reset();
                let actual = self.time_base.calc_time_saturating(found.actual_ts);
                // The packet found starts a little before the place asked for.
                let early = (self.start + to - actual.as_secs_f64()).clamp(0., PIECE);
                let skip = (early * f64::from(self.rate)) as usize * self.channels;
                self.fill(skip);
                self.rest.drain(..skip.min(self.rest.len()));
            }
            Err(_) => self.ended = true,
        }
    }

    fn piece(&mut self, from: Option<f64>) -> (Reply, Vec<u8>) {
        if let Some(from) = from {
            self.seek(from);
        }
        let wanted = (PIECE * f64::from(self.rate)) as usize * self.channels;
        self.fill(wanted);
        let taken: Vec<i16> = self.rest.drain(..wanted.min(self.rest.len())).collect();
        let at = self.at;
        self.at += (taken.len() / self.channels) as f64 / f64::from(self.rate);
        let reply = Reply::Samples {
            at,
            last: self.ended && self.rest.is_empty(),
        };
        (reply, taken.iter().flat_map(|s| s.to_le_bytes()).collect())
    }

    fn reply(&self) -> Reply {
        Reply::Sound {
            duration: self.duration,
            rate: self.rate,
            channels: self.channels as u16,
        }
    }
}

/// Appends the samples with at most two channels: of more, the extra ones go to both sides.
fn mix(samples: &[i16], from: usize, to: usize, into: &mut Vec<i16>) {
    if from == to {
        into.extend_from_slice(samples);
        return;
    }
    for frame in samples.chunks_exact(from) {
        for side in 0..to {
            let own = i32::from(frame[side.min(from - 1)]);
            let both: i32 = frame.iter().skip(2).map(|sample| i32::from(*sample)).sum();
            let mixed = own + both / 2;
            into.push(mixed.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16);
        }
    }
}

impl Document for Sound {
    fn answer(&mut self, request: Request) -> Answer {
        match request {
            Request::Samples { from } => Ok(self.piece(from)),
            _ => Err(Failure::PreviewFailed),
        }
    }
}

pub(crate) fn open(name: &str, bytes: Vec<u8>) -> crate::Opened {
    let sound = Sound::new(&bytes.into(), name).ok_or(Failure::PreviewFailed)?;
    let reply = sound.reply();
    Ok((Box::new(sound), reply, Vec::new()))
}

/// A stretch of sound, or a whole one of the app's own.
pub struct Clip {
    pub rate: u32,
    pub channels: u16,
    /// Interleaved.
    pub samples: Vec<i16>,
}

pub fn clip(bytes: &'static [u8]) -> Option<Clip> {
    let mut sound = Sound::new(&bytes.into(), "")?;
    sound.fill(usize::MAX);
    Some(Clip {
        rate: sound.rate,
        channels: sound.channels as u16,
        samples: sound.rest,
    })
}

/// Sound that is decoded while it still arrives.
pub struct Live {
    reader: Box<dyn FormatReader>,
    decoder: Decoder,
    track: u32,
    decoded: Vec<i16>,
}

impl Live {
    /// Reads until the sound's first frame is known, and waits for it where `source` does.
    pub fn open(source: impl Read + Send + Sync + 'static, extension: &str) -> Option<Self> {
        let mut hint = Hint::new();
        hint.with_extension(extension);
        let source = Box::new(ReadOnlySource::new(source));
        let reader = symphonia::default::get_probe()
            .probe(
                &hint,
                MediaSourceStream::new(source, Default::default()),
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .ok()?;
        let track = reader.default_track(TrackType::Audio)?;
        let decoder = Decoder::new(track.codec_params.as_ref()?.audio()?)?;
        Some(Self {
            track: track.id,
            reader,
            decoder,
            decoded: Vec::new(),
        })
    }

    /// The next few milliseconds, with at most two channels; `None` at the end.
    pub fn next_clip(&mut self) -> Option<Clip> {
        for _ in 0..BAD_PACKETS {
            let packet = match self.reader.next_packet() {
                Ok(Some(packet)) => packet,
                Err(Error::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Ok(None) | Err(_) => return None,
            };
            if packet.track_id != self.track {
                continue;
            }
            let Some((rate, from)) = self.decoder.decode(&packet, &mut self.decoded) else {
                continue;
            };
            if rate == 0 || from == 0 {
                continue;
            }
            let channels = from.min(2);
            let mut samples = Vec::with_capacity(self.decoded.len());
            mix(&self.decoded, from, channels, &mut samples);
            return Some(Clip {
                rate,
                channels: channels as u16,
                samples,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three seconds whose samples count up, 1000 a second.
    fn counting() -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
        bytes[4..8].copy_from_slice(&6036_u32.to_le_bytes());
        bytes.extend(1000_u32.to_le_bytes());
        bytes.extend(2000_u32.to_le_bytes());
        bytes.extend(b"\x02\0\x10\0data");
        bytes.extend(6000_u32.to_le_bytes());
        bytes.extend((0..3000_i16).flat_map(i16::to_le_bytes));
        bytes
    }

    #[test]
    fn plays_on_from_where_it_was_sent() {
        let (mut sound, reply, _) = open("a.wav", counting()).expect("a sound");
        let Reply::Sound { duration, .. } = reply else {
            panic!("no sound");
        };
        assert!((duration - 3.).abs() < 1e-6);
        let mut piece = |from| {
            let answer = sound.answer(Request::Samples { from });
            let Ok((Reply::Samples { at, last }, bytes)) = answer else {
                panic!("no samples");
            };
            let first = i16::from_le_bytes([bytes[0], bytes[1]]);
            (at, last, first, bytes.len() / 2)
        };
        assert_eq!(piece(None), (0., false, 0, 1000));
        assert_eq!(piece(Some(1.5)), (1.5, false, 1500, 1000));
        assert_eq!(piece(None), (2.5, true, 2500, 500));
        assert_eq!(piece(Some(0.25)), (0.25, false, 250, 1000));
        assert!(open("a.wav", b"RIFF".to_vec()).is_err());
    }
}
