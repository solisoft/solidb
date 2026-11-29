use serde_json::{Map, Value};

/// Metadata key storing a uniform blob chunk size in bytes.
pub const CHUNK_SIZE_FIELD: &str = "chunk_size";

/// Metadata key storing per-chunk byte sizes when chunks are non-uniform.
pub const CHUNK_SIZES_FIELD: &str = "chunk_sizes";

/// Record chunk layout in blob document metadata so byte-range reads can seek
/// directly to the matching chunks without scanning preceding chunks.
pub fn record_chunk_layout(metadata: &mut Map<String, Value>, sizes: &[u64]) {
    metadata.remove(CHUNK_SIZE_FIELD);
    metadata.remove(CHUNK_SIZES_FIELD);
    let Some((&first, _)) = sizes.split_first() else {
        return;
    };
    let (body, last) = sizes.split_at(sizes.len() - 1);
    let uniform = first > 0 && body.iter().all(|&s| s == first) && last[0] > 0 && last[0] <= first;
    if uniform {
        metadata.insert(CHUNK_SIZE_FIELD.to_string(), Value::from(first));
    } else {
        metadata.insert(
            CHUNK_SIZES_FIELD.to_string(),
            Value::Array(sizes.iter().map(|&s| Value::from(s)).collect()),
        );
    }
}
