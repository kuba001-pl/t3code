//! CLDR's plural categories for the app's languages (`Intl.PluralRules`).

/// The category of a number as it is written; a text that is no number counts as "other".
pub fn form(language: &str, value: &str, ordinal: bool) -> &'static str {
    let digits: String = value
        .chars()
        .filter(|letter| letter.is_ascii_digit() || *letter == '.')
        .collect();
    let Ok(whole) = digits.parse::<u64>() else {
        return match digits.parse::<f64>() {
            // French and Portuguese count everything below two as one.
            Ok(part) if part < 2. && matches!(language, "fr" | "pt-BR") && !ordinal => "one",
            Ok(_) if matches!(language, "pl" | "ru") => "other",
            _ => "other",
        };
    };
    if ordinal {
        return self::ordinal(language, whole);
    }
    let (ones, tens) = (whole % 10, whole % 100);
    let millions = whole != 0 && whole.is_multiple_of(1_000_000);
    match language {
        "ja" | "ko" | "zh" => "other",
        "fr" | "pt-BR" if whole < 2 => "one",
        "es" if whole == 1 => "one",
        "es" | "fr" | "pt-BR" if millions => "many",
        "es" | "fr" | "pt-BR" => "other",
        "pl" if whole == 1 => "one",
        "ru" if ones == 1 && tens != 11 => "one",
        "pl" | "ru" if (2..=4).contains(&ones) && !(12..=14).contains(&tens) => "few",
        "pl" | "ru" => "many",
        _ if whole == 1 => "one",
        _ => "other",
    }
}

fn ordinal(language: &str, whole: u64) -> &'static str {
    let (ones, tens) = (whole % 10, whole % 100);
    match (language, ones) {
        ("en", 1) if tens != 11 => "one",
        ("en", 2) if tens != 12 => "two",
        ("en", 3) if tens != 13 => "few",
        ("sv", 1 | 2) if !(11..=12).contains(&tens) => "one",
        ("fr", 1) if whole == 1 => "one",
        _ => "other",
    }
}
