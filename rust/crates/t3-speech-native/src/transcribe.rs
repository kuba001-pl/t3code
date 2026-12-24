//! transcribe.cpp 0.6.0 (`transcribe-cpp` on npm): speech to text and voice activity.
//!
//! The struct layouts and constants are those of the C header with [`HEADER_HASH`]; they are
//! checked against the loaded library before any of them is used.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::rc::Rc;

use libloading::Library;

/// The release this binding was written for.
pub const VERSION: &str = "0.6.0";
const HEADER_HASH: &str = "bbf5386cbd965136";

const OK: c_int = 0;
const ERR_BACKEND: c_int = 8;
const ERR_BAD_STRUCT_SIZE: c_int = 14;
const ERR_INPUT_TOO_LONG: c_int = 17;
const ERR_OUTPUT_TRUNCATED: c_int = 18;

const BACKEND_CPU: c_int = 1;
const TASK_TRANSLATE: c_int = 1;
const TIMESTAMPS_NONE: c_int = 0;
const EXT_SLOT_STREAM: c_int = 1;
const EXT_KIND_PARAKEET_BUFFERED_STREAM: u32 = 1_396_853_584;

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    status: c_int,
    message: String,
}

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Self {
            status: OK,
            message: message.into(),
        }
    }

    /// The recording was too long for one run, or its text was cut at the model's limit.
    pub fn is_over_limit(&self) -> bool {
        matches!(self.status, ERR_INPUT_TOO_LONG | ERR_OUTPUT_TRUNCATED)
    }
}

type Result<T> = std::result::Result<T, Error>;

/// Declares a C struct with the offsets the C compiler gave it.
macro_rules! c_struct {
    ($name:ident: $size:literal { $($field:ident: $type:ty = $offset:literal),* $(,)? }) => {
        #[repr(C)]
        struct $name { $($field: $type),* }
        const _: () = {
            assert!(size_of::<$name>() == $size);
            assert!(align_of::<$name>() == 8);
            $(assert!(std::mem::offset_of!($name, $field) == $offset);)*
        };
    };
}

c_struct!(Ext: 16 { size: u64 = 0, kind: u32 = 8 });
c_struct!(DeviceInfo: 72 {
    struct_size: u64 = 0,
    name: *const c_char = 8,
    description: *const c_char = 16,
    kind: *const c_char = 24,
    device_id: *const c_char = 32,
    memory_total: u64 = 40,
    memory_free: u64 = 48,
    device_type: c_int = 56,
    device_uuid: *const c_char = 64,
});
c_struct!(ModelLoadParams: 32 {
    struct_size: u64 = 0,
    backend: c_int = 8,
    device: *mut c_void = 16,
    no_mmap: bool = 24,
    metadata_only: bool = 25,
});
c_struct!(SessionParams: 24 {
    struct_size: u64 = 0,
    n_threads: c_int = 8,
    kv_type: c_int = 12,
    n_ctx: i32 = 16,
});
c_struct!(RunParams: 112 {
    struct_size: u64 = 0,
    task: c_int = 8,
    timestamps: c_int = 12,
    pnc: c_int = 16,
    itn: c_int = 20,
    diarize: c_int = 24,
    language: *const c_char = 32,
    target_language: *const c_char = 40,
    keep_special_tags: bool = 48,
    family: *const c_void = 56,
    spec_k_drafts: i32 = 64,
    vocabulary: *const *const c_char = 72,
    n_vocabulary: i32 = 80,
    prompt: *const c_char = 88,
    prefix: *const c_char = 96,
    transcript_style: c_int = 104,
});
c_struct!(Capabilities: 56 {
    struct_size: u64 = 0,
    native_sample_rate: i32 = 8,
    n_languages: c_int = 12,
    languages: *const *const c_char = 16,
    max_timestamp_kind: c_int = 24,
    supports_language_detect: bool = 28,
    supports_translate: bool = 29,
    supports_streaming: bool = 30,
    supports_spec_decode: bool = 31,
    max_audio_ms: i64 = 32,
    n_translate_target_languages: c_int = 40,
    translate_target_languages: *const *const c_char = 48,
});
c_struct!(StreamParams: 24 {
    struct_size: u64 = 0,
    family: *const c_void = 8,
    commit_policy: c_int = 16,
    stable_prefix_agreement_n: u32 = 20,
});
c_struct!(StreamUpdate: 48 {
    struct_size: u64 = 0,
    result_changed: bool = 8,
    is_final: bool = 9,
    revision: i32 = 12,
    input_received_ms: i64 = 16,
    audio_committed_ms: i64 = 24,
    buffered_ms: i64 = 32,
    committed_changed: bool = 40,
    tentative_changed: bool = 41,
});
c_struct!(StreamTextView: 64 {
    struct_size: u64 = 0,
    full_text: *const c_char = 8,
    full_text_bytes: u64 = 16,
    committed_text: *const c_char = 24,
    committed_text_bytes: u64 = 32,
    tentative_text: *const c_char = 40,
    tentative_text_bytes: u64 = 48,
    raw_tentative_start_bytes: u64 = 56,
});
c_struct!(ParakeetBufferedStreamExt: 32 {
    ext: Ext = 0,
    left_ms: i32 = 16,
    chunk_ms: i32 = 20,
    right_ms: i32 = 24,
});
c_struct!(VadInfoView: 16 { struct_size: u64 = 0, sample_rate: i32 = 8, frame_samples: i32 = 12 });
c_struct!(VadSessionParams: 16 { struct_size: u64 = 0, n_threads: i32 = 8 });
c_struct!(VadResult: 32 {
    struct_size: u64 = 0,
    n_probs: i32 = 8,
    first_frame: i64 = 16,
    n_segments: i32 = 24,
});

/// `(name, transcribe_abi_struct id, size)` of the whole header, as the C compiler laid it out;
/// all of them are aligned to eight bytes. A library that differs in any of them is another
/// release.
const ABI_STRUCTS: [(&str, c_int, usize); 34] = [
    ("transcribe_ext", 12, 16),
    ("transcribe_backend_init_params", 15, 24),
    ("transcribe_device_info", 13, 72),
    ("transcribe_model_load_params", 0, 32),
    ("transcribe_session_params", 1, 24),
    ("transcribe_run_params", 2, 112),
    ("transcribe_capabilities", 4, 56),
    ("transcribe_session_limits", 11, 32),
    ("transcribe_stream_params", 3, 24),
    ("transcribe_stream_update", 9, 48),
    ("transcribe_stream_text", 10, 64),
    ("transcribe_timings", 5, 24),
    ("transcribe_segment", 6, 56),
    ("transcribe_word", 7, 48),
    ("transcribe_token", 8, 48),
    ("transcribe_speaker_segment", 14, 32),
    ("transcribe_diarize_info", 16, 24),
    ("transcribe_diarize_session_params", 17, 16),
    ("transcribe_diarize_params", 18, 16),
    ("transcribe_diarize_result", 33, 24),
    ("transcribe_langid_info", 19, 24),
    ("transcribe_langid_session_params", 20, 16),
    ("transcribe_langid_params", 21, 24),
    ("transcribe_langid_result", 22, 16),
    ("transcribe_langid_candidate", 23, 40),
    ("transcribe_turn_info", 29, 32),
    ("transcribe_turn_session_params", 30, 16),
    ("transcribe_turn_params", 31, 16),
    ("transcribe_turn_result", 32, 48),
    ("transcribe_vad_info", 24, 16),
    ("transcribe_vad_session_params", 25, 16),
    ("transcribe_vad_params", 26, 40),
    ("transcribe_vad_result", 27, 32),
    ("transcribe_vad_segment", 28, 24),
];

type LogCallback = extern "C" fn(c_int, *const c_char, *mut c_void);

/// Declares the C functions and how they are looked up.
macro_rules! functions {
    ($($field:ident = $symbol:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Functions { $($field: unsafe extern "C" fn($($arg),*) $(-> $ret)?),* }

        impl Functions {
            fn load(library: &Library) -> Result<Self> {
                Ok(Self { $($field: {
                    // SAFETY: the signature is the one `ffi.js` binds for this symbol, and the
                    // contract check has tied the library to that header. The pointer outlives
                    // no call: `Native` keeps the library open beside it.
                    *unsafe { library.get($symbol.as_bytes()) }.map_err(|error| {
                        Error::new(format!("{} is missing: {error}", $symbol))
                    })?
                }),* })
            }
        }
    };
}

functions! {
    version = "transcribe_version": fn() -> *const c_char;
    status_string = "transcribe_status_string": fn(c_int) -> *const c_char;
    abi_struct_size = "transcribe_abi_struct_size": fn(c_int) -> usize;
    abi_struct_align = "transcribe_abi_struct_align": fn(c_int) -> usize;
    log_set = "transcribe_log_set": fn(Option<LogCallback>, *mut c_void);
    init_backends = "transcribe_init_backends": fn(*const c_char) -> c_int;
    init_backends_default = "transcribe_init_backends_default": fn() -> c_int;
    device_count = "transcribe_device_count": fn() -> c_int;
    device_get = "transcribe_device_get": fn(c_int) -> *mut c_void;
    device_info_init = "transcribe_device_info_init": fn(*mut DeviceInfo);
    device_get_info = "transcribe_device_get_info": fn(*mut c_void, *mut DeviceInfo) -> c_int;
    model_load_params_init = "transcribe_model_load_params_init": fn(*mut ModelLoadParams);
    model_load_file = "transcribe_model_load_file":
        fn(*const c_char, *const ModelLoadParams, *mut *mut c_void) -> c_int;
    model_free = "transcribe_model_free": fn(*mut c_void);
    model_backend = "transcribe_model_backend": fn(*mut c_void) -> *const c_char;
    model_device = "transcribe_model_device": fn(*mut c_void) -> *mut c_void;
    model_supports = "transcribe_model_supports": fn(*mut c_void, c_int) -> bool;
    model_accepts_ext_kind = "transcribe_model_accepts_ext_kind":
        fn(*mut c_void, c_int, u32) -> bool;
    capabilities_init = "transcribe_capabilities_init": fn(*mut Capabilities);
    model_get_capabilities = "transcribe_model_get_capabilities":
        fn(*mut c_void, *mut Capabilities) -> c_int;
    session_params_init = "transcribe_session_params_init": fn(*mut SessionParams);
    session_init = "transcribe_session_init":
        fn(*mut c_void, *const SessionParams, *mut *mut c_void) -> c_int;
    session_free = "transcribe_session_free": fn(*mut c_void);
    run_params_init = "transcribe_run_params_init": fn(*mut RunParams);
    run = "transcribe_run": fn(*mut c_void, *const f32, c_int, *const RunParams) -> c_int;
    full_text = "transcribe_full_text": fn(*mut c_void) -> *const c_char;
    stream_params_init = "transcribe_stream_params_init": fn(*mut StreamParams);
    stream_update_init = "transcribe_stream_update_init": fn(*mut StreamUpdate);
    stream_text_init = "transcribe_stream_text_init": fn(*mut StreamTextView);
    stream_begin = "transcribe_stream_begin":
        fn(*mut c_void, *const RunParams, *const StreamParams) -> c_int;
    stream_feed = "transcribe_stream_feed":
        fn(*mut c_void, *const f32, c_int, *mut StreamUpdate) -> c_int;
    stream_finalize = "transcribe_stream_finalize": fn(*mut c_void, *mut StreamUpdate) -> c_int;
    stream_get_text = "transcribe_stream_get_text":
        fn(*mut c_void, *mut StreamTextView) -> c_int;
    stream_reset = "transcribe_stream_reset": fn(*mut c_void);
    parakeet_buffered_stream_ext_init = "transcribe_parakeet_buffered_stream_ext_init":
        fn(*mut ParakeetBufferedStreamExt);
    vad_info_init = "transcribe_vad_info_init": fn(*mut VadInfoView);
    vad_get_info = "transcribe_vad_get_info": fn(*mut c_void, *mut VadInfoView) -> c_int;
    vad_session_params_init = "transcribe_vad_session_params_init": fn(*mut VadSessionParams);
    vad_session_init = "transcribe_vad_session_init":
        fn(*mut c_void, *const VadSessionParams, *mut *mut c_void) -> c_int;
    vad_session_free = "transcribe_vad_session_free": fn(*mut c_void);
    vad_stream_feed = "transcribe_vad_stream_feed": fn(*mut c_void, *const f32, c_int) -> c_int;
    vad_stream_flush = "transcribe_vad_stream_flush": fn(*mut c_void) -> c_int;
    vad_stream_reset = "transcribe_vad_stream_reset": fn(*mut c_void);
    vad_result_init = "transcribe_vad_result_init": fn(*mut VadResult);
    vad_get_result = "transcribe_vad_get_result": fn(*mut c_void, *mut VadResult) -> c_int;
    vad_probs = "transcribe_vad_probs": fn(*mut c_void) -> *const f32;
}

/// The library writes its diagnostics to stderr unless a callback takes them.
extern "C" fn discard_log(_level: c_int, _message: *const c_char, _user: *mut c_void) {}

/// The library's file name on this platform.
pub const LIBRARY: &str = if cfg!(target_os = "macos") {
    "libtranscribe.dylib"
} else if cfg!(windows) {
    "transcribe.dll"
} else {
    "libtranscribe.so"
};

fn text(pointer: *const c_char) -> Option<String> {
    if pointer.is_null() {
        return None;
    }
    // SAFETY: every string of the library is NUL-terminated and lives at least until the next
    // call on its owner; it is copied here, before any such call.
    let text = unsafe { CStr::from_ptr(pointer) };
    Some(text.to_string_lossy().into_owned())
}

fn texts(list: *const *const c_char, count: c_int) -> Vec<String> {
    let count = usize::try_from(count).unwrap_or(0);
    if list.is_null() || count == 0 {
        return Vec::new();
    }
    // SAFETY: the library gives the array together with its length, owned by the model that the
    // caller borrows.
    let list = unsafe { std::slice::from_raw_parts(list, count) };
    list.iter()
        .map(|item| text(*item).unwrap_or_default())
        .collect()
}

fn c_text(value: &str, name: &str) -> Result<CString> {
    CString::new(value).map_err(|_| Error::new(format!("{name} contains a NUL character")))
}

/// A struct with the library's defaults and its own size.
fn initialized<T>(init: unsafe extern "C" fn(*mut T)) -> T {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    // SAFETY: each `*_init` writes one struct of exactly this layout, which `verify_layouts`
    // has checked. All fields are integers, floats, booleans and pointers, for which the zeroed
    // bytes that `init` leaves alone are valid as well.
    unsafe {
        init(value.as_mut_ptr());
        value.assume_init()
    }
}

fn base_version(version: &str) -> &str {
    let end = version
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(version.len());
    version[..end].trim_end_matches('.')
}

struct Native {
    f: Functions,
    directory: PathBuf,
    /// Last, so that it is closed after everything that points into it.
    _library: Library,
}

impl Native {
    fn check(&self, status: c_int, context: &str) -> Result<()> {
        if status == OK {
            return Ok(());
        }
        // SAFETY: a pure lookup of a static string.
        let reason = text(unsafe { (self.f.status_string)(status) }).unwrap_or_default();
        Err(Error {
            status,
            message: format!("{context}: {reason} (status {status})"),
        })
    }

    fn verify_layouts(&self) -> Result<()> {
        let mut mismatches = Vec::new();
        for (name, id, size) in ABI_STRUCTS {
            // SAFETY: both are pure lookups by a number the library may not know.
            let (native_size, native_align) =
                unsafe { ((self.f.abi_struct_size)(id), (self.f.abi_struct_align)(id)) };
            if native_size == 0 {
                mismatches.push(format!(
                    "{name}: native size 0 (loaded library is older than this binding)"
                ));
                continue;
            }
            if native_size != size {
                mismatches.push(format!("{name}: size {size} != native {native_size}"));
            }
            if native_align != 8 {
                mismatches.push(format!("{name}: align 8 != native {native_align}"));
            }
        }
        if mismatches.is_empty() {
            return Ok(());
        }
        Err(Error {
            status: ERR_BAD_STRUCT_SIZE,
            message: format!(
                "transcribe_cpp ABI layout check failed — this is a version/build skew between \
                 the binding and the native library:\n  {}",
                mismatches.join("\n  ")
            ),
        })
    }

    fn device(&self, handle: *mut c_void, context: &str) -> Result<Device> {
        let mut info = initialized(self.f.device_info_init);
        // SAFETY: `handle` came from this library, whose devices live as long as it does.
        self.check(
            unsafe { (self.f.device_get_info)(handle, &raw mut info) },
            context,
        )?;
        Ok(Device {
            name: text(info.name).unwrap_or_default(),
            description: text(info.description).unwrap_or_default(),
            kind: text(info.kind).unwrap_or_default(),
            device_id: text(info.device_id),
            device_type: match info.device_type {
                0 => DeviceType::Cpu,
                1 => DeviceType::Gpu,
                2 => DeviceType::Igpu,
                3 => DeviceType::Accel,
                _ => DeviceType::Unknown,
            },
            handle,
            library: PhantomData,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceType {
    Cpu,
    Gpu,
    Igpu,
    Accel,
    Unknown,
}

/// A compute device the loaded backends found.
#[derive(Clone, Debug)]
pub struct Device {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub device_id: Option<String>,
    pub device_type: DeviceType,
    handle: *mut c_void,
    library: PhantomData<Rc<Native>>,
}

/// Where a model runs.
pub enum Placement<'a> {
    Auto,
    Cpu,
    Device(&'a Device),
}

/// What a model can be asked beyond plain transcription.
#[derive(Clone, Copy)]
pub enum Feature {
    LongForm = 2,
    Vocabulary = 7,
}

/// The loaded library with its compute backends ready. It stays on the thread that loaded it.
#[derive(Clone)]
pub struct Transcribe(Rc<Native>);

/// Whether `contract.json` beside the library is the one this binding was written for.
fn validate_contract(directory: &Path) -> Result<()> {
    let file = directory.join("contract.json");
    let contract: serde_json::Value = std::fs::read(&file)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
        .map_err(|error| {
            Error::new(format!(
                "no readable contract.json at {}: {error}",
                file.display()
            ))
        })?;
    let field = |name: &str| contract[name].as_str().unwrap_or_default().to_owned();
    if field("header_hash") != HEADER_HASH {
        return Err(Error::new(format!(
            "the speech library was built against header hash {} but this binding expects \
             {HEADER_HASH}",
            field("header_hash")
        )));
    }
    let version = field("version");
    if !version.is_empty() && base_version(&version) != VERSION {
        return Err(Error::new(format!(
            "the speech library is version {version} but this binding is {VERSION}"
        )));
    }
    Ok(())
}

impl Transcribe {
    /// Loads the library of `directory` and its compute backends. The library, the ggml
    /// libraries and `contract.json` lie side by side there.
    pub fn load(directory: &Path) -> Result<Self> {
        validate_contract(directory)?;
        let path = directory.join(LIBRARY);
        // SAFETY: loading runs the initializers of transcribe.cpp and ggml, which only set up
        // their own state. The contract beside it names the exact build this binding is for.
        let library = unsafe { Library::new(&path) }
            .map_err(|error| Error::new(format!("loading {}: {error}", path.display())))?;
        let native = Native {
            f: Functions::load(&library)?,
            directory: directory.to_owned(),
            _library: library,
        };
        native.verify_layouts()?;
        // SAFETY: returns a static string.
        let version = text(unsafe { (native.f.version)() }).unwrap_or_default();
        if base_version(&version) != VERSION {
            return Err(Error::new(format!(
                "native library is version {version} but this binding is {VERSION}"
            )));
        }
        // SAFETY: called once, before any backend can start a thread; the callback is a plain
        // function that lives as long as the program.
        unsafe { (native.f.log_set)(Some(discard_log), null_mut()) };
        native.init_backends()?;
        Ok(Self(Rc::new(native)))
    }

    /// Every compute device of this machine that a loaded backend can use.
    pub fn devices(&self) -> Result<Vec<Device>> {
        // SAFETY: the backends are ready; the index stays below the count.
        let count = unsafe { (self.0.f.device_count)() };
        (0..count)
            .filter_map(|index| {
                // SAFETY: as above.
                let handle = unsafe { (self.0.f.device_get)(index) };
                (!handle.is_null()).then(|| {
                    self.0
                        .device(handle, &format!("reading backend device {index}"))
                })
            })
            .collect()
    }

    pub fn load_model(&self, path: &Path, placement: &Placement<'_>) -> Result<Model> {
        let file = path
            .to_str()
            .ok_or_else(|| Error::new("the model path is not Unicode"))
            .and_then(|path| c_text(path, "path"))?;
        let mut params = initialized(self.0.f.model_load_params_init);
        match placement {
            Placement::Auto => {}
            Placement::Cpu => params.backend = BACKEND_CPU,
            Placement::Device(device) => params.device = device.handle,
        }
        let mut handle = null_mut();
        // SAFETY: the path and the params outlive the call, and `handle` receives the model.
        let status = unsafe {
            (self.0.f.model_load_file)(file.as_ptr(), &raw const params, &raw mut handle)
        };
        self.0
            .check(status, &format!("loading model {}", path.display()))?;
        if handle.is_null() {
            return Err(Error::new(format!(
                "model load returned a null handle for {}",
                path.display()
            )));
        }
        Ok(Model(Rc::new(ModelHandle {
            native: self.0.clone(),
            handle,
        })))
    }
}

impl Native {
    fn init_backends(&self) -> Result<()> {
        let directory = self
            .directory
            .to_str()
            .ok_or_else(|| Error::new("the speech library folder is not Unicode"))
            .and_then(|directory| c_text(directory, "directory"))?;
        // SAFETY: both only read the folder's name and may be called again after a failure.
        let mut status = unsafe { (self.f.init_backends)(directory.as_ptr()) };
        if status != OK {
            // SAFETY: as above.
            status = unsafe { (self.f.init_backends_default)() };
        }
        // SAFETY: a plain count, zero when no backend could be set up.
        if status == OK && unsafe { (self.f.device_count)() } <= 0 {
            status = ERR_BACKEND;
        }
        self.check(
            status,
            &format!(
                "transcribe_init_backends found no usable compute device in {}",
                self.directory.display()
            ),
        )
    }
}

struct ModelHandle {
    native: Rc<Native>,
    handle: *mut c_void,
}

impl Drop for ModelHandle {
    fn drop(&mut self) {
        // SAFETY: every session holds the `Rc` of this handle, so none is left, and nothing
        // frees the model twice.
        unsafe { (self.native.f.model_free)(self.handle) };
    }
}

/// A loaded GGUF model.
#[derive(Clone)]
pub struct Model(Rc<ModelHandle>);

/// What a model says about itself.
#[derive(Clone, Debug)]
pub struct ModelCapabilities {
    pub languages: Vec<String>,
    pub supports_translate: bool,
    pub supports_streaming: bool,
    /// Zero when a recording may be of any length.
    pub max_audio_ms: i64,
}

/// The frames a voice activity model scores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VadInfo {
    pub sample_rate: i32,
    pub frame_samples: i32,
}

impl Model {
    fn native(&self) -> &Native {
        &self.0.native
    }

    pub fn backend(&self) -> String {
        // SAFETY: the handle is alive, here and in the calls below.
        text(unsafe { (self.native().f.model_backend)(self.0.handle) }).unwrap_or_default()
    }

    pub fn device(&self) -> Result<Device> {
        // SAFETY: see `backend`.
        let handle = unsafe { (self.native().f.model_device)(self.0.handle) };
        if handle.is_null() {
            return Err(Error::new("model has no resolved compute device"));
        }
        self.native().device(handle, "reading model device")
    }

    pub fn supports(&self, feature: Feature) -> bool {
        // SAFETY: see `backend`.
        unsafe { (self.native().f.model_supports)(self.0.handle, feature as c_int) }
    }

    /// Whether a stream may choose the size of its window.
    pub fn accepts_window(&self) -> bool {
        // SAFETY: see `backend`.
        unsafe {
            (self.native().f.model_accepts_ext_kind)(
                self.0.handle,
                EXT_SLOT_STREAM,
                EXT_KIND_PARAKEET_BUFFERED_STREAM,
            )
        }
    }

    pub fn capabilities(&self) -> Result<ModelCapabilities> {
        let mut capabilities = initialized(self.native().f.capabilities_init);
        // SAFETY: the handle is alive and the struct has the library's layout.
        let status = unsafe {
            (self.native().f.model_get_capabilities)(self.0.handle, &raw mut capabilities)
        };
        self.native().check(status, "reading capabilities")?;
        Ok(ModelCapabilities {
            languages: texts(capabilities.languages, capabilities.n_languages),
            supports_translate: capabilities.supports_translate,
            supports_streaming: capabilities.supports_streaming,
            max_audio_ms: capabilities.max_audio_ms,
        })
    }

    pub fn session(&self, threads: i32) -> Result<Session> {
        let mut params = initialized(self.native().f.session_params_init);
        params.n_threads = threads;
        let mut handle = null_mut();
        // SAFETY: the model is alive, and the session keeps it alive from here on.
        let status = unsafe {
            (self.native().f.session_init)(self.0.handle, &raw const params, &raw mut handle)
        };
        self.native().check(status, "opening session")?;
        if handle.is_null() {
            return Err(Error::new("session init returned a null handle"));
        }
        Ok(Session {
            model: self.clone(),
            handle,
        })
    }

    pub fn vad_info(&self) -> Result<VadInfo> {
        let mut info = initialized(self.native().f.vad_info_init);
        // SAFETY: the handle is alive and the struct has the library's layout.
        let status = unsafe { (self.native().f.vad_get_info)(self.0.handle, &raw mut info) };
        self.native().check(status, "reading vad info")?;
        Ok(VadInfo {
            sample_rate: info.sample_rate,
            frame_samples: info.frame_samples,
        })
    }

    pub fn vad_session(&self, threads: i32) -> Result<VadSession> {
        let mut params = initialized(self.native().f.vad_session_params_init);
        params.n_threads = threads;
        let mut handle = null_mut();
        // SAFETY: the model is alive, and the session keeps it alive from here on.
        let status = unsafe {
            (self.native().f.vad_session_init)(self.0.handle, &raw const params, &raw mut handle)
        };
        self.native().check(status, "opening vad session")?;
        if handle.is_null() {
            return Err(Error::new("vad session init returned a null handle"));
        }
        Ok(VadSession {
            model: self.clone(),
            handle,
        })
    }
}

/// How a recording is transcribed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOptions {
    pub language: Option<String>,
    pub translate_to: Option<String>,
    pub vocabulary: Vec<String>,
}

/// A smaller window of a buffered stream finalizes sooner and costs more.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub chunk_ms: i32,
    pub right_ms: i32,
}

/// The C strings that a `RunParams` points into.
struct OwnedRunParams {
    params: RunParams,
    _language: Option<CString>,
    _target_language: Option<CString>,
    _vocabulary: Vec<CString>,
    _vocabulary_pointers: Vec<*const c_char>,
}

impl OwnedRunParams {
    fn new(native: &Native, options: &RunOptions) -> Result<Self> {
        let optional = |value: &Option<String>, name: &str| {
            value
                .as_deref()
                .map(|value| c_text(value, name))
                .transpose()
        };
        let language = optional(&options.language, "language")?;
        let target_language = optional(&options.translate_to, "targetLanguage")?;
        let vocabulary = options
            .vocabulary
            .iter()
            .map(|term| c_text(term, "vocabulary"))
            .collect::<Result<Vec<_>>>()?;
        let pointers: Vec<_> = vocabulary.iter().map(|term| term.as_ptr()).collect();
        let mut params = initialized(native.f.run_params_init);
        params.timestamps = TIMESTAMPS_NONE;
        if let Some(language) = &language {
            params.language = language.as_ptr();
        }
        if let Some(target_language) = &target_language {
            params.task = TASK_TRANSLATE;
            params.target_language = target_language.as_ptr();
        }
        if !pointers.is_empty() {
            params.vocabulary = pointers.as_ptr();
            params.n_vocabulary = i32::try_from(pointers.len())
                .map_err(|_| Error::new("the vocabulary has too many terms"))?;
        }
        Ok(Self {
            params,
            _language: language,
            _target_language: target_language,
            _vocabulary: vocabulary,
            _vocabulary_pointers: pointers,
        })
    }
}

fn sample_count(pcm: &[f32]) -> Result<c_int> {
    c_int::try_from(pcm.len()).map_err(|_| Error::new("the recording has too many samples"))
}

/// One decoder of a model.
pub struct Session {
    model: Model,
    handle: *mut c_void,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: only this value owns the session, and its model is still alive.
        unsafe { (self.model.native().f.session_free)(self.handle) };
    }
}

impl Session {
    /// The text of a whole recording at 16 kHz.
    pub fn run(&mut self, pcm: &[f32], options: &RunOptions) -> Result<String> {
        let count = sample_count(pcm)?;
        let native = self.model.native();
        let owned = OwnedRunParams::new(native, options)?;
        // SAFETY: the samples and everything the params point to outlive this blocking call, and
        // `&mut self` keeps every other call off the session.
        let status =
            unsafe { (native.f.run)(self.handle, pcm.as_ptr(), count, &raw const owned.params) };
        native.check(status, "transcribe_run")?;
        // SAFETY: a read of the finished run's text, copied at once.
        Ok(text(unsafe { (native.f.full_text)(self.handle) }).unwrap_or_default())
    }

    /// Starts a live transcription, which owns the session until it is dropped.
    pub fn stream(self, options: &RunOptions, window: Option<Window>) -> Result<Stream> {
        let native = self.model.native();
        let mut owned = OwnedRunParams::new(native, options)?;
        owned.params.spec_k_drafts = -1;
        let mut params = initialized(native.f.stream_params_init);
        let extension = window.map(|window| {
            let mut extension = initialized(native.f.parakeet_buffered_stream_ext_init);
            extension.chunk_ms = window.chunk_ms;
            extension.right_ms = window.right_ms;
            extension
        });
        if let Some(extension) = &extension {
            if !self.model.accepts_window() {
                return Err(Error::new(
                    "this model does not accept the \"parakeet_buffered\" stream extension",
                ));
            }
            params.family = std::ptr::from_ref(extension).cast();
        }
        // SAFETY: the library copies the strings and the extension before it returns.
        let status = unsafe {
            (native.f.stream_begin)(self.handle, &raw const owned.params, &raw const params)
        };
        native.check(status, "transcribe_stream_begin")?;
        Ok(Stream(self))
    }
}

/// The text of a live transcription: what is final, and what may still change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamText {
    pub full: String,
    pub committed: String,
    pub tentative: String,
}

/// A live transcription.
pub struct Stream(Session);

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: the session is alive and no call is running on it.
        unsafe { (self.0.model.native().f.stream_reset)(self.0.handle) };
    }
}

impl Stream {
    /// Adds a piece of audio; tells whether the text changed.
    pub fn feed(&mut self, pcm: &[f32]) -> Result<bool> {
        let count = sample_count(pcm)?;
        let native = self.0.model.native();
        let mut update = initialized(native.f.stream_update_init);
        // SAFETY: the samples outlive this blocking call and `&mut self` excludes all others.
        let status = unsafe {
            (native.f.stream_feed)(self.0.handle, pcm.as_ptr(), count, &raw mut update)
        };
        native.check(status, "transcribe_stream_feed")?;
        Ok(update.committed_changed || update.tentative_changed)
    }

    /// Transcribes what is still buffered and makes all of the text final.
    pub fn finalize(&mut self) -> Result<()> {
        let native = self.0.model.native();
        let mut update = initialized(native.f.stream_update_init);
        // SAFETY: as in `feed`.
        let status = unsafe { (native.f.stream_finalize)(self.0.handle, &raw mut update) };
        native.check(status, "transcribe_stream_finalize")
    }

    pub fn text(&self) -> Result<StreamText> {
        let native = self.0.model.native();
        let mut view = initialized(native.f.stream_text_init);
        // SAFETY: a read of the session's current text, copied before the next call.
        let status = unsafe { (native.f.stream_get_text)(self.0.handle, &raw mut view) };
        native.check(status, "transcribe_stream_get_text")?;
        Ok(StreamText {
            full: text(view.full_text).unwrap_or_default(),
            committed: text(view.committed_text).unwrap_or_default(),
            tentative: text(view.tentative_text).unwrap_or_default(),
        })
    }
}

/// How likely each of some frames holds speech.
#[derive(Clone, Debug, PartialEq)]
pub struct VadScores {
    pub first_frame: i64,
    pub probs: Vec<f32>,
}

/// Scores a stream of audio for speech.
pub struct VadSession {
    model: Model,
    handle: *mut c_void,
}

impl Drop for VadSession {
    fn drop(&mut self) {
        // SAFETY: only this value owns the session, and its model is still alive.
        unsafe { (self.model.native().f.vad_session_free)(self.handle) };
    }
}

impl VadSession {
    /// Scores every frame that `pcm` completes.
    pub fn feed(&mut self, pcm: &[f32]) -> Result<VadScores> {
        let count = sample_count(pcm)?;
        let samples = if pcm.is_empty() { null() } else { pcm.as_ptr() };
        let native = self.model.native();
        // SAFETY: the samples outlive this blocking call; the library takes null for none.
        let status = unsafe { (native.f.vad_stream_feed)(self.handle, samples, count) };
        native.check(status, "transcribe_vad_stream_feed")?;
        self.scores()
    }

    /// Scores the last, unfinished frame and starts over.
    pub fn flush(&mut self) -> Result<VadScores> {
        let native = self.model.native();
        // SAFETY: the session is alive and `&mut self` excludes every other call.
        let status = unsafe { (native.f.vad_stream_flush)(self.handle) };
        native.check(status, "transcribe_vad_stream_flush")?;
        self.scores()
    }

    pub fn reset(&mut self) {
        // SAFETY: as in `flush`.
        unsafe { (self.model.native().f.vad_stream_reset)(self.handle) };
    }

    fn scores(&self) -> Result<VadScores> {
        let native = self.model.native();
        let mut result = initialized(native.f.vad_result_init);
        // SAFETY: a read of the last call's result.
        let status = unsafe { (native.f.vad_get_result)(self.handle, &raw mut result) };
        native.check(status, "transcribe_vad_get_result")?;
        let count = usize::try_from(result.n_probs).unwrap_or(0);
        let probs = if count == 0 {
            Vec::new()
        } else {
            // SAFETY: the session owns `n_probs` floats there until the next call on it.
            let pointer = unsafe { (native.f.vad_probs)(self.handle) };
            if pointer.is_null() {
                return Err(Error::new("vad result has probabilities but no buffer"));
            }
            // SAFETY: as above; copied at once.
            unsafe { std::slice::from_raw_parts(pointer, count) }.to_vec()
        };
        Ok(VadScores {
            first_frame: result.first_frame,
            probs,
        })
    }
}
