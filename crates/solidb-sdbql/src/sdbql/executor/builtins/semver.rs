//! Semantic versions (card #1065): `SEMVER_COMPARE(a, b)` and
//! `SEMVER_SATISFIES(version, range)`, ranges written as npm writes them
//! (`^1.2.3`, `~1.2`, `>=1.0.0 <2.0.0`, `1.x`, `1.2.3 - 2.0.0`, `a || b`).

use std::cmp::Ordering;

/// A parsed `MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]` (a leading `v` or `=`
/// allowed). Build metadata does not count in comparisons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<Ident>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ident {
    Num(u64),
    Text(String),
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Ident::Num(a), Ident::Num(b)) => a.cmp(b),
            (Ident::Num(_), Ident::Text(_)) => Ordering::Less,
            (Ident::Text(_), Ident::Num(_)) => Ordering::Greater,
            (Ident::Text(a), Ident::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    /// SemVer 2.0 precedence: numbers, then a version with a pre-release is
    /// lower than the same without one, identifiers compared one by one.
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn number(s: &str) -> Option<u64> {
    if s.is_empty() || (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    s.parse().ok()
}

fn prerelease(s: &str) -> Option<Vec<Ident>> {
    s.split('.')
        .map(|id| {
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                None
            } else if id.bytes().all(|b| b.is_ascii_digit()) {
                number(id).map(Ident::Num)
            } else {
                Some(Ident::Text(id.to_string()))
            }
        })
        .collect()
}

/// A full version; `None` when the text is not one.
pub fn parse(text: &str) -> Option<Version> {
    let t = text.trim();
    let t = t.strip_prefix(['v', 'V', '=']).unwrap_or(t);
    let t = t
        .split_once('+')
        .map_or(t, |(v, build)| if build.is_empty() { "" } else { v });
    let (core, pre) = match t.split_once('-') {
        Some((c, p)) => (c, prerelease(p)?),
        None => (t, Vec::new()),
    };
    let mut parts = core.split('.');
    let v = Version {
        major: number(parts.next()?)?,
        minor: number(parts.next()?)?,
        patch: number(parts.next()?)?,
        pre,
    };
    parts.next().is_none().then_some(v)
}

/// A version in a range: missing or `x` / `*` parts are wildcards.
struct Partial {
    major: Option<u64>,
    minor: Option<u64>,
    patch: Option<u64>,
    pre: Vec<Ident>,
}

fn partial(text: &str) -> Option<Partial> {
    let t = text.strip_prefix(['v', 'V']).unwrap_or(text);
    let t = t.split_once('+').map_or(t, |(v, _)| v);
    let (core, pre) = match t.split_once('-') {
        Some((c, p)) => (c, prerelease(p)?),
        None => (t, Vec::new()),
    };
    let mut nums = [None, None, None];
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut wild = false;
    for (i, p) in parts.iter().enumerate() {
        if matches!(*p, "x" | "X" | "*") {
            wild = true;
        } else if wild {
            return None;
        } else {
            nums[i] = Some(number(p)?);
        }
    }
    Some(Partial {
        major: nums[0],
        minor: nums[1],
        patch: nums[2],
        pre,
    })
}

fn v(major: u64, minor: u64, patch: u64) -> Version {
    Version {
        major,
        minor,
        patch,
        pre: Vec::new(),
    }
}

/// The lowest version a partial stands for, with its pre-release.
fn floor(p: &Partial) -> Version {
    Version {
        major: p.major.unwrap_or(0),
        minor: p.minor.unwrap_or(0),
        patch: p.patch.unwrap_or(0),
        pre: p.pre.clone(),
    }
}

/// The first version past what a partial covers (`1.2` → `1.3.0`), or
/// `None` for `*`.
fn ceiling(p: &Partial) -> Option<Version> {
    match (p.major, p.minor, p.patch) {
        (None, _, _) => None,
        (Some(m), None, _) => Some(v(m + 1, 0, 0)),
        (Some(m), Some(n), None) => Some(v(m, n + 1, 0)),
        (Some(m), Some(n), Some(p)) => Some(Version {
            major: m,
            minor: n,
            patch: p + 1,
            pre: vec![Ident::Num(0)],
        }),
    }
}

/// One comparator: `version op bound`.
#[derive(Debug)]
enum Cmp {
    Ge(Version),
    Gt(Version),
    Lt(Version),
    Le(Version),
}

impl Cmp {
    fn test(&self, x: &Version) -> bool {
        match self {
            Cmp::Ge(b) => x >= b,
            Cmp::Gt(b) => x > b,
            Cmp::Lt(b) => x < b,
            Cmp::Le(b) => x <= b,
        }
    }

    fn bound(&self) -> &Version {
        match self {
            Cmp::Ge(b) | Cmp::Gt(b) | Cmp::Lt(b) | Cmp::Le(b) => b,
        }
    }
}

/// The comparators one npm comparator stands for.
fn expand(op: &str, p: &Partial) -> Vec<Cmp> {
    let lo = floor(p);
    let exact = p.patch.is_some();
    match op {
        "^" => {
            let hi = match (p.major, p.minor, p.patch) {
                (None, _, _) => return vec![],
                (Some(m), _, _) if m > 0 => v(m + 1, 0, 0),
                (Some(0), None, _) => v(1, 0, 0),
                (Some(0), Some(n), _) if n > 0 => v(0, n + 1, 0),
                (Some(0), Some(0), None) => v(0, 1, 0),
                (Some(0), Some(0), Some(pt)) => v(0, 0, pt + 1),
                _ => unreachable!(),
            };
            vec![Cmp::Ge(lo), Cmp::Lt(hi)]
        }
        "~" => {
            let hi = match (p.major, p.minor) {
                (None, _) => return vec![],
                (Some(m), None) => v(m + 1, 0, 0),
                (Some(m), Some(n)) => v(m, n + 1, 0),
            };
            vec![Cmp::Ge(lo), Cmp::Lt(hi)]
        }
        ">=" => vec![Cmp::Ge(lo)],
        "<" => vec![Cmp::Lt(lo)],
        ">" if exact => vec![Cmp::Gt(lo)],
        ">" => ceiling(p).map_or_else(|| vec![Cmp::Lt(v(0, 0, 0))], |c| vec![Cmp::Ge(clean(c))]),
        "<=" if exact => vec![Cmp::Le(lo)],
        "<=" => ceiling(p).map_or_else(Vec::new, |c| vec![Cmp::Lt(clean(c))]),
        // `=` or nothing: the versions the partial covers.
        _ if exact => vec![Cmp::Ge(lo.clone()), Cmp::Le(lo)],
        _ => match ceiling(p) {
            None => vec![],
            Some(c) => vec![Cmp::Ge(lo), Cmp::Lt(clean(c))],
        },
    }
}

/// A ceiling used as a plain bound: `1.3.0`, not `1.3.0-0`.
fn clean(mut c: Version) -> Version {
    c.pre.clear();
    c
}

/// Whether `x` is in `range`; `Err` when the range does not parse.
pub fn satisfies(x: &Version, range: &str) -> Result<bool, String> {
    let bad = |what: &str| format!("'{range}' is not a version range ({what})");
    for alternative in range.split("||") {
        let alt = alternative.trim();
        let mut set: Vec<Cmp> = Vec::new();
        let words: Vec<&str> = alt.split_whitespace().collect();
        if words.len() == 3 && words[1] == "-" {
            // Hyphen range: lower floor, upper inclusive or its ceiling.
            let lo = partial(words[0]).ok_or_else(|| bad(words[0]))?;
            let hi = partial(words[2]).ok_or_else(|| bad(words[2]))?;
            set.push(Cmp::Ge(floor(&lo)));
            if hi.patch.is_some() {
                set.push(Cmp::Le(floor(&hi)));
            } else if let Some(c) = ceiling(&hi) {
                set.push(Cmp::Lt(clean(c)));
            }
        } else {
            // `>= 1.2` is one comparator written in two words.
            let mut i = 0;
            while i < words.len() {
                let mut word = words[i].to_string();
                if matches!(word.as_str(), ">=" | "<=" | ">" | "<" | "=" | "^" | "~") {
                    i += 1;
                    word.push_str(words.get(i).ok_or_else(|| bad("an operator alone"))?);
                }
                let (op, rest) = ["~>", ">=", "<=", ">", "<", "=", "^", "~"]
                    .iter()
                    .find_map(|op| word.strip_prefix(op).map(|r| (*op, r)))
                    .unwrap_or(("", word.as_str()));
                let op = if op == "~>" { "~" } else { op };
                let p = partial(rest).ok_or_else(|| bad(rest))?;
                set.extend(expand(op, &p));
                i += 1;
            }
        }
        if set.iter().all(|c| c.test(x))
            // npm: a pre-release only matches a comparator of the same
            // MAJOR.MINOR.PATCH that has one itself.
            && (x.pre.is_empty()
                || set.iter().any(|c| {
                    let b = c.bound();
                    !b.pre.is_empty()
                        && (b.major, b.minor, b.patch) == (x.major, x.minor, x.patch)
                }))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(version: &str, range: &str) -> bool {
        satisfies(&parse(version).unwrap(), range).unwrap()
    }

    #[test]
    fn precedence() {
        let order = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.10.0",
            "2.0.0",
        ];
        for w in order.windows(2) {
            assert!(parse(w[0]).unwrap() < parse(w[1]).unwrap(), "{w:?}");
        }
        assert_eq!(parse("v1.2.3+build.5"), parse("1.2.3"));
        for bad in ["1.2", "01.2.3", "1.2.3-", "1.2.3.4", "a.b.c", ""] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn npm_ranges() {
        assert!(ok("1.9.9", "^1.2.3"));
        assert!(!ok("2.0.0", "^1.2.3"));
        assert!(!ok("1.2.2", "^1.2.3"));
        assert!(ok("0.2.9", "^0.2.3"));
        assert!(!ok("0.3.0", "^0.2.3"));
        assert!(!ok("0.0.4", "^0.0.3"));
        assert!(ok("1.2.9", "~1.2.3"));
        assert!(!ok("1.3.0", "~1.2"));
        assert!(ok("1.5.0", "~1"));
        assert!(ok("1.5.0", ">=1.0.0 <2.0.0"));
        assert!(ok("1.5.0", ">= 1.0.0 < 2.0.0"));
        assert!(!ok("2.0.0", ">=1.0.0 <2.0.0"));
        assert!(ok("1.4.2", "1.x"));
        assert!(ok("1.4.2", "1.4"));
        assert!(!ok("1.5.0", "1.4"));
        assert!(ok("7.0.0", "*"));
        assert!(ok("2.3.4", "1.2.3 - 2.3.4"));
        assert!(ok("2.3.9", "1.2.3 - 2.3"));
        assert!(!ok("2.4.0", "1.2.3 - 2.3"));
        assert!(ok("3.1.0", "^1.0.0 || ^3.0.0"));
        assert!(ok("1.3.0", ">1.2"));
        assert!(!ok("1.2.9", ">1.2"));
        assert!(ok("1.2.9", "<=1.2"));
        assert!(!ok("1.3.0", "<=1.2"));
        assert!(ok("1.2.3", "=1.2.3"));
        // Pre-releases only where a comparator of that version has one.
        assert!(!ok("1.3.0-beta", "^1.2.0"));
        assert!(ok("1.3.0-beta.2", ">=1.3.0-beta.1 <2.0.0"));
        assert!(!ok("1.3.0-alpha", ">=1.3.0-beta.1 <2.0.0"));
        assert!(satisfies(&parse("1.0.0").unwrap(), ">=1.0.0 <").is_err());
        assert!(satisfies(&parse("1.0.0").unwrap(), "^1.y").is_err());
    }
}
