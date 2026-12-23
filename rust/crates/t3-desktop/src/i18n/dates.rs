//! Months, weekdays, dates and lists in the app's languages, as the browser's ICU writes them
//! (`Intl.DateTimeFormat`, `Intl.ListFormat`; the table was made with Node's).

struct Words {
    language: &'static str,
    /// As they stand in a date, which some languages decline.
    months: [&'static str; 12],
    alone: [&'static str; 12],
    short_months: [&'static str; 12],
    /// Sunday first.
    days: [&'static str; 7],
    short_days: [&'static str; 7],
    long: &'static str,
    caption: &'static str,
    month_day: &'static str,
    medium: &'static str,
    /// Between a medium date and its time.
    before_time: &'static str,
    /// Between the first items, before the last one, and between two.
    list: [&'static str; 3],
}

fn words(language: &str) -> &'static Words {
    WORDS
        .iter()
        .find(|words| words.language == language)
        .unwrap_or(&WORDS[0])
}

fn here() -> &'static Words {
    words(super::language())
}

/// The table's language for a system locale such as `pl_PL.UTF-8`.
fn of_system(locale: &str) -> &'static Words {
    let tag = locale.split(['.', '@']).next().unwrap_or_default();
    let tag = tag.replace('_', "-");
    let language = tag.split('-').next().unwrap_or_default();
    words(if language == "pt" { "pt-BR" } else { language })
}

fn fill(pattern: &str, name: &str, (year, month, day): (i64, i64, i64)) -> String {
    pattern
        .replace("{y}", &year.to_string())
        .replace("{m}", name)
        .replace("{MM}", &format!("{month:02}"))
        .replace("{M}", &month.to_string())
        .replace("{dd}", &format!("{day:02}"))
        .replace("{d}", &day.to_string())
}

fn name(months: &[&'static str; 12], month: i64) -> &'static str {
    let at = usize::try_from(month - 1).unwrap_or_default();
    months.get(at).copied().unwrap_or_default()
}

/// "January 3, 2026".
pub fn long_date(date: (i64, i64, i64)) -> String {
    let words = here();
    fill(words.long, name(&words.months, date.1), date)
}

/// "January 2026", over a calendar.
pub fn month_caption(year: i64, month: i64) -> String {
    let words = here();
    fill(words.caption, name(&words.alone, month), (year, month, 1))
}

/// "Jan 3".
pub fn month_day(month: i64, day: i64) -> String {
    let words = here();
    fill(
        words.month_day,
        name(&words.short_months, month),
        (0, month, day),
    )
}

/// "Jan 3, 2026".
pub fn medium_date(date: (i64, i64, i64)) -> String {
    let words = here();
    fill(words.medium, name(&words.short_months, date.1), date)
}

/// A medium date and what stands between it and a time, as the system's locale writes them.
/// `None` for a locale outside the table.
pub fn system_medium_date(locale: &str, date: (i64, i64, i64)) -> Option<String> {
    let words = of_system(locale);
    if words.language == "en" {
        return None;
    }
    let shown = fill(words.medium, name(&words.short_months, date.1), date);
    Some(shown + words.before_time)
}

/// "Monday"; 0 is Sunday.
pub fn weekday(day: usize) -> &'static str {
    here().days[day % 7]
}

/// "Mon"; 0 is Sunday.
pub fn short_weekday(day: usize) -> &'static str {
    here().short_days[day % 7]
}

/// A weekday over a calendar's column: DayPicker's own "Su" in English, else the short name.
pub fn calendar_weekday(day: usize) -> &'static str {
    let name = short_weekday(day);
    if super::language() == "en" {
        &name[..2]
    } else {
        name
    }
}

/// "a, b, and c".
pub fn list<S: AsRef<str>>(items: &[S]) -> String {
    let [between, last, pair] = here().list;
    let mut out = String::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_str(match items.len() {
                2 => pair,
                count if index + 1 == count => last,
                _ => between,
            });
        }
        out.push_str(item.as_ref());
    }
    out
}

const WORDS: &[Words] = &[
    Words {
        language: "en",
        months: [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ],
        alone: [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ],
        short_months: [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ],
        days: [
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
        ],
        short_days: ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
        long: "{m} {d}, {y}",
        caption: "{m} {y}",
        month_day: "{m} {d}",
        medium: "{m} {d}, {y}",
        before_time: ", ",
        list: [", ", ", and ", " and "],
    },
    Words {
        language: "de",
        months: [
            "Januar",
            "Februar",
            "März",
            "April",
            "Mai",
            "Juni",
            "Juli",
            "August",
            "September",
            "Oktober",
            "November",
            "Dezember",
        ],
        alone: [
            "Januar",
            "Februar",
            "März",
            "April",
            "Mai",
            "Juni",
            "Juli",
            "August",
            "September",
            "Oktober",
            "November",
            "Dezember",
        ],
        short_months: [
            "Jan.", "Feb.", "März", "Apr.", "Mai", "Juni", "Juli", "Aug.", "Sept.", "Okt.", "Nov.",
            "Dez.",
        ],
        days: [
            "Sonntag",
            "Montag",
            "Dienstag",
            "Mittwoch",
            "Donnerstag",
            "Freitag",
            "Samstag",
        ],
        short_days: ["So", "Mo", "Di", "Mi", "Do", "Fr", "Sa"],
        long: "{d}. {m} {y}",
        caption: "{m} {y}",
        month_day: "{d}. {m}",
        medium: "{dd}.{MM}.{y}",
        before_time: ", ",
        list: [", ", " und ", " und "],
    },
    Words {
        language: "es",
        months: [
            "enero",
            "febrero",
            "marzo",
            "abril",
            "mayo",
            "junio",
            "julio",
            "agosto",
            "septiembre",
            "octubre",
            "noviembre",
            "diciembre",
        ],
        alone: [
            "enero",
            "febrero",
            "marzo",
            "abril",
            "mayo",
            "junio",
            "julio",
            "agosto",
            "septiembre",
            "octubre",
            "noviembre",
            "diciembre",
        ],
        short_months: [
            "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sept", "oct", "nov", "dic",
        ],
        days: [
            "domingo",
            "lunes",
            "martes",
            "miércoles",
            "jueves",
            "viernes",
            "sábado",
        ],
        short_days: ["dom", "lun", "mar", "mié", "jue", "vie", "sáb"],
        long: "{d} de {m} de {y}",
        caption: "{m} de {y}",
        month_day: "{d} {m}",
        medium: "{d} {m} {y}",
        before_time: ", ",
        list: [", ", " y ", " y "],
    },
    Words {
        language: "fr",
        months: [
            "janvier",
            "février",
            "mars",
            "avril",
            "mai",
            "juin",
            "juillet",
            "août",
            "septembre",
            "octobre",
            "novembre",
            "décembre",
        ],
        alone: [
            "janvier",
            "février",
            "mars",
            "avril",
            "mai",
            "juin",
            "juillet",
            "août",
            "septembre",
            "octobre",
            "novembre",
            "décembre",
        ],
        short_months: [
            "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.",
            "nov.", "déc.",
        ],
        days: [
            "dimanche", "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi",
        ],
        short_days: ["dim.", "lun.", "mar.", "mer.", "jeu.", "ven.", "sam."],
        long: "{d} {m} {y}",
        caption: "{m} {y}",
        month_day: "{d} {m}",
        medium: "{d} {m} {y}",
        before_time: ", ",
        list: [", ", " et ", " et "],
    },
    Words {
        language: "ja",
        months: [
            "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12",
        ],
        alone: [
            "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12",
        ],
        short_months: [
            "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12",
        ],
        days: [
            "日曜日",
            "月曜日",
            "火曜日",
            "水曜日",
            "木曜日",
            "金曜日",
            "土曜日",
        ],
        short_days: ["日", "月", "火", "水", "木", "金", "土"],
        long: "{y}年{m}月{d}日",
        caption: "{y}年{m}月",
        month_day: "{m}月{d}日",
        medium: "{y}/{MM}/{dd}",
        before_time: " ",
        list: ["、", "、", "、"],
    },
    Words {
        language: "ko",
        months: [
            "1월", "2월", "3월", "4월", "5월", "6월", "7월", "8월", "9월", "10월", "11월", "12월",
        ],
        alone: [
            "1월", "2월", "3월", "4월", "5월", "6월", "7월", "8월", "9월", "10월", "11월", "12월",
        ],
        short_months: [
            "1월", "2월", "3월", "4월", "5월", "6월", "7월", "8월", "9월", "10월", "11월", "12월",
        ],
        days: [
            "일요일",
            "월요일",
            "화요일",
            "수요일",
            "목요일",
            "금요일",
            "토요일",
        ],
        short_days: ["일", "월", "화", "수", "목", "금", "토"],
        long: "{y}년 {m} {d}일",
        caption: "{y}년 {m}",
        month_day: "{m} {d}일",
        medium: "{y}. {M}. {d}.",
        before_time: " ",
        list: [", ", " 및 ", " 및 "],
    },
    Words {
        language: "pl",
        months: [
            "stycznia",
            "lutego",
            "marca",
            "kwietnia",
            "maja",
            "czerwca",
            "lipca",
            "sierpnia",
            "września",
            "października",
            "listopada",
            "grudnia",
        ],
        alone: [
            "styczeń",
            "luty",
            "marzec",
            "kwiecień",
            "maj",
            "czerwiec",
            "lipiec",
            "sierpień",
            "wrzesień",
            "październik",
            "listopad",
            "grudzień",
        ],
        short_months: [
            "sty", "lut", "mar", "kwi", "maj", "cze", "lip", "sie", "wrz", "paź", "lis", "gru",
        ],
        days: [
            "niedziela",
            "poniedziałek",
            "wtorek",
            "środa",
            "czwartek",
            "piątek",
            "sobota",
        ],
        short_days: ["niedz.", "pon.", "wt.", "śr.", "czw.", "pt.", "sob."],
        long: "{d} {m} {y}",
        caption: "{m} {y}",
        month_day: "{d} {m}",
        medium: "{d} {m} {y}",
        before_time: ", ",
        list: [", ", " i ", " i "],
    },
    Words {
        language: "pt-BR",
        months: [
            "janeiro",
            "fevereiro",
            "março",
            "abril",
            "maio",
            "junho",
            "julho",
            "agosto",
            "setembro",
            "outubro",
            "novembro",
            "dezembro",
        ],
        alone: [
            "janeiro",
            "fevereiro",
            "março",
            "abril",
            "maio",
            "junho",
            "julho",
            "agosto",
            "setembro",
            "outubro",
            "novembro",
            "dezembro",
        ],
        short_months: [
            "jan.", "fev.", "mar.", "abr.", "mai.", "jun.", "jul.", "ago.", "set.", "out.", "nov.",
            "dez.",
        ],
        days: [
            "domingo",
            "segunda-feira",
            "terça-feira",
            "quarta-feira",
            "quinta-feira",
            "sexta-feira",
            "sábado",
        ],
        short_days: ["dom.", "seg.", "ter.", "qua.", "qui.", "sex.", "sáb."],
        long: "{d} de {m} de {y}",
        caption: "{m} de {y}",
        month_day: "{d} de {m}",
        medium: "{d} de {m} de {y}",
        before_time: ", ",
        list: [", ", " e ", " e "],
    },
    Words {
        language: "ru",
        months: [
            "января",
            "февраля",
            "марта",
            "апреля",
            "мая",
            "июня",
            "июля",
            "августа",
            "сентября",
            "октября",
            "ноября",
            "декабря",
        ],
        alone: [
            "январь",
            "февраль",
            "март",
            "апрель",
            "май",
            "июнь",
            "июль",
            "август",
            "сентябрь",
            "октябрь",
            "ноябрь",
            "декабрь",
        ],
        short_months: [
            "янв.",
            "февр.",
            "мар.",
            "апр.",
            "мая",
            "июн.",
            "июл.",
            "авг.",
            "сент.",
            "окт.",
            "нояб.",
            "дек.",
        ],
        days: [
            "воскресенье",
            "понедельник",
            "вторник",
            "среда",
            "четверг",
            "пятница",
            "суббота",
        ],
        short_days: ["вс", "пн", "вт", "ср", "чт", "пт", "сб"],
        long: "{d} {m} {y} г.",
        caption: "{m} {y} г.",
        month_day: "{d} {m}",
        medium: "{d} {m} {y} г.",
        before_time: ", ",
        list: [", ", " и ", " и "],
    },
    Words {
        language: "sv",
        months: [
            "januari",
            "februari",
            "mars",
            "april",
            "maj",
            "juni",
            "juli",
            "augusti",
            "september",
            "oktober",
            "november",
            "december",
        ],
        alone: [
            "januari",
            "februari",
            "mars",
            "april",
            "maj",
            "juni",
            "juli",
            "augusti",
            "september",
            "oktober",
            "november",
            "december",
        ],
        short_months: [
            "jan.", "feb.", "mars", "apr.", "maj", "juni", "juli", "aug.", "sep.", "okt.", "nov.",
            "dec.",
        ],
        days: [
            "söndag", "måndag", "tisdag", "onsdag", "torsdag", "fredag", "lördag",
        ],
        short_days: ["sön", "mån", "tis", "ons", "tors", "fre", "lör"],
        long: "{d} {m} {y}",
        caption: "{m} {y}",
        month_day: "{d} {m}",
        medium: "{d} {m} {y}",
        before_time: " ",
        list: [", ", " och ", " och "],
    },
    Words {
        language: "zh",
        months: [
            "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12",
        ],
        alone: [
            "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12",
        ],
        short_months: [
            "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12",
        ],
        days: [
            "星期日",
            "星期一",
            "星期二",
            "星期三",
            "星期四",
            "星期五",
            "星期六",
        ],
        short_days: ["周日", "周一", "周二", "周三", "周四", "周五", "周六"],
        long: "{y}年{m}月{d}日",
        caption: "{y}年{m}月",
        month_day: "{m}月{d}日",
        medium: "{y}年{M}月{d}日",
        before_time: " ",
        list: ["、", "和", "和"],
    },
];
