//! Unit-cost edit distance on Unicode scalar values. ASCII uses the input
//! bytes directly. Keep length checks ahead of all equality/affix shortcuts.
use std::collections::HashMap;

pub const LEVENSHTEIN_MAX_CHARS: usize = 4096;
const MAX_BAND: usize = 4;

/// Exact distance, or None if either input exceeds the character limit.
pub fn levenshtein_distance_bounded(a: &str, b: &str) -> Option<usize> {
    if [a, b]
        .iter()
        .any(|s| s.len() > LEVENSHTEIN_MAX_CHARS && s.chars().nth(LEVENSHTEIN_MAX_CHARS).is_some())
    {
        return None;
    }
    Some(distance(a, b, None))
}

/// Legacy full-text callers use the longer length for over-limit strings.
pub fn levenshtein_distance(a: &str, b: &str) -> usize {
    levenshtein_distance_bounded(a, b).unwrap_or_else(|| a.chars().count().max(b.chars().count()))
}

/// LEVENSHTEIN_MATCH rejects impossible lengths even when over the limit.
/// For small thresholds the band returns a witness of failure (max + 1)
/// instead of computing the precise distance beyond the threshold.
pub fn levenshtein_within_bounded(a: &str, b: &str, max: usize) -> Option<bool> {
    let (n, m) = (a.chars().count(), b.chars().count());
    if n.abs_diff(m) > max {
        return Some(false);
    }
    if n.max(m) > LEVENSHTEIN_MAX_CHARS {
        return None;
    }
    Some(if max == 0 {
        a == b
    } else {
        n.max(m) <= max || distance(a, b, Some(max)) <= max
    })
}

/// FUZZY_MATCH and full-text lookups preserve the saturated distance above.
pub fn levenshtein_within(a: &str, b: &str, max: usize) -> bool {
    levenshtein_within_bounded(a, b, max)
        .unwrap_or_else(|| a.chars().count().max(b.chars().count()) <= max)
}

fn distance(a: &str, b: &str, limit: Option<usize>) -> usize {
    if a == b {
        return 0;
    }
    if a.is_ascii() && b.is_ascii() {
        compare(a.as_bytes(), b.as_bytes(), limit, |block, text, delta| {
            let mut masks = [0u64; 128];
            for (i, &c) in block.iter().enumerate() {
                masks[c as usize] |= 1 << i;
            }
            myers_block(block.len(), text.iter().map(|&c| masks[c as usize]), delta)
        })
    } else {
        // Decode once, keeping the two slices in one allocation. Latin-1
        // masks cover common accented names without a per-block hash table.
        let mut chars = Vec::with_capacity(a.len() + b.len());
        chars.extend(a.chars());
        let split = chars.len();
        chars.extend(b.chars());
        let (a, b) = chars.split_at(split);
        compare(a, b, limit, |block, text, delta| {
            let mut latin = [0u64; 256];
            let mut other = HashMap::new();
            for (i, &c) in block.iter().enumerate() {
                let mask = match latin.get_mut(c as usize) {
                    Some(mask) => mask,
                    None => other.entry(c).or_insert(0),
                };
                *mask |= 1 << i;
            }
            let masks = text.iter().map(|&c| {
                latin
                    .get(c as usize)
                    .or_else(|| other.get(&c))
                    .copied()
                    .unwrap_or(0)
            });
            myers_block(block.len(), masks, delta)
        })
    }
}

fn compare<T: Eq>(
    a: &[T],
    b: &[T],
    limit: Option<usize>,
    block_distance: impl Fn(&[T], &[T], &mut [i8]) -> usize,
) -> usize {
    let (a, b) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[start..], &b[start..]);
    let end = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - end], &b[..b.len() - end]);
    if a.is_empty() {
        return b.len();
    }
    if let Some(k @ 1..=MAX_BAND) = limit {
        return banded(a, b, k);
    }
    if a.len() <= 64 {
        return block_distance(a, b, &mut []);
    }
    // Across blocks, carry the horizontal differences of the last row.
    // The top row starts at 0,1,2,..., hence all differences start at +1.
    let mut delta = vec![1; b.len()];
    for block in a.chunks(64) {
        block_distance(block, b, &mut delta);
    }
    (a.len() as isize + delta.iter().map(|&d| d as isize).sum::<isize>()) as usize
}

// Myers bit vectors encode the positive and negative vertical differences
// for up to 64 pattern characters. Each iteration advances one text column.
// A single block returns the bottom-right score directly. For multiple
// blocks only the outgoing differences are used.
fn myers_block(len: usize, masks: impl Iterator<Item = u64>, delta: &mut [i8]) -> usize {
    let (mut pos, mut neg) = (u64::MAX, 0u64);
    let high = 1u64 << (len - 1);
    let mut score = len;
    for (j, eq) in masks.enumerate() {
        let input = if delta.is_empty() { 1 } else { delta[j] };
        let vertical = eq | neg;
        let eq = eq | u64::from(input < 0);
        let horizontal = (((eq & pos).wrapping_add(pos)) ^ pos) | eq;
        let plus = neg | !(horizontal | pos);
        let minus = pos & horizontal;
        let output = i8::from(plus & high != 0) - i8::from(minus & high != 0);
        if delta.is_empty() {
            score = (score as isize + output as isize) as usize;
        } else {
            delta[j] = output;
        }
        let plus = (plus << 1) | u64::from(input > 0);
        let minus = (minus << 1) | u64::from(input < 0);
        pos = minus | !(vertical | plus);
        neg = plus & vertical;
    }
    score
}

// Ukkonen's band. At row i, slot d represents column i + d - (k+1).
// The two outer cells are sentinels. An edit path costing at most k
// cannot leave these diagonals or cross a row whose minimum exceeds k.
fn banded<T: Eq>(a: &[T], b: &[T], k: usize) -> usize {
    let center = k + 1;
    let mut prev = [MAX_BAND + 1; 2 * MAX_BAND + 3];
    for j in 0..=k.min(b.len()) {
        prev[center + j] = j;
    }
    for i in 1..=a.len() {
        let mut row = [MAX_BAND + 1; 2 * MAX_BAND + 3];
        let mut best = k + 1;
        if i <= k {
            row[center - i] = i;
            best = i;
        }
        for j in i.saturating_sub(k).max(1)..=b.len().min(i + k) {
            let d = center + j - i;
            row[d] = (prev[d + 1] + 1)
                .min(row[d - 1] + 1)
                .min(prev[d] + usize::from(a[i - 1] != b[j - 1]));
            best = best.min(row[d]);
        }
        if best > k {
            return k + 1;
        }
        prev = row;
    }
    prev[center + b.len() - a.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    // Independent scalar recurrence, including the original Unicode semantics.
    fn reference(a: &str, b: &str) -> usize {
        let mut row: Vec<_> = (0..=b.chars().count()).collect();
        for (i, x) in a.chars().enumerate() {
            let mut diagonal = row[0];
            row[0] = i + 1;
            for (j, y) in b.chars().enumerate() {
                let old = row[j + 1];
                row[j + 1] = (old + 1)
                    .min(row[j] + 1)
                    .min(diagonal + usize::from(x != y));
                diagonal = old;
            }
        }
        *row.last().unwrap()
    }

    fn check(a: &str, b: &str) {
        let expected = reference(a, b);
        for (x, y) in [(a, b), (b, a)] {
            assert_eq!(
                levenshtein_distance_bounded(x, y),
                Some(expected),
                "{x:?}, {y:?}"
            );
            for k in 0..=5 {
                assert_eq!(
                    levenshtein_within_bounded(x, y, k),
                    Some(expected <= k),
                    "{x:?}, {y:?}, k={k}"
                );
            }
        }
    }

    #[test]
    fn small_edit_paths() {
        let words: Vec<String> = (1u32..128)
            .map(|id| {
                (0..id.ilog2())
                    .map(|i| if (id >> i) & 1 == 1 { 'a' } else { 'b' })
                    .collect()
            })
            .collect();
        for (i, x) in words.iter().enumerate() {
            for y in &words[i..] {
                check(x, y);
            }
        }
        check("éclair🦀", "e\u{301}clair🐚");
        check("España", "Espana");
    }

    #[test]
    fn carries_between_words_and_band_boundaries() {
        let mut seed = 55u32;
        for alphabet in [['a', 'b', 'c', 'd'], ['é', '🍌', 'a', '水']] {
            let mut word = |len| {
                (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        alphabet[(seed >> 30) as usize]
                    })
                    .collect::<String>()
            };
            for n in [1, 2, 7, 31, 63, 64, 65, 66, 100, 127, 128, 129, 192, 257] {
                for m in [n - 1, n, n + 1, n + 3, n + 5, 269] {
                    check(&word(n), &word(m));
                }
                let s = word(n);
                check(&format!("x{s}x"), &format!("y{s}y"));
                check(&format!("a{s}"), &format!("{s}b"));
                check(&format!("abc{s}"), &format!("{s}d"));
                check(&format!("abcd{s}"), &format!("{s}e"));
            }
        }
    }

    #[test]
    fn limit_precedes_trimming_and_saturation_is_preserved() {
        let s = "é".repeat(4096);
        let t = format!("{s}x");
        assert_eq!(levenshtein_distance_bounded(&s, &s), Some(0));
        assert_eq!(levenshtein_distance_bounded(&t, &t), None);
        assert_eq!(levenshtein_within_bounded(&t, &t, 0), None);
        assert_eq!(levenshtein_within_bounded(&s, &t, 1), None);
        assert_eq!(levenshtein_within_bounded(&t, "a", 4), Some(false));
        assert!(!levenshtein_within(&t, &t, 4));
        assert!(levenshtein_within(&t, &t, 4097));
        assert_eq!(
            levenshtein_distance_bounded(&s, &"a".repeat(4096)),
            Some(4096)
        );
        assert_eq!(
            levenshtein_distance_bounded(&"a".repeat(4096), &"b".repeat(4096)),
            Some(4096)
        );
    }
}
