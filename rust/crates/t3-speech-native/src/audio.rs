//! audio.cpp (`packages/audio-cpp`): text to speech, and the times of words in a recording.

use std::cell::Cell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::rc::Rc;

use libloading::Library;

/// The major ABI version these signatures describe.
const ABI_MAJOR: u32 = 0;

#[derive(Clone, Debug, thiserror::Error)]
#[error("{0}")]
pub struct Error(String);

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

type Result<T> = std::result::Result<T, Error>;

#[repr(C)]
struct BackendConfig {
    backend: *const c_char,
    device: c_int,
    threads: c_int,
}
const _: () = assert!(size_of::<BackendConfig>() == 16);

functions! {
    abi_version = "audiocpp_abi_version": fn() -> u32;
    last_error = "audiocpp_last_error": fn() -> *const c_char;
    status_string = "audiocpp_status_string": fn(c_int) -> *const c_char;
    registry_create = "audiocpp_registry_create": fn(*const c_char, *mut *mut c_void) -> c_int;
    registry_free = "audiocpp_registry_free": fn(*mut c_void);
    model_load = "audiocpp_model_load":
        fn(*mut c_void, *const c_char, *mut c_void, *mut c_void, *mut *mut c_void) -> c_int;
    model_free = "audiocpp_model_free": fn(*mut c_void);
    model_supports = "audiocpp_model_supports":
        fn(*mut c_void, *const c_char, *const c_char) -> c_int;
    language_count = "audiocpp_model_language_count": fn(*mut c_void) -> usize;
    language = "audiocpp_model_language":
        fn(*mut c_void, usize, *mut *const c_char) -> c_int;
    session_create = "audiocpp_session_create":
        fn(
            *mut c_void,
            *const c_char,
            *const c_char,
            *const BackendConfig,
            *mut c_void,
            *mut *mut c_void
        ) -> c_int;
    session_free = "audiocpp_session_free": fn(*mut c_void);
    session_run = "audiocpp_session_run":
        fn(*mut c_void, *mut c_void, *mut *mut c_void) -> c_int;
    result_free = "audiocpp_result_free": fn(*mut c_void);
    stream_start = "audiocpp_stream_start": fn(*mut c_void, *mut c_void) -> c_int;
    stream_next_event = "audiocpp_stream_next_event":
        fn(*mut c_void, *mut *mut c_void) -> c_int;
    stream_reset = "audiocpp_stream_reset": fn(*mut c_void) -> c_int;
    event_free = "audiocpp_event_free": fn(*mut c_void);
    event_as_result = "audiocpp_event_as_result": fn(*mut c_void) -> *mut c_void;
    named_audio_count = "audiocpp_result_named_audio_count": fn(*mut c_void) -> usize;
    result_audio = "audiocpp_result_audio":
        fn(*mut c_void, *mut *const f32, *mut usize, *mut c_int, *mut c_int) -> c_int;
    named_audio = "audiocpp_result_named_audio":
        fn(
            *mut c_void,
            usize,
            *mut *const c_char,
            *mut *const f32,
            *mut usize,
            *mut c_int,
            *mut c_int
        ) -> c_int;
    request_create = "audiocpp_request_create": fn() -> *mut c_void;
    request_free = "audiocpp_request_free": fn(*mut c_void);
    request_set_text = "audiocpp_request_set_text":
        fn(*mut c_void, *const c_char, *const c_char) -> c_int;
    request_set_option = "audiocpp_request_set_option":
        fn(*mut c_void, *const c_char, *const c_char) -> c_int;
    request_set_audio = "audiocpp_request_set_audio":
        fn(*mut c_void, *const f32, usize, c_int, c_int) -> c_int;
    request_set_voice_audio = "audiocpp_request_set_voice_audio":
        fn(*mut c_void, *const f32, usize, c_int, c_int) -> c_int;
    word_count = "audiocpp_result_word_count": fn(*mut c_void) -> usize;
    word = "audiocpp_result_word":
        fn(
            *mut c_void,
            usize,
            *mut *const c_char,
            *mut i64,
            *mut i64,
            *mut f32
        ) -> c_int;
}

/// Interleaved samples in [-1, 1].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Audio {
    pub samples: Vec<f32>,
    pub rate: u32,
    pub channels: usize,
}

/// A word that was found, in seconds from the start of the audio.
#[derive(Clone, Debug, PartialEq)]
pub struct AlignedWord {
    pub word: String,
    pub start_seconds: f64,
    pub end_seconds: f64,
}

/// What to say, and how.
#[derive(Clone, Copy, Debug)]
pub struct SpeechRequest<'a> {
    pub text: &'a str,
    /// Nothing when the model picks its own language.
    pub language: Option<&'a str>,
    /// Options the model declares, such as `voice_id` or `speed`.
    pub options: &'a [(String, String)],
    /// The speaker that a voice-cloning model imitates.
    pub voice: Option<&'a Audio>,
}

fn text(pointer: *const c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    // SAFETY: every string of the library is NUL-terminated and lives at least until the next
    // call on its owner; it is copied here, before any such call.
    let text = unsafe { CStr::from_ptr(pointer) };
    text.to_string_lossy().into_owned()
}

/// C reads a string up to its first NUL.
fn c_text(value: &str) -> CString {
    let end = value.find('\0').unwrap_or(value.len());
    CString::new(&value[..end]).expect("text without NUL")
}

/// The library with its registry of model families. Not `Send`: its error text belongs to the
/// thread that called.
struct Native {
    functions: Functions,
    registry: *mut c_void,
    _library: Library,
}

impl Native {
    fn check(&self, status: c_int, operation: &str) -> Result<()> {
        if status == 0 {
            return Ok(());
        }
        // SAFETY: neither function takes a pointer.
        let (detail, name) = unsafe {
            (
                text((self.functions.last_error)()),
                text((self.functions.status_string)(status)),
            )
        };
        let detail = if detail.is_empty() {
            detail
        } else {
            format!(": {detail}")
        };
        Err(Error(format!(
            "audio.cpp {operation} failed ({name}){detail}"
        )))
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: the registry came from this library and is freed once, after every model.
        unsafe { (self.functions.registry_free)(self.registry) };
    }
}

#[derive(Clone)]
pub struct AudioCpp(Rc<Native>);

impl AudioCpp {
    pub fn load(library: &Path) -> Result<Self> {
        // SAFETY: the file is the release that T3 downloads and verifies by its digest. Its
        // initializers register its own backends only.
        let library = unsafe { Library::new(library) }
            .map_err(|error| Error(format!("audio.cpp does not load: {error}")))?;
        let functions = Functions::load(&library)?;
        // SAFETY: takes nothing and returns a number, in every version.
        if unsafe { (functions.abi_version)() } >> 16 != ABI_MAJOR {
            return Err(Error::new("Unsupported audio.cpp ABI version."));
        }
        let mut native = Native {
            functions,
            registry: null_mut(),
            _library: library,
        };
        let mut registry = null_mut();
        // SAFETY: a null path means the built-in families; `registry` is a valid out pointer.
        let status = unsafe { (native.functions.registry_create)(null(), &raw mut registry) };
        native.registry = registry;
        native.check(status, "registry creation")?;
        Ok(Self(Rc::new(native)))
    }

    /// Opens a session for `task`, on the CPU when `backend` fails.
    fn open(
        &self,
        path: &Path,
        task: &'static str,
        modes: &[&'static str],
        unsupported: &str,
        backend: &str,
        threads: usize,
    ) -> Result<(Session, &'static str)> {
        let native = &self.0;
        let path = c_text(&path.to_string_lossy());
        let mut handle = null_mut();
        // SAFETY: the registry and the path live through the call; the two null pointers mean
        // no hints and no options; `handle` is a valid out pointer.
        let status = unsafe {
            (native.functions.model_load)(
                native.registry,
                path.as_ptr(),
                null_mut(),
                null_mut(),
                &raw mut handle,
            )
        };
        native.check(status, "model load")?;
        let model = Model {
            handle,
            native: native.clone(),
        };
        let mode = modes
            .iter()
            .copied()
            .find(|mode| model.supports(task, mode))
            .ok_or_else(|| Error::new(unsupported))?;
        let mut session = model.session(task, mode, backend, threads);
        let mut used = backend;
        if session.is_err() && backend != "cpu" {
            used = "cpu";
            session = model.session(task, mode, used, threads);
        }
        let session = Session {
            handle: session?,
            backend: used.to_owned(),
            model,
        };
        Ok((session, mode))
    }

    pub fn speech_model(&self, path: &Path, backend: &str, threads: usize) -> Result<SpeechModel> {
        let (session, mode) = self.open(
            path,
            "tts",
            &["streaming", "offline"],
            "This model does not support text to speech.",
            backend,
            threads,
        )?;
        Ok(SpeechModel {
            streams: mode == "streaming",
            session,
        })
    }

    pub fn aligner(&self, path: &Path, backend: &str, threads: usize) -> Result<Aligner> {
        let (session, _) = self.open(
            path,
            "align",
            &["offline"],
            "This model does not support forced alignment.",
            backend,
            threads,
        )?;
        Ok(Aligner { session })
    }
}

struct Model {
    handle: *mut c_void,
    native: Rc<Native>,
}

impl Model {
    fn supports(&self, task: &str, mode: &str) -> bool {
        let (task, mode) = (c_text(task), c_text(mode));
        // SAFETY: the model is alive and both strings live through the call.
        let supported = unsafe {
            (self.native.functions.model_supports)(self.handle, task.as_ptr(), mode.as_ptr())
        };
        supported != 0
    }

    fn session(
        &self,
        task: &str,
        mode: &str,
        backend: &str,
        threads: usize,
    ) -> Result<*mut c_void> {
        let (task, mode, name) = (c_text(task), c_text(mode), c_text(backend));
        let config = BackendConfig {
            backend: name.as_ptr(),
            device: 0,
            threads: c_int::try_from(threads).unwrap_or(1),
        };
        let mut session = null_mut();
        // SAFETY: the model is alive; the strings and the configuration live through the call,
        // which copies them; the null pointer means no options.
        let status = unsafe {
            (self.native.functions.session_create)(
                self.handle,
                task.as_ptr(),
                mode.as_ptr(),
                &raw const config,
                null_mut(),
                &raw mut session,
            )
        };
        self.native
            .check(status, &format!("{backend} session creation"))?;
        Ok(session)
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        // SAFETY: the model came from this library and is freed once, after its session.
        unsafe { (self.native.functions.model_free)(self.handle) };
    }
}

struct Session {
    handle: *mut c_void,
    backend: String,
    model: Model,
}

impl Session {
    fn native(&self) -> &Native {
        &self.model.native
    }

    /// Runs a whole request.
    fn run(&self, request: &Request, operation: &str) -> Result<Outcome<'_>> {
        let native = self.native();
        let mut result = null_mut();
        // SAFETY: the session and the request are alive and `result` is a valid out pointer.
        let status =
            unsafe { (native.functions.session_run)(self.handle, request.handle, &raw mut result) };
        let outcome = Outcome {
            handle: result,
            native,
        };
        native.check(status, operation)?;
        Ok(outcome)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: the session came from this library and is freed once; its model is a field
        // and goes after it.
        unsafe { (self.native().functions.session_free)(self.handle) };
    }
}

struct Request<'a> {
    handle: *mut c_void,
    native: &'a Native,
}

impl<'a> Request<'a> {
    fn new(
        native: &'a Native,
        words: &str,
        language: Option<&str>,
        options: &[(String, String)],
    ) -> Result<Self> {
        // SAFETY: takes nothing; null means that there is no memory.
        let handle = unsafe { (native.functions.request_create)() };
        if handle.is_null() {
            return Err(Error::new("audio.cpp could not allocate a request."));
        }
        let request = Self { handle, native };
        let words = c_text(words);
        let language = language.map(c_text);
        let language = language.as_ref().map_or(null(), |text| text.as_ptr());
        // SAFETY: the request is alive and the strings live through the call, which copies them.
        let status = unsafe {
            (native.functions.request_set_text)(request.handle, words.as_ptr(), language)
        };
        native.check(status, "request text")?;
        for (key, value) in options {
            let (name, value) = (c_text(key), c_text(value));
            // SAFETY: as above.
            let status = unsafe {
                (native.functions.request_set_option)(request.handle, name.as_ptr(), value.as_ptr())
            };
            native.check(status, &format!("request option {key}"))?;
        }
        Ok(request)
    }

    fn set_audio(&self, audio: &Audio, is_voice: bool) -> Result<()> {
        let functions = &self.native.functions;
        let (set, operation) = if is_voice {
            (functions.request_set_voice_audio, "voice audio")
        } else {
            (functions.request_set_audio, "request audio")
        };
        let frames = audio.samples.len() / audio.channels.max(1);
        // SAFETY: the samples hold `frames` whole frames and live through the call, which
        // copies them.
        let status = unsafe {
            set(
                self.handle,
                audio.samples.as_ptr(),
                frames,
                audio.rate as c_int,
                audio.channels as c_int,
            )
        };
        self.native.check(status, operation)
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        // SAFETY: the request came from this library and is freed once.
        unsafe { (self.native.functions.request_free)(self.handle) };
    }
}

/// A result that this side has to free. It can be null.
struct Outcome<'a> {
    handle: *mut c_void,
    native: &'a Native,
}

impl Drop for Outcome<'_> {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: the result came from this library and is freed once.
            unsafe { (self.native.functions.result_free)(self.handle) };
        }
    }
}

/// Families that work in pieces name each; families that make all of it at once do not.
fn read_audio(native: &Native, result: *mut c_void) -> Result<Audio> {
    let functions = &native.functions;
    let mut samples = null();
    let mut frames = 0;
    let (mut rate, mut channels) = (0, 0);
    let mut name = null();
    // SAFETY: `result` is alive in both callers, and all out pointers are valid.
    let status = unsafe {
        if (functions.named_audio_count)(result) > 0 {
            (functions.named_audio)(
                result,
                0,
                &raw mut name,
                &raw mut samples,
                &raw mut frames,
                &raw mut rate,
                &raw mut channels,
            )
        } else {
            (functions.result_audio)(
                result,
                &raw mut samples,
                &raw mut frames,
                &raw mut rate,
                &raw mut channels,
            )
        }
    };
    native.check(status, "audio read")?;
    let channels = usize::try_from(channels).unwrap_or(0);
    let length = frames.saturating_mul(channels);
    let samples = if samples.is_null() || length == 0 {
        Vec::new()
    } else {
        // SAFETY: the library gives `frames` frames of `channels` samples, owned by the result;
        // they are copied before it is freed.
        unsafe { std::slice::from_raw_parts(samples, length) }.to_vec()
    };
    Ok(Audio {
        samples,
        rate: u32::try_from(rate).unwrap_or(0),
        channels,
    })
}

/// A model that speaks.
pub struct SpeechModel {
    session: Session,
    streams: bool,
}

impl SpeechModel {
    /// Where it runs, which is the CPU when the wanted backend has no device.
    pub fn backend(&self) -> &str {
        &self.session.backend
    }

    pub fn languages(&self) -> Vec<String> {
        let (native, model) = (self.session.native(), self.session.model.handle);
        // SAFETY: the model is alive.
        let count = unsafe { (native.functions.language_count)(model) };
        (0..count)
            .filter_map(|index| {
                let mut language = null();
                // SAFETY: the model is alive, the index is in range and the out pointer valid.
                let status =
                    unsafe { (native.functions.language)(model, index, &raw mut language) };
                Some(text(language)).filter(|language| status == 0 && !language.is_empty())
            })
            .collect()
    }

    /// Starts to say a text. Only one can be said at a time.
    pub fn speak<'a>(&'a mut self, request: &SpeechRequest) -> Result<SpeechStream<'a>> {
        let session = &self.session;
        let native = session.native();
        let built = Request::new(native, request.text, request.language, request.options)?;
        if let Some(voice) = request.voice {
            built.set_audio(voice, true)?;
        }
        let whole = if self.streams {
            // SAFETY: the session and the request are alive. Starting copies the request.
            let status = unsafe { (native.functions.stream_start)(session.handle, built.handle) };
            native.check(status, "stream start")?;
            None
        } else {
            Some(built)
        };
        Ok(SpeechStream {
            session,
            whole,
            open: Cell::new(true),
        })
    }
}

/// The audio of a text, in the pieces the model makes.
pub struct SpeechStream<'a> {
    session: &'a Session,
    /// The request of a model that makes all of its audio in one run.
    whole: Option<Request<'a>>,
    open: Cell<bool>,
}

impl SpeechStream<'_> {
    /// Makes the next piece; nothing once the text is spoken.
    pub fn next_audio(&mut self) -> Result<Option<Audio>> {
        if !self.open.get() {
            return Ok(None);
        }
        let native = self.session.native();
        if let Some(request) = &self.whole {
            self.open.set(false);
            let outcome = self.session.run(request, "synthesis")?;
            return read_audio(native, outcome.handle).map(Some);
        }
        let mut event = null_mut();
        // SAFETY: the session is alive and has a started stream; the out pointer is valid.
        let status =
            unsafe { (native.functions.stream_next_event)(self.session.handle, &raw mut event) };
        native
            .check(status, "synthesis")
            .inspect_err(|_| self.close())?;
        if event.is_null() {
            self.close();
            return Ok(None);
        }
        // SAFETY: the event is alive until the next call; the result is a view of it.
        let audio = read_audio(native, unsafe { (native.functions.event_as_result)(event) });
        // SAFETY: the event came from this library and is freed once; nothing refers to it.
        unsafe { (native.functions.event_free)(event) };
        audio.map(Some)
    }

    fn close(&self) {
        if self.open.replace(false) && self.whole.is_none() {
            // SAFETY: the session is alive; a reset ends its stream.
            unsafe { (self.session.native().functions.stream_reset)(self.session.handle) };
        }
    }
}

impl Drop for SpeechStream<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

/// A model that finds the words of a transcript in its recording.
pub struct Aligner {
    session: Session,
}

impl Aligner {
    pub fn backend(&self) -> &str {
        &self.session.backend
    }

    /// Times each word of `text` in order; words with nothing to find are left out.
    pub fn align(
        &mut self,
        audio: &Audio,
        words: &str,
        language: &str,
        options: &[(String, String)],
    ) -> Result<Vec<AlignedWord>> {
        let native = self.session.native();
        let request = Request::new(native, words, Some(language), options)?;
        request.set_audio(audio, false)?;
        let outcome = self.session.run(&request, "alignment")?;
        // SAFETY: the result is alive.
        let count = unsafe { (native.functions.word_count)(outcome.handle) };
        let rate = f64::from(audio.rate);
        (0..count)
            .map(|index| {
                let mut word = null();
                let (mut start, mut end, mut score) = (0, 0, 0.0);
                // SAFETY: the result is alive, the index in range and all out pointers valid.
                let status = unsafe {
                    (native.functions.word)(
                        outcome.handle,
                        index,
                        &raw mut word,
                        &raw mut start,
                        &raw mut end,
                        &raw mut score,
                    )
                };
                native.check(status, "word read")?;
                Ok(AlignedWord {
                    word: text(word),
                    start_seconds: start as f64 / rate,
                    end_seconds: end as f64 / rate,
                })
            })
            .collect()
    }
}
