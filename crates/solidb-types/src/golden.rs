//! Golden files for byte formats (card #1185).
//!
//! A format other nodes or older versions read — what a shard sends of an
//! aggregate, a sync log entry, a stored document, a driver message, a
//! vector index — is encoded from fixed values and compared, as hex, with
//! a file kept in the repository. A change to those bytes fails the test:
//! if it is meant (a new field read with a default, a new variant at the
//! end), run the test with `SOLIDB_UPDATE_GOLDEN=1`, which writes the
//! file, and say in the changelog what reads the new bytes and what reads
//! the old ones.

use std::path::Path;

/// Bytes as lowercase hex, 64 to a line.
pub fn to_hex(bytes: &[u8]) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut out = String::new();
    for chunk in hex.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out
}

/// Bytes back from [`to_hex`]'s text (whitespace ignored).
pub fn from_hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("00"), 16).unwrap_or(0))
        .collect()
}

/// Compare `bytes` with the golden file `dir/name.hex`, or write it under
/// `SOLIDB_UPDATE_GOLDEN`. Returns the golden bytes, for a caller that also
/// checks the old bytes still decode. Panics on a difference: for tests.
pub fn check(dir: &Path, name: &str, bytes: &[u8]) -> Vec<u8> {
    let path = dir.join(format!("{name}.hex"));
    if std::env::var_os("SOLIDB_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(dir).expect("golden directory");
        std::fs::write(&path, to_hex(bytes)).expect("golden file written");
        return bytes.to_vec();
    }
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; create it with SOLIDB_UPDATE_GOLDEN=1",
            path.display()
        )
    });
    let want = from_hex(&text);
    assert!(
        want == bytes,
        "the bytes of `{name}` changed ({} now, {} in {}). Other nodes and older \
         versions read this format: if the change is meant, run with \
         SOLIDB_UPDATE_GOLDEN=1 and say in the changelog what reads which bytes.\nnow:\n{}",
        bytes.len(),
        want.len(),
        path.display(),
        to_hex(bytes)
    );
    want
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_goes_both_ways() {
        let bytes: Vec<u8> = (0..=255).collect();
        assert_eq!(from_hex(&to_hex(&bytes)), bytes);
        assert_eq!(from_hex(" 0a\nff "), vec![0x0a, 0xff]);
    }
}
