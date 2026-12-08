//! Identifier checks: `IS_VAT` (EU VAT numbers), `IS_BIC` (bank identifier
//! codes), `IS_NIR` (French social security numbers), `IS_ISBN` (book
//! numbers), `IS_EAN` (barcodes: EAN-8, UPC-A, EAN-13, GTIN-14) and
//! `IS_POSTCODE` (the form of a postal code, country by country).
//!
//! As `IS_IBAN` and `IS_SIREN` do: they answer true or false, never null
//! and never an error for a value that is not an identifier; letters may be
//! in either case, and spaces are ignored (by `IS_POSTCODE`, a run of them
//! counts as the one space some formats have).
//!
//! They say whether the identifier is well formed and its check digits
//! right — not whether it was ever issued. Only the registry (VIES for a
//! VAT number) knows that.

use crate::error::{DbError, DbResult};
use serde_json::Value;

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    let ok = match name {
        "IS_VAT" => {
            if args.is_empty() || args.len() > 2 {
                return Err(DbError::ExecutionError(
                    "IS_VAT requires 1-2 arguments: value, [country]".to_string(),
                ));
            }
            let country = match args.get(1) {
                None | Some(Value::Null) => None,
                Some(Value::String(country)) => Some(country.as_str()),
                Some(_) => {
                    return Err(DbError::ExecutionError(
                        "IS_VAT: the country is a two-letter code, like \"FR\"".to_string(),
                    ))
                }
            };
            args[0].as_str().is_some_and(|text| is_vat(text, country))
        }
        "IS_POSTCODE" => {
            if args.len() != 2 {
                return Err(DbError::ExecutionError(
                    "IS_POSTCODE requires 2 arguments: value, country".to_string(),
                ));
            }
            let country = match &args[1] {
                Value::String(c) => c.trim().to_ascii_uppercase(),
                Value::Null => return Ok(Some(Value::Bool(false))),
                _ => {
                    return Err(DbError::ExecutionError(
                        "IS_POSTCODE: the country is a two-letter code, like \"FR\"".to_string(),
                    ))
                }
            };
            let Some(pattern) = POSTCODES.get(country.as_str()) else {
                let mut known: Vec<&str> = POSTCODES.keys().copied().collect();
                known.sort_unstable();
                return Err(DbError::ExecutionError(format!(
                    "IS_POSTCODE: no postal code format for '{country}' (known: {})",
                    known.join(" ")
                )));
            };
            // Runs of spaces count as one: where a format has a space
            // (GB, NL, CA…) one is expected, and a postcode typed with two
            // still matches. Spaces are not dropped: "75 011" is not a
            // French postcode as written.
            args[0].as_str().is_some_and(|text| {
                let one_space = text.split_whitespace().collect::<Vec<_>>().join(" ");
                pattern.is_match(&one_space.to_ascii_uppercase())
            })
        }
        "IS_ISBN" | "IS_EAN" => {
            if args.len() != 1 {
                return Err(DbError::ExecutionError(format!(
                    "{name} requires 1 argument"
                )));
            }
            let check = if name == "IS_ISBN" { is_isbn } else { is_ean };
            args[0].as_str().is_some_and(check)
        }
        "IS_BIC" | "IS_NIR" => {
            if args.len() != 1 {
                return Err(DbError::ExecutionError(format!(
                    "{name} requires 1 argument"
                )));
            }
            let check = if name == "IS_BIC" { is_bic } else { is_nir };
            args[0].as_str().is_some_and(check)
        }
        _ => return Ok(None),
    };
    Ok(Some(Value::Bool(ok)))
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The digit at `i` of a text of digits.
fn digit(s: &str, i: usize) -> u32 {
    u32::from(s.as_bytes()[i] - b'0')
}

/// Sum of the first digits of `s`, each times its weight.
fn weighted(s: &str, weights: &[u32]) -> u32 {
    s.bytes()
        .zip(weights)
        .map(|(b, w)| u32::from(b - b'0') * w)
        .sum()
}

/// The sum of the two digits of twice a digit, as Luhn counts it.
fn doubled(d: u32) -> u32 {
    let x = d * 2;
    x / 10 + x % 10
}

/// Luhn over digits, the last being the check digit.
fn luhn(s: &str) -> bool {
    let sum: u32 = s
        .bytes()
        .rev()
        .enumerate()
        .map(|(i, b)| {
            let d = u32::from(b - b'0');
            if i % 2 == 1 {
                doubled(d)
            } else {
                d
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// ISO 7064 mod 11,10 over digits, the last being the check digit.
fn mod_11_10(s: &str) -> bool {
    let mut product = 10;
    for i in 0..s.len() - 1 {
        let sum = match (digit(s, i) + product) % 10 {
            0 => 10,
            sum => sum,
        };
        product = (2 * sum) % 11;
    }
    (11 - product) % 10 == digit(s, s.len() - 1)
}

/// The remainder of a number written in digits, however long.
fn remainder(s: &str, by: u64) -> u64 {
    s.bytes()
        .fold(0, |rem, b| (rem * 10 + u64::from(b - b'0')) % by)
}

// ---------------------------------------------------------------------------
// IS_VAT
// ---------------------------------------------------------------------------

/// A country's check of its VAT number, the country code taken off.
type VatCheck = fn(&str) -> bool;

/// The countries IS_VAT knows — the member states of the EU, and `XI`
/// (Northern Ireland) and `GB`. Greece is `EL`, as on its numbers.
const VAT: &[(&str, VatCheck)] = &[
    ("AT", vat_at),
    ("BE", vat_be),
    ("BG", |n| digits(n) && matches!(n.len(), 9 | 10)),
    ("CY", vat_cy),
    ("CZ", |n| digits(n) && matches!(n.len(), 8..=10)),
    ("DE", |n| {
        digits(n) && n.len() == 9 && !n.starts_with('0') && mod_11_10(n)
    }),
    ("DK", |n| {
        digits(n)
            && n.len() == 8
            && !n.starts_with('0')
            && weighted(n, &[2, 7, 6, 5, 4, 3, 2, 1]).is_multiple_of(11)
    }),
    ("EE", |n| {
        digits(n) && n.len() == 9 && weighted(n, &[3, 7, 1, 3, 7, 1, 3, 7, 1]).is_multiple_of(10)
    }),
    ("EL", |n| {
        digits(n)
            && n.len() == 9
            && weighted(n, &[256, 128, 64, 32, 16, 8, 4, 2]) % 11 % 10 == digit(n, 8)
    }),
    ("ES", vat_es),
    ("FI", |n| {
        digits(n) && n.len() == 8 && weighted(n, &[7, 9, 10, 5, 8, 4, 2, 1]).is_multiple_of(11)
    }),
    ("FR", vat_fr),
    ("GB", vat_gb),
    ("HR", |n| digits(n) && n.len() == 11 && mod_11_10(n)),
    ("HU", |n| {
        digits(n) && n.len() == 8 && weighted(n, &[9, 7, 3, 1, 9, 7, 3, 1]).is_multiple_of(10)
    }),
    ("IE", vat_ie),
    ("IT", |n| {
        digits(n) && n.len() == 11 && !n.starts_with("0000000") && luhn(n)
    }),
    ("LT", |n| digits(n) && matches!(n.len(), 9 | 12)),
    ("LU", |n| {
        digits(n) && n.len() == 8 && remainder(&n[..6], 89) == remainder(&n[6..], 100)
    }),
    ("LV", |n| digits(n) && n.len() == 11),
    ("MT", |n| {
        digits(n)
            && n.len() == 8
            && !n.starts_with('0')
            && 37 - weighted(n, &[3, 4, 6, 7, 8, 9]) % 37 == digit(n, 6) * 10 + digit(n, 7)
    }),
    ("NL", vat_nl),
    ("PL", |n| {
        // The check digit is the weighted sum modulo 11, which is never 10.
        digits(n) && n.len() == 10 && weighted(n, &[6, 5, 7, 2, 3, 4, 5, 6, 7]) % 11 == digit(n, 9)
    }),
    ("PT", |n| {
        digits(n)
            && n.len() == 9
            && !n.starts_with('0')
            && (11 - weighted(n, &[9, 8, 7, 6, 5, 4, 3, 2]) % 11) % 11 % 10 == digit(n, 8)
    }),
    ("RO", vat_ro),
    ("SE", |n| {
        digits(n) && n.len() == 12 && n.ends_with("01") && luhn(&n[..10])
    }),
    ("SI", |n| {
        if !digits(n) || n.len() != 8 || n.starts_with('0') {
            return false;
        }
        let check = 11 - weighted(n, &[8, 7, 6, 5, 4, 3, 2]) % 11;
        check != 11 && check % 10 == digit(n, 7)
    }),
    ("SK", |n| {
        digits(n) && n.len() == 10 && !n.starts_with('0') && remainder(n, 11) == 0
    }),
    ("XI", vat_gb),
];

/// Austria: `U` and 8 digits, the last a Luhn-like check.
fn vat_at(n: &str) -> bool {
    let Some(d) = n.strip_prefix('U') else {
        return false;
    };
    if !digits(d) || d.len() != 8 {
        return false;
    }
    let sum: u32 = (0..7)
        .map(|i| {
            if i % 2 == 1 {
                doubled(digit(d, i))
            } else {
                digit(d, i)
            }
        })
        .sum();
    (10 - (sum + 4) % 10) % 10 == digit(d, 7)
}

/// Belgium: 10 digits (9 before 2005, a zero in front since), the last two
/// being 97 less the rest modulo 97.
fn vat_be(n: &str) -> bool {
    if !digits(n) {
        return false;
    }
    let n = match n.len() {
        9 => format!("0{n}"),
        10 if n.starts_with(['0', '1']) => n.to_string(),
        _ => return false,
    };
    97 - remainder(&n[..8], 97) == remainder(&n[8..], 100)
}

/// Cyprus: 8 digits and a letter.
fn vat_cy(n: &str) -> bool {
    n.len() == 9 && digits(&n[..8]) && n.as_bytes()[8].is_ascii_uppercase()
}

/// Spain: a DNI (8 digits and a letter), a NIE (`X`, `Y` or `Z`, 7 digits
/// and a letter), a NIF of a person without DNI (`K`, `L`, `M`), or the CIF
/// of an organisation (a letter, 7 digits and a check digit or letter).
fn vat_es(n: &str) -> bool {
    const LETTERS: &[u8] = b"TRWAGMYFPDXBNJZSQVHLCKE";
    let b = n.as_bytes();
    if b.len() != 9 || !digits(&n[1..8]) {
        return false;
    }
    let (first, last) = (b[0], b[8]);
    let middle = remainder(&n[1..8], 23);
    // Ten millions are 14 modulo 23.
    let person = |lead: u8| LETTERS[((u64::from(lead) * 14 + middle) % 23) as usize] == last;
    match first {
        b'0'..=b'9' => person(first - b'0'),
        b'X'..=b'Z' => person(first - b'X'),
        b'K'..=b'M' => person(0),
        b'A'..=b'H' | b'J' | b'N' | b'P'..=b'S' | b'U'..=b'W' => {
            let sum: u32 = (1..8)
                .map(|i| {
                    if i % 2 == 1 {
                        doubled(digit(n, i))
                    } else {
                        digit(n, i)
                    }
                })
                .sum();
            let control = ((10 - sum % 10) % 10) as usize;
            // Which kinds of organisation take the letter and which the
            // digit is not settled: either is right.
            last == b"0123456789"[control] || last == b"JABCDEFGHI"[control]
        }
        _ => false,
    }
}

/// France: a two-character key and the SIREN. A key of digits is
/// `(12 + 3 × (SIREN mod 97)) mod 97`; one with a letter (the newer kind,
/// which has neither I nor O) is read in base 34 and checked modulo 11.
fn vat_fr(n: &str) -> bool {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    if n.len() != 11 || !digits(&n[2..]) {
        return false;
    }
    let key = &n[..2];
    if digits(key) {
        return (12 + 3 * remainder(&n[2..], 97)) % 97 == remainder(key, 100);
    }
    let at = |b: u8| ALPHABET.iter().position(|a| *a == b).map(|at| at as u64);
    let (Some(first), Some(second)) = (at(key.as_bytes()[0]), at(key.as_bytes()[1])) else {
        return false;
    };
    // One of the two is a letter, worth 10 at least.
    let check = if first < 10 {
        first * 24 + second - 10
    } else {
        first * 34 + second - 100
    };
    (remainder(&n[2..], 11) + 1 + check / 11) % 11 == check % 11
}

/// The United Kingdom, and Northern Ireland as `XI`: 9 or 12 digits, or
/// `GD` or `HA` and 3 digits (government and health bodies).
fn vat_gb(n: &str) -> bool {
    match n.len() {
        9 | 12 => digits(n),
        5 => (n.starts_with("GD") || n.starts_with("HA")) && digits(&n[2..]),
        _ => false,
    }
}

/// Ireland: 7 digits, a check letter and sometimes a second letter; or the
/// older form, a digit, a letter (or `+`, `*`), 5 digits and the check
/// letter.
fn vat_ie(n: &str) -> bool {
    const LETTERS: &[u8] = b"WABCDEFGHIJKLMNOPQRSTUV";
    const WEIGHTS: [u32; 7] = [8, 7, 6, 5, 4, 3, 2];
    let b = n.as_bytes();
    let check = |sum: u32| LETTERS[(sum % 23) as usize];
    match b.len() {
        8 | 9 if digits(&n[..7]) => {
            let mut sum = weighted(n, &WEIGHTS);
            if let Some(second) = b.get(8) {
                // W, or A to I.
                let Some(at) = LETTERS.iter().take(10).position(|l| l == second) else {
                    return false;
                };
                sum += 9 * at as u32;
            }
            check(sum) == b[7]
        }
        8 if b[0].is_ascii_digit()
            && (b[1].is_ascii_uppercase() || matches!(b[1], b'+' | b'*'))
            && digits(&n[2..7]) =>
        {
            let moved = format!("0{}{}", &n[2..7], &n[..1]);
            check(weighted(&moved, &WEIGHTS)) == b[7]
        }
        _ => false,
    }
}

/// The Netherlands: 9 digits, `B` and 2 digits. Either the ninth digit is
/// the "elfproef" of the first eight, or — numbers given to sole traders
/// since 2020 — the whole number, `NL` in front and letters as in an IBAN,
/// is 1 modulo 97.
fn vat_nl(n: &str) -> bool {
    let b = n.as_bytes();
    if b.len() != 12 || !digits(&n[..9]) || b[9] != b'B' || !digits(&n[10..]) {
        return false;
    }
    let sum = weighted(n, &[9, 8, 7, 6, 5, 4, 3, 2]) % 11;
    if sum == digit(n, 8) && &n[..9] != "000000000" {
        return true;
    }
    // N is 23, L 21, B 11.
    remainder(&format!("2321{}11{}", &n[..9], &n[10..]), 97) == 1
}

/// Romania: 2 to 10 digits, the last a check of the others.
fn vat_ro(n: &str) -> bool {
    if !digits(n) || !(2..=10).contains(&n.len()) || n.starts_with('0') {
        return false;
    }
    let body = format!("{:0>9}", &n[..n.len() - 1]);
    10 * weighted(&body, &[7, 5, 3, 2, 1, 7, 5, 3, 2]) % 11 % 10 == digit(n, n.len() - 1)
}

/// The check of a country, by its code on VAT numbers (`GR` is `EL`).
fn vat_check(country: &str) -> Option<VatCheck> {
    let country = if country == "GR" { "EL" } else { country };
    VAT.iter()
        .find(|(code, _)| *code == country)
        .map(|(_, check)| *check)
}

/// `IS_VAT(value, [country])`: whether the text is a VAT number of the EU
/// (or `GB`, `XI`), as written on an invoice: the country code, then the
/// number. With a `country`, the number of that country, with or without
/// its code in front. Spaces, dots and dashes are ignored.
///
/// The length and the letters are checked for every country, and the check
/// digits for those that have some: all but Bulgaria, Cyprus, Czechia,
/// Latvia, Lithuania and the United Kingdom.
fn is_vat(text: &str, country: Option<&str>) -> bool {
    let id: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(*c, '.' | '-'))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    // ASCII only from here: the checks cut the text at byte positions.
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'*'))
    {
        return false;
    }
    match country {
        Some(country) => {
            let country = country.trim().to_ascii_uppercase();
            let Some(check) = vat_check(&country) else {
                return false;
            };
            let codes: &[&str] = match country.as_str() {
                "EL" | "GR" => &["EL", "GR"],
                _ => &[country.as_str()],
            };
            check(&id)
                || codes
                    .iter()
                    .any(|code| id.strip_prefix(code).is_some_and(check))
        }
        None => id.len() > 2 && vat_check(&id[..2]).is_some_and(|check| check(&id[2..])),
    }
}

// ---------------------------------------------------------------------------
// IS_BIC
// ---------------------------------------------------------------------------

/// ISO 3166-1 country codes, and `XK` (Kosovo), which SWIFT uses; sorted.
const COUNTRIES: [&str; 250] = [
    "AD", "AE", "AF", "AG", "AI", "AL", "AM", "AO", "AQ", "AR", "AS", "AT", "AU", "AW", "AX", "AZ",
    "BA", "BB", "BD", "BE", "BF", "BG", "BH", "BI", "BJ", "BL", "BM", "BN", "BO", "BQ", "BR", "BS",
    "BT", "BV", "BW", "BY", "BZ", "CA", "CC", "CD", "CF", "CG", "CH", "CI", "CK", "CL", "CM", "CN",
    "CO", "CR", "CU", "CV", "CW", "CX", "CY", "CZ", "DE", "DJ", "DK", "DM", "DO", "DZ", "EC", "EE",
    "EG", "EH", "ER", "ES", "ET", "FI", "FJ", "FK", "FM", "FO", "FR", "GA", "GB", "GD", "GE", "GF",
    "GG", "GH", "GI", "GL", "GM", "GN", "GP", "GQ", "GR", "GS", "GT", "GU", "GW", "GY", "HK", "HM",
    "HN", "HR", "HT", "HU", "ID", "IE", "IL", "IM", "IN", "IO", "IQ", "IR", "IS", "IT", "JE", "JM",
    "JO", "JP", "KE", "KG", "KH", "KI", "KM", "KN", "KP", "KR", "KW", "KY", "KZ", "LA", "LB", "LC",
    "LI", "LK", "LR", "LS", "LT", "LU", "LV", "LY", "MA", "MC", "MD", "ME", "MF", "MG", "MH", "MK",
    "ML", "MM", "MN", "MO", "MP", "MQ", "MR", "MS", "MT", "MU", "MV", "MW", "MX", "MY", "MZ", "NA",
    "NC", "NE", "NF", "NG", "NI", "NL", "NO", "NP", "NR", "NU", "NZ", "OM", "PA", "PE", "PF", "PG",
    "PH", "PK", "PL", "PM", "PN", "PR", "PS", "PT", "PW", "PY", "QA", "RE", "RO", "RS", "RU", "RW",
    "SA", "SB", "SC", "SD", "SE", "SG", "SH", "SI", "SJ", "SK", "SL", "SM", "SN", "SO", "SR", "SS",
    "ST", "SV", "SX", "SY", "SZ", "TC", "TD", "TF", "TG", "TH", "TJ", "TK", "TL", "TM", "TN", "TO",
    "TR", "TT", "TV", "TW", "TZ", "UA", "UG", "UM", "US", "UY", "UZ", "VA", "VC", "VE", "VG", "VI",
    "VN", "VU", "WF", "WS", "XK", "YE", "YT", "ZA", "ZM", "ZW",
];

/// `IS_BIC(value)`: whether the text is a BIC (the SWIFT code of a bank,
/// ISO 9362): 4 characters for the institution, the 2 letters of a country,
/// 2 characters for the place, and for a branch 3 more — 8 or 11 in all.
fn is_bic(text: &str) -> bool {
    let id: String = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    matches!(id.len(), 8 | 11)
        && id.bytes().all(|b| b.is_ascii_alphanumeric())
        && COUNTRIES.binary_search(&&id[4..6]).is_ok()
}

// ---------------------------------------------------------------------------
// IS_NIR
// ---------------------------------------------------------------------------

/// `IS_NIR(value)`: whether the text is a French social security number
/// (numéro d'inscription au répertoire): 13 characters — sex, year and
/// month of birth, department (`2A` and `2B` in Corsica), commune, rank —
/// and a key of 2 digits, 97 less the number modulo 97. The month is one
/// of the year's or, for a birth whose record is incomplete, 20 or more;
/// there is no department 00.
fn is_nir(text: &str) -> bool {
    let id: String = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if id.len() != 15 || !id.is_ascii() {
        return false;
    }
    // 1 and 2; 3, 4, 7 and 8 for numbers given while waiting for one.
    if !matches!(id.as_bytes()[0], b'1' | b'2' | b'3' | b'4' | b'7' | b'8') {
        return false;
    }
    // 01 to 12, and 20 and up where the month is not known for sure.
    if matches!(
        &id[3..5],
        "00" | "13" | "14" | "15" | "16" | "17" | "18" | "19"
    ) || &id[5..7] == "00"
    {
        return false;
    }
    // The key counts Corsica's 2A as 19 and 2B as 18.
    let department = match &id[5..7] {
        "2A" => "19",
        "2B" => "18",
        other => other,
    };
    let number = format!("{}{department}{}", &id[..5], &id[7..13]);
    digits(&number) && digits(&id[13..]) && 97 - remainder(&number, 97) == remainder(&id[13..], 100)
}

/// The characters of a code, the separators people write in it (spaces
/// and hyphens) left out.
fn compact(text: &str) -> String {
    text.chars().filter(|c| *c != ' ' && *c != '-').collect()
}

/// The GS1 check digit (EAN, UPC, GTIN, ISBN-13): from the right, the
/// digits before the last weigh 3 and 1 in turn.
fn gs1(code: &str) -> bool {
    if !digits(code) {
        return false;
    }
    let len = code.len();
    let sum: u32 = (0..len - 1)
        .map(|i| digit(code, i) * if (len - 1 - i) % 2 == 1 { 3 } else { 1 })
        .sum();
    (10 - sum % 10) % 10 == digit(code, len - 1)
}

/// `IS_EAN(value)`: a barcode number of 8 (EAN-8), 12 (UPC-A), 13 (EAN-13)
/// or 14 (GTIN-14) digits with the right check digit.
fn is_ean(text: &str) -> bool {
    let code = compact(text);
    matches!(code.len(), 8 | 12 | 13 | 14) && gs1(&code)
}

/// `IS_ISBN(value)`: an ISBN-13 (978 or 979, GS1 check digit) or an
/// ISBN-10 (weights 10 down to 1, modulo 11, the last digit `X` for 10).
fn is_isbn(text: &str) -> bool {
    let code = compact(text).to_ascii_uppercase();
    match code.len() {
        13 => (code.starts_with("978") || code.starts_with("979")) && gs1(&code),
        10 => {
            let (body, last) = code.split_at(9);
            if !digits(body) {
                return false;
            }
            let check = match last {
                "X" => 10,
                d if digits(d) => digit(d, 0),
                _ => return false,
            };
            let sum: u32 = (0..9)
                .map(|i| digit(body, i) * (10 - i as u32))
                .sum::<u32>()
                + check;
            sum.is_multiple_of(11)
        }
        _ => false,
    }
}

/// The form of the postal codes of a country, upper-case, as people write
/// them (with the space or the hyphen the country uses, which may be left
/// out where it is commonly left out). Only the form: whether the code is
/// given to a place is for the postal service to say.
static POSTCODES: once_cell::sync::Lazy<std::collections::HashMap<&'static str, regex::Regex>> =
    once_cell::sync::Lazy::new(|| {
        let patterns: &[(&str, &str)] = &[
            ("AT", r"^[1-9][0-9]{3}$"),
            ("AU", r"^[0-9]{4}$"),
            ("BE", r"^[1-9][0-9]{3}$"),
            ("BR", r"^[0-9]{5}-?[0-9]{3}$"),
            (
                "CA",
                r"^[ABCEGHJ-NPRSTVXY][0-9][ABCEGHJ-NPRSTV-Z] ?[0-9][ABCEGHJ-NPRSTV-Z][0-9]$",
            ),
            ("CH", r"^[1-9][0-9]{3}$"),
            ("CZ", r"^[1-7][0-9]{2} ?[0-9]{2}$"),
            ("DE", r"^[0-9]{5}$"),
            ("DK", r"^[1-9][0-9]{3}$"),
            ("ES", r"^(0[1-9]|[1-4][0-9]|5[0-2])[0-9]{3}$"),
            ("FI", r"^[0-9]{5}$"),
            ("FR", r"^(0[1-9]|[1-8][0-9]|9[0-8])[0-9]{3}$"),
            (
                "GB",
                r"^(GIR ?0AA|[A-PR-UWYZ]([0-9]{1,2}|[A-HK-Y][0-9]{1,2}|[0-9][A-HJKPSTUW]|[A-HK-Y][0-9][ABEHMNPRV-Y]) ?[0-9][ABD-HJLNP-UW-Z]{2})$",
            ),
            ("GR", r"^[1-8][0-9]{2} ?[0-9]{2}$"),
            (
                "IE",
                r"^([AC-FHKNPRTV-Y][0-9]{2}|D6W) ?[0-9AC-FHKNPRTV-Y]{4}$",
            ),
            ("IN", r"^[1-9][0-9]{2} ?[0-9]{3}$"),
            ("IT", r"^[0-9]{5}$"),
            ("JP", r"^[0-9]{3}-?[0-9]{4}$"),
            ("LU", r"^(L-?)?[0-9]{4}$"),
            ("NL", r"^[1-9][0-9]{3} ?([A-RT-Z][A-Z]|S[BCE-RT-Z])$"),
            ("NO", r"^[0-9]{4}$"),
            ("PL", r"^[0-9]{2}-?[0-9]{3}$"),
            ("PT", r"^[1-9][0-9]{3}-?[0-9]{3}$"),
            ("SE", r"^[1-9][0-9]{2} ?[0-9]{2}$"),
            ("SK", r"^[089][0-9]{2} ?[0-9]{2}$"),
            ("US", r"^[0-9]{5}(-?[0-9]{4})?$"),
        ];
        patterns
            .iter()
            .filter_map(|(c, p)| regex::Regex::new(p).ok().map(|r| (*c, r)))
            .collect()
    });

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(name: &str, args: &[Value]) -> bool {
        evaluate(name, args).unwrap().unwrap().as_bool().unwrap()
    }

    fn vat(text: &str) -> bool {
        check("IS_VAT", &[json!(text)])
    }

    #[test]
    fn vat_numbers_with_a_check_digit() {
        for number in [
            "ATU13585627",
            "BE0403019261",
            "BE0428759497",
            "BE403019261",
            "DE136695976",
            "DE129273398",
            "DK13585628",
            "EE100931558",
            "EE100594102",
            "EL094259216",
            "GR094259216",
            "ES54362315K",
            "ESX2482300W",
            "ESX5253868R",
            "ESB58378431",
            "ESA58818501",
            "ESQ2876031B",
            "FI20774740",
            "FR40303265045",
            "FR23334175221",
            "FRK7399859412",
            "HR33392005961",
            "HU12892312",
            "IE6433435F",
            "IE6433435OA",
            "IE8D79739I",
            "IT00743110157",
            "LU15027442",
            "MT11679112",
            "NL004495445B01",
            "NL123456789B13",
            "PL8567346215",
            "PT501964843",
            "RO18547290",
            "SE123456789701",
            "SI50223054",
            "SK2022749619",
        ] {
            assert!(vat(number), "{number}");
            // One digit off is caught wherever a digit is checked.
            let mut wrong = number.to_string().into_bytes();
            let at = wrong.iter().rposition(u8::is_ascii_digit).unwrap();
            // Sweden's last two digits are always 01, and the two after
            // the B of a Dutch number are not checked: change one before.
            let at = match &number[..2] {
                "SE" => at - 2,
                "NL" => at - 3,
                _ => at,
            };
            wrong[at] = if wrong[at] == b'9' {
                b'0'
            } else {
                wrong[at] + 1
            };
            let wrong = String::from_utf8(wrong).unwrap();
            assert!(!vat(&wrong), "{wrong}");
        }
    }

    #[test]
    fn vat_numbers_checked_by_their_form() {
        for number in [
            "BG175074752",
            "BG7523169263",
            "CY10259033P",
            "CZ25123891",
            "CZ7103192745",
            "LT119511515",
            "LT100001919017",
            "LV40003521600",
            "GB980780684",
            "XI980780684",
            "GBGD001",
            "GBHA599",
        ] {
            assert!(vat(number), "{number}");
        }
        for number in [
            "BG12345678",
            "CY1025903PP",
            "CZ1234567",
            "LT1234567890",
            "LV4000352160",
            "GB98078068",
            "GBXX001",
        ] {
            assert!(!vat(number), "{number}");
        }
    }

    #[test]
    fn vat_as_written_and_with_a_country() {
        assert!(vat("FR 40 303 265 045"));
        assert!(vat("fr40303265045"));
        assert!(vat("BE 0428.759.497"));
        assert!(vat("NL-004495445-B01"));
        // With a country: its code is optional, another country's is wrong.
        let with = |text: &str, country: &str| check("IS_VAT", &[json!(text), json!(country)]);
        assert!(with("40303265045", "FR"));
        assert!(with("FR40303265045", "fr"));
        assert!(with("094259216", "GR"));
        assert!(with("EL094259216", "GR"));
        assert!(with("GR094259216", "EL"));
        assert!(!with("DE136695976", "FR"));
        assert!(!with("40303265045", "DE"));
        assert!(!with("40303265045", "US"));
        assert!(check("IS_VAT", &[json!("FR40303265045"), Value::Null]));
        // Without one the code is needed.
        assert!(!vat("40303265045"));
        assert!(!vat("US123456789"));
        assert!(!vat("FR"));
        assert!(!vat(""));
        assert!(!vat("FR4030326504é"));
        assert!(!vat("ÉÉ40303265045"));
        // A French key cannot hold I or O, and one with a letter is checked.
        assert!(!vat("FRI7399859412"));
        assert!(!vat("FRK8399859412"));
        assert!(vat("FR0J399859412"));
        assert!(!vat("FR0K399859412"));
        assert!(!vat("FR4030326504"));
    }

    #[test]
    fn vat_other_types_and_errors() {
        assert!(!check("IS_VAT", &[Value::Null]));
        assert!(!check("IS_VAT", &[json!(40303265045_u64)]));
        assert!(!check("IS_VAT", &[json!(["FR40303265045"])]));
        assert!(evaluate("IS_VAT", &[]).is_err());
        assert!(evaluate("IS_VAT", &[json!("x"), json!(1)]).is_err());
        assert!(evaluate("IS_VAT", &[json!("x"), json!("FR"), json!(1)]).is_err());
    }

    #[test]
    fn countries_are_sorted_and_complete() {
        assert!(COUNTRIES.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(COUNTRIES
            .iter()
            .all(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase())));
        assert!(VAT.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn bic() {
        let bic = |text: &str| check("IS_BIC", &[json!(text)]);
        assert!(bic("BNPAFRPP"));
        assert!(bic("BNPAFRPPXXX"));
        assert!(bic("DEUTDEFF500"));
        assert!(bic("deutdeff"));
        assert!(bic("SOGE FR PP"));
        assert!(bic("NWBKGB2L"));
        // Not a country.
        assert!(!bic("BNPAZZPP"));
        assert!(!bic("BNPA12PP"));
        // 8 or 11.
        assert!(!bic("BNPAFRP"));
        assert!(!bic("BNPAFRPPX"));
        assert!(!bic("BNPAFRPPXXXX"));
        assert!(!bic("BNPA-FRPP"));
        assert!(!bic("BNPAFRPÉ"));
        assert!(!bic(""));
        assert!(!check("IS_BIC", &[Value::Null]));
        assert!(!check("IS_BIC", &[json!(12345678)]));
        assert!(evaluate("IS_BIC", &[]).is_err());
    }

    #[test]
    fn nir() {
        let nir = |text: &str| check("IS_NIR", &[json!(text)]);
        assert!(nir("2 55 08 14 168 025 38"));
        assert!(nir("255081416802538"));
        assert!(nir("184067511100180"));
        // Corsica.
        assert!(nir("1 85 05 2A 123 456 33"));
        assert!(nir("2 91 07 2b 042 007 08"));
        // A wrong key, a wrong digit.
        assert!(!nir("255081416802539"));
        assert!(!nir("255081416802438"));
        assert!(!nir("1 85 05 2B 123 456 33"));
        // Sex is 1 or 2 (3, 4, 7, 8 for temporary numbers).
        assert!(!nir("555081416802538"));
        // The month: one of the twelve, or 20 and up for a birth whose
        // record is incomplete. Not 00, not 13 to 19, whatever the key.
        assert!(nir("255201416802536"));
        assert!(nir("255351416802582"));
        assert!(!nir("255131416802521"));
        assert!(!nir("100000000000047"));
        // No department 00.
        assert!(!nir("255080016802528"));
        // 15 characters.
        assert!(!nir("25508141680253"));
        assert!(!nir("2550814168025380"));
        assert!(!nir("2550814168025AB"));
        assert!(!nir("25508é416802538"));
        assert!(!nir(""));
        assert!(!check("IS_NIR", &[Value::Null]));
        assert!(!check("IS_NIR", &[json!(255081416802538_u64)]));
        assert!(evaluate("IS_NIR", &[json!("a"), json!("b")]).is_err());
    }

    fn yes(name: &str, args: &[Value]) -> bool {
        evaluate(name, args).unwrap().unwrap() == Value::Bool(true)
    }

    #[test]
    fn isbn_and_ean() {
        // The ISBN of Dune (Ace, 1990), in its two forms.
        assert!(yes("IS_ISBN", &[json!("978-0-441-17271-9")]));
        assert!(yes("IS_ISBN", &[json!("0-441-17271-7")]));
        assert!(yes("IS_ISBN", &[json!("080442957X")]));
        assert!(yes("IS_ISBN", &[json!("080442957x")]));
        assert!(!yes("IS_ISBN", &[json!("978-0-441-17271-8")]));
        assert!(!yes("IS_ISBN", &[json!("0-441-17271-8")]));
        // An EAN-13 that is not a book.
        assert!(!yes("IS_ISBN", &[json!("4006381333931")]));
        assert!(!yes("IS_ISBN", &[json!(9780441172719_i64)]));
        assert!(!yes("IS_ISBN", &[Value::Null]));
        assert!(yes("IS_EAN", &[json!("4006381333931")]));
        assert!(yes("IS_EAN", &[json!("9780441172719")]));
        assert!(yes("IS_EAN", &[json!("96385074")]));
        assert!(yes("IS_EAN", &[json!("036000291452")]));
        assert!(yes("IS_EAN", &[json!("10614141000415")]));
        assert!(!yes("IS_EAN", &[json!("4006381333932")]));
        assert!(!yes("IS_EAN", &[json!("400638133393")]));
        assert!(!yes("IS_EAN", &[json!("40063813339a1")]));
        assert!(evaluate("IS_EAN", &[]).is_err());
    }

    #[test]
    fn postcodes() {
        for (code, country) in [
            ("75011", "FR"),
            ("SW1A  1AA", "GB"),
            ("97400", "fr"),
            ("10115", "DE"),
            ("1000", "BE"),
            ("L-1611", "LU"),
            ("1012 AB", "NL"),
            ("1012ab", "NL"),
            ("28013", "ES"),
            ("SW1A 1AA", "GB"),
            ("sw1a1aa", "GB"),
            ("EC1A 1BB", "GB"),
            ("K1A 0B1", "CA"),
            ("90210", "US"),
            ("90210-1234", "US"),
            ("1000-001", "PT"),
            ("00-950", "PL"),
            ("D02 X285", "IE"),
            (" 8001 ", "CH"),
        ] {
            assert!(
                yes("IS_POSTCODE", &[json!(code), json!(country)]),
                "{code} {country}"
            );
        }
        for (code, country) in [
            ("7501", "FR"),
            ("00100", "FR"),
            ("99000", "FR"),
            ("1012 SA", "NL"),
            ("53000", "ES"),
            ("Q1A 1AA", "GB"),
            ("D1A 0B1", "CA"),
            ("9021", "US"),
            ("75011", "BE"),
        ] {
            assert!(
                !yes("IS_POSTCODE", &[json!(code), json!(country)]),
                "{code} {country}"
            );
        }
        assert!(!yes("IS_POSTCODE", &[Value::Null, json!("FR")]));
        assert!(!yes("IS_POSTCODE", &[json!(75011), json!("FR")]));
        assert!(!yes("IS_POSTCODE", &[json!("75011"), Value::Null]));
        assert!(evaluate("IS_POSTCODE", &[json!("75011"), json!("XX")]).is_err());
        assert!(evaluate("IS_POSTCODE", &[json!("75011"), json!(33)]).is_err());
        assert!(evaluate("IS_POSTCODE", &[json!("75011")]).is_err());
    }
}
