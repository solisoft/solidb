use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::HashSet;

/// Type of index
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum IndexType {
    /// Hash index - fast equality lookups (==)
    Hash,
    /// Persistent index - range queries and sorting (>, <, >=, <=)
    Persistent,
    /// Fulltext index - n-gram based text search with fuzzy matching
    Fulltext,
    /// TTL index - automatic document expiration based on timestamp field
    TTL,
    /// Bloom Filter index - probabilistic existence check
    Bloom,
    /// Cuckoo Filter index - probabilistic existence check with deletion support
    Cuckoo,
    /// Vector index - approximate nearest neighbor search using HNSW
    Vector,
    /// Trigram index - candidate rows for `LIKE "%term%"` (substring) matches,
    /// one entry per distinct trigram of the field's text. Serves no other
    /// condition.
    Trigram,
    /// One posting per distinct scalar array element or object key.
    Multikey,
    /// Partial index for LENGTH(last_field) > 0.
    NonEmpty,
}

impl IndexType {
    pub fn is_posting(&self) -> bool {
        matches!(self, Self::Trigram | Self::Multikey | Self::NonEmpty)
    }

    /// The leading equality value is repeated per posting. Bound its size
    /// and fall back to scans for complex or oversized prefixes.
    pub fn posting_prefix_supported(v: &Value) -> bool {
        match v {
            Value::String(s) => s.len() <= 256,
            Value::Number(n) => n.as_f64().is_some_and(|x| x.abs() < 9007199254740992.0),
            Value::Bool(_) => true,
            _ => false,
        }
    }
}

/// A complete, serialisable description of an index.
///
/// Index creation used to exist only as a local side effect: nothing was
/// written to the replication log and nothing was forwarded to physical
/// shards, so an index created on one node existed only on that node, and an
/// index on a sharded collection indexed the (empty) logical collection rather
/// than the shards holding the data.
///
/// This type is the payload that makes both possible — one description that
/// the HTTP handlers, the replication worker, and the shard fan-out all apply
/// through `Collection::create_index_from_spec`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IndexSpec {
    /// hash / persistent / bloom / cuckoo
    Regular {
        name: String,
        fields: Vec<String>,
        index_type: IndexType,
        #[serde(default)]
        unique: bool,
        /// Absent from specs written before the option existed: sparse.
        #[serde(default = "sparse_default")]
        sparse: bool,
    },
    Fulltext {
        name: String,
        fields: Vec<String>,
        #[serde(default)]
        min_length: Option<usize>,
        /// Absent from specs written before the option existed: false.
        #[serde(default)]
        fold_accents: bool,
    },
    Geo {
        name: String,
        field: String,
    },
    Ttl {
        name: String,
        field: String,
        expire_after_seconds: u64,
    },
    Vector(VectorIndexConfig),
}

impl IndexSpec {
    /// Index name, used as the replication log entry key.
    pub fn name(&self) -> &str {
        match self {
            IndexSpec::Regular { name, .. }
            | IndexSpec::Fulltext { name, .. }
            | IndexSpec::Geo { name, .. }
            | IndexSpec::Ttl { name, .. } => name,
            IndexSpec::Vector(config) => &config.name,
        }
    }

    /// The family this index belongs to, so a drop can be routed to the right
    /// `drop_*` call without re-reading the index metadata.
    pub fn kind(&self) -> IndexKind {
        match self {
            IndexSpec::Regular { .. } | IndexSpec::Fulltext { .. } => IndexKind::Regular,
            IndexSpec::Geo { .. } => IndexKind::Geo,
            IndexSpec::Ttl { .. } => IndexKind::Ttl,
            IndexSpec::Vector(_) => IndexKind::Vector,
        }
    }
}

/// Which family an index belongs to. Each has its own storage and its own
/// `drop_*` entry point, so a drop has to say which one it means.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IndexKind {
    /// hash / persistent / fulltext / bloom / cuckoo — all via `drop_index`
    Regular,
    Geo,
    Ttl,
    Vector,
}

/// Identifies an index to drop.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexRef {
    pub kind: IndexKind,
    pub name: String,
}

/// Distance metric for vector similarity search
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
pub enum VectorMetric {
    /// Cosine similarity (normalized dot product, range 0-1 for normalized vectors)
    #[default]
    Cosine,
    /// Euclidean distance (L2 norm)
    Euclidean,
    /// Dot product (inner product)
    DotProduct,
}

/// Quantization method for vector compression
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
pub enum VectorQuantization {
    /// No quantization - full f32 precision (4 bytes/dim)
    #[default]
    None,
    /// Scalar Quantization - u8 per dimension (1 byte/dim), 4x compression
    Scalar,
    /// Binary Quantization - 1 bit per dimension, 32x compression; searches
    /// are re-scored against the exact vectors (card #999)
    Binary,
    /// Product Quantization - a byte per sub-vector of 4 dimensions (16x),
    /// codebooks learned by k-means; searches are re-scored (card #1000)
    Pq,
}

impl VectorQuantization {
    /// Bits a dimension the graph keeps: 8 (scalar), 1 (binary), or `None`
    /// for full precision.
    pub fn bits(self) -> Option<u8> {
        match self {
            VectorQuantization::None => None,
            VectorQuantization::Scalar => Some(8),
            VectorQuantization::Binary => Some(1),
            VectorQuantization::Pq => None,
        }
    }
}

/// Configuration for vector index
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorIndexConfig {
    /// Index name
    pub name: String,
    /// Field path containing the vector (must be array of f32/f64)
    pub field: String,
    /// Dimension of vectors (must be consistent across all documents)
    pub dimension: usize,
    /// Distance metric to use
    #[serde(default)]
    pub metric: VectorMetric,
    /// HNSW M parameter - max connections per node (default: 16)
    #[serde(default = "default_hnsw_m")]
    pub m: usize,
    /// HNSW ef_construction - build quality parameter (default: 200)
    #[serde(default = "default_ef_construction")]
    pub ef_construction: usize,
    /// Quantization method for storage compression (default: None)
    #[serde(default)]
    pub quantization: VectorQuantization,
    /// Optional source text field for automatic embedding generation.
    /// When set, on insert/update if the target `field` vector is missing,
    /// the DB will generate an embedding from this text field using a configured LLM provider.
    #[serde(default)]
    pub embedding_source: Option<String>,
    /// Optional embedding provider override ("openai", "ollama", "gemini").
    /// Falls back to NL_DEFAULT_PROVIDER or ANTHROPIC/OPENAI etc. env.
    #[serde(default)]
    pub embedding_provider: Option<String>,
    /// Optional specific embedding model (e.g. "text-embedding-3-small").
    /// Provider-specific defaults are used if not provided.
    #[serde(default)]
    pub embedding_model: Option<String>,
    /// The field holds a list of vectors (ColBERT, ColPali: one a token or
    /// a patch), each a node of the graph; a search with a list of query
    /// vectors scores documents by MaxSim, the sum over the query vectors
    /// of the best match among the document's (card #1005).
    #[serde(default)]
    pub multivector: bool,
}

fn default_hnsw_m() -> usize {
    16
}

fn default_ef_construction() -> usize {
    200
}

impl VectorIndexConfig {
    /// Create a new vector index configuration with defaults
    pub fn new(name: String, field: String, dimension: usize) -> Self {
        Self {
            name,
            field,
            dimension,
            metric: VectorMetric::default(),
            m: default_hnsw_m(),
            ef_construction: default_ef_construction(),
            quantization: VectorQuantization::default(),
            embedding_source: None,
            embedding_provider: None,
            embedding_model: None,
            multivector: false,
        }
    }

    /// A field holding a list of vectors, searched by MaxSim (card #1005).
    pub fn with_multivector(mut self, multivector: bool) -> Self {
        self.multivector = multivector;
        self
    }

    /// Set the distance metric
    pub fn with_metric(mut self, metric: VectorMetric) -> Self {
        self.metric = metric;
        self
    }

    /// Set HNSW M parameter
    pub fn with_m(mut self, m: usize) -> Self {
        self.m = m;
        self
    }

    /// Set HNSW ef_construction parameter
    pub fn with_ef_construction(mut self, ef_construction: usize) -> Self {
        self.ef_construction = ef_construction;
        self
    }

    /// Set quantization method
    pub fn with_quantization(mut self, quantization: VectorQuantization) -> Self {
        self.quantization = quantization;
        self
    }

    /// Enable automatic embedding generation from a source text field.
    pub fn with_embedding_source(mut self, source_field: String) -> Self {
        self.embedding_source = Some(source_field);
        self
    }

    /// Set embedding provider override.
    pub fn with_embedding_provider(mut self, provider: String) -> Self {
        self.embedding_provider = Some(provider);
        self
    }

    /// Set specific embedding model.
    pub fn with_embedding_model(mut self, model: String) -> Self {
        self.embedding_model = Some(model);
        self
    }
}

/// Vector index statistics
#[derive(Debug, Clone, Serialize)]
pub struct VectorIndexStats {
    #[serde(default)]
    pub multivector: bool,
    #[serde(default)]
    pub embedding_source: Option<String>,
    #[serde(default)]
    pub embedding_provider: Option<String>,
    #[serde(default)]
    pub embedding_model: Option<String>,
    pub name: String,
    pub field: String,
    pub dimension: usize,
    pub metric: VectorMetric,
    pub m: usize,
    pub ef_construction: usize,
    pub indexed_vectors: usize,
    /// Quantization method in use
    pub quantization: VectorQuantization,
    /// Estimated memory usage in bytes
    pub memory_bytes: usize,
    /// Compression ratio (1.0 = no compression, 4.0 = 4x compression)
    pub compression_ratio: f32,
}

// ==================== Trigram index ====================

/// One character as a trigram index stores and searches it: lowercased, then
/// uppercased (so `ß`/`ẞ` both read `SS`, `ſ` reads `S`, `ς`/`σ` read `Σ`,
/// the Kelvin sign reads `K`). The fold must be at least as coarse as every
/// equality LIKE can find between characters — exact for the case-sensitive
/// forms, the regex engine's case-insensitive matching for `LIKE(…, true)` —
/// so that a text matching a pattern always holds the pattern's trigrams.
/// Applied character by character, it maps a substring to a substring.
fn trigram_fold_char(c: char, out: &mut String) {
    for lower in c.to_lowercase() {
        out.extend(lower.to_uppercase());
    }
}

/// `text` folded for the trigram index, as characters.
fn trigram_fold(text: &str) -> Vec<char> {
    let mut folded = String::with_capacity(text.len());
    for c in text.chars() {
        trigram_fold_char(c, &mut folded);
    }
    folded.chars().collect()
}

/// The distinct trigrams of `text`, folded. Empty for a text shorter than
/// three folded characters: no pattern the index can serve matches it.
pub fn text_trigrams(text: &str) -> std::collections::BTreeSet<String> {
    trigram_fold(text)
        .windows(3)
        .map(|w| w.iter().collect())
        .collect()
}

/// The trigrams every text matching the LIKE `pattern` contains: those of
/// each literal run between wildcards (`%`, `_`), escapes read as the
/// characters they stand for. Empty when no run is three
/// folded characters long, so the index cannot narrow the match.
pub fn like_trigrams(pattern: &str) -> std::collections::BTreeSet<String> {
    let mut grams = std::collections::BTreeSet::new();
    let mut run = String::new();
    let flush = |run: &mut String, grams: &mut std::collections::BTreeSet<String>| {
        grams.extend(text_trigrams(run));
        run.clear();
    };
    // Escapes as `like_to_regex` reads them: `\\` before `%`, `_` or `\\`
    // is that character; before anything else it is a backslash, and the
    // next character is read on its own.
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '%' | '_' => flush(&mut run, &mut grams),
            '\\' => match chars.peek() {
                Some(&next) if matches!(next, '%' | '_' | '\\') => {
                    chars.next();
                    run.push(next);
                }
                _ => run.push('\\'),
            },
            other => run.push(other),
        }
    }
    flush(&mut run, &mut grams);
    grams
}

// ==================== N-gram Utilities ====================

/// Default n-gram size for fulltext indexing
pub const NGRAM_SIZE: usize = 3;

/// UTF-8 windows with scalar boundaries. Even the empty normalized string
/// and a string shorter than n each represent one whole gram.
fn gram_slices(text: &str, n: usize) -> impl Iterator<Item = &str> {
    let n = n.max(1);
    let starts = text.char_indices().map(|(i, _)| i);
    let mut ends = starts.clone().skip(n).chain(std::iter::once(text.len()));
    let first = ends.next().unwrap();
    std::iter::once(&text[..first]).chain(
        starts
            .skip(1)
            .zip(ends)
            .map(move |(start, end)| &text[start..end]),
    )
}

/// Generate owned n-grams for callers that retain them.
pub fn generate_ngrams(text: &str, n: usize) -> Vec<String> {
    let normalized = normalize_text(text);
    gram_slices(&normalized, n).map(str::to_owned).collect()
}

/// Jaccard score for SDBQL. Borrow windows from the two normalized strings
/// so repeated grams require no allocation.
pub fn text_ngram_similarity(a: &str, b: &str, n: usize) -> f64 {
    let a = normalize_text(a);
    let b = normalize_text(b);
    if a == b {
        return 1.0;
    }
    let left: HashSet<_> = gram_slices(&a, n).collect();
    let right: HashSet<_> = gram_slices(&b, n).collect();
    let common = left.intersection(&right).count();
    common as f64 / (left.len() + right.len() - common) as f64
}

/// Lowercase the whole string first to preserve contextual Unicode casing.
pub fn normalize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.to_lowercase().chars() {
        if c.is_alphanumeric() {
            if space {
                out.push(' ');
            }
            space = false;
            out.push(c);
        } else if c.is_whitespace() {
            space = !out.is_empty();
        }
    }
    out
}

/// Tokenize text into words
pub fn tokenize(text: &str) -> Vec<String> {
    normalize_text(text)
        .split_whitespace()
        .map(|s| s.to_string())
        .collect()
}

/// [`tokenize`], with accents folded first when `fold` is set — the terms a
/// fulltext index created with `fold_accents` stores and searches for. The
/// fold runs before `normalize_text`, so anything it maps to punctuation is
/// stripped with the rest and no term can contain the `:` key separator.
pub fn tokenize_folded(text: &str, fold: bool) -> Vec<String> {
    if fold {
        tokenize(&fold_accents(text))
    } else {
        tokenize(text)
    }
}

/// One word of [`tokenize_folded`], located in the original text.
///
/// `start` is inclusive and `end` exclusive, both counted in Unicode scalar
/// values. `term` is the indexed form (lowercased, accents folded when asked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSpan {
    pub term: String,
    pub start: usize,
    pub end: usize,
}

/// [`tokenize_folded`] with the original-text range of each term.
///
/// Scoring keeps using [`tokenize_folded`] for the term strings, and keeps
/// these offsets only when the two agree, so a span can never change a BM25
/// score. Offsets are into `text`, not into the folded string: `ß` folds to
/// `ss` and stays one character wide.
pub fn tokenize_spans(text: &str, fold: bool) -> Vec<TokenSpan> {
    let mut folded = String::with_capacity(text.len());
    let mut origin = Vec::with_capacity(text.chars().count());
    for (i, c) in text.chars().enumerate() {
        let before = folded.len();
        if fold {
            push_fold_char(&mut folded, c);
        } else {
            folded.push(c);
        }
        for _ in folded[before..].chars() {
            origin.push(i);
        }
    }

    // `str::to_lowercase` is what `normalize_text` uses, including the
    // context-sensitive final sigma. Per-char lowercasing has the same length
    // for that case, so the origins still line up and the characters come
    // from the whole-string fold.
    let (lower, lower_origin) = lowercase_mapped(&folded, &origin);

    let mut out = Vec::new();
    let mut term = String::new();
    let mut start = None;
    let mut end = 0usize;
    for (ch, orig) in lower.chars().zip(lower_origin) {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                out.push(TokenSpan {
                    term: std::mem::take(&mut term),
                    start: s,
                    end,
                });
            }
        } else if ch.is_alphanumeric() {
            // Punctuation is dropped rather than turned into a gap, so
            // "hello,world" is one term and the span covers the comma.
            if start.is_none() {
                start = Some(orig);
            }
            term.push(ch);
            end = orig + 1;
        }
    }
    if let Some(s) = start {
        out.push(TokenSpan {
            term,
            start: s,
            end,
        });
    }
    out
}

/// Whole-string lowercase, with each output character mapped back to an
/// entry of `origin` (one entry per input character).
fn lowercase_mapped(s: &str, origin: &[usize]) -> (String, Vec<usize>) {
    let mut per = String::with_capacity(s.len());
    let mut per_origin = Vec::with_capacity(origin.len());
    for (i, c) in s.chars().enumerate() {
        for ch in c.to_lowercase() {
            per.push(ch);
            per_origin.push(origin[i]);
        }
    }
    let full = s.to_lowercase();
    if full.chars().count() == per_origin.len() {
        (full, per_origin)
    } else {
        (per, per_origin)
    }
}

/// Latin letters folded to their unaccented form — `é` → `e`,
/// `Ç` → `C`, `ß` → `ss`, `Œ` → `OE` — keeping case, and combining accents
/// dropped. Other scripts are left alone (unlike `SLUGIFY`, which
/// transliterates everything and lowercases). Backs SDBQL `UNACCENT` and
/// fulltext indexes created with `fold_accents`.
pub fn fold_accents(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        push_fold_char(&mut out, c);
    }
    out
}

/// One character of [`fold_accents`]. A combining mark appends nothing.
fn push_fold_char(out: &mut String, c: char) {
    let cp = c as u32;
    let combining = matches!(
        cp,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
    );
    if combining {
        return;
    }
    let latin = matches!(
        cp,
        0x00C0..=0x00D6 | 0x00D8..=0x00F6 | 0x00F8..=0x024F | 0x1E00..=0x1EFF | 0x2C60..=0x2C7F
            | 0xA720..=0xA7FF
    );
    match latin.then(|| deunicode::deunicode_char(c)).flatten() {
        Some(folded) if !folded.is_empty() => out.push_str(folded),
        _ => out.push(c),
    }
}

mod levenshtein;
pub use levenshtein::{
    levenshtein_distance, levenshtein_distance_bounded, levenshtein_within,
    levenshtein_within_bounded, LEVENSHTEIN_MAX_CHARS,
};

/// Calculate n-gram similarity (Jaccard coefficient)
pub fn ngram_similarity(ngrams1: &[String], ngrams2: &[String]) -> f64 {
    if ngrams1.is_empty() && ngrams2.is_empty() {
        return 1.0;
    }
    if ngrams1.is_empty() || ngrams2.is_empty() {
        return 0.0;
    }

    let set1: HashSet<_> = ngrams1.iter().collect();
    let set2: HashSet<_> = ngrams2.iter().collect();

    let intersection = set1.intersection(&set2).count();
    let union = set1.len() + set2.len() - intersection;

    intersection as f64 / union as f64
}

// ==================== BM25 Scoring ====================

/// BM25 parameters
pub const BM25_K1: f64 = 1.5; // Term frequency saturation parameter
pub const BM25_B: f64 = 0.75; // Length normalization parameter

/// Calculate BM25 score for a document given query terms
///
/// # Arguments
/// * `query_terms` - Tokenized query terms
/// * `doc_terms` - Tokenized document terms
/// * `doc_length` - Length of the document (number of terms)
/// * `avg_doc_length` - Average document length in the collection
/// * `total_docs` - Total number of documents in the collection
/// * `term_doc_freq` - Map of term -> number of documents containing that term
pub fn bm25_score(
    query_terms: &[String],
    doc_terms: &[String],
    doc_length: usize,
    avg_doc_length: f64,
    total_docs: usize,
    term_doc_freq: &std::collections::HashMap<String, usize>,
) -> f64 {
    if query_terms.is_empty() || doc_terms.is_empty() || total_docs == 0 {
        return 0.0;
    }

    // Count term frequencies in document
    let mut doc_term_freq: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for term in doc_terms {
        *doc_term_freq.entry(term.clone()).or_insert(0) += 1;
    }

    let mut score = 0.0;

    for query_term in query_terms {
        // Get term frequency in document
        let tf = *doc_term_freq.get(query_term).unwrap_or(&0) as f64;

        if tf == 0.0 {
            continue; // Term not in document
        }

        // Calculate IDF
        let df = *term_doc_freq.get(query_term).unwrap_or(&0) as f64;
        let idf = calculate_idf(total_docs, df as usize);

        // Calculate BM25 component for this term
        let numerator = tf * (BM25_K1 + 1.0);
        let denominator =
            tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (doc_length as f64 / avg_doc_length));

        score += idf * (numerator / denominator);
    }

    score
}

/// Calculate Inverse Document Frequency (IDF)
///
/// # Arguments
/// * `total_docs` - Total number of documents in the collection
/// * `doc_freq` - Number of documents containing the term
///
/// # Returns
/// `ln(1 + (N - df + 0.5) / (df + 0.5))`, Lucene's form. The classic
/// `ln((N - df + 0.5) / (df + 0.5))` turns negative once a term is in more
/// than half the documents, so a stop word would *lower* the score of every
/// document containing it; this one only tends to zero.
pub fn calculate_idf(total_docs: usize, doc_freq: usize) -> f64 {
    if total_docs == 0 || doc_freq == 0 {
        return 0.0;
    }

    let n = total_docs.max(doc_freq) as f64;
    let df = doc_freq as f64;

    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

/// Edits a fuzzy match may make to a query term of `len` characters, capped
/// at `max_distance`: none up to 2 characters, 1 up to 5, 2 beyond (Lucene's
/// AUTO). At distance 2, `de` would otherwise match `le`, `la`, `se`, `du`…
pub fn fuzzy_edits_for(len: usize, max_distance: usize) -> usize {
    let auto = match len {
        0..=2 => 0,
        3..=5 => 1,
        _ => 2,
    };
    auto.min(max_distance)
}

/// One ordered occurrence of the query tokens inside a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhraseHit {
    /// Index of the first matched token in the document term list.
    pub start: usize,
    /// Index of the last matched token, inclusive.
    pub end: usize,
    /// Document-token indexes of the matched query words, in query order.
    pub tokens: Vec<usize>,
}

/// Ordered phrase inside `doc_terms`.
///
/// `slop` is the most extra tokens allowed inside the match: if the first
/// matched token is at `i` and the last at `j`, then
/// `(j - i + 1) - query.len() <= slop`. `0` means the words are adjacent.
/// Words must appear in order, and a repeated query word must match a
/// repeated document word. A document token matches a query word exactly, or
/// within [`fuzzy_edits_for`] edits when `max_distance > 0` — the same rule
/// scoring uses.
///
/// Returns `None` when the query has fewer than two tokens (nothing to
/// order) or when no window fits. For a fixed start the next word is the
/// earliest one that still ends inside the window, which is the tightest
/// match from that start. Across starts, the smallest window wins, then the
/// earliest.
pub fn find_phrase(
    doc_terms: &[String],
    query: &[String],
    slop: usize,
    max_distance: usize,
) -> Option<PhraseHit> {
    if query.len() < 2 || doc_terms.is_empty() {
        return None;
    }
    let needles: Vec<(&str, usize, usize)> = query
        .iter()
        .map(|term| {
            let len = term.chars().count();
            (term.as_str(), len, fuzzy_edits_for(len, max_distance))
        })
        .collect();
    let mut positions: Vec<Vec<usize>> = vec![Vec::new(); needles.len()];
    for (ti, doc_term) in doc_terms.iter().enumerate() {
        let doc_len = doc_term.chars().count();
        for (qi, (query_term, query_len, edits)) in needles.iter().enumerate() {
            let near = *edits > 0
                && query_len.abs_diff(doc_len) <= *edits
                && levenshtein_within(query_term, doc_term, *edits);
            if doc_term == query_term || near {
                positions[qi].push(ti);
            }
        }
    }
    if positions.iter().any(|p| p.is_empty()) {
        return None;
    }
    // `saturating_add`: a slop of `usize::MAX` means "anywhere, still in
    // order", and `query.len() + slop` must not wrap.
    let room = (query.len() - 1).saturating_add(slop);
    let mut best: Option<PhraseHit> = None;
    for &start in &positions[0] {
        let end_limit = start.saturating_add(room);
        let mut prev = start;
        let mut tokens = Vec::with_capacity(query.len());
        tokens.push(start);
        let mut placed = true;
        for pos in &positions[1..] {
            let idx = pos.partition_point(|&p| p <= prev);
            if idx == pos.len() || pos[idx] > end_limit {
                placed = false;
                break;
            }
            prev = pos[idx];
            tokens.push(prev);
        }
        if !placed {
            continue;
        }
        let end = prev;
        let width = end - start;
        if best.as_ref().is_none_or(|hit| width < hit.end - hit.start) {
            best = Some(PhraseHit { start, end, tokens });
        }
    }
    best
}

/// Fulltext search result with scoring.
///
/// `field` and `spans` are filled while the document is scored. They are not
/// stored in the index: postings stay `ft_term:<index>:<term>:<doc_key>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FulltextMatch {
    pub doc_key: String,
    pub score: f64,
    pub matched_terms: Vec<String>,
    /// Indexed field the score came from.
    #[serde(default)]
    pub field: String,
    /// `[start, end)` char offsets, in `field`'s text, of the tokens that
    /// matched a query term exactly or within the fuzzy distance. With a
    /// phrase slop, only the tokens of the chosen occurrence. Empty when
    /// the span walk did not reproduce the terms used for the score.
    #[serde(default)]
    pub spans: Vec<(usize, usize)>,
}

/// Custom deserializer for backward compatibility with single 'field'
pub fn deserialize_fields<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum FieldOrFields {
        Single(String),
        Multiple(Vec<String>),
    }

    match FieldOrFields::deserialize(deserializer)? {
        FieldOrFields::Single(s) => Ok(vec![s]),
        FieldOrFields::Multiple(v) => Ok(v),
    }
}

/// Index metadata stored in the engine
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Index {
    /// Index name
    pub name: String,
    /// Field path(s) being indexed (e.g., "age" or ["name", "age"])
    #[serde(alias = "field", deserialize_with = "deserialize_fields")]
    pub fields: Vec<String>,
    /// Type of index
    pub index_type: IndexType,
    /// Whether index values must be unique
    pub unique: bool,
    /// Whether a document whose index fields are all null (or missing) is
    /// left out. The default, and what every index written before the option
    /// existed is. A non-sparse index holds exactly one entry per document,
    /// null values encoded as null, which is what lets `== null`, `IN [null]`
    /// and `!=` be read from it.
    #[serde(default = "sparse_default")]
    pub sparse: bool,
    /// The version of the key codec its entries were written with
    /// (`codec::CODEC_VERSION`). Absent from an index written before the
    /// field existed, which is version 1; `index_codec_migration` brings
    /// those to the current one at startup.
    #[serde(default = "codec_v1")]
    pub codec: u8,
}

fn codec_v1() -> u8 {
    1
}

/// Indexes are sparse unless created with `sparse: false`.
pub fn sparse_default() -> bool {
    true
}

impl Index {
    /// Create a new (sparse) index
    pub fn new(name: String, fields: Vec<String>, index_type: IndexType, unique: bool) -> Self {
        Self {
            name,
            fields,
            index_type,
            unique,
            sparse: true,
            codec: crate::storage::codec::CODEC_VERSION,
        }
    }

    /// This index, sparse or not.
    pub fn with_sparse(mut self, sparse: bool) -> Self {
        self.sparse = sparse;
        self
    }

    /// Whether a document with these index field values has an entry.
    pub fn holds(&self, values: &[Value]) -> bool {
        !self.sparse || !values.iter().all(Value::is_null)
    }
}

/// Index statistics
#[derive(Debug, Clone, Serialize)]
pub struct IndexStats {
    pub name: String,
    pub fields: Vec<String>,
    /// Primary field (for backward compatibility)
    pub field: String,
    pub index_type: IndexType,
    pub unique: bool,
    pub unique_values: usize,
    pub indexed_documents: usize,
    /// Fulltext only: shortest term indexed, in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_length: Option<usize>,
    /// Fulltext only: whether terms are stored and searched accent-folded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fold_accents: Option<bool>,
    /// Regular indexes: whether rows whose fields are all null are left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sparse: Option<bool>,
}

/// TTL index metadata stored in the engine
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtlIndex {
    /// Index name
    pub name: String,
    /// Timestamp field path (must contain Unix timestamp in seconds)
    pub field: String,
    /// Documents expire after this many seconds from the timestamp value
    pub expire_after_seconds: u64,
}

impl TtlIndex {
    /// Create a new TTL index
    pub fn new(name: String, field: String, expire_after_seconds: u64) -> Self {
        Self {
            name,
            field,
            expire_after_seconds,
        }
    }
}

/// TTL index statistics
#[derive(Debug, Clone, Serialize)]
pub struct TtlIndexStats {
    pub name: String,
    pub field: String,
    pub expire_after_seconds: u64,
}

/// Extract a field value from a document
pub fn extract_field_value(doc: &Value, field_path: &str) -> Value {
    let mut current = doc;

    for part in field_path.split('.') {
        match current.get(part) {
            Some(val) => current = val,
            None => return Value::Null,
        }
    }

    current.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Metadata and replication specs written before `sparse` existed read
    /// back as sparse, which is what those indexes are.
    #[test]
    fn index_without_sparse_reads_as_sparse() {
        let index: Index = serde_json::from_str(
            r#"{"name":"i","fields":["a"],"index_type":"Hash","unique":false}"#,
        )
        .unwrap();
        assert!(index.sparse);
        let spec: IndexSpec = serde_json::from_value(json!({
            "kind": "regular", "name": "i", "fields": ["a"],
            "index_type": "Hash", "unique": false
        }))
        .unwrap();
        assert!(matches!(spec, IndexSpec::Regular { sparse: true, .. }));
        let dense =
            Index::new("d".into(), vec!["a".into()], IndexType::Hash, false).with_sparse(false);
        let back: Index = serde_json::from_slice(&serde_json::to_vec(&dense).unwrap()).unwrap();
        assert!(!back.sparse);
        assert!(back.holds(&[Value::Null]));
        assert!(
            !Index::new("s".into(), vec!["a".into()], IndexType::Hash, false).holds(&[Value::Null])
        );
    }

    #[test]
    fn short_grams_use_characters_and_jaccard_matches_owned_sets() {
        assert_eq!(generate_ngrams("éé", 3), ["éé"]);
        assert_eq!(generate_ngrams("猫", 3), ["猫"]);
        assert_eq!(generate_ngrams("𐐨a猫猫", 2), ["𐐨a", "a猫", "猫猫"]);
        assert_eq!(normalize_text("  ΟΣ!  -É.é\t 雪  "), "ος éé 雪");
        let inputs = [
            "", "  ", "a", "b", "猫", "狗", "éé", "àà", "ééé", "a a", "aaaaa", "ÉÉ!  a", "a猫b狗",
        ];
        for n in 1..=16 {
            for a in inputs {
                for b in inputs {
                    let owned = |s: &str| {
                        let s = normalize_text(s);
                        let chars: Vec<_> = s.chars().collect();
                        if chars.len() < n {
                            vec![s]
                        } else {
                            chars
                                .windows(n)
                                .map(|w| w.iter().collect::<String>())
                                .collect()
                        }
                    };
                    assert_eq!(
                        text_ngram_similarity(a, b, n),
                        ngram_similarity(&owned(a), &owned(b)),
                        "{a:?} {b:?} {n}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_generate_ngrams() {
        let ngrams = generate_ngrams("hello", 3);
        assert!(ngrams.contains(&"hel".to_string()));
        assert!(ngrams.contains(&"ell".to_string()));
        assert!(ngrams.contains(&"llo".to_string()));
    }

    #[test]
    fn test_generate_ngrams_short_string() {
        // When string is shorter than n, returns vec with the normalized string
        let ngrams = generate_ngrams("ab", 3);
        assert_eq!(ngrams.len(), 1);
        assert_eq!(ngrams[0], "ab");
    }

    #[test]
    fn test_normalize_text() {
        assert_eq!(normalize_text("Hello World!"), "hello world");
        assert_eq!(normalize_text("Test123"), "test123");
        assert_eq!(normalize_text("  spaced  "), "spaced");
    }

    #[test]
    fn test_tokenize() {
        let tokens = tokenize("Hello World  Test");
        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[0], "hello");
        assert_eq!(tokens[1], "world");
        assert_eq!(tokens[2], "test");
    }

    #[test]
    fn test_levenshtein_distance() {
        assert_eq!(levenshtein_distance("", ""), 0);
        assert_eq!(levenshtein_distance("abc", "abc"), 0);
        assert_eq!(levenshtein_distance("abc", "ab"), 1);
        assert_eq!(levenshtein_distance("abc", "adc"), 1);
        assert_eq!(levenshtein_distance("kitten", "sitting"), 3);
        assert_eq!(levenshtein_distance("flaw", "lawn"), 2);
        assert_eq!(levenshtein_distance("héllo", "hello"), 1);
    }

    #[test]
    fn test_levenshtein_distance_is_capped() {
        let long_a = "a".repeat(LEVENSHTEIN_MAX_CHARS + 1);
        let long_b = "b".repeat(LEVENSHTEIN_MAX_CHARS + 10);
        assert_eq!(levenshtein_distance_bounded(&long_a, "a"), None);
        // Saturates at the upper bound instead of allocating a matrix.
        assert_eq!(
            levenshtein_distance(&long_a, &long_b),
            LEVENSHTEIN_MAX_CHARS + 10
        );
        let at_cap = "a".repeat(LEVENSHTEIN_MAX_CHARS);
        assert_eq!(levenshtein_distance_bounded(&at_cap, &at_cap), Some(0));
    }

    #[test]
    fn test_ngram_similarity() {
        let ngrams1 = generate_ngrams("hello", 3);
        let ngrams2 = generate_ngrams("hello", 3);
        assert!((ngram_similarity(&ngrams1, &ngrams2) - 1.0).abs() < 1e-10);

        let ngrams3 = generate_ngrams("world", 3);
        let sim = ngram_similarity(&ngrams1, &ngrams3);
        assert!(sim < 1.0);
    }

    #[test]
    fn test_ngram_similarity_empty() {
        // Both empty means identical (returns 1.0)
        let sim = ngram_similarity(&[], &[]);
        assert!((sim - 1.0).abs() < 1e-10);
    }

    #[test]
    fn test_calculate_idf() {
        let idf_all = calculate_idf(100, 100);
        let idf_most = calculate_idf(100, 80);
        let idf_few = calculate_idf(100, 5);

        // Term appearing in fewer docs should have higher IDF
        assert!(idf_few > idf_most && idf_most > idf_all);
        // A term in most documents weighs little, never negatively.
        assert!(idf_all > 0.0 && idf_all < 0.01);
    }

    #[test]
    fn fuzzy_edits_scale_with_term_length() {
        assert_eq!(fuzzy_edits_for(2, 2), 0);
        assert_eq!(fuzzy_edits_for(4, 2), 1);
        assert_eq!(fuzzy_edits_for(8, 2), 2);
        assert_eq!(fuzzy_edits_for(8, 1), 1);
        assert_eq!(fuzzy_edits_for(8, 0), 0);
    }

    #[test]
    fn test_index_type() {
        assert_ne!(IndexType::Hash, IndexType::Persistent);
        assert_ne!(IndexType::Fulltext, IndexType::TTL);
    }

    #[test]
    fn test_index_new() {
        let index = Index::new(
            "idx_name".to_string(),
            vec!["field1".to_string(), "field2".to_string()],
            IndexType::Persistent,
            true,
        );

        assert_eq!(index.name, "idx_name");
        assert_eq!(index.fields.len(), 2);
        assert_eq!(index.index_type, IndexType::Persistent);
        assert!(index.unique);
    }

    #[test]
    fn test_ttl_index_new() {
        let ttl_idx = TtlIndex::new("ttl_idx".to_string(), "expires_at".to_string(), 3600);

        assert_eq!(ttl_idx.name, "ttl_idx");
        assert_eq!(ttl_idx.field, "expires_at");
        assert_eq!(ttl_idx.expire_after_seconds, 3600);
    }

    #[test]
    fn fold_accents_latin_only() {
        assert_eq!(fold_accents("Élodie Hélène Çà"), "Elodie Helene Ca");
        assert_eq!(fold_accents("Straße Œuvre Øre ł"), "Strasse OEuvre Ore l");
        assert_eq!(fold_accents("e\u{0301}te\u{0301}"), "ete");
        assert_eq!(fold_accents("Москва 東京"), "Москва 東京");
        assert_eq!(fold_accents("plain ascii"), "plain ascii");
    }

    #[test]
    fn tokenize_folded_folds_only_when_asked() {
        let text = "Crème brûlée, Hélène!";
        assert_eq!(tokenize_folded(text, false), tokenize(text));
        assert_eq!(
            tokenize_folded(text, true),
            vec!["creme", "brulee", "helene"]
        );
        // Nothing a fold produces survives as a key separator.
        assert!(tokenize_folded("a:b ǀ c", true)
            .iter()
            .all(|t| !t.contains(':')));
    }

    #[test]
    fn tokenize_spans_match_tokenize_folded() {
        let samples = [
            "",
            "   ",
            "plain ascii",
            "MIXED Case",
            "hello,world",
            "hello, world",
            "foo-bar baz",
            "Crème brûlée, Hélène!",
            "Straße Œuvre Øre",
            "e\u{0301}cole",
            "e\u{0301} cole",
            "a:b ǀ c",
            "İstanbul",
            "ß",
            "préambule réplication",
            "ΣΟΣ ΟΔΥΣΣΕΥΣ",
            "Москва 東京",
        ];
        for &text in &samples {
            for fold in [false, true] {
                let terms = tokenize_folded(text, fold);
                let spans = tokenize_spans(text, fold);
                let got: Vec<&str> = spans.iter().map(|s| s.term.as_str()).collect();
                let want: Vec<&str> = terms.iter().map(String::as_str).collect();
                assert_eq!(got, want, "{text:?} fold={fold}");
                let chars: Vec<char> = text.chars().collect();
                for span in &spans {
                    assert!(span.start < span.end && span.end <= chars.len(), "{span:?}");
                }
            }
        }

        let text = "xxxx Hélène yyyy";
        let chars: Vec<char> = text.chars().collect();
        let folded = tokenize_spans(text, true);
        let helene = folded.iter().find(|s| s.term == "helene").unwrap();
        assert_eq!(
            chars[helene.start..helene.end].iter().collect::<String>(),
            "Hélène"
        );

        let sharp = tokenize_spans("Straße", true);
        assert_eq!(sharp[0].term, "strasse");
        assert_eq!(sharp[0].end - sharp[0].start, "Straße".chars().count());

        // A comma is not a gap: one term, and the span covers it.
        let joined = tokenize_spans("hello,world", false);
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].term, "helloworld");
        assert_eq!(joined[0].start, 0);
        assert_eq!(joined[0].end, "hello,world".chars().count());
    }

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn find_phrase_requires_order_and_counts_slop() {
        let query = words("replication asynchrone");
        assert_eq!(
            find_phrase(&words("replication asynchrone"), &query, 0, 0),
            Some(PhraseHit {
                start: 0,
                end: 1,
                tokens: vec![0, 1]
            })
        );
        assert!(find_phrase(&words("asynchrone replication"), &query, 0, 0).is_none());
        // Still in the wrong order, however large the window.
        assert!(find_phrase(&words("asynchrone replication"), &query, usize::MAX, 0).is_none());
        let distant = words("replication un deux asynchrone");
        assert!(find_phrase(&distant, &query, 0, 0).is_none());
        assert!(find_phrase(&distant, &query, 1, 0).is_none());
        assert_eq!(
            find_phrase(&distant, &query, 2, 0).map(|hit| hit.tokens),
            Some(vec![0, 3])
        );
        let one = words("replication un asynchrone");
        assert!(find_phrase(&one, &query, 0, 0).is_none());
        assert_eq!(
            find_phrase(&one, &query, 1, 0).map(|hit| hit.tokens),
            Some(vec![0, 2])
        );
        // A huge slop still requires the words, in order, somewhere.
        assert_eq!(
            find_phrase(&one, &query, usize::MAX, 0).map(|hit| hit.tokens),
            Some(vec![0, 2])
        );
    }

    #[test]
    fn find_phrase_picks_the_tightest_then_the_earliest() {
        // The later pair is adjacent; the earlier one has a filler.
        let query = words("a b");
        assert_eq!(
            find_phrase(&words("a x b a b"), &query, 1, 0).map(|hit| hit.tokens),
            Some(vec![3, 4])
        );
        // Two adjacent pairs: the earliest start wins.
        assert_eq!(
            find_phrase(&words("a b x a b"), &query, 0, 0).map(|hit| hit.tokens),
            Some(vec![0, 1])
        );
    }

    #[test]
    fn find_phrase_repeated_words_short_words_and_fuzzy() {
        let repeated = words("cluster cluster");
        assert!(find_phrase(&words("cluster cluster"), &repeated, 0, 0).is_some());
        assert!(find_phrase(&words("cluster"), &repeated, 5, 0).is_none());
        assert!(find_phrase(&words("cluster du cluster"), &repeated, 0, 0).is_none());
        assert_eq!(
            find_phrase(&words("cluster du cluster"), &repeated, 1, 0).map(|hit| hit.tokens),
            Some(vec![0, 2])
        );

        // "de" is kept. Two letters get no fuzzy edits, so "xx" cannot stand in.
        let phrase = words("base de donnees");
        assert!(find_phrase(&words("base de donnees"), &phrase, 0, 0).is_some());
        assert!(find_phrase(&words("base xx donnees"), &phrase, 0, 2).is_none());

        let fuzzy = words("replicaton cluster");
        let stored = words("replication cluster");
        assert!(find_phrase(&stored, &fuzzy, 0, 0).is_none());
        assert_eq!(
            find_phrase(&stored, &fuzzy, 0, 1).map(|hit| hit.tokens),
            Some(vec![0, 1])
        );
        assert!(find_phrase(&words("cluster replication"), &fuzzy, 0, 1).is_none());

        // One word has no order. The caller treats that as "no phrase".
        assert!(find_phrase(&words("replication"), &words("replication"), 0, 0).is_none());
    }

    #[test]
    fn test_extract_field_value_simple() {
        let doc = json!({"name": "Alice", "age": 30});

        assert_eq!(extract_field_value(&doc, "name"), json!("Alice"));
        assert_eq!(extract_field_value(&doc, "age"), json!(30));
        assert_eq!(extract_field_value(&doc, "missing"), Value::Null);
    }

    #[test]
    fn test_extract_field_value_nested() {
        let doc = json!({
            "user": {
                "profile": {
                    "name": "Bob"
                }
            }
        });

        assert_eq!(extract_field_value(&doc, "user.profile.name"), json!("Bob"));
        assert_eq!(extract_field_value(&doc, "user.missing"), Value::Null);
    }

    #[test]
    fn test_fulltext_match() {
        let match_result = FulltextMatch {
            doc_key: "doc1".to_string(),
            score: 2.5,
            matched_terms: vec!["hello".to_string()],
            field: "body".to_string(),
            spans: vec![(0, 5)],
        };

        assert_eq!(match_result.doc_key, "doc1");
        assert!((match_result.score - 2.5).abs() < 1e-10);
    }

    #[test]
    fn test_index_serialization() {
        let index = Index::new(
            "test_idx".to_string(),
            vec!["field".to_string()],
            IndexType::Hash,
            false,
        );

        let json = serde_json::to_string(&index).unwrap();
        assert!(json.contains("test_idx"));
        assert!(json.contains("Hash"));

        let deserialized: Index = serde_json::from_str(&json).unwrap();
        assert_eq!(index.name, deserialized.name);
    }

    #[test]
    fn test_index_stats() {
        let stats = IndexStats {
            name: "idx".to_string(),
            index_type: IndexType::Persistent,
            fields: vec!["field1".to_string()],
            field: "field1".to_string(),
            unique: true,
            unique_values: 500,
            indexed_documents: 1000,
            min_length: None,
            fold_accents: None,
            sparse: Some(true),
        };

        assert_eq!(stats.indexed_documents, 1000);
        assert_eq!(stats.unique_values, 500);
    }

    #[test]
    fn test_bm25_score_empty() {
        let query_terms: Vec<String> = vec![];
        let doc_terms: Vec<String> = vec![];
        let term_doc_freq = std::collections::HashMap::new();

        let score = bm25_score(&query_terms, &doc_terms, 0, 1.0, 1, &term_doc_freq);
        assert!((score - 0.0).abs() < 1e-10);
    }

    /// BM25 against the formula written out here, on terms that differ in
    /// frequency, rarity and document length (card #1188: the mutation pass
    /// left 28 changes to `bm25_score` and 3 to `calculate_idf` unnoticed).
    #[test]
    fn bm25_is_the_formula() {
        let terms = |s: &str| -> Vec<String> { s.split(' ').map(str::to_string).collect() };
        let df: std::collections::HashMap<String, usize> = [
            ("rare".to_string(), 2),
            ("common".to_string(), 90),
            ("absent".to_string(), 0),
        ]
        .into_iter()
        .collect();
        let idf = |n: f64, d: f64| (1.0 + (n - d + 0.5) / (d + 0.5)).ln();
        let part = |tf: f64, len: f64, avg: f64, n: f64, d: f64| {
            idf(n, d) * tf * (BM25_K1 + 1.0) / (tf + BM25_K1 * (1.0 - BM25_B + BM25_B * len / avg))
        };
        let cases = [
            // (query, document, average length, documents)
            ("rare", "rare rare common x y", 4.0, 100usize),
            ("rare common", "rare common common x", 10.0, 100),
            (
                "common rare absent",
                "common x x x x x x x x rare",
                3.0,
                100,
            ),
            ("rare", "rare", 1.0, 3),
        ];
        for (q, d, avg, n) in cases {
            let (q, d) = (terms(q), terms(d));
            let mut want = 0.0;
            for t in &q {
                let tf = d.iter().filter(|x| *x == t).count() as f64;
                let df_t = *df.get(t).unwrap_or(&0) as f64;
                if tf > 0.0 && df_t > 0.0 {
                    want += part(tf, d.len() as f64, avg, (n as f64).max(df_t), df_t);
                }
            }
            let got = bm25_score(&q, &d, d.len(), avg, n, &df);
            assert!(
                (got - want).abs() < 1e-12,
                "{q:?} in {d:?}: {got} against {want}"
            );
            assert!(got > 0.0, "{q:?} in {d:?} scores");
        }
        // Rarer and more frequent weigh more; a longer document less.
        let one =
            |q: &str, d: &str| bm25_score(&terms(q), &terms(d), terms(d).len(), 5.0, 100, &df);
        assert!(one("rare", "rare a b") > one("common", "common a b"));
        assert!(one("rare", "rare rare a") > one("rare", "rare a b"));
        assert!(one("rare", "rare a b") > one("rare", "rare a b c d e f g"));
        // Nothing to score.
        assert_eq!(bm25_score(&[], &terms("rare"), 1, 1.0, 10, &df), 0.0);
        assert_eq!(bm25_score(&terms("rare"), &[], 0, 1.0, 10, &df), 0.0);
        assert_eq!(
            bm25_score(&terms("rare"), &terms("rare"), 1, 1.0, 0, &df),
            0.0
        );
        // IDF: the Lucene form, zero without documents or occurrences, and
        // N raised to the frequency when a count ran ahead of it.
        assert!((calculate_idf(100, 2) - idf(100.0, 2.0)).abs() < 1e-12);
        assert!((calculate_idf(100, 90) - idf(100.0, 90.0)).abs() < 1e-12);
        assert_eq!(calculate_idf(0, 3), 0.0);
        assert_eq!(calculate_idf(10, 0), 0.0);
        assert!((calculate_idf(3, 5) - idf(5.0, 5.0)).abs() < 1e-12);
        assert!(calculate_idf(100, 2) > calculate_idf(100, 90));
    }

    /// What the replication log keys an index by, the bits a quantization
    /// keeps, and the trigram fold (card #1188: survivors of the mutation
    /// pass, read nowhere else in the package's tests).
    #[test]
    fn small_accessors_say_what_they_hold() {
        let geo = IndexSpec::Geo {
            name: "near".to_string(),
            field: "at".to_string(),
        };
        let ttl = IndexSpec::Ttl {
            name: "expiry".to_string(),
            field: "at".to_string(),
            expire_after_seconds: 60,
        };
        assert_eq!(geo.name(), "near");
        assert_eq!(ttl.name(), "expiry");

        assert_eq!(VectorQuantization::None.bits(), None);
        assert_eq!(VectorQuantization::Scalar.bits(), Some(8));
        assert_eq!(VectorQuantization::Binary.bits(), Some(1));
        assert_eq!(VectorQuantization::Pq.bits(), None);

        assert_eq!(trigram_fold("aBc"), vec!['A', 'B', 'C']);
        assert_eq!(trigram_fold("ß"), vec!['S', 'S']);
        assert_eq!(trigram_fold(""), Vec::<char>::new());
    }
}
