//! Text functions: `TEXT_CHUNK` (cut a text into pieces for embedding),
//! `STRIP_HTML` (the text of an HTML fragment), `JARO_WINKLER`, the case
//! conversions `SNAKE_CASE`, `CAMEL_CASE`, `KEBAB_CASE`, `FORMAT`
//! (printf), `NUMBER_TO_WORDS` (amounts in letters) and `REGEX_COUNT`.
//!
//! As the string module does: a null text gives null, anything else that is
//! not text is an error; lengths are counted in characters, not bytes.

use super::string::{cached_regex_with, stringify, RegexKind};
use crate::error::{DbError, DbResult};
use serde_json::Value;

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    Ok(Some(match name {
        "TEXT_CHUNK" => text_chunk(args)?,
        "PARSE_USER_AGENT" => super::useragent::parse_user_agent(args)?,
        "STRIP_HTML" => match one_text(name, args)? {
            Some(html) => Value::String(strip_html(html)),
            None => Value::Null,
        },
        "JARO_WINKLER" => jaro_winkler(args)?,
        "SNAKE_CASE" | "KEBAB_CASE" | "CAMEL_CASE" => match one_text(name, args)? {
            Some(text) => Value::String(identifier_case(text, name)),
            None => Value::Null,
        },
        "FORMAT" => format(args)?,
        "NUMBER_TO_WORDS" => number_to_words(args)?,
        "REGEX_COUNT" => regex_count(args)?,
        _ => return Ok(None),
    }))
}

fn err(text: String) -> DbError {
    DbError::ExecutionError(text)
}

/// The single text argument of `name`; `None` when it is null.
fn one_text<'a>(name: &str, args: &'a [Value]) -> DbResult<Option<&'a str>> {
    if args.len() != 1 {
        return Err(err(format!("{name} requires 1 argument: a text")));
    }
    match &args[0] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        other => Err(err(format!(
            "{name}: the argument must be text, not {}",
            super::misc::type_name(other)
        ))),
    }
}

// ---------------------------------------------------------------------------
// TEXT_CHUNK
// ---------------------------------------------------------------------------

/// Longest chunk TEXT_CHUNK cuts, in characters.
const MAX_CHUNK: u64 = 1_000_000;

fn ends_sentence(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '…' | '。' | '！' | '？')
}

/// The full-width marks end a sentence wherever they stand: no space
/// follows them in Chinese or Japanese, and they are in no number or
/// abbreviation.
fn ends_sentence_alone(c: char) -> bool {
    matches!(c, '。' | '！' | '？')
}

/// Whether the line break before `at` (`chars[at - 1]` is `\n`) follows an
/// empty line.
fn after_blank_line(chars: &[char], start: usize, at: usize) -> bool {
    chars[start..at - 1]
        .iter()
        .rev()
        .find(|c| !matches!(**c, ' ' | '\t' | '\r'))
        .is_some_and(|c| *c == '\n')
}

/// Where to end a chunk that starts at `start` and may not go past `hard`
/// (which is before the end of the text): after the last paragraph break in
/// its second half, else the last line break, else the last sentence, else
/// the last word there; else the last word of its first half, so that a
/// word that fits in a piece is not cut; `hard` itself when the chunk is
/// one run of characters without a space.
fn chunk_end(chars: &[char], start: usize, hard: usize) -> usize {
    let lo = (start + (hard - start) / 2).max(start + 1);
    let ends = || (lo..=hard).rev();
    if let Some(b) = ends().find(|b| chars[b - 1] == '\n' && after_blank_line(chars, start, *b)) {
        return b;
    }
    if let Some(b) = ends().find(|b| chars[b - 1] == '\n') {
        return b;
    }
    if let Some(b) = ends().find(|b| {
        ends_sentence_alone(chars[b - 1])
            || (ends_sentence(chars[b - 1]) && chars[*b].is_whitespace())
    }) {
        return b;
    }
    let between_words = |b: &usize| chars[*b].is_whitespace() || chars[b - 1].is_whitespace();
    ends()
        .find(between_words)
        .or_else(|| (start + 1..lo).rev().find(between_words))
        .unwrap_or(hard)
}

/// `TEXT_CHUNK(text, size, [overlap])`: the text cut into pieces of at most
/// `size` characters, for embedding or indexing, as an array of texts.
///
/// A piece ends where the text does: at a paragraph if one ends in its
/// second half, else at a line, a sentence, a word, and in the middle of a
/// word only when no space is in reach (a word longer than a piece, a
/// script written without spaces). With an `overlap`, each piece starts
/// with the last words of the one before, up to that many characters, so
/// that a sentence cut in two is whole in one of them; fewer of them, or
/// none, when the next word would not fit after them. Where a piece ends
/// inside a run of characters without a space there are no words to
/// repeat, and the next piece starts exactly `overlap` characters back.
/// Pieces are trimmed; a text of spaces gives none.
fn text_chunk(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "TEXT_CHUNK";
    if args.len() < 2 || args.len() > 3 {
        return Err(err(format!(
            "{NAME} requires 2-3 arguments: text, size (in characters), [overlap]"
        )));
    }
    let text = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::String(s) => s,
        other => {
            return Err(err(format!(
                "{NAME}: the first argument must be text, not {}",
                super::misc::type_name(other)
            )))
        }
    };
    let size = super::array::as_count(&args[1])
        .filter(|n| (1..=MAX_CHUNK).contains(n))
        .ok_or_else(|| {
            err(format!(
                "{NAME}: the size is a number of characters from 1 to {MAX_CHUNK}"
            ))
        })? as usize;
    let overlap = match args.get(2) {
        None | Some(Value::Null) => 0,
        Some(v) => super::array::as_count(v)
            .filter(|o| *o < size as u64)
            .ok_or_else(|| {
                err(format!(
                    "{NAME}: the overlap is a number of characters smaller than the size"
                ))
            })? as usize,
    };
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        while start < n && chars[start].is_whitespace() {
            start += 1;
        }
        if start >= n {
            break;
        }
        let hard = start + size;
        let end = if hard >= n {
            n
        } else {
            chunk_end(&chars, start, hard)
        };
        let piece: String = chars[start..end].iter().collect();
        let piece = piece.trim_end();
        if !piece.is_empty() {
            out.push(Value::String(piece.to_string()));
        }
        if end >= n {
            break;
        }
        // The next piece starts at the first word that begins in the last
        // `overlap` characters of this one. When none does: where this one
        // ends if that is between two words (its last word is longer than
        // the overlap), `overlap` characters back if it is not (Chinese and
        // Japanese have no spaces; a word longer than a piece).
        let mut next = end;
        if overlap > 0 {
            let back = end.saturating_sub(overlap).max(start + 1);
            let mut i = back;
            if !chars[i - 1].is_whitespace() {
                while i < end && !chars[i].is_whitespace() {
                    i += 1;
                }
            }
            while i < end && chars[i].is_whitespace() {
                i += 1;
            }
            let between_words = chars[end - 1].is_whitespace() || chars[end].is_whitespace();
            next = if i < end || between_words { i } else { back };
            // The piece that starts there must hold the word after this
            // one whole, or it would repeat words and cut that one: words
            // are taken off the front of the overlap until it does.
            let word = (end..n).find(|i| !chars[*i].is_whitespace());
            if let (true, Some(word)) = (between_words, word) {
                let word_end = (word..n).find(|i| chars[*i].is_whitespace()).unwrap_or(n);
                if word_end - word <= size {
                    while next < word && word_end - next > size {
                        while next < word && !chars[next].is_whitespace() {
                            next += 1;
                        }
                        while next < word && chars[next].is_whitespace() {
                            next += 1;
                        }
                    }
                }
            }
        }
        start = next;
    }
    Ok(Value::Array(out))
}

// ---------------------------------------------------------------------------
// STRIP_HTML
// ---------------------------------------------------------------------------

/// Named character references STRIP_HTML reads (with `&#233;` and `&#xE9;`).
const ENTITIES: &[(&str, &str)] = &[
    ("amp", "&"),
    ("lt", "<"),
    ("gt", ">"),
    ("quot", "\""),
    ("apos", "'"),
    ("nbsp", " "),
    ("ensp", " "),
    ("emsp", " "),
    ("thinsp", " "),
    ("shy", ""),
    ("zwj", ""),
    ("zwnj", ""),
    ("agrave", "à"),
    ("aacute", "á"),
    ("acirc", "â"),
    ("atilde", "ã"),
    ("auml", "ä"),
    ("aring", "å"),
    ("aelig", "æ"),
    ("ccedil", "ç"),
    ("egrave", "è"),
    ("eacute", "é"),
    ("ecirc", "ê"),
    ("euml", "ë"),
    ("igrave", "ì"),
    ("iacute", "í"),
    ("icirc", "î"),
    ("iuml", "ï"),
    ("ntilde", "ñ"),
    ("ograve", "ò"),
    ("oacute", "ó"),
    ("ocirc", "ô"),
    ("otilde", "õ"),
    ("ouml", "ö"),
    ("oslash", "ø"),
    ("oelig", "œ"),
    ("ugrave", "ù"),
    ("uacute", "ú"),
    ("ucirc", "û"),
    ("uuml", "ü"),
    ("yacute", "ý"),
    ("yuml", "ÿ"),
    ("szlig", "ß"),
    ("Agrave", "À"),
    ("Aacute", "Á"),
    ("Acirc", "Â"),
    ("Atilde", "Ã"),
    ("Auml", "Ä"),
    ("Aring", "Å"),
    ("AElig", "Æ"),
    ("Ccedil", "Ç"),
    ("Egrave", "È"),
    ("Eacute", "É"),
    ("Ecirc", "Ê"),
    ("Euml", "Ë"),
    ("Igrave", "Ì"),
    ("Iacute", "Í"),
    ("Icirc", "Î"),
    ("Iuml", "Ï"),
    ("Ntilde", "Ñ"),
    ("Ograve", "Ò"),
    ("Oacute", "Ó"),
    ("Ocirc", "Ô"),
    ("Otilde", "Õ"),
    ("Ouml", "Ö"),
    ("Oslash", "Ø"),
    ("OElig", "Œ"),
    ("Ugrave", "Ù"),
    ("Uacute", "Ú"),
    ("Ucirc", "Û"),
    ("Uuml", "Ü"),
    ("Yacute", "Ý"),
    ("laquo", "«"),
    ("raquo", "»"),
    ("lsquo", "‘"),
    ("rsquo", "’"),
    ("sbquo", "‚"),
    ("ldquo", "“"),
    ("rdquo", "”"),
    ("bdquo", "„"),
    ("hellip", "…"),
    ("ndash", "–"),
    ("mdash", "—"),
    ("bull", "•"),
    ("middot", "·"),
    ("euro", "€"),
    ("pound", "£"),
    ("yen", "¥"),
    ("cent", "¢"),
    ("copy", "©"),
    ("reg", "®"),
    ("trade", "™"),
    ("deg", "°"),
    ("plusmn", "±"),
    ("times", "×"),
    ("divide", "÷"),
    ("frac12", "½"),
    ("frac14", "¼"),
    ("frac34", "¾"),
    ("sup2", "²"),
    ("sup3", "³"),
    ("micro", "µ"),
    ("para", "¶"),
    ("sect", "§"),
    ("dagger", "†"),
    ("larr", "←"),
    ("rarr", "→"),
    ("uarr", "↑"),
    ("darr", "↓"),
    ("harr", "↔"),
    ("le", "≤"),
    ("ge", "≥"),
    ("ne", "≠"),
    ("infin", "∞"),
    ("iexcl", "¡"),
    ("iquest", "¿"),
    ("ordf", "ª"),
    ("ordm", "º"),
];

/// Longest character reference read, `&` and `;` included.
const MAX_ENTITY: usize = 12;

/// The character reference at `chars[at]` (an `&`): what it stands for and
/// how many characters it takes. `None` when it is not one: the `&` is text.
fn entity(chars: &[char], at: usize) -> Option<(String, usize)> {
    let end = chars[at..chars.len().min(at + MAX_ENTITY)]
        .iter()
        .position(|c| *c == ';')?;
    let name: String = chars[at + 1..at + end].iter().collect();
    let text = if let Some(code) = name.strip_prefix('#') {
        let code = match code.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => code.parse::<u32>().ok()?,
        };
        match char::from_u32(code)? {
            '\u{a0}' => " ".to_string(),
            c if c.is_control() && !c.is_whitespace() => return None,
            c => c.to_string(),
        }
    } else {
        ENTITIES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, text)| (*text).to_string())?
    };
    Some((text, end + 1))
}

/// The `>` that closes the tag opened before `from`, quoted attribute
/// values skipped.
fn tag_end(chars: &[char], from: usize) -> Option<usize> {
    let mut quote = None;
    for (j, c) in chars.iter().enumerate().skip(from) {
        match (quote, *c) {
            (None, '>') => return Some(j),
            (None, '"' | '\'') => quote = Some(*c),
            (Some(q), c) if c == q => quote = None,
            _ => {}
        }
    }
    None
}

/// Whether `chars[at..]` starts with `text`, ASCII case ignored.
fn starts_with(chars: &[char], at: usize, text: &str) -> bool {
    let mut rest = chars[at.min(chars.len())..].iter();
    text.chars()
        .all(|t| rest.next().is_some_and(|c| c.eq_ignore_ascii_case(&t)))
}

/// What a tag does to the text around it.
enum Tag {
    /// Starts and ends a paragraph: an empty line after it.
    Paragraph,
    /// Starts and ends a line.
    Line,
    /// `<br>`.
    Break,
    /// A table cell: a space apart from the next.
    Cell,
    Inline,
}

fn tag_kind(name: &str) -> Tag {
    match name {
        "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote" | "pre" | "table" | "ul"
        | "ol" | "dl" | "section" | "article" => Tag::Paragraph,
        "div" | "li" | "tr" | "header" | "footer" | "nav" | "aside" | "main" | "figure"
        | "figcaption" | "form" | "dt" | "dd" | "hr" | "address" | "details" | "summary"
        | "option" | "title" | "thead" | "tbody" | "tfoot" | "caption" | "fieldset" | "legend"
        | "body" | "html" | "head" => Tag::Line,
        "br" => Tag::Break,
        "td" | "th" => Tag::Cell,
        _ => Tag::Inline,
    }
}

/// End `out` with `breaks` line breaks at least (nothing at its start).
fn end_line(out: &mut String, breaks: usize) {
    out.truncate(out.trim_end_matches(' ').len());
    if out.is_empty() {
        return;
    }
    let have = out.len() - out.trim_end_matches('\n').len();
    for _ in have..breaks {
        out.push('\n');
    }
}

/// `STRIP_HTML(html)`: the text a browser would show, for search, an
/// embedding or a summary. Tags go, `<script>`, `<style>` and comments
/// with their content; blocks, list items and `<br>` end a line, paragraphs
/// leave an empty one, table cells are a space apart; character references
/// (`&eacute;`, `&#233;`, `&nbsp;`) are read; runs of spaces become one.
///
/// The result is text, not safe HTML: `&lt;script&gt;` comes out as
/// `<script>`. To clean input that will be shown as HTML, use SANITIZE.
fn strip_html(html: &str) -> String {
    let chars: Vec<char> = html.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < n {
        let c = chars[i];
        if c == '<' {
            if starts_with(&chars, i, "<!--") {
                i = (i + 4..n)
                    .find(|j| starts_with(&chars, *j, "-->"))
                    .map_or(n, |j| j + 3);
                continue;
            }
            let opens_tag = chars
                .get(i + 1)
                .is_some_and(|d| d.is_ascii_alphabetic() || matches!(*d, '/' | '!' | '?'));
            if opens_tag {
                // A tag that is never closed takes the rest with it.
                let Some(end) = tag_end(&chars, i + 1) else {
                    break;
                };
                let closing = chars[i + 1] == '/';
                let name: String = chars[i + 1 + usize::from(closing)..end]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .map(char::to_ascii_lowercase)
                    .collect();
                i = end + 1;
                if !closing && chars[end - 1] != '/' && (name == "script" || name == "style") {
                    let close = format!("</{name}");
                    i = (i..n)
                        .find(|j| starts_with(&chars, *j, &close))
                        .and_then(|j| tag_end(&chars, j + 1))
                        .map_or(n, |j| j + 1);
                    continue;
                }
                match tag_kind(&name) {
                    Tag::Paragraph if closing => end_line(&mut out, 2),
                    Tag::Paragraph | Tag::Line => end_line(&mut out, 1),
                    Tag::Break => {
                        out.truncate(out.trim_end_matches(' ').len());
                        out.push('\n');
                    }
                    Tag::Cell => {
                        if !out.is_empty() && !out.ends_with([' ', '\n']) {
                            out.push(' ');
                        }
                    }
                    Tag::Inline => {}
                }
                continue;
            }
        }
        if c == '&' {
            if let Some((text, taken)) = entity(&chars, i) {
                out.push_str(&text);
                i += taken;
                continue;
            }
        }
        // Line breaks in the source are spaces, as in a browser.
        out.push(if c.is_whitespace() { ' ' } else { c });
        i += 1;
    }

    // One space between words, no space around a line, one empty line at
    // most between two lines, none at either end.
    let mut tidy = String::with_capacity(out.len());
    let mut empty_lines = 0;
    for line in out.split('\n') {
        let mut words = line.split(' ').filter(|w| !w.is_empty()).peekable();
        if words.peek().is_none() {
            empty_lines += 1;
            continue;
        }
        if !tidy.is_empty() {
            tidy.push_str(if empty_lines > 0 { "\n\n" } else { "\n" });
        }
        empty_lines = 0;
        while let Some(word) = words.next() {
            tidy.push_str(word);
            if words.peek().is_some() {
                tidy.push(' ');
            }
        }
    }
    tidy
}

// ---------------------------------------------------------------------------
// JARO_WINKLER
// ---------------------------------------------------------------------------

/// Longest text JARO_WINKLER compares, in characters (it is made for names;
/// the comparison is quadratic).
const MAX_JARO_CHARS: usize = 4096;

fn jaro(a: &[char], b: &[char]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    // Two characters match when equal and no further apart than this.
    let reach = (a.len().max(b.len()) / 2).saturating_sub(1);
    // Lower bounds increase monotonically. For each character keep the
    // earliest unused position, skipping positions that left the window.
    let mut latin = [b.len(); 256];
    let mut other = std::collections::HashMap::new();
    let mut next = vec![b.len(); b.len()];
    for (j, &c) in b.iter().enumerate().rev() {
        let head = match latin.get_mut(c as usize) {
            Some(head) => head,
            None => other.entry(c).or_insert(b.len()),
        };
        next[j] = std::mem::replace(head, j);
    }
    let mut taken = vec![false; b.len()];
    let mut matched = Vec::with_capacity(a.len().min(b.len()));
    for (i, &c) in a.iter().enumerate() {
        let Some(head) = latin.get_mut(c as usize).or_else(|| other.get_mut(&c)) else {
            continue;
        };
        let lo = i.saturating_sub(reach);
        if lo >= b.len() {
            break;
        }
        while *head < lo {
            *head = next[*head];
        }
        if *head < (i + reach + 1).min(b.len()) {
            taken[*head] = true;
            matched.push(c);
            *head = next[*head];
        }
    }
    if matched.is_empty() {
        return 0.0;
    }
    let others = b.iter().zip(&taken).filter(|(_, t)| **t).map(|(c, _)| *c);
    let swapped = matched
        .iter()
        .zip(others)
        .filter(|(x, y)| **x != *y)
        .count()
        / 2;
    let m = matched.len() as f64;
    (m / a.len() as f64 + m / b.len() as f64 + (m - swapped as f64) / m) / 3.0
}

/// `JARO_WINKLER(a, b, [prefix_weight])`: how alike two short texts are,
/// from 0 (nothing in common) to 1 (equal) — the measure made for names,
/// where a typo or two swapped letters cost little and a shared beginning
/// counts for more (up to 4 characters, each worth `prefix_weight`, 0.1 by
/// default and 0.25 at most, once the texts are more than 0.7 alike).
/// Case and accents count: lower-case and UNACCENT first to ignore them.
fn jaro_winkler(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "JARO_WINKLER";
    if args.len() < 2 || args.len() > 3 {
        return Err(err(format!(
            "{NAME} requires 2-3 arguments: text, text, [prefix weight]"
        )));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    let (Value::String(a), Value::String(b)) = (&args[0], &args[1]) else {
        return Err(err(format!("{NAME}: the two arguments must be text")));
    };
    let weight = match args.get(2) {
        None | Some(Value::Null) => 0.1,
        Some(v) => v
            .as_f64()
            .filter(|w| (0.0..=0.25).contains(w))
            .ok_or_else(|| {
                err(format!(
                    "{NAME}: the prefix weight is a number from 0 to 0.25"
                ))
            })?,
    };
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len() > MAX_JARO_CHARS || b.len() > MAX_JARO_CHARS {
        return Err(err(format!(
            "{NAME}: compares texts of {MAX_JARO_CHARS} characters at most"
        )));
    }
    let mut score = jaro(&a, &b);
    if score > 0.7 {
        let prefix = a.iter().zip(&b).take(4).take_while(|(x, y)| x == y).count();
        score += prefix as f64 * weight * (1.0 - score);
    }
    Ok(super::stats::float_or_null(Some(score)))
}

// ---------------------------------------------------------------------------
// SNAKE_CASE, CAMEL_CASE, KEBAB_CASE
// ---------------------------------------------------------------------------

/// The words of an identifier or a phrase, in lower case: cut at whatever
/// is neither a letter nor a digit, before a capital that follows a small
/// letter or a digit (`fooBar`, `sha256Hash`), and before the last capital
/// of a run that a small letter follows (`HTTPServer` is `http`, `server`).
fn identifier_case(text: &str, name: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut previous: Option<char> = None;
    while let Some(c) = chars.next() {
        if !c.is_alphanumeric() {
            previous = None;
            continue;
        }
        let boundary = previous.is_none_or(|before| {
            c.is_uppercase()
                && (before.is_lowercase()
                    || before.is_numeric()
                    || (before.is_uppercase() && chars.peek().is_some_and(|c| c.is_lowercase())))
        });
        let mut lower = c.to_lowercase();
        if boundary && !out.is_empty() {
            match name {
                "SNAKE_CASE" => out.push('_'),
                "KEBAB_CASE" => out.push('-'),
                // The old two-pass form capitalized only the first scalar
                // of the lowercase word, even if a mapping expands.
                _ => {
                    if let Some(first) = lower.next() {
                        out.extend(first.to_uppercase())
                    }
                }
            }
        }
        out.extend(lower);
        previous = Some(c);
    }
    out
}

// ---------------------------------------------------------------------------
// FORMAT
// ---------------------------------------------------------------------------

/// Widest field and longest precision FORMAT writes.
const MAX_FORMAT_WIDTH: usize = 255;

/// `%[n$][flags][width][.precision]` of one conversion.
#[derive(Default)]
struct Spec {
    /// `n$`: the argument to take, from 1.
    arg: Option<usize>,
    left: bool,
    plus: bool,
    space: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
}

impl Spec {
    fn parse(text: &str) -> Option<Self> {
        let mut spec = Self::default();
        let mut rest = text;
        let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
        // `n$` first: digits are otherwise a zero flag and a width.
        let n = digits(rest);
        if n > 0 && rest[n..].starts_with('$') {
            spec.arg = Some(rest[..n].parse().ok().filter(|a| *a >= 1)?);
            rest = &rest[n + 1..];
        }
        loop {
            match rest.bytes().next() {
                Some(b'-') => spec.left = true,
                Some(b'+') => spec.plus = true,
                Some(b' ') => spec.space = true,
                Some(b'0') => spec.zero = true,
                _ => break,
            }
            rest = &rest[1..];
        }
        let n = digits(rest);
        if n > 0 {
            spec.width = rest[..n].parse().ok().filter(|w| *w <= MAX_FORMAT_WIDTH)?;
            rest = &rest[n..];
        }
        if let Some(after) = rest.strip_prefix('.') {
            let n = digits(after);
            spec.precision = Some(if n == 0 {
                0
            } else {
                after[..n].parse().ok().filter(|p| *p <= MAX_FORMAT_WIDTH)?
            });
            rest = &after[n..];
        }
        rest.is_empty().then_some(spec)
    }

    /// `sign` and `body` in a field of the width asked for.
    fn write(&self, out: &mut String, sign: &str, body: &str, number: bool) {
        let fill = self
            .width
            .saturating_sub(sign.chars().count() + body.chars().count());
        if self.left {
            out.push_str(sign);
            out.push_str(body);
            out.extend(std::iter::repeat_n(' ', fill));
        } else if self.zero && number {
            out.push_str(sign);
            out.extend(std::iter::repeat_n('0', fill));
            out.push_str(body);
        } else {
            out.extend(std::iter::repeat_n(' ', fill));
            out.push_str(sign);
            out.push_str(body);
        }
    }

    fn sign(&self, negative: bool) -> &'static str {
        if negative {
            "-"
        } else if self.plus {
            "+"
        } else if self.space {
            " "
        } else {
            ""
        }
    }
}

/// A number as an integer, the way `%d` reads it: a float loses its
/// fraction. `(negative, magnitude)`.
fn whole_number(conv: char, v: &Value) -> DbResult<(bool, u128)> {
    let Value::Number(n) = v else {
        return Err(err(format!(
            "FORMAT: %{conv} takes a number, not {}",
            super::misc::type_name(v)
        )));
    };
    if let Some(i) = n.as_i64() {
        return Ok((i < 0, u128::from(i.unsigned_abs())));
    }
    if let Some(u) = n.as_u64() {
        return Ok((false, u128::from(u)));
    }
    match n.as_f64().filter(|f| f.is_finite()) {
        Some(f) if f.abs() < 1e38 => Ok((f < 0.0 && f.trunc() != 0.0, f.abs().trunc() as u128)),
        _ => Err(err(format!("FORMAT: %{conv} cannot write {n}"))),
    }
}

/// `1.234560e+03`, as C writes `%e` (Rust writes `1.23456e3`).
fn scientific(f: f64, precision: usize, upper: bool) -> String {
    let text = format!("{f:.precision$e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let e = if upper { 'E' } else { 'e' };
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}{e}{sign}{:02}", exponent.abs())
}

/// `FORMAT(template, values…)`: the template with each `%` conversion
/// replaced by the next value, as `printf` writes it.
///
/// `%s` any value as text, `%d` an integer, `%f` a decimal number (6
/// decimals, `%.2f` for 2), `%e` scientific, `%x` `%X` `%o` `%b`
/// hexadecimal, octal and binary, `%%` a percent sign. Between `%` and the
/// letter: `-` (left-align), `0` (pad with zeros), `+` or a space (sign of
/// positive numbers), a width, `.precision` (decimals of a number, least
/// digits of an integer, most characters of a text), and `n$` to take the
/// n-th value whatever the order (`%2$s`). A null value writes nothing, as
/// in CONCAT.
fn format(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "FORMAT";
    let template = match args.first() {
        None => {
            return Err(err(format!(
                "{NAME} requires a template and the values it takes"
            )))
        }
        Some(Value::Null) => return Ok(Value::Null),
        Some(Value::String(s)) => s,
        Some(other) => {
            return Err(err(format!(
                "{NAME}: the template must be text, not {}",
                super::misc::type_name(other)
            )))
        }
    };
    let values = &args[1..];
    let mut out = String::with_capacity(template.len() + 16);
    let mut next = 0;
    let mut rest = template.as_str();
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('%') {
            out.push('%');
            rest = after;
            continue;
        }
        // Up to the letter of the conversion.
        let Some((len, conv)) = rest.char_indices().find(|(_, c)| c.is_alphabetic()) else {
            return Err(err(format!(
                "{NAME}: '%{rest}' is not a conversion (write %% for a percent sign)"
            )));
        };
        let Some(spec) = Spec::parse(&rest[..len]) else {
            return Err(err(format!(
                "{NAME}: '%{}{conv}' is not a conversion (flags - + 0 or a space, a width and \
                 a .precision of {MAX_FORMAT_WIDTH} at most, n$ from 1)",
                &rest[..len]
            )));
        };
        rest = &rest[len + conv.len_utf8()..];
        let index = match spec.arg {
            Some(n) => n - 1,
            None => {
                next += 1;
                next - 1
            }
        };
        let Some(value) = values.get(index) else {
            return Err(err(format!(
                "{NAME}: the template needs {} value{}, {} given",
                index + 1,
                if index == 0 { "" } else { "s" },
                values.len()
            )));
        };
        if value.is_null() {
            spec.write(&mut out, "", "", false);
            continue;
        }
        match conv {
            's' => {
                let text = stringify(value);
                match spec.precision {
                    Some(most) if text.chars().count() > most => {
                        let cut: String = text.chars().take(most).collect();
                        spec.write(&mut out, "", &cut, false);
                    }
                    _ => spec.write(&mut out, "", &text, false),
                }
            }
            'd' | 'i' | 'x' | 'X' | 'o' | 'b' => {
                let (negative, magnitude) = whole_number(conv, value)?;
                let digits = match conv {
                    'x' => format!("{magnitude:x}"),
                    'X' => format!("{magnitude:X}"),
                    'o' => format!("{magnitude:o}"),
                    'b' => format!("{magnitude:b}"),
                    _ => magnitude.to_string(),
                };
                // A precision is the least number of digits; as in C, `.0`
                // writes no digit for 0 and a precision turns the 0 flag off.
                let digits = match spec.precision {
                    Some(0) if magnitude == 0 => String::new(),
                    Some(least) if digits.len() < least => format!("{digits:0>least$}"),
                    _ => digits,
                };
                let zero_fill = spec.precision.is_none();
                spec.write(&mut out, spec.sign(negative), &digits, zero_fill);
            }
            'f' | 'F' | 'e' | 'E' => {
                let Some(f) = value.as_f64().filter(|f| f.is_finite()) else {
                    return Err(err(format!(
                        "{NAME}: %{conv} takes a number, not {}",
                        super::misc::type_name(value)
                    )));
                };
                let precision = spec.precision.unwrap_or(6);
                let body = match conv {
                    'f' | 'F' => format!("{:.precision$}", f.abs()),
                    _ => scientific(f.abs(), precision, conv == 'E'),
                };
                spec.write(&mut out, spec.sign(f < 0.0), &body, true);
            }
            other => {
                return Err(err(format!(
                    "{NAME}: unknown conversion %{other} (known: s d i f F e E x X o b, and %%)"
                )))
            }
        }
    }
    out.push_str(rest);
    Ok(Value::String(out))
}

// ---------------------------------------------------------------------------
// NUMBER_TO_WORDS
// ---------------------------------------------------------------------------

/// The language a number is written in. French counts differently in
/// Belgium (septante, nonante) and in Switzerland (and huitante).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    English,
    French,
    Belgian,
    Swiss,
}

impl Language {
    fn parse(tag: &str) -> Option<Self> {
        let tag = tag.to_ascii_lowercase().replace('_', "-");
        Some(match tag.as_str() {
            "fr-be" => Self::Belgian,
            "fr-ch" => Self::Swiss,
            t if t == "fr" || t.starts_with("fr-") => Self::French,
            t if t == "en" || t.starts_with("en-") => Self::English,
            _ => return None,
        })
    }

    fn french(self) -> bool {
        self != Self::English
    }
}

const EN_SMALL: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const EN_TENS: [&str; 10] = [
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];
const EN_SCALES: [(u64, &str); 5] = [
    (1_000_000_000_000_000, "quadrillion"),
    (1_000_000_000_000, "trillion"),
    (1_000_000_000, "billion"),
    (1_000_000, "million"),
    (1_000, "thousand"),
];

fn en_below_1000(n: u64) -> String {
    let (hundreds, rest) = (n / 100, n % 100);
    let mut out = String::new();
    if hundreds > 0 {
        out.push_str(EN_SMALL[hundreds as usize]);
        out.push_str(" hundred");
    }
    if rest > 0 {
        if !out.is_empty() {
            out.push(' ');
        }
        if rest < 20 {
            out.push_str(EN_SMALL[rest as usize]);
        } else {
            out.push_str(EN_TENS[(rest / 10) as usize]);
            if rest % 10 > 0 {
                out.push('-');
                out.push_str(EN_SMALL[(rest % 10) as usize]);
            }
        }
    }
    out
}

fn en_integer(n: u64) -> String {
    if n == 0 {
        return "zero".to_string();
    }
    let mut parts = Vec::new();
    let mut rest = n;
    for (scale, name) in EN_SCALES {
        let count = rest / scale;
        rest %= scale;
        if count > 0 {
            parts.push(format!("{} {name}", en_below_1000(count)));
        }
    }
    if rest > 0 {
        parts.push(en_below_1000(rest));
    }
    parts.join(" ")
}

const FR_SMALL: [&str; 17] = [
    "zéro", "un", "deux", "trois", "quatre", "cinq", "six", "sept", "huit", "neuf", "dix", "onze",
    "douze", "treize", "quatorze", "quinze", "seize",
];
const FR_TENS: [&str; 7] = [
    "",
    "dix",
    "vingt",
    "trente",
    "quarante",
    "cinquante",
    "soixante",
];
/// The long scale: a billion is a million millions.
const FR_SCALES: [(u64, &str); 4] = [
    (1_000_000_000_000_000, "billiard"),
    (1_000_000_000_000, "billion"),
    (1_000_000_000, "milliard"),
    (1_000_000, "million"),
];

/// 1 to 99. `last`: nothing follows but a noun (`quatre-vingts`, and
/// `quatre-vingts millions`, but `quatre-vingt mille`).
fn fr_below_100(n: u64, last: bool, language: Language) -> String {
    match n {
        0..=16 => FR_SMALL[n as usize].to_string(),
        17..=19 => format!("dix-{}", FR_SMALL[(n - 10) as usize]),
        _ => {
            let (tens, unit) = (n / 10, n % 10);
            // The word of the tens, and what is counted on top of it:
            // soixante-dix is sixty and ten, quatre-vingt-onze eighty and
            // eleven.
            let (base, rest) = match tens {
                7 if language == Language::French => ("soixante", 10 + unit),
                7 => ("septante", unit),
                8 if language == Language::Swiss => ("huitante", unit),
                8 => ("quatre-vingt", unit),
                9 if language == Language::French => ("quatre-vingt", 10 + unit),
                9 => ("nonante", unit),
                _ => (FR_TENS[tens as usize], unit),
            };
            let eighty = base == "quatre-vingt";
            match rest {
                0 if eighty && last => "quatre-vingts".to_string(),
                0 => base.to_string(),
                1 if !eighty => format!("{base} et un"),
                11 if !eighty => format!("{base} et onze"),
                rest => format!("{base}-{}", fr_below_100(rest, false, language)),
            }
        }
    }
}

/// 1 to 999; `last` as [`fr_below_100`] (`deux cents`, `deux cent mille`).
fn fr_below_1000(n: u64, last: bool, language: Language) -> String {
    let (hundreds, rest) = (n / 100, n % 100);
    let mut out = String::new();
    if hundreds > 0 {
        if hundreds > 1 {
            out.push_str(FR_SMALL[hundreds as usize]);
            out.push(' ');
        }
        out.push_str("cent");
        if hundreds > 1 && rest == 0 && last {
            out.push('s');
        }
    }
    if rest > 0 {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&fr_below_100(rest, last, language));
    }
    out
}

fn fr_integer(n: u64, language: Language) -> String {
    if n == 0 {
        return "zéro".to_string();
    }
    let mut parts = Vec::new();
    let mut rest = n;
    for (scale, name) in FR_SCALES {
        let count = rest / scale;
        rest %= scale;
        if count > 0 {
            let plural = if count > 1 { "s" } else { "" };
            parts.push(format!(
                "{} {name}{plural}",
                fr_below_1000(count, true, language)
            ));
        }
    }
    let thousands = rest / 1000;
    rest %= 1000;
    match thousands {
        0 => {}
        1 => parts.push("mille".to_string()),
        // Before `mille`, vingt and cent take no s.
        n => parts.push(format!("{} mille", fr_below_1000(n, false, language))),
    }
    if rest > 0 {
        parts.push(fr_below_1000(rest, true, language));
    }
    parts.join(" ")
}

fn integer_words(n: u64, language: Language) -> String {
    if language.french() {
        fr_integer(n, language)
    } else {
        en_integer(n)
    }
}

/// A currency NUMBER_TO_WORDS names: its unit and its hundredth, singular
/// and plural, in English and in French.
struct Currency {
    code: &'static str,
    en: [&'static str; 4],
    fr: [&'static str; 4],
    /// The French unit is feminine (une livre).
    feminine: bool,
}

const CURRENCIES: &[Currency] = &[
    Currency {
        code: "EUR",
        en: ["euro", "euros", "cent", "cents"],
        fr: ["euro", "euros", "centime", "centimes"],
        feminine: false,
    },
    Currency {
        code: "USD",
        en: ["dollar", "dollars", "cent", "cents"],
        fr: ["dollar", "dollars", "cent", "cents"],
        feminine: false,
    },
    Currency {
        code: "GBP",
        en: ["pound", "pounds", "penny", "pence"],
        fr: ["livre sterling", "livres sterling", "penny", "pence"],
        feminine: true,
    },
    Currency {
        code: "CHF",
        en: ["Swiss franc", "Swiss francs", "centime", "centimes"],
        fr: ["franc suisse", "francs suisses", "centime", "centimes"],
        feminine: false,
    },
    Currency {
        code: "CAD",
        en: ["Canadian dollar", "Canadian dollars", "cent", "cents"],
        fr: ["dollar canadien", "dollars canadiens", "cent", "cents"],
        feminine: false,
    },
];

/// Largest whole part NUMBER_TO_WORDS writes (below a trillion millions).
const MAX_WORDS: u64 = 999_999_999_999_999_999;
/// Most decimals it reads out.
const MAX_DECIMALS: usize = 30;

/// `NUMBER_TO_WORDS(number, [locale], [currency])`: the number in letters,
/// in English (`"en"`, the default) or French (`"fr"`, `"fr-BE"` and
/// `"fr-CH"` for septante, huitante, nonante) — what an invoice, a cheque
/// or a contract writes next to the figures.
///
/// With a currency (`"EUR"`, `"USD"`, `"GBP"`, `"CHF"`, `"CAD"`) the number
/// is an amount, rounded to the hundredth: `deux cents euros et cinquante
/// centimes`. Without one, decimals are read after `point` or `virgule`.
/// The number may be a decimal given as text (`"1234.50"`), read without a
/// float in between.
fn number_to_words(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "NUMBER_TO_WORDS";
    if args.is_empty() || args.len() > 3 {
        return Err(err(format!(
            "{NAME} requires 1-3 arguments: number, [locale], [currency]"
        )));
    }
    // The number as its decimal digits.
    let digits = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            (_, _, Some(f)) if f.is_finite() => f.to_string(),
            _ => return Err(err(format!("{NAME}: {n} is not a number to write"))),
        },
        Value::String(s) => match super::decimal::text_to_decimal(s) {
            Some(d) => d.to_string(),
            None => {
                return Err(err(format!(
                    "{NAME}: '{s}' is neither a number nor a decimal (like \"19.90\")"
                )))
            }
        },
        other => {
            return Err(err(format!(
                "{NAME}: the first argument must be a number or a decimal as text, not {}",
                super::misc::type_name(other)
            )))
        }
    };
    let language = match args.get(1) {
        None | Some(Value::Null) => Language::English,
        Some(Value::String(tag)) => Language::parse(tag).ok_or_else(|| {
            err(format!(
                "{NAME}: unknown locale '{tag}' (known: en, fr, fr-BE, fr-CH)"
            ))
        })?,
        Some(_) => return Err(err(format!("{NAME}: the locale is text, like \"fr\""))),
    };
    let currency = match args.get(2) {
        None | Some(Value::Null) => None,
        Some(Value::String(code)) => Some(
            CURRENCIES
                .iter()
                .find(|c| c.code.eq_ignore_ascii_case(code))
                .ok_or_else(|| {
                    err(format!(
                        "{NAME}: unknown currency '{code}' (known: EUR, USD, GBP, CHF, CAD)"
                    ))
                })?,
        ),
        Some(_) => return Err(err(format!("{NAME}: the currency is text, like \"EUR\""))),
    };

    // An amount is rounded to the hundredth, halves away from zero.
    let digits = match currency {
        Some(_) => {
            let exact: rust_decimal::Decimal = digits
                .parse()
                .map_err(|_| err(format!("{NAME}: {digits} is out of range")))?;
            exact
                .round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
                .to_string()
        }
        None => digits,
    };
    let (negative, digits) = match digits.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, digits.as_str()),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let whole: u64 = whole
        .parse()
        .ok()
        .filter(|w| *w <= MAX_WORDS)
        .ok_or_else(|| {
            err(format!(
                "{NAME}: writes numbers below a billion billions, not {digits}"
            ))
        })?;
    let fraction = fraction.trim_end_matches('0');
    if fraction.len() > MAX_DECIMALS {
        return Err(err(format!(
            "{NAME}: reads {MAX_DECIMALS} decimals at most"
        )));
    }
    let french = language.french();

    let mut words = match currency {
        Some(currency) => {
            let names = if french { currency.fr } else { currency.en };
            // "1.5" is fifty hundredths.
            let hundredths: u64 = format!("{fraction:0<2}").parse().unwrap_or(0);
            // French counts one and a half as singular; English only one.
            let plural = |n: u64| if french { n >= 2 } else { n != 1 };
            let mut unit_words = integer_words(whole, language);
            if french && currency.feminine && unit_words.ends_with("un") {
                unit_words.push('e');
            }
            let unit = names[usize::from(plural(whole))];
            // "un million d'euros", "deux milliards de dollars".
            let link = if french && whole > 0 && whole.is_multiple_of(1_000_000) {
                if unit.starts_with(['a', 'e', 'i', 'o', 'u']) {
                    " d'"
                } else {
                    " de "
                }
            } else {
                " "
            };
            let mut out = format!("{unit_words}{link}{unit}");
            if hundredths > 0 {
                out.push_str(if french { " et " } else { " and " });
                out.push_str(&integer_words(hundredths, language));
                out.push(' ');
                out.push_str(names[2 + usize::from(plural(hundredths))]);
            }
            out
        }
        None => {
            let mut out = integer_words(whole, language);
            if !fraction.is_empty() {
                out.push_str(if french { " virgule" } else { " point" });
                let zeros = fraction.len() - fraction.trim_start_matches('0').len();
                let significant = &fraction[zeros..];
                // French reads short decimals as a number (trois virgule
                // quatorze), after their zeros; English digit by digit.
                let as_number = french && significant.len() <= 3;
                let spelled = if as_number { zeros } else { fraction.len() };
                for digit in fraction[..spelled].bytes() {
                    out.push(' ');
                    out.push_str(&integer_words(u64::from(digit - b'0'), language));
                }
                if as_number {
                    out.push(' ');
                    out.push_str(&integer_words(significant.parse().unwrap_or(0), language));
                }
            }
            out
        }
    };
    if negative && (whole > 0 || !fraction.is_empty()) {
        words.insert_str(0, if french { "moins " } else { "minus " });
    }
    Ok(Value::String(words))
}

// ---------------------------------------------------------------------------
// REGEX_COUNT
// ---------------------------------------------------------------------------

/// `REGEX_COUNT(text, pattern, [caseInsensitive])`: how many times the
/// pattern matches in the text, matches not overlapping: the length of
/// what REGEX_MATCHES returns, empty matches included. Null for a null
/// text or pattern.
fn regex_count(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "REGEX_COUNT";
    if args.len() < 2 || args.len() > 3 {
        return Err(err(format!(
            "{NAME} requires 2-3 arguments: text, pattern, [caseInsensitive]"
        )));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    let (Value::String(text), Value::String(pattern)) = (&args[0], &args[1]) else {
        return Err(err(format!(
            "{NAME}: the text and the pattern must be text"
        )));
    };
    // As many as REGEX_MATCHES returns: a pattern that matches nothing
    // at all (the empty one, `x*`) is found between every two characters.
    let insensitive = args.get(2).and_then(Value::as_bool).unwrap_or(false);
    let re = cached_regex_with(pattern, insensitive, RegexKind::Regex)?;
    Ok(Value::from(re.find_iter(text).count()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    fn text(name: &str, args: &[Value]) -> String {
        call(name, args).as_str().unwrap().to_string()
    }

    // --- TEXT_CHUNK ---

    fn chunks(args: &[Value]) -> Vec<String> {
        call("TEXT_CHUNK", args)
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn chunk_prefers_paragraphs_then_sentences_then_words() {
        let doc = "First paragraph, one sentence.\n\nSecond paragraph. It has two sentences.";
        // The paragraph break is in the second half of the first 40.
        assert_eq!(
            chunks(&[json!(doc), json!(40)]),
            vec![
                "First paragraph, one sentence.",
                "Second paragraph. It has two sentences."
            ]
        );
        // No paragraph in reach: the sentence.
        assert_eq!(
            chunks(&[
                json!("One two three. Four five six seven eight."),
                json!(20)
            ]),
            vec!["One two three.", "Four five six seven", "eight."]
        );
        // No sentence: the word.
        assert_eq!(
            chunks(&[json!("alpha beta gamma delta"), json!(12)]),
            vec!["alpha beta", "gamma delta"]
        );
        // One long word: cut where the size says.
        assert_eq!(
            chunks(&[json!("abcdefghij"), json!(4)]),
            vec!["abcd", "efgh", "ij"]
        );
        // A word that fits in a piece is not cut because the only space
        // is in the first half of the piece.
        assert_eq!(
            chunks(&[json!("ab abcdefgh xy"), json!(8)]),
            vec!["ab", "abcdefgh", "xy"]
        );
        // A sentence that ends exactly in the middle ends the piece.
        assert_eq!(
            chunks(&[json!("abcd. efgh ijkl"), json!(10)]),
            vec!["abcd.", "efgh ijkl"]
        );
    }

    #[test]
    fn chunk_overlap_leaves_room_for_the_next_word() {
        // After "gamma delta", repeating "delta" would leave no room for
        // "epsilon": the piece starts at "epsilon", whole.
        assert_eq!(
            chunks(&[
                json!("alpha beta gamma delta epsilon zeta"),
                json!(12),
                json!(6)
            ]),
            vec!["alpha beta", "beta gamma", "gamma delta", "epsilon zeta"]
        );
        // No word is cut and no piece only repeats the one before, for
        // any overlap, as long as every word fits in a piece.
        let doc = "alpha beta gamma delta epsilon zeta omega theta iota kappa lambda";
        let words: Vec<&str> = doc.split(' ').collect();
        for size in [7, 9, 12, 16, 30] {
            for overlap in 0..size {
                let parts = chunks(&[json!(doc), json!(size), json!(overlap)]);
                for (i, part) in parts.iter().enumerate() {
                    assert!(part.chars().count() <= size, "{size}/{overlap}: {parts:?}");
                    assert!(
                        part.split(' ').all(|w| words.contains(&w)),
                        "{size}/{overlap}: {parts:?}"
                    );
                    if i > 0 {
                        assert!(
                            !parts[i - 1].ends_with(part.as_str()),
                            "{size}/{overlap}: {parts:?}"
                        );
                    }
                }
                assert_eq!(parts.last().map(|p| p.ends_with("lambda")), Some(true));
            }
        }
    }

    #[test]
    fn chunk_sizes_are_respected_and_nothing_is_lost() {
        let doc = "Le vieux port s'éveille. Les pêcheurs rentrent, chargés de sardines ; \
                   les mouettes crient.\nPlus loin, la criée ouvre ses portes : on y vend \
                   le poisson du jour. Été comme hiver, à l'aube.\n\nFin."
            .repeat(7);
        for size in [1, 2, 7, 30, 64, 200, 5000] {
            let parts = chunks(&[json!(doc), json!(size)]);
            assert!(parts.iter().all(|p| p.chars().count() <= size), "{size}");
            assert!(parts.iter().all(|p| !p.trim().is_empty() && p.trim() == p));
            // Without overlap the pieces are the text, spaces apart.
            let squeeze = |s: &str| s.split_whitespace().collect::<String>();
            assert_eq!(squeeze(&parts.concat()), squeeze(&doc), "{size}");
        }
    }

    #[test]
    fn chunk_overlap_repeats_the_last_words() {
        let doc = "one two three four five six seven eight nine ten";
        let parts = chunks(&[json!(doc), json!(20), json!(8)]);
        assert_eq!(
            parts,
            vec![
                "one two three four",
                "four five six seven",
                "seven eight nine ten"
            ]
        );
        // Each piece starts with a whole word of the one before.
        for size in [10, 15, 25] {
            for overlap in [1, 4, 9] {
                let parts = chunks(&[json!(doc), json!(size), json!(overlap)]);
                assert!(parts.iter().all(|p| p.chars().count() <= size));
                assert!(parts
                    .iter()
                    .all(|p| p.split(' ').all(|w| doc.split(' ').any(|d| d == w))));
                assert_eq!(parts.last().unwrap().split(' ').next_back(), Some("ten"));
            }
        }
    }

    #[test]
    fn chunk_overlap_without_spaces_counts_characters() {
        // One long word: nothing to repeat but characters.
        assert_eq!(
            chunks(&[json!("abcdefghijklmnopqrstuvwxyz"), json!(10), json!(3)]),
            vec!["abcdefghij", "hijklmnopq", "opqrstuvwx", "vwxyz"]
        );
        // Without spaces a piece ends at a full-width full stop…
        let doc = "一二三四五。六七八九十。甲乙丙丁。";
        assert_eq!(
            chunks(&[json!(doc), json!(8)]),
            vec!["一二三四五。", "六七八九十。", "甲乙丙丁。"]
        );
        // … and the overlap is counted in characters.
        assert_eq!(
            chunks(&[json!(doc), json!(8), json!(2)]),
            vec!["一二三四五。", "五。六七八九十。", "十。甲乙丙丁。"]
        );
        // Between two words a last word longer than the overlap is not cut.
        assert_eq!(
            chunks(&[json!("alpha beta gamma delta"), json!(12), json!(2)]),
            vec!["alpha beta", "gamma delta"]
        );
    }

    #[test]
    fn chunk_edges_and_errors() {
        assert_eq!(call("TEXT_CHUNK", &[json!(""), json!(10)]), json!([]));
        assert_eq!(call("TEXT_CHUNK", &[json!("  \n "), json!(10)]), json!([]));
        assert_eq!(
            call("TEXT_CHUNK", &[json!("  short  "), json!(100)]),
            json!(["short"])
        );
        assert_eq!(call("TEXT_CHUNK", &[Value::Null, json!(10)]), Value::Null);
        assert!(evaluate("TEXT_CHUNK", &[json!("a")]).is_err());
        assert!(evaluate("TEXT_CHUNK", &[json!("a"), json!(0)]).is_err());
        assert!(evaluate("TEXT_CHUNK", &[json!("a"), json!(10), json!(10)]).is_err());
        assert!(evaluate("TEXT_CHUNK", &[json!(12), json!(10)]).is_err());
        assert!(evaluate("TEXT_CHUNK", &[json!("a"), json!("big")]).is_err());
    }

    // --- STRIP_HTML ---

    fn strip(html: &str) -> String {
        text("STRIP_HTML", &[json!(html)])
    }

    #[test]
    fn strip_html_gives_the_text() {
        assert_eq!(
            strip("<p>Hello <b>world</b></p><p>Bye</p>"),
            "Hello world\n\nBye"
        );
        assert_eq!(strip("a<br>b<br/>c"), "a\nb\nc");
        assert_eq!(strip("<ul><li>one</li><li>two</li></ul>"), "one\ntwo");
        assert_eq!(
            strip("<table><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table>"),
            "a b\nc d"
        );
        assert_eq!(
            strip("<h1>Title</h1>\n<div>Body\n text</div>"),
            "Title\n\nBody text"
        );
        assert_eq!(strip("  several\n   spaces\there  "), "several spaces here");
        assert_eq!(strip("plain"), "plain");
        assert_eq!(strip(""), "");
    }

    #[test]
    fn strip_html_drops_what_is_not_shown() {
        assert_eq!(
            strip("<script>alert(1)</script>ok<style>p { color: red }</style>"),
            "ok"
        );
        assert_eq!(
            strip("<SCRIPT type='x'>if (a < b) {}</SCRIPT>shown"),
            "shown"
        );
        assert_eq!(strip("<!-- hidden <b> -->shown"), "shown");
        assert_eq!(strip("<a href=\"x>y\" title='>'>link</a>"), "link");
        assert_eq!(strip("<!DOCTYPE html><html><body>x</body></html>"), "x");
        // Never closed: the rest goes with it.
        assert_eq!(strip("hello <b"), "hello");
        assert_eq!(strip("a <script>never closed"), "a");
        assert_eq!(strip("a <!-- never closed"), "a");
    }

    #[test]
    fn strip_html_reads_character_references() {
        assert_eq!(
            strip("caf&eacute; &#233; &#xE9; &euro;5&nbsp;!"),
            "café é é €5 !"
        );
        assert_eq!(strip("1 < 2 &amp; 3 &gt; 2"), "1 < 2 & 3 > 2");
        // The result is text: a reference to a tag is that tag's text.
        assert_eq!(strip("&lt;script&gt;"), "<script>");
        // Not references: left as they are.
        assert_eq!(strip("&foo; & &#xZZ; &amp"), "&foo; & &#xZZ; &amp");
        assert_eq!(strip("&laquo;&nbsp;oui&nbsp;&raquo;"), "« oui »");
    }

    #[test]
    fn strip_html_nulls_and_errors() {
        assert_eq!(call("STRIP_HTML", &[Value::Null]), Value::Null);
        assert!(evaluate("STRIP_HTML", &[json!(1)]).is_err());
        assert!(evaluate("STRIP_HTML", &[]).is_err());
    }

    // --- JARO_WINKLER ---

    fn jw(a: &str, b: &str) -> f64 {
        call("JARO_WINKLER", &[json!(a), json!(b)])
            .as_f64()
            .unwrap()
    }

    #[test]
    fn jaro_matches_greedy_window_search() {
        fn reference(a: &[char], b: &[char]) -> f64 {
            if a.is_empty() && b.is_empty() {
                return 1.0;
            }
            if a.is_empty() || b.is_empty() {
                return 0.0;
            }
            // Two characters match when equal and no further apart than this.
            let reach = (a.len().max(b.len()) / 2).saturating_sub(1);
            let mut taken = vec![false; b.len()];
            let mut matched = Vec::with_capacity(a.len());
            for (i, c) in a.iter().enumerate() {
                let lo = i.saturating_sub(reach);
                let hi = (i + reach + 1).min(b.len());
                if let Some(j) = (lo..hi).find(|j| !taken[*j] && b[*j] == *c) {
                    taken[j] = true;
                    matched.push(*c);
                }
            }
            if matched.is_empty() {
                return 0.0;
            }
            let others = b.iter().zip(&taken).filter(|(_, t)| **t).map(|(c, _)| *c);
            let swapped = matched
                .iter()
                .zip(others)
                .filter(|(x, y)| **x != *y)
                .count()
                / 2;
            let m = matched.len() as f64;
            (m / a.len() as f64 + m / b.len() as f64 + (m - swapped as f64) / m) / 3.0
        }

        let mut seed = 777_u32;
        let mut word = |n| {
            (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    ['a', 'a', 'é', '猫', '🍐', 'b', 'a', 'c'][(seed >> 29) as usize]
                })
                .collect::<Vec<_>>()
        };
        for n in 0..96 {
            for m in [0, 1, 7, n, 127] {
                let (a, b) = (word(n), word(m));
                assert_eq!(jaro(&a, &b), reference(&a, &b));
                assert_eq!(jaro(&b, &a), reference(&b, &a));
            }
        }
    }

    #[test]
    fn identifier_expanding_case_and_acronyms() {
        assert_eq!(
            identifier_case("HTMLParser_İx-ßa", "CAMEL_CASE"),
            "htmlParserI\u{307}xSSa"
        );
        assert_eq!(
            identifier_case("HTTPServer2ID", "SNAKE_CASE"),
            "http_server2_id"
        );
        assert_eq!(identifier_case("  ab_猫--Τι ", "KEBAB_CASE"), "ab-猫-τι");
    }

    #[test]
    fn jaro_winkler_known_values() {
        assert!((jw("MARTHA", "MARHTA") - 0.961_111).abs() < 1e-6);
        assert!((jw("DIXON", "DICKSONX") - 0.813_333).abs() < 1e-6);
        assert!((jw("DWAYNE", "DUANE") - 0.84).abs() < 1e-6);
        // No shared beginning: the plain Jaro measure.
        assert!((jw("CRATE", "TRACE") - 0.733_333).abs() < 1e-6);
        assert_eq!(jw("same", "same"), 1.0);
        assert_eq!(jw("", ""), 1.0);
        assert_eq!(jw("abc", ""), 0.0);
        assert_eq!(jw("abc", "xyz"), 0.0);
        // Symmetric.
        assert_eq!(jw("DIXON", "DICKSONX"), jw("DICKSONX", "DIXON"));
        // Characters, not bytes.
        assert!(jw("Zoë", "Zoé") > 0.8);
    }

    #[test]
    fn jaro_winkler_weight_nulls_and_errors() {
        // Without the prefix bonus: Jaro.
        let plain = call(
            "JARO_WINKLER",
            &[json!("MARTHA"), json!("MARHTA"), json!(0)],
        );
        assert!((plain.as_f64().unwrap() - 0.944_444).abs() < 1e-6);
        assert_eq!(
            call("JARO_WINKLER", &[Value::Null, json!("a")]),
            Value::Null
        );
        assert!(evaluate("JARO_WINKLER", &[json!("a")]).is_err());
        assert!(evaluate("JARO_WINKLER", &[json!("a"), json!(1)]).is_err());
        assert!(evaluate("JARO_WINKLER", &[json!("a"), json!("b"), json!(0.5)]).is_err());
        let long = "x".repeat(MAX_JARO_CHARS + 1);
        assert!(evaluate("JARO_WINKLER", &[json!(long), json!("x")]).is_err());
    }

    // --- cases ---

    #[test]
    fn case_conversions() {
        for (input, snake, camel, kebab) in [
            ("fooBar", "foo_bar", "fooBar", "foo-bar"),
            ("FooBar", "foo_bar", "fooBar", "foo-bar"),
            ("foo_bar", "foo_bar", "fooBar", "foo-bar"),
            ("foo-bar baz", "foo_bar_baz", "fooBarBaz", "foo-bar-baz"),
            ("HTTPServer", "http_server", "httpServer", "http-server"),
            (
                "XMLHttpRequest",
                "xml_http_request",
                "xmlHttpRequest",
                "xml-http-request",
            ),
            ("sha256Hash", "sha256_hash", "sha256Hash", "sha256-hash"),
            ("HTML5Parser", "html5_parser", "html5Parser", "html5-parser"),
            (
                "  Hello,   World! ",
                "hello_world",
                "helloWorld",
                "hello-world",
            ),
            ("ÉtéChaud", "été_chaud", "étéChaud", "été-chaud"),
            (
                "user.first_name",
                "user_first_name",
                "userFirstName",
                "user-first-name",
            ),
            ("ID", "id", "id", "id"),
            ("", "", "", ""),
            ("--", "", "", ""),
        ] {
            assert_eq!(text("SNAKE_CASE", &[json!(input)]), snake, "{input}");
            assert_eq!(text("CAMEL_CASE", &[json!(input)]), camel, "{input}");
            assert_eq!(text("KEBAB_CASE", &[json!(input)]), kebab, "{input}");
        }
        assert_eq!(call("SNAKE_CASE", &[Value::Null]), Value::Null);
        assert!(evaluate("CAMEL_CASE", &[json!(1)]).is_err());
        assert!(evaluate("KEBAB_CASE", &[]).is_err());
    }

    // --- FORMAT ---

    fn fmt(args: &[Value]) -> String {
        text("FORMAT", args)
    }

    #[test]
    fn format_conversions() {
        assert_eq!(
            fmt(&[json!("%s is %d years old"), json!("Ada"), json!(36)]),
            "Ada is 36 years old"
        );
        assert_eq!(fmt(&[json!("%.2f €"), json!(19.999)]), "20.00 €");
        assert_eq!(fmt(&[json!("%f"), json!(1.5)]), "1.500000");
        assert_eq!(
            fmt(&[json!("%05d|%5d|%-5d|"), json!(42), json!(42), json!(42)]),
            "00042|   42|42   |"
        );
        assert_eq!(
            fmt(&[json!("%+d %+d % d"), json!(5), json!(-5), json!(5)]),
            "+5 -5  5"
        );
        assert_eq!(fmt(&[json!("%08.3f"), json!(-5.14159)]), "-005.142");
        assert_eq!(
            fmt(&[
                json!("%x %X %o %b"),
                json!(255),
                json!(255),
                json!(8),
                json!(5)
            ]),
            "ff FF 10 101"
        );
        assert_eq!(fmt(&[json!("%e"), json!(1234.5678)]), "1.234568e+03");
        assert_eq!(fmt(&[json!("%.2E"), json!(0.00012)]), "1.20E-04");
        assert_eq!(fmt(&[json!("100%%")]), "100%");
        assert_eq!(fmt(&[json!("no conversion")]), "no conversion");
        // A float written as an integer loses its fraction; big integers
        // keep every digit.
        assert_eq!(fmt(&[json!("%d %d"), json!(3.99), json!(-3.99)]), "3 -3");
        assert_eq!(
            fmt(&[json!("%d"), json!(9_007_199_254_740_993_i64)]),
            "9007199254740993"
        );
        assert_eq!(fmt(&[json!("%.3d"), json!(7)]), "007");
        // As in C: a precision turns the 0 flag off, and `.0` writes no
        // digit for 0.
        assert_eq!(
            fmt(&[
                json!("[%08.4x][%06.3d][%-6.3d]"),
                json!(255),
                json!(-7),
                json!(7)
            ]),
            "[    00ff][  -007][007   ]"
        );
        assert_eq!(
            fmt(&[
                json!("[%.0d][%5.0x][%.0d][%.1d]"),
                json!(0),
                json!(0),
                json!(3),
                json!(0)
            ]),
            "[][     ][3][0]"
        );
    }

    #[test]
    fn format_text_and_positions() {
        assert_eq!(
            fmt(&[
                json!("[%5s][%-5s][%.2s]"),
                json!("ab"),
                json!("ab"),
                json!("abcdef")
            ]),
            "[   ab][ab   ][ab]"
        );
        assert_eq!(
            fmt(&[json!("%2$s, %1$s"), json!("Ada"), json!("Lovelace")]),
            "Lovelace, Ada"
        );
        assert_eq!(fmt(&[json!("%1$s %1$s"), json!("echo")]), "echo echo");
        assert_eq!(
            fmt(&[json!("%s %s %s"), json!(true), json!(2.0), json!([1, "a"])]),
            "true 2 [1,\"a\"]"
        );
        assert_eq!(fmt(&[json!("é%sè"), json!("ü")]), "éüè");
        // A null writes nothing, in a field of the width asked for.
        assert_eq!(
            fmt(&[
                json!("[%s][%d][%4.1f]"),
                Value::Null,
                Value::Null,
                Value::Null
            ]),
            "[][][    ]"
        );
        // More values than conversions: the rest is not used.
        assert_eq!(fmt(&[json!("%s"), json!("a"), json!("b")]), "a");
    }

    #[test]
    fn format_errors() {
        assert_eq!(call("FORMAT", &[Value::Null, json!(1)]), Value::Null);
        assert!(evaluate("FORMAT", &[]).is_err());
        assert!(evaluate("FORMAT", &[json!(12)]).is_err());
        // Too few values.
        assert!(evaluate("FORMAT", &[json!("%s %s"), json!("a")]).is_err());
        assert!(evaluate("FORMAT", &[json!("%3$s"), json!("a")]).is_err());
        // Not conversions.
        assert!(evaluate("FORMAT", &[json!("50%"), json!(1)]).is_err());
        assert!(evaluate("FORMAT", &[json!("%q"), json!(1)]).is_err());
        assert!(evaluate("FORMAT", &[json!("%0$s"), json!(1)]).is_err());
        assert!(evaluate("FORMAT", &[json!("%999d"), json!(1)]).is_err());
        assert!(evaluate("FORMAT", &[json!("%*d"), json!(1)]).is_err());
        // A number is wanted.
        assert!(evaluate("FORMAT", &[json!("%d"), json!("12")]).is_err());
        assert!(evaluate("FORMAT", &[json!("%f"), json!(true)]).is_err());
        assert!(evaluate("FORMAT", &[json!("%x"), json!([1])]).is_err());
    }

    // --- NUMBER_TO_WORDS ---

    fn fr(n: u64) -> String {
        text("NUMBER_TO_WORDS", &[json!(n), json!("fr")])
    }

    #[test]
    fn french_numbers() {
        for (n, words) in [
            (0, "zéro"),
            (1, "un"),
            (16, "seize"),
            (17, "dix-sept"),
            (20, "vingt"),
            (21, "vingt et un"),
            (22, "vingt-deux"),
            (61, "soixante et un"),
            (70, "soixante-dix"),
            (71, "soixante et onze"),
            (72, "soixante-douze"),
            (77, "soixante-dix-sept"),
            (80, "quatre-vingts"),
            (81, "quatre-vingt-un"),
            (90, "quatre-vingt-dix"),
            (91, "quatre-vingt-onze"),
            (99, "quatre-vingt-dix-neuf"),
            (100, "cent"),
            (101, "cent un"),
            (180, "cent quatre-vingts"),
            (200, "deux cents"),
            (201, "deux cent un"),
            (280, "deux cent quatre-vingts"),
            (1000, "mille"),
            (1001, "mille un"),
            (1100, "mille cent"),
            (2000, "deux mille"),
            (80_000, "quatre-vingt mille"),
            (200_000, "deux cent mille"),
            (1_000_000, "un million"),
            (2_000_000, "deux millions"),
            (80_000_000, "quatre-vingts millions"),
            (200_000_000, "deux cents millions"),
            (1_000_000_000, "un milliard"),
            (
                1_234_567,
                "un million deux cent trente-quatre mille cinq cent soixante-sept",
            ),
            (2_000_000_000_000, "deux billions"),
            (
                999_999,
                "neuf cent quatre-vingt-dix-neuf mille neuf cent quatre-vingt-dix-neuf",
            ),
        ] {
            assert_eq!(fr(n), words, "{n}");
        }
    }

    #[test]
    fn belgian_and_swiss_numbers() {
        let be = |n: u64| text("NUMBER_TO_WORDS", &[json!(n), json!("fr-BE")]);
        let ch = |n: u64| text("NUMBER_TO_WORDS", &[json!(n), json!("fr_CH")]);
        assert_eq!(be(70), "septante");
        assert_eq!(be(71), "septante et un");
        assert_eq!(be(80), "quatre-vingts");
        assert_eq!(be(81), "quatre-vingt-un");
        assert_eq!(be(90), "nonante");
        assert_eq!(be(91), "nonante et un");
        assert_eq!(be(99), "nonante-neuf");
        assert_eq!(ch(70), "septante");
        assert_eq!(ch(80), "huitante");
        assert_eq!(ch(81), "huitante et un");
        assert_eq!(ch(95), "nonante-cinq");
        assert_eq!(
            text("NUMBER_TO_WORDS", &[json!(91), json!("fr-FR")]),
            "quatre-vingt-onze"
        );
    }

    #[test]
    fn english_numbers() {
        let en = |n: u64| text("NUMBER_TO_WORDS", &[json!(n)]);
        assert_eq!(en(0), "zero");
        assert_eq!(en(13), "thirteen");
        assert_eq!(en(21), "twenty-one");
        assert_eq!(en(40), "forty");
        assert_eq!(en(100), "one hundred");
        assert_eq!(en(115), "one hundred fifteen");
        assert_eq!(en(1000), "one thousand");
        assert_eq!(
            en(1_234_567),
            "one million two hundred thirty-four thousand five hundred sixty-seven"
        );
        assert_eq!(en(1_000_000_000), "one billion");
        assert_eq!(
            text("NUMBER_TO_WORDS", &[json!(7), json!("en-GB")]),
            "seven"
        );
    }

    #[test]
    fn decimals_and_signs() {
        let w = |n: Value, locale: &str| text("NUMBER_TO_WORDS", &[n, json!(locale)]);
        assert_eq!(w(json!(12.5), "fr"), "douze virgule cinq");
        assert_eq!(w(json!(4.14), "fr"), "quatre virgule quatorze");
        assert_eq!(w(json!(0.05), "fr"), "zéro virgule zéro cinq");
        assert_eq!(
            w(json!(2.61828), "fr"),
            "deux virgule six un huit deux huit"
        );
        assert_eq!(w(json!(4.14), "en"), "four point one four");
        assert_eq!(w(json!(0.05), "en"), "zero point zero five");
        assert_eq!(w(json!(-7), "fr"), "moins sept");
        assert_eq!(w(json!(-0.5), "en"), "minus zero point five");
        assert_eq!(w(json!(2.0), "en"), "two");
        // A decimal as text keeps its digits; its trailing zeros say nothing.
        assert_eq!(
            w(json!("1234.50"), "en"),
            "one thousand two hundred thirty-four point five"
        );
        assert_eq!(w(json!("0.10"), "fr"), "zéro virgule un");
    }

    #[test]
    fn amounts() {
        let w = |n: Value, locale: &str, currency: &str| {
            text("NUMBER_TO_WORDS", &[n, json!(locale), json!(currency)])
        };
        assert_eq!(
            w(json!(1234.56), "fr", "EUR"),
            "mille deux cent trente-quatre euros et cinquante-six centimes"
        );
        assert_eq!(
            w(json!(200.5), "fr", "EUR"),
            "deux cents euros et cinquante centimes"
        );
        assert_eq!(w(json!(1), "fr", "EUR"), "un euro");
        assert_eq!(w(json!(0), "fr", "EUR"), "zéro euro");
        assert_eq!(w(json!(1.01), "fr", "eur"), "un euro et un centime");
        assert_eq!(
            w(json!(0.8), "fr", "EUR"),
            "zéro euro et quatre-vingts centimes"
        );
        assert_eq!(w(json!(1_000_000), "fr", "EUR"), "un million d'euros");
        assert_eq!(w(json!(2_000_000), "fr", "USD"), "deux millions de dollars");
        assert_eq!(
            w(json!(1_500_000), "fr", "EUR"),
            "un million cinq cent mille euros"
        );
        assert_eq!(w(json!(21), "fr", "GBP"), "vingt et une livres sterling");
        assert_eq!(w(json!(1), "fr", "GBP"), "une livre sterling");
        assert_eq!(w(json!(11), "fr", "GBP"), "onze livres sterling");
        assert_eq!(
            w(json!(81.5), "fr-CH", "CHF"),
            "huitante et un francs suisses et cinquante centimes"
        );
        assert_eq!(
            w(json!(1234.56), "en", "USD"),
            "one thousand two hundred thirty-four dollars and fifty-six cents"
        );
        assert_eq!(w(json!(1), "en", "EUR"), "one euro");
        assert_eq!(w(json!(0), "en", "EUR"), "zero euros");
        assert_eq!(w(json!(1.01), "en", "GBP"), "one pound and one penny");
        assert_eq!(w(json!(2.02), "en", "GBP"), "two pounds and two pence");
        assert_eq!(w(json!(-5), "en", "CAD"), "minus five Canadian dollars");
        // Rounded to the hundredth, halves away from zero; text is exact.
        assert_eq!(w(json!("19.995"), "en", "EUR"), "twenty euros");
        assert_eq!(w(json!("0.004"), "en", "EUR"), "zero euros");
        assert_eq!(w(json!("-0.004"), "en", "EUR"), "zero euros");
        assert_eq!(
            w(json!("1234.5"), "fr", "EUR"),
            "mille deux cent trente-quatre euros et cinquante centimes"
        );
    }

    #[test]
    fn number_to_words_nulls_and_errors() {
        assert_eq!(call("NUMBER_TO_WORDS", &[Value::Null]), Value::Null);
        assert!(evaluate("NUMBER_TO_WORDS", &[]).is_err());
        assert!(evaluate("NUMBER_TO_WORDS", &[json!("twelve")]).is_err());
        assert!(evaluate("NUMBER_TO_WORDS", &[json!([1])]).is_err());
        assert!(evaluate("NUMBER_TO_WORDS", &[json!(1), json!("de")]).is_err());
        assert!(evaluate("NUMBER_TO_WORDS", &[json!(1), json!("fr"), json!("JPY")]).is_err());
        assert!(evaluate("NUMBER_TO_WORDS", &[json!(1e30)]).is_err());
        assert_eq!(
            text("NUMBER_TO_WORDS", &[json!(999_999_999_999_999_999_u64)])
                .split(' ')
                .next(),
            Some("nine")
        );
    }

    // --- REGEX_COUNT ---

    #[test]
    fn regex_count() {
        let count = |args: &[Value]| call("REGEX_COUNT", args);
        assert_eq!(count(&[json!("a1b22c333"), json!("\\d+")]), json!(3));
        assert_eq!(count(&[json!("a1b22c333"), json!("\\d")]), json!(6));
        // Matches do not overlap.
        assert_eq!(count(&[json!("aaaa"), json!("aa")]), json!(2));
        assert_eq!(count(&[json!("Hello hello"), json!("hello")]), json!(1));
        assert_eq!(
            count(&[json!("Hello hello"), json!("hello"), json!(true)]),
            json!(2)
        );
        assert_eq!(count(&[json!("abc"), json!("x")]), json!(0));
        // An empty match counts, as REGEX_MATCHES returns it: before each
        // character and at the end.
        assert_eq!(count(&[json!("abc"), json!("")]), json!(4));
        assert_eq!(count(&[json!("abc"), json!("x*")]), json!(4));
        assert_eq!(count(&[Value::Null, json!("x")]), Value::Null);
        assert_eq!(count(&[json!("x"), Value::Null]), Value::Null);
        assert!(evaluate("REGEX_COUNT", &[json!("x")]).is_err());
        assert!(evaluate("REGEX_COUNT", &[json!("x"), json!("(")]).is_err());
        assert!(evaluate("REGEX_COUNT", &[json!(1), json!("x")]).is_err());
    }
}
