//! Embeds every file under `assets/icons` and `assets/images` so the asset source needs no
//! hand-kept list, and packs the translations.

use std::fmt::Write as _;
use std::path::Path;

mod catalogs;

fn main() {
    // `cfg(automation)`: the FIFO driver and frame log, in debug builds and in release builds
    // made with `--features automation` (for release-mode measurements).
    println!("cargo::rustc-check-cfg=cfg(automation)");
    if std::env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_some()
        || std::env::var_os("CARGO_FEATURE_AUTOMATION").is_some()
    {
        println!("cargo::rustc-cfg=automation");
    }
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    let mut code = String::from("pub const EMBEDDED: &[(&str, &[u8])] = &[\n");
    for folder in ["icons", "images"] {
        let dir = assets.join(folder);
        println!("cargo:rerun-if-changed={}", dir.display());
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("asset folder")
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                (name.ends_with(".svg") || name.ends_with(".png")).then_some(name)
            })
            .collect();
        names.sort();
        for name in names {
            let path = dir.join(&name);
            writeln!(
                code,
                "    (\"{folder}/{name}\", include_bytes!({:?})),",
                path.display().to_string()
            )
            .expect("write");
        }
    }
    code.push_str("];\n");
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let out = Path::new(&out);
    std::fs::write(out.join("embedded.rs"), code).expect("write embedded.rs");
    catalogs::write(out);
}
