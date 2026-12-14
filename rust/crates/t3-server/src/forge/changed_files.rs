//! `summarizeChangedFiles` (`packages/shared/src/changedFileKind.ts`): a change's line counts split
//! by what each changed file is, judged from its path alone.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

const GENERATED_FILES: [&str; 23] = [
    ".terraform.lock.hcl",
    "bun.lock",
    "bun.lockb",
    "cargo.lock",
    "composer.lock",
    "deno.lock",
    "flake.lock",
    "gemfile.lock",
    "go.sum",
    "gradle.lockfile",
    "mix.lock",
    "npm-shrinkwrap.json",
    "package-lock.json",
    "package.resolved",
    "packages.lock.json",
    "pdm.lock",
    "pipfile.lock",
    "pnpm-lock.yaml",
    "podfile.lock",
    "poetry.lock",
    "pubspec.lock",
    "uv.lock",
    "yarn.lock",
];
const GENERATED_DIRS: [&str; 3] = ["__generated__", "_generated", "generated"];
const MOCK_DIRS: [&str; 10] = [
    "__fixtures__",
    "__mocks__",
    "__snapshots__",
    "fakes",
    "fixture",
    "fixtures",
    "mock",
    "mocks",
    "stubs",
    "testdata",
];
const TEST_DIRS: [&str; 9] = [
    "__tests__",
    "__test__",
    "cypress",
    "e2e",
    "evals",
    "spec",
    "specs",
    "test",
    "tests",
];

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid pattern"))
}

/// `classifyChangedFile`: `code`, `tests`, `mocks`, `generated` or `docs`.
pub fn classify(path: &str) -> &'static str {
    static GENERATED: OnceLock<Regex> = OnceLock::new();
    static MOCK: OnceLock<Regex> = OnceLock::new();
    static MOCK_PREFIX: OnceLock<Regex> = OnceLock::new();
    static TEST: OnceLock<Regex> = OnceLock::new();
    static CLASS_TEST: OnceLock<Regex> = OnceLock::new();
    static DOCS: OnceLock<Regex> = OnceLock::new();
    static NOT_DOCS: OnceLock<Regex> = OnceLock::new();
    let mut segments: Vec<&str> = path.split('/').collect();
    let name = segments.pop().unwrap_or_default();
    let dirs: Vec<String> = segments.iter().map(|s| s.to_lowercase()).collect();
    let in_dir = |set: &[&str]| dirs.iter().any(|d| set.contains(&d.as_str()));
    if GENERATED_FILES.contains(&name.to_lowercase().as_str())
        || regex(&GENERATED, r"(?i)(^zz_generated\.|\.generated\.|\.gen\.|\.(g|freezed)\.dart$|\.pb\.(gw\.)?go$|\.(pb|grpc)\.swift$|\.pb(grpc|enum|json|server)?\.dart$|_pb2(_grpc)?\.pyi?$|_pb\.(js|ts|d\.ts)$|\.pb\.(cc|h)$|\.min\.(js|css)$|\.([cm]?js|jsx|d\.[cm]?ts|css)\.map$)").is_match(name)
        || in_dir(&GENERATED_DIRS)
    {
        return "generated";
    }
    if regex(
        &MOCK,
        r"(?i)(\.snap$|\.(mocks?|fixtures?|stubs?|fakes?)\.[^.]+$)",
    )
    .is_match(name)
        || regex(
            &MOCK_PREFIX,
            r"^([Mm]ocks?|[Ff]ixtures?|[Ss]tubs?|[Ff]akes?)([-_.A-Z]|$)",
        )
        .is_match(name)
        || in_dir(&MOCK_DIRS)
    {
        return "mocks";
    }
    if regex(&TEST, r"(?i)(\.(test|spec|e2e|eval|stories)\.[^.]+$|\.(test|spec)-d\.[cm]?[jt]sx?$|\.cy\.[cm]?[jt]sx?$|_(tests?|spec)\.[^.]+$|^test_.+\.py$|^tests\.py$|^conftest\.py$|^(vitest|jest)\.setup\.[^.]+$)").is_match(name)
        || regex(
            &CLASS_TEST,
            r"(Tests?|Spec)\.(java|kt|kts|scala|groovy|cs|php|swift|m)$",
        )
        .is_match(name)
        || in_dir(&TEST_DIRS)
    {
        return "tests";
    }
    if regex(&DOCS, r"(?i)\.(md|mdx|markdown|rst|adoc|txt)$").is_match(name)
        && !regex(
            &NOT_DOCS,
            r"(?i)^(requirements.*|constraints.*|CMakeLists|robots|llms)\.txt$",
        )
        .is_match(name)
    {
        return "docs";
    }
    "code"
}

/// `summarizeChangedFiles` over `(path, additions, deletions)`.
pub fn summarize(files: &[(String, u64, u64)]) -> Value {
    let kinds = ["code", "tests", "mocks", "generated", "docs"];
    let mut counts = [(0u64, 0u64); 5];
    for (path, additions, deletions) in files {
        let kind = classify(path);
        let index = kinds.iter().position(|k| *k == kind).unwrap_or(0);
        counts[index].0 += additions;
        counts[index].1 += deletions;
    }
    let mut out = serde_json::Map::new();
    for (kind, (additions, deletions)) in kinds.iter().zip(counts) {
        out.insert(
            (*kind).to_owned(),
            json!({"additions": additions, "deletions": deletions}),
        );
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::classify;

    #[test]
    fn classifies_like_t3() {
        assert_eq!(classify("pnpm-lock.yaml"), "generated");
        assert_eq!(classify("src/__generated__/a.ts"), "generated");
        assert_eq!(classify("a.min.js"), "generated");
        assert_eq!(classify("MockClock.ts"), "mocks");
        assert_eq!(classify("Mockup.ts"), "code");
        assert_eq!(classify("x/__snapshots__/a.snap"), "mocks");
        assert_eq!(classify("src/a.test.ts"), "tests");
        assert_eq!(classify("FooTest.java"), "tests");
        assert_eq!(classify("Latest.java"), "code");
        assert_eq!(classify("README.md"), "docs");
        assert_eq!(classify("requirements-dev.txt"), "code");
        assert_eq!(classify("README"), "code");
    }
}
