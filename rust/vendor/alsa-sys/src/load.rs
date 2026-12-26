//! Finds ALSA when a function of it is first called, so that a program using this crate starts on
//! a machine without `libasound.so.2`. There every call fails as if there were no sound card.

use std::ffi::{CStr, c_char, c_void};
use std::sync::OnceLock;

/// `None` without the library, or without this function in it.
pub fn find(name: &CStr) -> Option<*mut c_void> {
    struct Library(*mut c_void);
    // SAFETY: a handle of `dlopen` may be used by any thread, and it is never closed.
    unsafe impl Send for Library {}
    unsafe impl Sync for Library {}
    static LIBRARY: OnceLock<Library> = OnceLock::new();
    let library = LIBRARY.get_or_init(|| {
        // SAFETY: the name is a C string; ALSA's initialisers may run on any thread.
        Library(unsafe { libc::dlopen(c"libasound.so.2".as_ptr(), libc::RTLD_NOW) })
    });
    if library.0.is_null() {
        return None;
    }
    // SAFETY: the handle is open and the name is a C string.
    let found = unsafe { libc::dlsym(library.0, name.as_ptr()) };
    (!found.is_null()).then_some(found)
}

/// What a function answers without the library.
pub trait Absent {
    fn absent() -> Self;
}

impl Absent for () {
    fn absent() {}
}

/// Signed answers are an error, or a number of frames or bytes that is negative for one.
macro_rules! no_device {
    ($($number:ty)*) => { $(impl Absent for $number { fn absent() -> Self { -(libc::ENODEV as $number) } })* };
}
no_device!(i32 i64 isize);

macro_rules! zero {
    ($($number:ty)*) => { $(impl Absent for $number { fn absent() -> Self { 0 } })* };
}
zero!(i8 u8 i16 u16 u32 u64 usize);

impl<T> Absent for Option<T> {
    fn absent() -> Self {
        None
    }
}

impl Absent for crate::_snd_pcm_sync_id {
    fn absent() -> Self {
        Self { id: [0; 16] }
    }
}

impl Absent for libc::timespec {
    fn absent() -> Self {
        Self {
            tv_sec: 0,
            tv_nsec: 0,
        }
    }
}

impl<T> Absent for *mut T {
    fn absent() -> Self {
        std::ptr::null_mut()
    }
}

impl<T> Absent for *const T {
    fn absent() -> Self {
        // Only strings are read without a check, such as the text of an error.
        const NONE: &CStr = c"ALSA is not installed";
        if size_of::<T>() == size_of::<c_char>() {
            NONE.as_ptr().cast()
        } else {
            std::ptr::null()
        }
    }
}

macro_rules! load {
    (pub fn $name:ident($($arg:ident: $type:ty),* $(,)?) $(-> $ret:ty)?;) => {
        pub unsafe extern "C" fn $name($($arg: $type),*) $(-> $ret)? {
            static FOUND: std::sync::OnceLock<Option<unsafe extern "C" fn($($type),*) $(-> $ret)?>> =
                std::sync::OnceLock::new();
            let found = FOUND.get_or_init(|| {
                let name = const {
                    match std::ffi::CStr::from_bytes_with_nul(
                        concat!(stringify!($name), "\0").as_bytes(),
                    ) {
                        Ok(name) => name,
                        Err(_) => unreachable!(),
                    }
                };
                // SAFETY: the type is the one ALSA declares for this name.
                load::find(name).map(|found| unsafe { std::mem::transmute(found) })
            });
            match found {
                // SAFETY: the caller keeps to what ALSA asks of this function's callers.
                Some(found) => unsafe { found($($arg),*) },
                None => load::Absent::absent(),
            }
        }
    };
}
pub(crate) use load;
