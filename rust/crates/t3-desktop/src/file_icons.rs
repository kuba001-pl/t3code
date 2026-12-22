//! Workspace entry icons (`PierreEntryIcon.tsx` over `@pierre/trees`' "complete" colored set):
//! the icon a file name resolves to and its token colour. Generated from the web resolver for
//! common names and extensions; anything else gets the default glyph.

/// `(file name, icon, token)`, matched case-insensitively.
const BY_NAME: &[(&str, &str, &str)] = &[
    (".env", "pierre-text", "text"),
    (".eslintrc", "pierre-eslint", "eslint"),
    (".gitattributes", "pierre-git", "git"),
    (".gitignore", "pierre-git", "git"),
    (".gitmodules", "pierre-git", "git"),
    (".prettierrc", "pierre-prettier", "prettier"),
    ("biome.json", "pierre-biome", "biome"),
    ("bun.lockb", "pierre-bun", "bun"),
    ("claude.md", "pierre-claude", "claude"),
    ("dockerfile", "pierre-docker", "docker"),
    ("package.json", "pierre-npm", "default"),
    ("readme.md", "pierre-markdown", "markdown"),
    ("tailwind.config.js", "pierre-tailwind", "tailwind"),
    ("tsconfig.json", "pierre-typescript", "default"),
    ("vite.config.ts", "pierre-vite", "vite"),
];

/// Test files (`byFileExtension` in `pierre-icons.ts`): two-part extensions, checked first.
const TEST_EXT: &[(&str, &str)] = &[
    ("test.js", "pierre-javascript-test"),
    ("spec.js", "pierre-javascript-test"),
    ("test.jsx", "pierre-javascript-test"),
    ("spec.jsx", "pierre-javascript-test"),
    ("test.ts", "pierre-typescript-test"),
    ("spec.ts", "pierre-typescript-test"),
    ("test.tsx", "pierre-typescript-test"),
    ("spec.tsx", "pierre-typescript-test"),
];

/// `(extension, icon, token)`.
const BY_EXT: &[(&str, &str, &str)] = &[
    ("astro", "pierre-astro", "astro"),
    ("bash", "pierre-bash", "bash"),
    ("c", "pierre-c", "c"),
    ("cjs", "pierre-javascript", "javascript"),
    ("cpp", "pierre-cpp", "cpp"),
    ("css", "pierre-css", "css"),
    ("csv", "pierre-table", "table"),
    ("gif", "pierre-image", "image"),
    ("go", "pierre-go", "go"),
    ("graphql", "pierre-graphql", "graphql"),
    ("h", "pierre-c", "c"),
    ("hpp", "pierre-cpp", "cpp"),
    ("html", "pierre-html", "html"),
    ("ico", "pierre-image", "image"),
    ("jpeg", "pierre-image", "image"),
    ("jpg", "pierre-image", "image"),
    ("js", "pierre-javascript", "javascript"),
    ("json", "pierre-json", "json"),
    ("jsx", "pierre-react", "react"),
    ("less", "pierre-css", "css"),
    ("md", "pierre-markdown", "markdown"),
    ("mdx", "pierre-markdown", "markdown"),
    ("mjs", "pierre-javascript", "javascript"),
    ("png", "pierre-image", "image"),
    ("py", "pierre-python", "python"),
    ("rb", "pierre-ruby", "ruby"),
    ("rs", "pierre-rust", "rust"),
    ("sass", "pierre-sass", "sass"),
    ("scss", "pierre-sass", "sass"),
    ("sh", "pierre-bash", "bash"),
    ("sql", "pierre-database", "database"),
    ("svelte", "pierre-svelte", "svelte"),
    ("svg", "pierre-svg", "svg"),
    ("swift", "pierre-swift", "swift"),
    ("tf", "pierre-terraform", "terraform"),
    ("ts", "pierre-typescript", "typescript"),
    ("tsx", "pierre-react", "react"),
    ("txt", "pierre-text", "text"),
    ("vue", "pierre-vue", "vue"),
    ("wasm", "pierre-wasm", "wasm"),
    ("webp", "pierre-image", "image"),
    ("yaml", "pierre-yml", "yml"),
    ("yml", "pierre-yml", "yml"),
    ("zig", "pierre-zig", "zig"),
    ("zip", "pierre-zip", "zip"),
    ("zsh", "pierre-bash", "bash"),
];

/// `ICON_COLORS`: `(token, light, dark)`.
const COLORS: &[(&str, u32, u32)] = &[
    ("astro", 0xa6_31_be, 0xd5_68_ea),
    ("babel", 0xd5_a9_10, 0xff_d4_52),
    ("bash", 0x19_9f_43, 0x5e_cc_71),
    ("biome", 0x1a_85_d4, 0x69_b1_ff),
    ("bootstrap", 0x69_3a_cf, 0x9d_6a_fb),
    ("browserslist", 0xd5_a9_10, 0xff_d4_52),
    ("bun", 0x59_4c_5b, 0x79_69_7b),
    ("c", 0x1a_85_d4, 0x69_b1_ff),
    ("claude", 0xd4_76_28, 0xff_a3_59),
    ("cpp", 0x1a_85_d4, 0x69_b1_ff),
    ("css", 0x69_3a_cf, 0x9d_6a_fb),
    ("database", 0xa6_31_be, 0xd5_68_ea),
    ("default", 0x84_84_8a, 0xad_ad_b1),
    ("docker", 0x1a_85_d4, 0x69_b1_ff),
    ("eslint", 0x69_3a_cf, 0x9d_6a_fb),
    ("git", 0xff_8c_5b, 0xd5_51_2f),
    ("go", 0x1c_a1_c7, 0x68_cd_f2),
    ("graphql", 0xd3_2a_61, 0xff_67_8d),
    ("html", 0xd4_76_28, 0xff_a3_59),
    ("image", 0xd3_2a_61, 0xff_67_8d),
    ("javascript", 0xd5_a9_10, 0xff_d4_52),
    ("json", 0xd4_76_28, 0xff_a3_59),
    ("markdown", 0x19_9f_43, 0x5e_cc_71),
    ("mcp", 0x17_a5_af, 0x64_d1_db),
    ("nextjs", 0x84_84_8a, 0xad_ad_b1),
    ("npm", 0xd5_2c_36, 0xff_67_62),
    ("oxc", 0x1c_a1_c7, 0x68_cd_f2),
    ("postcss", 0xd5_2c_36, 0xff_67_62),
    ("prettier", 0x17_a5_af, 0x64_d1_db),
    ("python", 0x1a_85_d4, 0x69_b1_ff),
    ("react", 0x1c_a1_c7, 0x68_cd_f2),
    ("ruby", 0xd5_2c_36, 0xff_67_62),
    ("rust", 0xd4_76_28, 0xff_a3_59),
    ("sass", 0xd3_2a_61, 0xff_67_8d),
    ("stylelint", 0x84_84_8a, 0xad_ad_b1),
    ("svelte", 0xd5_2c_36, 0xff_67_62),
    ("svg", 0xd4_76_28, 0xff_a3_59),
    ("svgo", 0x19_9f_43, 0x5e_cc_71),
    ("swift", 0xd4_76_28, 0xff_a3_59),
    ("table", 0x17_a5_af, 0x64_d1_db),
    ("tailwind", 0x1c_a1_c7, 0x68_cd_f2),
    ("terraform", 0x69_3a_cf, 0x9d_6a_fb),
    ("text", 0x84_84_8a, 0xad_ad_b1),
    ("typescript", 0x1a_85_d4, 0x69_b1_ff),
    ("vite", 0xa6_31_be, 0xd5_68_ea),
    ("vscode", 0x1a_85_d4, 0x69_b1_ff),
    ("vue", 0x19_9f_43, 0x5e_cc_71),
    ("wasm", 0x69_3a_cf, 0x9d_6a_fb),
    ("webpack", 0x1a_85_d4, 0x69_b1_ff),
    ("yml", 0xd5_2c_36, 0xff_67_62),
    ("zig", 0xd4_76_28, 0xff_a3_59),
    ("zip", 0xd4_76_28, 0xff_a3_59),
];

/// `PierreEntryIcon` for a file.
pub fn entry_icon(
    path: &str,
    size: gpui_kit::Pixels,
    theme: &crate::theme::Theme,
) -> gpui_kit::AnyElement {
    let (name, light, dark) = file_icon(path);
    let color = gpui_kit::rgb(if theme.is_dark() { dark } else { light });
    gpui_kit::IntoElement::into_any_element(crate::ui::icon(name, size, color.into()))
}

/// The icon asset and `(light, dark)` colour for a workspace file path.
pub fn file_icon(path: &str) -> (&'static str, u32, u32) {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    if let Some((_, icon)) = TEST_EXT
        .iter()
        .find(|(ext, _)| name.ends_with(&format!(".{ext}")))
    {
        return (icon, 0xd5_2c_36, 0xff_67_62);
    }
    let found = BY_NAME
        .iter()
        .find(|(file, _, _)| *file == name)
        .or_else(|| {
            let ext = name.rsplit_once('.')?.1;
            BY_EXT.iter().find(|(known, _, _)| *known == ext)
        });
    let (icon, token) = found.map_or(("pierre-default", "default"), |(_, icon, token)| {
        (*icon, *token)
    });
    let (light, dark) = COLORS
        .iter()
        .find(|(known, _, _)| *known == token)
        .or_else(|| COLORS.iter().find(|(known, _, _)| *known == "default"))
        .map_or((0x84_84_8a, 0xad_ad_b1), |(_, light, dark)| (*light, *dark));
    (icon, light, dark)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_extensions_resolve_like_the_web() {
        assert_eq!(file_icon("src/index.ts").0, "pierre-typescript");
        assert_eq!(file_icon("src/components/Button.tsx").0, "pierre-react");
        assert_eq!(file_icon("README.md").0, "pierre-markdown");
        assert_eq!(
            file_icon("docs/notes.md"),
            ("pierre-markdown", 0x19_9f_43, 0x5e_cc_71)
        );
    }
}
