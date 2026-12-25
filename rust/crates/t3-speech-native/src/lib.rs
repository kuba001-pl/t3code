//! Safe interface to the prebuilt speech libraries. They are loaded at run time, in the speech
//! worker process only: a crash or a hang in one of them never reaches the server.

/// Declares the C functions and how they are looked up.
macro_rules! functions {
    ($($field:ident = $symbol:literal: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Functions { $($field: unsafe extern "C" fn($($arg),*) $(-> $ret)?),* }

        impl Functions {
            fn load(library: &Library) -> Result<Self> {
                Ok(Self { $($field: {
                    // SAFETY: the signature is the one that T3's own binding uses for this
                    // symbol, and the module checks the library's version before it calls more
                    // than that. The library stays open beside the pointer.
                    *unsafe { library.get($symbol.as_bytes()) }.map_err(|error| {
                        Error::new(format!("{} is missing: {error}", $symbol))
                    })?
                }),* })
            }
        }
    };
}

pub mod audio;
pub mod transcribe;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe extern "C" {
    fn gnu_get_libc_version() -> *const std::ffi::c_char;
}

/// The version of the C library this process runs on, where that is glibc.
#[must_use]
pub fn glibc_version() -> Option<String> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: glibc returns a static NUL-terminated string.
        let version = unsafe { std::ffi::CStr::from_ptr(gnu_get_libc_version()) };
        Some(version.to_string_lossy().into_owned())
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    None
}
