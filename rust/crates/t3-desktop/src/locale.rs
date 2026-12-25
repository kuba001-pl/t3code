//! Numbers and numeric dates as a browser writes them (`toLocaleString`, `toLocaleDateString`). The table holds CLDR's patterns, as ICU gives them.

use std::sync::OnceLock;

type Date = (Option<i64>, i64, i64);

#[derive(Clone, Copy)]
struct Locale {
    date: &'static str,
    /// A day without its year.
    day: &'static str,
    group: char,
    decimal: char,
    /// Four digits stand together.
    late: bool,
    /// Digits in the groups after the last one.
    size: usize,
}

type Row = (
    &'static str,
    &'static str,
    &'static str,
    char,
    char,
    bool,
    usize,
);

#[rustfmt::skip]
const LOCALES: &[Row] = &[
    ("en", "M/d/y", "M/d", ',', '.', false, 3),
    ("en-GB", "dd/MM/y", "dd/MM", ',', '.', false, 3),
    ("en-AU", "dd/MM/y", "d/M", ',', '.', false, 3),
    ("en-CA", "y-MM-dd", "MM-dd", ',', '.', false, 3),
    ("en-IN", "d/M/y", "dd/MM", ',', '.', false, 2),
    ("en-IE", "d/M/y", "d/M", ',', '.', false, 3),
    ("en-NZ", "d/MM/y", "d/M", ',', '.', false, 3),
    ("en-ZA", "y/MM/dd", "MM/dd", '\u{a0}', ',', false, 3),
    ("en-SG", "dd/MM/y", "dd/MM", ',', '.', false, 3),
    ("en-HK", "d/M/y", "dd/MM", ',', '.', false, 3),
    ("pl", "d.MM.y", "d.MM", '\u{a0}', ',', true, 3),
    ("de", "d.M.y", "d.M.", '.', ',', false, 3),
    ("de-AT", "d.M.y", "d.M.", '\u{a0}', ',', false, 3),
    ("de-CH", "d.M.y", "d.M.", '\'', '.', false, 3),
    ("fr", "dd/MM/y", "dd/MM", '\u{202f}', ',', false, 3),
    ("fr-CA", "y-MM-dd", "MM-dd", '\u{a0}', ',', false, 3),
    ("fr-CH", "dd.MM.y", "dd.MM.", '\'', ',', false, 3),
    ("fr-BE", "dd/MM/y", "dd/MM", '\u{202f}', ',', false, 3),
    ("es", "d/M/y", "d/M", '.', ',', true, 3),
    ("es-MX", "d/M/y", "d/M", ',', '.', false, 3),
    ("es-US", "d/M/y", "d/M", ',', '.', false, 3),
    ("es-AR", "d/M/y", "d/M", '.', ',', false, 3),
    ("it", "dd/MM/y", "dd/MM", '.', ',', true, 3),
    ("it-CH", "dd/MM/y", "dd/MM", '\'', '.', true, 3),
    ("pt", "dd/MM/y", "dd/MM", '.', ',', false, 3),
    ("pt-PT", "dd/MM/y", "dd/MM", '\u{a0}', ',', true, 3),
    ("nl", "d-M-y", "d-M", '.', ',', false, 3),
    ("nl-BE", "d/M/y", "d/M", '.', ',', false, 3),
    ("sv", "y-MM-dd", "d/M", '\u{a0}', ',', false, 3),
    ("nb", "d.M.y", "d.M.", '\u{a0}', ',', false, 3),
    ("no", "d.M.y", "d.M.", '\u{a0}', ',', false, 3),
    ("nn", "d.M.y", "d.M.", '\u{a0}', ',', false, 3),
    ("da", "d.M.y", "d.M", '.', ',', false, 3),
    ("fi", "d.M.y", "d.M.", '\u{a0}', ',', false, 3),
    ("cs", "d. M. y", "d. M.", '\u{a0}', ',', false, 3),
    ("sk", "d. M. y", "d. M.", '\u{a0}', ',', false, 3),
    ("hu", "y. MM. dd.", "M. d.", '\u{a0}', ',', true, 3),
    ("ro", "dd.MM.y", "dd.MM", '.', ',', false, 3),
    ("bg", "d.MM.y г.", "d.MM", '\u{a0}', ',', true, 3),
    ("hr", "dd. MM. y.", "dd. MM.", '.', ',', false, 3),
    ("sr", "d. M. y.", "d. M.", '.', ',', false, 3),
    ("sl", "d. M. y", "d. M.", '.', ',', true, 3),
    ("uk", "dd.MM.y", "dd.MM", '\u{a0}', ',', false, 3),
    ("ru", "dd.MM.y", "dd.MM", '\u{a0}', ',', false, 3),
    ("tr", "dd.MM.y", "d/M", '.', ',', false, 3),
    ("el", "d/M/y", "d/M", '.', ',', false, 3),
    ("he", "d.M.y", "d.M", ',', '.', false, 3),
    ("ja", "y/M/d", "M/d", ',', '.', false, 3),
    ("ko", "y. M. d.", "M. d.", ',', '.', false, 3),
    ("zh", "y/M/d", "M/d", ',', '.', false, 3),
    ("zh-TW", "y/M/d", "M/d", ',', '.', false, 3),
    ("zh-HK", "d/M/y", "d/M", ',', '.', false, 3),
    ("vi", "d/M/y", "d/M", '.', ',', false, 3),
    ("id", "d/M/y", "d/M", '.', ',', false, 3),
    ("lt", "y-MM-dd", "MM-d", '\u{a0}', ',', false, 3),
    ("lv", "d.MM.y.", "dd.MM.", '\u{a0}', ',', true, 3),
    ("et", "d.M.y", "d.M", '\u{a0}', ',', true, 3),
    ("ca", "d/M/y", "d/M", '.', ',', false, 3),
    ("hi", "d/M/y", "d/M", ',', '.', false, 2),
];

/// The system's locale for times, like `pl_PL.UTF-8`.
pub fn system() -> String {
    ["LC_ALL", "LC_TIME", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

/// The locale of times and the dates beside them.
fn times() -> &'static Locale {
    static TIMES: OnceLock<Locale> = OnceLock::new();
    // Tests read the same everywhere.
    let name = || if cfg!(test) { String::new() } else { system() };
    TIMES.get_or_init(|| of(&name()))
}

/// The locale of the app's own words (`resolveWebLocaleSelection`): the language on screen, and
/// English as its region writes it where the system is an English one.
fn words() -> Locale {
    static ENGLISH: OnceLock<Locale> = OnceLock::new();
    match crate::i18n::language() {
        "en" => *ENGLISH.get_or_init(|| of(&english(system()))),
        language => of(language),
    }
}

fn english(system: String) -> String {
    let is_english = system.split(['_', '-', '.']).next() == Some("en");
    if is_english && !cfg!(test) {
        system
    } else {
        String::new()
    }
}

/// A locale by its own row, else by its language's; English in the United States for any other.
fn of(locale: &str) -> Locale {
    let tag = locale.split(['.', '@']).next().unwrap_or_default();
    let tag = tag.replace('_', "-");
    let language = tag.split('-').next().unwrap_or_default();
    let row = |wanted: &str| LOCALES.iter().find(|(name, ..)| *name == wanted);
    let row = row(&tag).or_else(|| row(language)).unwrap_or(&LOCALES[0]);
    let (_, date, day, group, decimal, late, size) = *row;
    Locale {
        date,
        day,
        group,
        decimal,
        late,
        size,
    }
}

impl Locale {
    fn date(&self, (year, month, day): Date) -> String {
        let pattern = if year.is_some() { self.date } else { self.day };
        let mut out = String::new();
        let mut letters = pattern.chars().peekable();
        while let Some(letter) = letters.next() {
            let two = matches!(letter, 'd' | 'M') && letters.next_if_eq(&letter).is_some();
            let number = match letter {
                'y' => year.unwrap_or_default(),
                'M' => month,
                'd' => day,
                other => {
                    out.push(other);
                    continue;
                }
            };
            out.push_str(&match two {
                true => format!("{number:02}"),
                false => number.to_string(),
            });
        }
        out
    }

    fn number(&self, digits: &str) -> String {
        if digits.len() <= if self.late { 4 } else { 3 } {
            return digits.to_owned();
        }
        let mut out = String::new();
        for (index, digit) in digits.chars().enumerate() {
            let after = digits.len() - index;
            let starts_group = after >= 3 && (after - 3).is_multiple_of(self.size);
            if index > 0 && starts_group {
                out.push(self.group);
            }
            out.push(digit);
        }
        out
    }
}

/// The date beside a time: "1/3/2026", or "1/3" without a year.
pub fn date(year: Option<i64>, month: i64, day: i64) -> String {
    times().date((year, month, day))
}

/// A date among the app's words: "1/3/2026".
pub fn word_date(year: i64, month: i64, day: i64) -> String {
    words().date((Some(year), month, day))
}

/// A whole number with its groups: "1,234".
pub fn number(value: impl ToString) -> String {
    words().number(&value.to_string())
}

/// A number with one digit after the point, without groups.
pub fn tenths(value: f64) -> String {
    format!("{value:.1}").replace('.', &words().decimal.to_string())
}

/// A number with two digits after the point at most.
pub fn hundredths(value: f64) -> String {
    let rounded = (value * 100.).round() / 100.;
    rounded
        .to_string()
        .replace('.', &words().decimal.to_string())
}

#[cfg(test)]
mod tests {
    use super::of;

    #[test]
    fn dates_and_numbers_follow_the_locale() {
        let shown = |locale: &str| {
            let locale = of(locale);
            let numbers = ["1234", "1234567"].map(|digits| locale.number(digits));
            let days = [Some(2026), None].map(|year| locale.date((year, 1, 3)));
            [days.join(" "), numbers.join(" ")]
        };
        assert_eq!(shown("C"), ["1/3/2026 1/3", "1,234 1,234,567"]);
        assert_eq!(
            shown("pl_PL.UTF-8"),
            ["3.01.2026 3.01", "1234 1\u{a0}234\u{a0}567"]
        );
        assert_eq!(shown("de_DE@euro"), ["3.1.2026 3.1.", "1.234 1.234.567"]);
        assert_eq!(shown("en_IN"), ["3/1/2026 03/01", "1,234 12,34,567"]);
    }
}
