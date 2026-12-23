//! Playback at another speed with the same pitch (WSOLA, as the browser does it): short windows
//! of the sound overlap, each taken from where it continues the one before it best.

const WINDOW: f64 = 0.02;
/// How far around its own place a window is looked for.
const SEARCH: f64 = 0.015;
/// Only every few frames are compared; the best place is found all the same.
const STRIDE: usize = 4;

pub struct Stretch {
    speed: f64,
    channels: usize,
    /// Frames in half a window, and in the search to each side.
    half: usize,
    search: usize,
    /// Interleaved sound from `from` on, in frames of the source.
    held: Vec<f32>,
    from: usize,
    /// Where the next window belongs in the source.
    next: f64,
    /// The last window's second half, which fades into the next one.
    tail: Vec<f32>,
}

impl Stretch {
    pub fn new(speed: f64, rate: u32, channels: usize) -> Self {
        let half = (WINDOW / 2. * f64::from(rate)).round().max(2.) as usize;
        Self {
            speed,
            channels: channels.max(1),
            half,
            search: (SEARCH * f64::from(rate)) as usize,
            held: Vec::new(),
            from: 0,
            next: 0.,
            tail: Vec::new(),
        }
    }

    /// What plays for the next piece of the sound; `last` also gives back what waits.
    pub fn push(&mut self, samples: &[i16], last: bool) -> Vec<i16> {
        #[allow(clippy::float_cmp)]
        if self.speed == 1. {
            return samples.to_vec();
        }
        self.held.extend(samples.iter().copied().map(f32::from));
        let mut out = Vec::new();
        loop {
            let place = self.next as usize;
            let frames = self.from + self.held.len() / self.channels;
            if place + self.search + 2 * self.half > frames {
                break;
            }
            let start = if self.tail.is_empty() {
                place
            } else {
                self.best(place)
            };
            let at = (start - self.from) * self.channels;
            let length = self.half * self.channels;
            let window = &self.held[at..at + 2 * length];
            if self.tail.is_empty() {
                out.extend(window[..length].iter().map(|sample| *sample as i16));
            } else {
                let joined = self.tail.iter().zip(window).enumerate();
                out.extend(joined.map(|(at, (old, new))| {
                    let fade = (at / self.channels) as f32 / self.half as f32;
                    (old + (new - old) * fade) as i16
                }));
            }
            self.tail = window[length..].to_vec();
            self.next += self.half as f64 * self.speed;
            let done = (self.next as usize).saturating_sub(self.search);
            let done = done.saturating_sub(self.from).min(frames - self.from);
            self.held.drain(..done * self.channels);
            self.from += done;
        }
        if last {
            out.extend(self.tail.drain(..).map(|sample| sample as i16));
        }
        out
    }

    /// The place near `place` whose sound is most like the last window's second half.
    fn best(&self, place: usize) -> usize {
        let low = place.saturating_sub(self.search).max(self.from);
        let likeness = |start: usize| {
            let at = (start - self.from) * self.channels;
            let sound = self.held[at..].iter().step_by(STRIDE * self.channels);
            let (mut same, mut power) = (0_f32, 1_f32);
            for (old, new) in self.tail.iter().step_by(STRIDE * self.channels).zip(sound) {
                same += old * new;
                power += new * new;
            }
            same / power.sqrt()
        };
        let near = (low..=place + self.search).step_by(STRIDE);
        near.map(|start| (start, likeness(start)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map_or(place, |(start, _)| start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How often a tone crosses zero upwards in a second.
    fn pitch(sound: &[i16], rate: u32) -> f64 {
        let rises = sound.windows(2).filter(|pair| pair[0] < 0 && pair[1] >= 0);
        rises.count() as f64 * f64::from(rate) / sound.len() as f64
    }

    #[test]
    fn a_faster_sound_is_shorter_and_keeps_its_pitch() {
        const RATE: u32 = 16_000;
        let tone = |at: u32| (f64::from(at) / f64::from(RATE) * 440. * std::f64::consts::TAU).sin();
        let sound: Vec<i16> = (0..RATE * 2)
            .map(|at| (tone(at) * 12_000.) as i16)
            .collect();
        for speed in [0.5, 1.5, 2.] {
            let mut stretch = Stretch::new(speed, RATE, 1);
            let mut played = Vec::new();
            for piece in sound.chunks(5_000) {
                played.extend(stretch.push(piece, false));
            }
            played.extend(stretch.push(&[], true));
            let wanted = sound.len() as f64 / speed;
            let length = played.len() as f64;
            assert!((length - wanted).abs() < wanted * 0.05, "{speed}: {length}");
            let pitch = pitch(&played, RATE);
            assert!((pitch - 440.).abs() < 12., "{speed}: {pitch}");
        }
    }
}
