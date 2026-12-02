#![no_main]

use libfuzzer_sys::fuzz_target;

// Bytes as they could be found on disk or on the wire: a document, a
// column block, a replication message. Each decoder returns an error on
// garbage, never panics or allocates without bound.
fuzz_target!(|data: &[u8]| {
    let _ = solidb::storage::serializer::deserialize_doc(data);
    let _ = solidb::storage::serializer::deserialize_doc_as_value(data);
    let _ = solidb::storage::serializer::deserialize_doc_projected(data, &["a".to_string(), "b.c".to_string()]);
    let _ = solidb::storage::columnar_blocks::ColBlock::decode(data.to_vec());
    let _ = solidb::sync::protocol::SyncMessage::decode(data);
    let _ = solidb::sync::protocol::SyncMessage::decode_frame(data);
    let _ = solidb::sync::protocol::decode_documents(data);
});
