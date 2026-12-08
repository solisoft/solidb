//! Words of dates in the languages `DATE_FORMAT` and `HUMAN_TIME` write:
//! English (chrono's own), French, German, Spanish, Italian, Dutch and
//! Portuguese, from the CLDR's wide and abbreviated forms.

use crate::error::{DbError, DbResult};
use serde_json::Value;

/// The languages known, as their two-letter codes.
pub const LANGUAGES: &[&str] = &["en", "fr", "de", "es", "it", "nl", "pt"];

/// The language of a locale argument: `"fr"`, `"fr-FR"`, `"fr_CA"` give
/// `"fr"`; null gives English.
pub fn language(name: &str, v: Option<&Value>) -> DbResult<&'static str> {
    let tag = match v {
        None | Some(Value::Null) => return Ok("en"),
        Some(Value::String(s)) => s,
        Some(_) => {
            return Err(DbError::ExecutionError(format!(
                "{name}: the locale is a language code as text, such as \"fr\""
            )))
        }
    };
    let lang = tag
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    LANGUAGES
        .iter()
        .find(|l| **l == lang)
        .copied()
        .ok_or_else(|| {
            DbError::ExecutionError(format!(
                "{name}: unknown locale '{tag}' (known: {})",
                LANGUAGES.join(", ")
            ))
        })
}

struct Words {
    months: [&'static str; 12],
    months_short: [&'static str; 12],
    /// Monday first.
    days: [&'static str; 7],
    days_short: [&'static str; 7],
}

fn words(lang: &str) -> Option<&'static Words> {
    Some(match lang {
        "fr" => &Words {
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
            months_short: [
                "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.",
                "nov.", "déc.",
            ],
            days: [
                "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi", "dimanche",
            ],
            days_short: ["lun.", "mar.", "mer.", "jeu.", "ven.", "sam.", "dim."],
        },
        "de" => &Words {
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
            months_short: [
                "Jan.", "Feb.", "März", "Apr.", "Mai", "Juni", "Juli", "Aug.", "Sept.", "Okt.",
                "Nov.", "Dez.",
            ],
            days: [
                "Montag",
                "Dienstag",
                "Mittwoch",
                "Donnerstag",
                "Freitag",
                "Samstag",
                "Sonntag",
            ],
            days_short: ["Mo.", "Di.", "Mi.", "Do.", "Fr.", "Sa.", "So."],
        },
        "es" => &Words {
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
            months_short: [
                "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sept", "oct", "nov", "dic",
            ],
            days: [
                "lunes",
                "martes",
                "miércoles",
                "jueves",
                "viernes",
                "sábado",
                "domingo",
            ],
            days_short: ["lun", "mar", "mié", "jue", "vie", "sáb", "dom"],
        },
        "it" => &Words {
            months: [
                "gennaio",
                "febbraio",
                "marzo",
                "aprile",
                "maggio",
                "giugno",
                "luglio",
                "agosto",
                "settembre",
                "ottobre",
                "novembre",
                "dicembre",
            ],
            months_short: [
                "gen", "feb", "mar", "apr", "mag", "giu", "lug", "ago", "set", "ott", "nov", "dic",
            ],
            days: [
                "lunedì",
                "martedì",
                "mercoledì",
                "giovedì",
                "venerdì",
                "sabato",
                "domenica",
            ],
            days_short: ["lun", "mar", "mer", "gio", "ven", "sab", "dom"],
        },
        "nl" => &Words {
            months: [
                "januari",
                "februari",
                "maart",
                "april",
                "mei",
                "juni",
                "juli",
                "augustus",
                "september",
                "oktober",
                "november",
                "december",
            ],
            months_short: [
                "jan", "feb", "mrt", "apr", "mei", "jun", "jul", "aug", "sep", "okt", "nov", "dec",
            ],
            days: [
                "maandag",
                "dinsdag",
                "woensdag",
                "donderdag",
                "vrijdag",
                "zaterdag",
                "zondag",
            ],
            days_short: ["ma", "di", "wo", "do", "vr", "za", "zo"],
        },
        "pt" => &Words {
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
            months_short: [
                "jan.", "fev.", "mar.", "abr.", "mai.", "jun.", "jul.", "ago.", "set.", "out.",
                "nov.", "dez.",
            ],
            days: [
                "segunda-feira",
                "terça-feira",
                "quarta-feira",
                "quinta-feira",
                "sexta-feira",
                "sábado",
                "domingo",
            ],
            days_short: ["seg.", "ter.", "qua.", "qui.", "sex.", "sáb.", "dom."],
        },
        _ => return None,
    })
}

/// A `strftime` pattern with its name specifiers (`%A`, `%a`, `%B`, `%b`,
/// `%h`) replaced by the words of `lang` for `month` (1-12) and `weekday`
/// (0 for Monday), so that chrono writes the rest. A `%` in a word would be
/// read as a specifier: none of the words holds one. English is returned
/// as it is.
pub fn localize_pattern(pattern: &str, lang: &str, month: u32, weekday: usize) -> String {
    let Some(w) = words(lang) else {
        return pattern.to_string();
    };
    // `%c` and `%v` hold names: spelt out so that the names are translated.
    let expanded;
    let pattern = if pattern.contains("%c") || pattern.contains("%v") {
        expanded = expand_composites(pattern);
        expanded.as_str()
    } else {
        pattern
    };
    let m = (month.clamp(1, 12) - 1) as usize;
    let d = weekday.min(6);
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        // A padding flag may sit between `%` and the letter.
        let mut spec = String::from('%');
        while let Some(&f) = chars.peek() {
            if matches!(f, '-' | '_' | '0' | '^' | '#') {
                spec.push(f);
                chars.next();
            } else {
                break;
            }
        }
        // A flag on a name is left for chrono, which refuses it in English
        // too: the same pattern fails the same way in every language.
        let plain = spec.len() == 1;
        match chars.next() {
            Some('A') if plain => out.push_str(w.days[d]),
            Some('a') if plain => out.push_str(w.days_short[d]),
            Some('B') if plain => out.push_str(w.months[m]),
            Some('b' | 'h') if plain => out.push_str(w.months_short[m]),
            Some(other) => {
                out.push_str(&spec);
                out.push(other);
            }
            None => out.push_str(&spec),
        }
    }
    out
}

/// `%c` and `%v` written out (`%a %b %e %H:%M:%S %Y`, `%e-%b-%Y`), `%%`
/// kept as it is.
fn expand_composites(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 24);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('c') => out.push_str("%a %b %e %H:%M:%S %Y"),
            Some('v') => out.push_str("%e-%b-%Y"),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

/// "5 minutes ago" or "in 5 minutes" in `lang`; `unit` is one of minute,
/// hour, day, month, year. `None` for English, which the caller writes.
pub fn relative(lang: &str, n: i64, unit: &str, future: bool) -> Option<String> {
    let one = n == 1;
    let (single, many) = match (lang, unit) {
        ("fr", "minute") => ("minute", "minutes"),
        ("fr", "hour") => ("heure", "heures"),
        ("fr", "day") => ("jour", "jours"),
        ("fr", "month") => ("mois", "mois"),
        ("fr", "year") => ("an", "ans"),
        // German takes the dative after "vor" and "in".
        ("de", "minute") => ("Minute", "Minuten"),
        ("de", "hour") => ("Stunde", "Stunden"),
        ("de", "day") => ("Tag", "Tagen"),
        ("de", "month") => ("Monat", "Monaten"),
        ("de", "year") => ("Jahr", "Jahren"),
        ("es", "minute") => ("minuto", "minutos"),
        ("es", "hour") => ("hora", "horas"),
        ("es", "day") => ("día", "días"),
        ("es", "month") => ("mes", "meses"),
        ("es", "year") => ("año", "años"),
        ("it", "minute") => ("minuto", "minuti"),
        ("it", "hour") => ("ora", "ore"),
        ("it", "day") => ("giorno", "giorni"),
        ("it", "month") => ("mese", "mesi"),
        ("it", "year") => ("anno", "anni"),
        ("nl", "minute") => ("minuut", "minuten"),
        ("nl", "hour") => ("uur", "uur"),
        ("nl", "day") => ("dag", "dagen"),
        ("nl", "month") => ("maand", "maanden"),
        ("nl", "year") => ("jaar", "jaar"),
        ("pt", "minute") => ("minuto", "minutos"),
        ("pt", "hour") => ("hora", "horas"),
        ("pt", "day") => ("dia", "dias"),
        ("pt", "month") => ("mês", "meses"),
        ("pt", "year") => ("ano", "anos"),
        _ => return None,
    };
    let amount = format!("{n} {}", if one { single } else { many });
    Some(match (lang, future) {
        ("fr", false) => format!("il y a {amount}"),
        ("fr", true) => format!("dans {amount}"),
        ("de", false) => format!("vor {amount}"),
        ("de", true) => format!("in {amount}"),
        ("es", false) => format!("hace {amount}"),
        ("es", true) => format!("dentro de {amount}"),
        ("it", false) => format!("{amount} fa"),
        ("it", true) => format!("tra {amount}"),
        ("nl", false) => format!("{amount} geleden"),
        ("nl", true) => format!("over {amount}"),
        ("pt", false) => format!("há {amount}"),
        ("pt", true) => format!("em {amount}"),
        _ => return None,
    })
}

/// "just now" in `lang`; `None` for English.
pub fn just_now(lang: &str) -> Option<&'static str> {
    Some(match lang {
        "fr" => "à l'instant",
        "de" => "gerade eben",
        "es" => "ahora mismo",
        "it" => "proprio ora",
        "nl" => "zojuist",
        "pt" => "agora mesmo",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn languages() {
        assert_eq!(language("X", None).unwrap(), "en");
        assert_eq!(language("X", Some(&json!("fr-FR"))).unwrap(), "fr");
        assert_eq!(language("X", Some(&json!("PT_br"))).unwrap(), "pt");
        assert!(language("X", Some(&json!("xx"))).is_err());
        assert!(language("X", Some(&json!(3))).is_err());
    }

    #[test]
    fn patterns() {
        // Friday 6 December.
        assert_eq!(
            localize_pattern("%A %-d %B %Y, %a %b %%B", "fr", 12, 4),
            "vendredi %-d décembre %Y, ven. déc. %%B"
        );
        assert_eq!(localize_pattern("%A", "de", 3, 0), "Montag");
        assert_eq!(localize_pattern("%A %B", "en", 3, 0), "%A %B");
        assert_eq!(localize_pattern("100%", "fr", 1, 0), "100%");
        // A flag on a name stays for chrono to refuse, as in English.
        assert_eq!(localize_pattern("%^B %-d", "fr", 12, 4), "%^B %-d");
        assert_eq!(
            localize_pattern("%c|%v|%%c", "fr", 12, 4),
            "ven. déc. %e %H:%M:%S %Y|%e-déc.-%Y|%%c"
        );
    }

    #[test]
    fn phrases() {
        assert_eq!(
            relative("fr", 5, "minute", false).unwrap(),
            "il y a 5 minutes"
        );
        assert_eq!(relative("fr", 1, "year", true).unwrap(), "dans 1 an");
        assert_eq!(relative("de", 2, "day", false).unwrap(), "vor 2 Tagen");
        assert_eq!(relative("it", 3, "hour", false).unwrap(), "3 ore fa");
        assert_eq!(relative("nl", 3, "hour", true).unwrap(), "over 3 uur");
        assert_eq!(relative("en", 3, "hour", true), None);
        assert_eq!(just_now("es"), Some("ahora mismo"));
    }

    fn date(name: &str, args: &[Value]) -> Value {
        crate::sdbql::executor::builtins::datetime::evaluate(name, args)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn date_format_in_a_language() {
        let at = json!("2024-12-06T23:30:00Z");
        assert_eq!(
            date("DATE_FORMAT", &[at.clone(), json!("%A %-d %B %Y")]),
            json!("Friday 6 December 2024")
        );
        assert_eq!(
            date(
                "DATE_FORMAT",
                &[at.clone(), json!("%A %-d %B %Y"), Value::Null, json!("fr")]
            ),
            json!("vendredi 6 décembre 2024")
        );
        // The names follow the time zone: in Paris it is already Saturday.
        assert_eq!(
            date(
                "DATE_FORMAT",
                &[
                    at.clone(),
                    json!("%a %-d %b, %H:%M"),
                    json!("Europe/Paris"),
                    json!("de-DE")
                ]
            ),
            json!("Sa. 7 Dez., 00:30")
        );
        assert_eq!(
            date(
                "DATE_FORMAT",
                &[at.clone(), json!("%d/%m/%Y"), Value::Null, json!("es")]
            ),
            json!("06/12/2024")
        );
        assert!(crate::sdbql::executor::builtins::datetime::evaluate(
            "DATE_FORMAT",
            &[at, json!("%B"), Value::Null, json!("klingon")]
        )
        .is_err());
    }

    #[test]
    fn human_time_in_a_language() {
        let now = json!("2024-12-06T12:00:00Z");
        let cases = [
            ("2024-12-06T11:55:00Z", "fr", "il y a 5 minutes"),
            ("2024-12-06T11:59:30Z", "fr", "à l'instant"),
            ("2024-12-09T12:00:00Z", "fr", "dans 3 jours"),
            ("2024-12-04T12:00:00Z", "de", "vor 2 Tagen"),
            ("2024-12-06T09:00:00Z", "it", "3 ore fa"),
            ("2024-12-06T11:00:00Z", "en", "1 hour ago"),
        ];
        for (at, lang, want) in cases {
            assert_eq!(
                date("HUMAN_TIME", &[json!(at), now.clone(), json!(lang)]),
                json!(want),
                "{at} {lang}"
            );
        }
    }

    #[test]
    fn number_format_with_a_currency() {
        let fmt = |args: &[Value]| {
            crate::sdbql::executor::builtins::string::evaluate("NUMBER_FORMAT", args)
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            fmt(&[json!(1234.5), json!(2), json!("fr"), json!("EUR")]),
            json!("1\u{202f}234,50\u{a0}€")
        );
        assert_eq!(
            fmt(&[json!(1234.5), json!(2), json!("en"), json!("EUR")]),
            json!("€1,234.50")
        );
        assert_eq!(
            fmt(&[json!(-5), json!(2), Value::Null, json!("USD")]),
            json!("-$5.00")
        );
        assert_eq!(
            fmt(&[json!(1234.5), json!(2), json!("de-CH"), json!("CHF")]),
            json!("CHF\u{a0}1\u{2019}234.50")
        );
        assert_eq!(
            fmt(&[json!(1234.5), json!(2), json!("nl"), json!("EUR")]),
            json!("€\u{a0}1.234,50")
        );
        assert_eq!(
            fmt(&[json!(99), json!(0), json!("de"), json!("SEK")]),
            json!("99\u{a0}SEK")
        );
        assert!(crate::sdbql::executor::builtins::string::evaluate(
            "NUMBER_FORMAT",
            &[json!(1), json!(2), json!("fr"), json!(978)]
        )
        .is_err());
        assert_eq!(
            fmt(&[json!(1234.5), json!(2), json!("pt-BR"), json!("BRL")]),
            json!("R$\u{a0}1.234,50")
        );
        assert!(crate::sdbql::executor::builtins::string::evaluate(
            "NUMBER_FORMAT",
            &[json!(1), json!(2), json!("en"), json!("  ")]
        )
        .is_err());
    }
}
