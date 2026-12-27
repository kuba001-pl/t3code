//! The order of release versions.

use std::cmp::Ordering;

/// `compareExactServiceVersions`: semver order.
pub fn compare_versions(left: &str, right: &str) -> Ordering {
    type Parsed = ([u128; 3], Vec<String>);
    let parse = |version: &str| -> Parsed {
        let version = version.split('+').next().unwrap_or(version);
        let (core, prerelease) = match version.split_once('-') {
            Some((core, prerelease)) => (core, prerelease.split('.').map(str::to_owned).collect()),
            None => (version, Vec::new()),
        };
        let mut numbers = core.split('.').map(|part| part.parse().unwrap_or(0));
        let core = std::array::from_fn(|_| numbers.next().unwrap_or(0));
        (core, prerelease)
    };
    let ((core, words), (other_core, other_words)) = (parse(left), parse(right));
    core.cmp(&other_core).then_with(|| {
        // A release comes after its prereleases.
        match (words.is_empty(), other_words.is_empty()) {
            (true, other) => {
                return if other {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                };
            }
            (false, true) => return Ordering::Less,
            _ => {}
        }
        for (word, other) in words.iter().zip(&other_words) {
            let order = match (word.parse::<u128>(), other.parse::<u128>()) {
                (Ok(word), Ok(other)) => word.cmp(&other),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                _ => word.cmp(other),
            };
            if order != Ordering::Equal {
                return order;
            }
        }
        words.len().cmp(&other_words.len())
    })
}
