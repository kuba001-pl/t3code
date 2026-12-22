//! Builds the lexers as `apps/mobile/modules/t3-highlights/android/CMakeLists.txt` does.

use std::path::Path;

fn main() {
    let module = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../apps/mobile/modules/t3-highlights")
        .canonicalize()
        .expect("apps/mobile/modules/t3-highlights");
    let vendor = module.join("Vendor");
    println!("cargo:rerun-if-changed={}", module.join("cpp").display());
    println!("cargo:rerun-if-changed={}", vendor.display());
    cc::Build::new()
        .files([
            module.join("cpp/t3_highlights.c"),
            vendor.join("highlights/highlights.c"),
            vendor.join("wasm2c/wasm-rt-impl.c"),
            vendor.join("wasm2c/wasm-rt-mem-impl.c"),
        ])
        .includes([
            module.join("cpp"),
            vendor.clone(),
            vendor.join("highlights"),
            vendor.join("wasm2c"),
        ])
        // Plain memory with explicit bounds checks: no signal handlers in the app.
        .define("WASM_RT_USE_MMAP", "0")
        .define("WASM_RT_MEMCHECK_BOUNDS_CHECK", "1")
        .define("WASM_RT_SKIP_SIGNAL_RECOVERY", "1")
        // Generated code, needed fast in debug builds too.
        .opt_level(2)
        .debug(false)
        .warnings(false)
        .compile("t3highlights");
}
