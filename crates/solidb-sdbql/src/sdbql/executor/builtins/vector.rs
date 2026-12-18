//! Vector functions on values: `VECTOR_AVG` (the centroid of vectors, also
//! a COLLECT aggregate) and `MMR` (maximal marginal relevance: results
//! that are relevant and unlike each other).

use super::misc::{lookup_path, type_name};
use crate::error::{DbError, DbResult};
use crate::sdbql::executor::exact_sum::ExactSum;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    Ok(Some(match name {
        "VECTOR_AVG" => vector_avg(args)?,
        "VECTOR_CENTROID" if matches!(args, [_] | [_, Value::Bool(_)]) => {
            let mut center = vector_avg(&args[..1])?;
            if args.get(1) == Some(&Value::Bool(true)) {
                if let Some(coords) = center.as_array_mut() {
                    // Scale first so a finite vector can have a norm above f64::MAX.
                    let scale = coords
                        .iter()
                        .filter_map(Value::as_f64)
                        .map(f64::abs)
                        .fold(0.0, f64::max);
                    if scale > 0.0 {
                        let norm = coords
                            .iter()
                            .filter_map(Value::as_f64)
                            .map(|x| (x / scale).powi(2))
                            .sum::<f64>()
                            .sqrt();
                        for v in coords {
                            *v = (v.as_f64().ok_or_else(|| {
                                err("VECTOR_CENTROID: invalid coordinate".into())
                            })? / scale
                                / norm)
                                .into();
                        }
                    }
                }
            }
            center
        }
        "VECTOR_CENTROID" => {
            return Err(DbError::ExecutionError(
                "VECTOR_CENTROID expects vectors and an optional boolean".into(),
            ))
        }
        "MMR" => mmr(args)?,
        _ => return Ok(None),
    }))
}

fn err(text: String) -> DbError {
    DbError::ExecutionError(text)
}

/// A vector: an array of numbers. `what` names it in the error.
fn vector(name: &str, what: &str, v: &Value) -> Result<Vec<f64>, String> {
    let Value::Array(items) = v else {
        return Err(format!(
            "{name}: {what} must be a vector (an array of numbers), not {}",
            type_name(v)
        ));
    };
    items
        .iter()
        .map(|x| {
            x.as_f64()
                .ok_or_else(|| format!("{name}: {what} must be a vector (an array of numbers)"))
        })
        .collect()
}

/// The sum of vectors of one dimension, dimension by dimension — exact, so
/// that their mean is the same in whatever order they come and however
/// they are split between threads or shards. What it refuses (a value that
/// is not a vector, vectors of several dimensions) does not depend on the
/// order either.
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Centroid {
    sums: Vec<ExactSum>,
    count: u64,
    /// The smallest and the largest dimension met.
    low: usize,
    high: usize,
    /// A value that is not an array of numbers was met.
    not_a_vector: bool,
    /// Why there is no mean, from the three fields above.
    bad: Option<String>,
}

impl Centroid {
    fn judge(&mut self) {
        self.bad = if self.not_a_vector {
            Some("VECTOR_AVG: every value must be a vector (an array of numbers) or null".into())
        } else if self.low != self.high {
            Some(format!(
                "VECTOR_AVG: vectors must have the same dimension (from {} to {} here)",
                self.low, self.high
            ))
        } else {
            None
        };
        if self.bad.is_some() {
            self.sums = Vec::new();
        }
    }

    /// Add a value: a vector, or what [`Self::failure`] will report.
    pub fn push(&mut self, value: &Value) {
        let vector = match value {
            Value::Array(items) => items.iter().map(Value::as_f64).collect::<Option<Vec<_>>>(),
            _ => None,
        };
        let Some(vector) = vector else {
            self.not_a_vector = true;
            return self.judge();
        };
        if self.count == 0 {
            (self.low, self.high) = (vector.len(), vector.len());
            if self.bad.is_none() {
                self.sums = vec![ExactSum::default(); vector.len()];
            }
        } else {
            self.low = self.low.min(vector.len());
            self.high = self.high.max(vector.len());
        }
        self.count += 1;
        if self.low != self.high {
            return self.judge();
        }
        if self.bad.is_none() {
            for (sum, x) in self.sums.iter_mut().zip(vector) {
                sum.add(x);
            }
        }
    }

    pub fn merge(&mut self, other: &Centroid) {
        self.not_a_vector |= other.not_a_vector;
        match (self.count, other.count) {
            (_, 0) => {}
            (0, _) => {
                (self.low, self.high) = (other.low, other.high);
                self.sums = other.sums.clone();
            }
            _ => {
                self.low = self.low.min(other.low);
                self.high = self.high.max(other.high);
                if self.low == self.high && !self.not_a_vector {
                    for (sum, theirs) in self.sums.iter_mut().zip(&other.sums) {
                        sum.merge(theirs);
                    }
                }
            }
        }
        self.count += other.count;
        self.judge();
    }

    /// Why there is no mean: a value was not a vector, or two vectors
    /// differ in dimension.
    pub fn failure(&self) -> Option<&str> {
        self.bad.as_deref()
    }

    /// The mean vector; `None` when no vector was added (or when
    /// [`Self::failure`] says why not).
    pub fn mean(&self) -> Option<Value> {
        (self.count > 0 && self.bad.is_none()).then(|| {
            Value::Array(
                self.sums
                    .iter()
                    .map(|sum| super::stats::float_or_null(Some(sum.value() / self.count as f64)))
                    .collect(),
            )
        })
    }
}

/// `VECTOR_AVG(vectors)`: the mean of the vectors, dimension by dimension
/// — the centroid of a set of embeddings (a user's taste from what they
/// read, a category from its products). Nulls are skipped; null when there
/// is no vector; an error when two vectors differ in dimension.
///
/// Also an aggregate: `COLLECT c = d.category AGGREGATE center =
/// VECTOR_AVG(d.embedding)`.
fn vector_avg(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "VECTOR_AVG";
    let [vectors] = args else {
        return Err(err(format!(
            "{NAME} requires 1 argument: an array of vectors"
        )));
    };
    let vectors = match vectors {
        Value::Null => return Ok(Value::Null),
        Value::Array(vectors) => vectors,
        other => {
            return Err(err(format!(
                "{NAME}: expects an array of vectors, not {}",
                type_name(other)
            )))
        }
    };
    let mut centroid = Centroid::default();
    for v in vectors.iter().filter(|v| !v.is_null()) {
        centroid.push(v);
    }
    match centroid.failure() {
        Some(why) => Err(err(why.to_string())),
        None => Ok(centroid.mean().unwrap_or(Value::Null)),
    }
}

/// Most candidates MMR chooses among: it is a re-ranking of the best
/// results of a search, and compares each candidate to each one chosen.
const MAX_MMR_CANDIDATES: usize = 10_000;

/// `v` at length 1 (as it is when it has none), so that a dot product of
/// two is their cosine similarity.
fn unit(mut v: Vec<f64>) -> Vec<f64> {
    let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm > 0.0 && norm.is_finite() {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// `MMR(candidates, query, k, [lambda], [field])`: the `k` candidates that
/// are closest to the `query` vector while unlike each other — maximal
/// marginal relevance, the usual way to keep ten near-identical chunks of
/// one document out of the context given to a model.
///
/// Candidates are vectors, or objects holding their vector at `field`
/// (`"embedding"` by default; a path like `"meta.vector"` works). They are
/// chosen one by one: each time the one with the highest `lambda ×
/// similarity to the query − (1 − lambda) × similarity to the closest one
/// already chosen` (cosine similarities). `lambda` is 0.5 by default: 1 is
/// plain ranking by similarity, 0 looks only for variety. The candidates
/// chosen are returned as they were given, in the order chosen.
fn mmr(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "MMR";
    if args.len() < 3 || args.len() > 5 {
        return Err(err(format!(
            "{NAME} requires 3-5 arguments: candidates, query vector, k, [lambda], [field]"
        )));
    }
    let candidates = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Array(candidates) => candidates,
        other => {
            return Err(err(format!(
                "{NAME}: the candidates must be an array, not {}",
                type_name(other)
            )))
        }
    };
    if candidates.len() > MAX_MMR_CANDIDATES {
        return Err(err(format!(
            "{NAME}: chooses among {MAX_MMR_CANDIDATES} candidates at most ({} given): keep the \
             best of the search first",
            candidates.len()
        )));
    }
    let query = unit(vector(NAME, "the query", &args[1]).map_err(err)?);
    let k = super::array::as_count(&args[2])
        .ok_or_else(|| err(format!("{NAME}: k is a whole number of results, 0 or more")))?;
    let k = usize::try_from(k)
        .unwrap_or(usize::MAX)
        .min(candidates.len());
    let lambda = match args.get(3) {
        None | Some(Value::Null) => 0.5,
        Some(v) => v
            .as_f64()
            .filter(|l| (0.0..=1.0).contains(l))
            .ok_or_else(|| err(format!("{NAME}: lambda is a number from 0 to 1")))?,
    };
    let field = match args.get(4) {
        None | Some(Value::Null) => "embedding",
        Some(Value::String(field)) => field.as_str(),
        Some(_) => return Err(err(format!("{NAME}: the field is a name or a path"))),
    };

    let mut vectors = Vec::with_capacity(candidates.len());
    for (i, candidate) in candidates.iter().enumerate() {
        let what = format!("candidate {}", i + 1);
        let raw = match candidate {
            Value::Object(_) => lookup_path(candidate, field)
                .filter(|v| !v.is_null())
                .ok_or_else(|| err(format!("{NAME}: {what} has no vector at '{field}'")))?,
            other => other,
        };
        let v = vector(NAME, &what, raw).map_err(err)?;
        if v.len() != query.len() {
            return Err(err(format!(
                "{NAME}: {what} has {} dimensions and the query {}",
                v.len(),
                query.len()
            )));
        }
        vectors.push(unit(v));
    }

    let relevance: Vec<f64> = vectors.iter().map(|v| dot(v, &query)).collect();
    // For each candidate, its similarity to the closest one chosen so far.
    let mut closest = vec![f64::NEG_INFINITY; vectors.len()];
    let mut chosen = vec![false; vectors.len()];
    let mut out = Vec::with_capacity(k);
    for _ in 0..k {
        let mut best: Option<(usize, f64)> = None;
        for i in (0..vectors.len()).filter(|i| !chosen[*i]) {
            // Nothing is chosen yet: only the query counts.
            let redundancy = if out.is_empty() { 0.0 } else { closest[i] };
            let score = lambda * relevance[i] - (1.0 - lambda) * redundancy;
            // On a tie (the first pick when lambda is 0, every pick after
            // a candidate equal to the query when it is 0.5), the closer to
            // the query, so that the order of the candidates decides last.
            let better = best.is_none_or(|(top, top_score)| {
                score > top_score || (score == top_score && relevance[i] > relevance[top])
            });
            if better {
                best = Some((i, score));
            }
        }
        let Some((pick, _)) = best else { break };
        chosen[pick] = true;
        out.push(candidates[pick].clone());
        for i in (0..vectors.len()).filter(|i| !chosen[*i]) {
            closest[i] = closest[i].max(dot(&vectors[i], &vectors[pick]));
        }
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    #[test]
    fn vector_avg() {
        assert_eq!(
            call("VECTOR_AVG", &[json!([[1, 2, 3], [3, 4, 5]])]),
            json!([2.0, 3.0, 4.0])
        );
        assert_eq!(
            call("VECTOR_AVG", &[json!([[1.5, -2], null, [0.5, 4]])]),
            json!([1.0, 1.0])
        );
        assert_eq!(call("VECTOR_AVG", &[json!([[7, 8]])]), json!([7.0, 8.0]));
        assert_eq!(call("VECTOR_AVG", &[json!([])]), Value::Null);
        assert_eq!(call("VECTOR_AVG", &[json!([null])]), Value::Null);
        assert_eq!(call("VECTOR_AVG", &[Value::Null]), Value::Null);
        assert_eq!(call("VECTOR_AVG", &[json!([[], []])]), json!([]));
        assert!(evaluate("VECTOR_AVG", &[json!([[1, 2], [1, 2, 3]])]).is_err());
        assert!(evaluate("VECTOR_AVG", &[json!([[1, "a"]])]).is_err());
        assert!(evaluate("VECTOR_AVG", &[json!([1, 2])]).is_err());
        assert!(evaluate("VECTOR_AVG", &[json!("x")]).is_err());
        assert!(evaluate("VECTOR_AVG", &[]).is_err());
    }

    #[test]
    fn centroid_is_exact_in_any_order_and_split() {
        let vectors: Vec<Value> = (0..200)
            .map(|i| {
                let x = f64::from(i);
                json!([0.1 * x, 1e15 - x, 1.0 / (x + 1.0), -1e15 + x * 0.3])
            })
            .collect();
        let mean = |order: &mut dyn Iterator<Item = &Value>| {
            let mut c = Centroid::default();
            for v in order {
                c.push(v);
            }
            c.mean().unwrap()
        };
        let forward = mean(&mut vectors.iter());
        assert_eq!(forward, mean(&mut vectors.iter().rev()));
        // Split in three and merged, an empty part included.
        let mut parts = vec![Centroid::default(); 4];
        for (i, v) in vectors.iter().enumerate() {
            parts[i % 3].push(v);
        }
        let mut merged = Centroid::default();
        for part in parts.iter().rev() {
            merged.merge(part);
        }
        assert_eq!(merged.mean().unwrap(), forward);
        assert_eq!(merged.failure(), None);
        assert_eq!(Centroid::default().mean(), None);
    }

    #[test]
    fn centroid_refuses_the_same_in_any_order() {
        let failure = |values: &[Value]| {
            let mut c = Centroid::default();
            for v in values {
                c.push(v);
            }
            assert_eq!(c.mean(), None);
            c.failure().unwrap().to_string()
        };
        // Several dimensions: the smallest and the largest, whichever came
        // first.
        let dims = [json!([1, 2, 3]), json!([1, 2]), json!([1, 2, 3, 4])];
        let said = failure(&dims);
        assert!(said.contains("from 2 to 4"), "{said}");
        let mut back = dims.clone();
        back.reverse();
        assert_eq!(failure(&back), said);
        // Not a vector: that is said first, wherever it comes.
        let mixed = [json!([1, 2]), json!("x"), json!([1])];
        let said = failure(&mixed);
        assert!(said.contains("must be a vector"), "{said}");
        assert_eq!(failure(&[json!([1]), json!([1, 2]), json!([true])]), said);
        // Merged parts say what one pass says.
        let (mut a, mut b) = (Centroid::default(), Centroid::default());
        a.push(&dims[0]);
        b.push(&dims[1]);
        b.push(&dims[2]);
        let mut ab = a.clone();
        ab.merge(&b);
        b.merge(&a);
        assert_eq!(ab.failure(), b.failure());
        assert!(ab.failure().unwrap().contains("from 2 to 4"));
        let mut odd = Centroid::default();
        odd.push(&json!(7));
        ab.merge(&odd);
        assert!(ab.failure().unwrap().contains("must be a vector"));
        odd.merge(&a);
        assert!(odd.failure().unwrap().contains("must be a vector"));
    }

    #[test]
    fn mmr_trades_relevance_for_variety() {
        // Two near-duplicates close to the query, one further but different.
        let candidates = json!([
            {"_key": "a", "embedding": [1.0, 0.0]},
            {"_key": "a2", "embedding": [0.99, 0.05]},
            {"_key": "b", "embedding": [0.6, 0.8]},
            {"_key": "c", "embedding": [-1.0, 0.0]},
        ]);
        let keys = |args: &[Value]| -> Vec<String> {
            call("MMR", args)
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["_key"].as_str().unwrap().to_string())
                .collect()
        };
        let query = json!([1.0, 0.1]);
        // lambda 1: by similarity alone.
        assert_eq!(
            keys(&[candidates.clone(), query.clone(), json!(3), json!(1)]),
            ["a2", "a", "b"]
        );
        // The default: the duplicate gives way to the different one.
        assert_eq!(
            keys(&[candidates.clone(), query.clone(), json!(2)]),
            ["a2", "b"]
        );
        // lambda 0: only variety, after the first, which is the closest
        // (nothing is chosen yet, so every candidate ties).
        assert_eq!(
            keys(&[candidates.clone(), query.clone(), json!(2), json!(0)]),
            ["a2", "c"]
        );
        // k past the end: all of them, each once.
        let all = keys(&[candidates.clone(), query.clone(), json!(10)]);
        assert_eq!(all.len(), 4);
        assert_eq!(
            keys(&[candidates.clone(), query.clone(), json!(0)]).len(),
            0
        );
        // The whole object comes back.
        assert_eq!(
            call("MMR", &[candidates.clone(), query.clone(), json!(1)]),
            json!([{"_key": "a2", "embedding": [0.99, 0.05]}])
        );
    }

    #[test]
    fn mmr_candidates_and_fields() {
        // Bare vectors.
        assert_eq!(
            call(
                "MMR",
                &[json!([[0, 1], [1, 0], [1, 0.1]]), json!([1, 0.2]), json!(2)]
            ),
            json!([[1, 0.1], [0, 1]])
        );
        // A query equal to a candidate ties every later pick at lambda
        // 0.5 (what a candidate gains by its closeness to the query it
        // loses by its closeness to the pick): the closer one is taken,
        // whatever the order they came in.
        for candidates in [
            json!([[1, 0], [0.99, 0.05], [0.6, 0.8]]),
            json!([[1, 0], [0.6, 0.8], [0.99, 0.05]]),
        ] {
            assert_eq!(
                call("MMR", &[candidates, json!([1, 0]), json!(2)]),
                json!([[1, 0], [0.99, 0.05]])
            );
        }
        // k as a whole float.
        assert_eq!(
            call("MMR", &[json!([[0, 1], [1, 0]]), json!([1, 0]), json!(1.0)]),
            json!([[1, 0]])
        );
        assert!(evaluate("MMR", &[json!([[0, 1]]), json!([1, 0]), json!(1.5)]).is_err());
        // Another field, a path.
        let docs = json!([
            {"id": 1, "meta": {"vec": [0, 1]}},
            {"id": 2, "meta": {"vec": [1, 0]}},
        ]);
        assert_eq!(
            call(
                "MMR",
                &[
                    docs.clone(),
                    json!([1, 0]),
                    json!(1),
                    Value::Null,
                    json!("meta.vec")
                ]
            ),
            json!([{"id": 2, "meta": {"vec": [1, 0]}}])
        );
        // A vector of zeros is like nothing: similarity 0.
        assert_eq!(
            call("MMR", &[json!([[0, 0], [1, 0]]), json!([1, 0]), json!(1)]),
            json!([[1, 0]])
        );
        assert_eq!(
            call("MMR", &[json!([]), json!([1, 0]), json!(3)]),
            json!([])
        );
        assert_eq!(
            call("MMR", &[Value::Null, json!([1, 0]), json!(3)]),
            Value::Null
        );
    }

    #[test]
    fn mmr_errors() {
        let docs = json!([{"embedding": [1, 0]}, {"title": "no vector"}]);
        assert!(evaluate("MMR", &[docs.clone(), json!([1, 0]), json!(1)]).is_err());
        assert!(evaluate("MMR", &[json!([[1, 0, 0]]), json!([1, 0]), json!(1)]).is_err());
        assert!(evaluate("MMR", &[json!([[1, "x"]]), json!([1, 0]), json!(1)]).is_err());
        assert!(evaluate("MMR", &[json!([[1, 0]]), json!("q"), json!(1)]).is_err());
        assert!(evaluate("MMR", &[json!([[1, 0]]), json!([1, 0]), json!(-1)]).is_err());
        assert!(evaluate("MMR", &[json!([[1, 0]]), json!([1, 0]), json!(1.5)]).is_err());
        assert!(evaluate("MMR", &[json!([[1, 0]]), json!([1, 0]), json!(1), json!(2)]).is_err());
        assert!(evaluate(
            "MMR",
            &[
                json!([[1, 0]]),
                json!([1, 0]),
                json!(1),
                json!(0.5),
                json!(3)
            ]
        )
        .is_err());
        assert!(evaluate("MMR", &[json!("x"), json!([1, 0]), json!(1)]).is_err());
        assert!(evaluate("MMR", &[json!([[1, 0]]), json!([1, 0])]).is_err());
        let many = vec![json!([1, 0]); MAX_MMR_CANDIDATES + 1];
        assert!(evaluate("MMR", &[json!(many), json!([1, 0]), json!(1)]).is_err());
    }
}
