//! Replies being read aloud: MP3 that players open while it is made, with the words and the
//! loudness that go with it (`synthesisStreams.ts`).

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::Bytes;
use futures_util::{Stream, stream};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use super::aligner::AlignmentSession;
use super::cloud::{CloudSpeech, Part, Provider, Reason, SpokenPcm, SynthesisRequest};
use super::js;
use super::local::LocalSpeech;
use super::synthesis_timings::{
    self as timings, Level, MP3_DELAY_SAMPLES, Position, Word, milliseconds,
};

/// A started stream that nobody opens is abandoned.
const UNREAD_GRACE: Duration = Duration::from_secs(30);
/// Players come back: Safari probes a byte range before the real request.
const RECONNECT_GRACE: Duration = Duration::from_secs(5);
/// Finished audio stays for players that ask for it again after playing.
const FINISHED_RETENTION: Duration = Duration::from_secs(120);
/// A read of the timings answers by then even when nothing changed.
const TIMINGS_WAIT: Duration = Duration::from_secs(10);

/// Who speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Voice {
    Cloud(Provider),
    Local,
}

/// Speech from a word on is made from the start of its sentence. Its audio is held until that
/// word is timed, then released from the frame it starts in, with the earlier words dropped and
/// the later ones moved to the clock of the released audio.
struct Lead {
    /// Where the wanted word starts in the text.
    from: usize,
    held: Vec<u8>,
    words: Vec<Word>,
    levels: Vec<Level>,
    /// The seconds that were cut off, once the audio is released.
    cut: Option<f64>,
}

impl Lead {
    fn moved_words(&self, words: &[Word], cut: f64) -> Vec<Word> {
        words
            .iter()
            .filter(|word| word.end > self.from)
            .map(|word| Word {
                start_seconds: milliseconds((word.start_seconds - cut).max(0.0)),
                end_seconds: milliseconds((word.end_seconds - cut).max(0.0)),
                ..*word
            })
            .collect()
    }
}

fn moved_levels(levels: &[Level], cut: f64) -> Vec<Level> {
    levels
        .iter()
        .filter(|level| level.seconds >= cut)
        .map(|level| Level {
            seconds: milliseconds(level.seconds - cut),
            ..*level
        })
        .collect()
}

#[derive(Default)]
struct State {
    chunks: Vec<Bytes>,
    words: Vec<Word>,
    levels: Vec<Level>,
    duration: timings::Duration,
    lead: Option<Lead>,
    done: bool,
    /// Every word is timed; this can come after `done`, while the last audio is aligned.
    timed: bool,
    failed: bool,
    readers: usize,
    ever_read: bool,
    /// Counts readers and idle periods; a later one replaces the wait of an earlier one.
    idle: u64,
    tasks: Vec<AbortHandle>,
}

impl State {
    fn publish(&mut self, chunk: Vec<u8>) {
        self.duration.push(&chunk);
        self.chunks.push(chunk.into());
    }

    fn add_chunk(&mut self, chunk: Vec<u8>) {
        match &mut self.lead {
            Some(lead) if lead.cut.is_none() => {
                lead.held.extend_from_slice(&chunk);
                self.release(false);
            }
            _ => self.publish(chunk),
        }
    }

    fn add_words(&mut self, words: &[Word]) {
        match &mut self.lead {
            None => self.words.extend_from_slice(words),
            Some(lead) => match lead.cut {
                Some(cut) => self.words.extend(lead.moved_words(words, cut)),
                None => {
                    lead.words.extend_from_slice(words);
                    self.release(false);
                }
            },
        }
    }

    /// Loudness is measured on the samples, which the MP3 holds after the delay of its encoder.
    fn add_levels(&mut self, audio: &SpokenPcm) {
        let start = audio.start_seconds + MP3_DELAY_SAMPLES as f64 / f64::from(audio.rate);
        let levels = timings::levels(&audio.pcm, audio.rate, start);
        match &mut self.lead {
            None => self.levels.extend(levels),
            Some(lead) => match lead.cut {
                Some(cut) => self.levels.extend(moved_levels(&levels, cut)),
                None => lead.levels.extend(levels),
            },
        }
    }

    /// Lets the held audio go. `force` does once no more times can come, from its start if need
    /// be.
    fn release(&mut self, force: bool) {
        let Some(lead) = self.lead.as_mut().filter(|lead| lead.cut.is_none()) else {
            return;
        };
        let target = lead.words.iter().find(|word| word.end > lead.from);
        if target.is_none() && !force {
            return;
        }
        let frame = target
            .and_then(|word| timings::frame_at(&lead.held, word.start_seconds))
            .or(force.then(Position::default));
        let Some(frame) = frame else {
            return;
        };
        lead.cut = Some(frame.seconds);
        let audio = lead.held.split_off(frame.offset);
        lead.held = Vec::new();
        let words = std::mem::take(&mut lead.words);
        let levels = std::mem::take(&mut lead.levels);
        self.words.extend(lead.moved_words(&words, frame.seconds));
        self.levels.extend(moved_levels(&levels, frame.seconds));
        if !audio.is_empty() {
            self.publish(audio);
        }
    }
}

struct Job {
    state: Mutex<State>,
    changed: watch::Sender<()>,
}

impl Job {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("speech stream")
    }

    fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.changed.send_replace(());
    }

    async fn wait_until(&self, holds: impl Fn(&State) -> bool) {
        let mut changes = self.changed.subscribe();
        while !holds(&self.state()) {
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    fn stop(&self) {
        for task in &self.state().tasks {
            task.abort();
        }
    }
}

type Jobs = Arc<Mutex<HashMap<String, Arc<Job>>>>;

pub(crate) struct SpeechStreams {
    cloud: Arc<CloudSpeech>,
    local: LocalSpeech,
    jobs: Jobs,
}

/// Stops a speech whose request is given up before its first audio.
struct Unstarted(Option<Arc<Job>>);

impl Drop for Unstarted {
    fn drop(&mut self) {
        if let Some(job) = &self.0 {
            job.stop();
        }
    }
}

/// Counts a player while it reads.
struct Reader {
    jobs: Jobs,
    token: String,
    job: Arc<Job>,
}

impl Reader {
    fn new(jobs: &Jobs, token: &str, job: &Arc<Job>) -> Self {
        let mut state = job.state();
        state.readers += 1;
        state.ever_read = true;
        state.idle += 1;
        drop(state);
        Self {
            jobs: jobs.clone(),
            token: token.to_owned(),
            job: job.clone(),
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let is_last = {
            let mut state = self.job.state();
            state.readers -= 1;
            state.readers == 0
        };
        if is_last {
            expire_when_idle(&self.jobs, &self.token, &self.job);
        }
    }
}

fn expire_when_idle(jobs: &Jobs, token: &str, job: &Arc<Job>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (generation, grace) = {
        let mut state = job.state();
        state.idle += 1;
        let grace = if state.done {
            FINISHED_RETENTION
        } else if state.ever_read {
            RECONNECT_GRACE
        } else {
            UNREAD_GRACE
        };
        (state.idle, grace)
    };
    let (jobs, token, job) = (jobs.clone(), token.to_owned(), job.clone());
    runtime.spawn(async move {
        tokio::time::sleep(grace).await;
        {
            let state = job.state();
            if state.idle != generation || state.readers > 0 {
                return;
            }
        }
        jobs.lock().expect("speech streams").remove(&token);
        job.stop();
    });
}

/// Times the words of audio that comes without them, off the audio's own way.
async fn align(
    job: &Job,
    local: LocalSpeech,
    request: &SynthesisRequest,
    mut audio: mpsc::UnboundedReceiver<SpokenPcm>,
) {
    let mut session = None;
    // Opened by the first samples, so that a provider with its own times loads no model.
    if let Some(first) = audio.recv().await {
        session = AlignmentSession::open(&local, &request.text, &request.language);
        if session.is_none() {
            // The word is never timed, so the audio plays from the start of its sentence.
            job.update(|state| state.release(true));
        }
        let mut next = Some(first);
        while let Some(part) = next {
            if let Some(session) = &mut session {
                let words = session.push(part).await;
                job.update(|state| state.add_words(&words));
            }
            next = audio.recv().await;
        }
    }
    if let Some(session) = &mut session
        && !job.state().failed
    {
        let words = session.finish().await;
        job.update(|state| state.add_words(&words));
    }
    job.update(|state| state.release(true));
}

impl SpeechStreams {
    pub fn new(cloud: Arc<CloudSpeech>, local: LocalSpeech) -> Self {
        Self {
            cloud,
            local,
            jobs: Jobs::default(),
        }
    }

    /// Starts a speech and gives its token once the first audio exists, so that what a provider
    /// refuses is known here.
    pub async fn start(&self, voice: Voice, request: SynthesisRequest) -> Result<String, Reason> {
        let from = Some(request.from).filter(|from| *from < js::length(&request.text));
        let job = Arc::new(Job {
            state: Mutex::new(State {
                lead: from.filter(|from| *from > 0).map(|from| Lead {
                    from,
                    held: Vec::new(),
                    words: Vec::new(),
                    levels: Vec::new(),
                    cut: None,
                }),
                ..State::default()
            }),
            changed: watch::Sender::new(()),
        });
        let (pcm, samples) = mpsc::unbounded_channel();
        let request = Arc::new(request);
        let alignment = tokio::spawn({
            let (job, local, request) = (job.clone(), self.local.clone(), request.clone());
            async move {
                align(&job, local, &request, samples).await;
                job.update(|state| state.timed = true);
            }
        });
        let stops_alignment = alignment.abort_handle();
        let synthesis = tokio::spawn({
            let (job, local, cloud) = (job.clone(), self.local.clone(), self.cloud.clone());
            async move {
                let emit = |part| match part {
                    Part::Mp3(bytes) => job.update(|state| state.add_chunk(bytes)),
                    Part::Words(words) => job.update(|state| state.add_words(&words)),
                    Part::Pcm(audio) => {
                        job.update(|state| state.add_levels(&audio));
                        let _ = pcm.send(audio);
                    }
                };
                let result = match voice {
                    Voice::Local => local.synthesize(&request, emit).await,
                    Voice::Cloud(provider) => cloud.synthesize(provider, &request, emit).await,
                };
                job.state().failed = result.is_err();
                drop(pcm);
                let has_lead = job.state().lead.is_some();
                if has_lead {
                    // Held audio is released once the last of it is timed.
                    let _ = alignment.await;
                }
                job.update(|state| {
                    state.release(true);
                    state.done = true;
                });
                result
            }
        });
        job.state().tasks = vec![synthesis.abort_handle(), stops_alignment];
        let mut unstarted = Unstarted(Some(job.clone()));
        job.wait_until(|state| state.done || !state.chunks.is_empty())
            .await;
        if job.state().chunks.is_empty() {
            synthesis.await.unwrap_or(Err(Reason::Unavailable))?;
            eprintln!("Speech synthesis produced no audio.");
            return Err(Reason::Unavailable);
        }
        unstarted.0 = None;
        let token = uuid::Uuid::new_v4().to_string();
        self.jobs
            .lock()
            .expect("speech streams")
            .insert(token.clone(), job.clone());
        expire_when_idle(&self.jobs, &token, &job);
        Ok(token)
    }

    fn find(&self, token: &str) -> Option<Arc<Job>> {
        self.jobs
            .lock()
            .expect("speech streams")
            .get(token)
            .cloned()
    }

    /// The audio from its start, or from the frame at `at` seconds, then live as it is made.
    /// Nothing once it expired, or before that audio exists.
    pub fn read(
        &self,
        token: &str,
        at: Option<f64>,
    ) -> Option<impl Stream<Item = io::Result<Bytes>> + Send + 'static> {
        let job = self.find(token)?;
        let mut sent = 0;
        let mut head = None;
        if let Some(at) = at {
            let state = job.state();
            let bytes = Bytes::from(state.chunks.concat());
            let frame = timings::frame_at(&bytes, at)?;
            head = Some(bytes.slice(frame.offset..));
            sent = state.chunks.len();
        }
        let reader = Reader::new(&self.jobs, token, &job);
        Some(stream::unfold(
            Some((reader, head, sent)),
            |reading| async move {
                let (reader, head, sent) = reading?;
                if let Some(head) = head {
                    return Some((Ok(head), Some((reader, None, sent))));
                }
                let job = reader.job.clone();
                job.wait_until(|state| state.done || state.chunks.len() > sent)
                    .await;
                let (chunk, failed) = {
                    let state = job.state();
                    (state.chunks.get(sent).cloned(), state.failed)
                };
                match chunk {
                    Some(chunk) => Some((Ok(chunk), Some((reader, None, sent + 1)))),
                    // Audio that breaks off must fail the player, not look complete. Hyper drops
                    // what it has not sent yet when a body fails, so it gets a turn to send first.
                    None if failed => {
                        tokio::task::yield_now().await;
                        Some((Err(io::Error::other("Speech synthesis failed.")), None))
                    }
                    None => None,
                }
            },
        ))
    }

    /// The words after the first `after`, once there are any or the speech ends; with
    /// `levels_after` the levels after that many too, and new levels answer as well.
    pub async fn timings(&self, token: &str, after: usize, levels_after: Option<usize>) -> Value {
        let Some(job) = self.find(token) else {
            return json!({ "words": [], "done": true });
        };
        let news = job.wait_until(|state| {
            state.timed
                || state.words.len() > after
                || levels_after.is_some_and(|after| state.levels.len() > after)
        });
        let _ = tokio::time::timeout(TIMINGS_WAIT, news).await;
        let state = job.state();
        let mut answer = json!({
            "words": state.words.iter().skip(after).map(|word| word.to_wire()).collect::<Vec<_>>(),
        });
        if let Some(after) = levels_after {
            answer["levels"] = state
                .levels
                .iter()
                .skip(after)
                .map(|level| level.to_wire())
                .collect();
        }
        answer["done"] = json!(state.timed);
        if state.timed && !state.failed {
            answer["durationSeconds"] = js::number(state.duration.seconds);
        }
        answer
    }

    pub fn close(&self) {
        for (_, job) in self.jobs.lock().expect("speech streams").drain() {
            job.stop();
        }
    }
}
