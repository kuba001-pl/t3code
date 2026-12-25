//! The names of languages in the app's language, as the browser's ICU has them
//! (`Intl.DisplayNames`; the table was made with Node's). A row lists them in that language's
//! own order (`localeCompare`).

const NAMES: &str = include_str!("languages.tsv");

fn row() -> impl Iterator<Item = (&'static str, &'static str)> {
    let here = super::language();
    let rows = || NAMES.lines().filter_map(|row| row.split_once('\t'));
    let own = rows().find(|(language, _)| *language == here);
    let row = own.or_else(|| rows().next()).map_or("", |(_, names)| names);
    row.split('\t').filter_map(|name| name.split_once('='))
}

/// `languageLabel`: the code itself where nobody named it.
pub fn language_name(code: &str) -> &str {
    let named = row().find(|(known, _)| *known == code);
    named.map_or(code, |(_, name)| name)
}

/// Sorts codes by their names (`compareLanguageLabels`).
pub fn sort_languages(codes: &mut [String]) {
    let order: Vec<&str> = row().map(|(code, _)| code).collect();
    codes.sort_by_key(|code| order.iter().position(|known| known == code));
}
