#![no_main]

use libfuzzer_sys::fuzz_target;
use solidb::storage::codec::{decode_key, encode_key};

// Any bytes: decoding never panics. What decodes encodes to a key that
// decodes to the same value again (card #1190).
fuzz_target!(|data: &[u8]| {
    let _ = solidb::storage::codec::v1_key_differs(data);
    if let Some(value) = decode_key(data) {
        let again = decode_key(&encode_key(&value)).expect("a key the codec wrote decodes");
        assert_eq!(encode_key(&again), encode_key(&value));
    }
});
