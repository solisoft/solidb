//! Order statistics over a sliding window. Compress numeric values once,
//! then use a Fenwick tree for logarithmic updates and rank selection.
use super::{float_or_null, parse_interval_ms, shaped_points, with_value};
use crate::error::{DbError, DbResult};
use serde_json::Value;

struct Ranks {
    values: Vec<f64>,
    tree: Vec<usize>,
    count: usize,
}

impl Ranks {
    fn new(mut values: Vec<f64>) -> Self {
        values.sort_unstable_by(f64::total_cmp);
        values.dedup_by(|a, b| a.total_cmp(b).is_eq());
        Self {
            tree: vec![0; values.len() + 1],
            values,
            count: 0,
        }
    }

    fn update(&mut self, value: f64, add: bool) {
        let mut i = self
            .values
            .binary_search_by(|v| v.total_cmp(&value))
            .expect("input was compressed")
            + 1;
        if add {
            self.count += 1
        } else {
            self.count -= 1
        }
        while i < self.tree.len() {
            if add {
                self.tree[i] += 1
            } else {
                self.tree[i] -= 1
            }
            // Advance by the lowest set bit on Rust 1.94.
            i += i & i.wrapping_neg();
        }
    }

    fn at(&self, mut rank: usize) -> f64 {
        let mut step = self.values.len().next_power_of_two();
        let mut i = 0;
        while step > 0 {
            let j = i + step;
            if j < self.tree.len() && self.tree[j] <= rank {
                i = j;
                rank -= self.tree[j];
            }
            step /= 2;
        }
        self.values[i]
    }
    fn percentile(&self, p: f64) -> Option<f64> {
        let r = self.count.checked_sub(1)? as f64 * (p / 100.0);
        let f = r.fract();
        Some(self.at(r.floor() as usize) * (1.0 - f) + self.at(r.ceil() as usize) * f)
    }
}

pub(super) fn evaluate(name: &str, args: &[Value]) -> DbResult<Value> {
    let arity = match name {
        "ANOMALY_SCORE" => 1,
        "MOVING_MEDIAN" => 2,
        _ => 3,
    };
    if args.len() != arity {
        return Err(DbError::ExecutionError(format!(
            "{name} expects {arity} arguments"
        )));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let pts = shaped_points(name, &args[0])?;
    let nums: Vec<_> = pts.iter().filter_map(|p| p.v).collect();
    if name == "ANOMALY_SCORE" {
        let mut values = nums;
        let center = super::super::math::percentile_of(&mut values, 50.0, true);
        let scale = center.and_then(|m| {
            for x in &mut values {
                *x = (*x - m).abs()
            }
            super::super::math::percentile_of(&mut values, 50.0, true)
        });
        return Ok(Value::Array(
            pts.iter()
                .map(|p| {
                    let score = match (p.v, center, scale) {
                        (Some(x), Some(m), Some(s)) if s > 0.0 => {
                            Some(0.6744897501960817 * ((x - m) / s).abs())
                        }
                        _ => None,
                    };
                    with_value(p, float_or_null(score))
                })
                .collect(),
        ));
    }
    let p = match args.get(2) {
        None => 50.0,
        Some(x) => x
            .as_f64()
            .filter(|v| (0.0..=100.0).contains(v))
            .ok_or_else(|| {
                DbError::ExecutionError(format!("{name} expects a percentile between 0 and 100"))
            })?,
    };
    let (size, duration) = match &args[1] {
        Value::String(s) => (usize::MAX, Some(parse_interval_ms(s)?)),
        v => (
            super::super::array::as_count(v)
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    DbError::ExecutionError(format!("{name} expects a positive window"))
                })? as usize,
            None,
        ),
    };
    let mut ranks = Ranks::new(nums);
    let mut start = 0;
    let mut out = Vec::with_capacity(pts.len());
    for (i, pt) in pts.iter().enumerate() {
        if let Some(v) = pt.v {
            ranks.update(v, true)
        }
        while start < i
            && (i - start >= size
                || duration.is_some_and(|ms| pt.t.saturating_sub(pts[start].t) >= ms))
        {
            if let Some(v) = pts[start].v {
                ranks.update(v, false)
            }
            start += 1;
        }
        out.push(with_value(pt, float_or_null(ranks.percentile(p))));
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rolling_ranks_agree_with_repeated_selection() {
        let a: Vec<_> = (0..100)
            .map(|i| {
                if i % 7 == 0 {
                    Value::Null
                } else {
                    Value::from((i * 37) % 13)
                }
            })
            .collect();
        for n in [1, 3, 16, 101] {
            for p in [0., 1., 40., 50., 99., 100.] {
                let got = evaluate(
                    "MOVING_PERCENTILE",
                    &[Value::Array(a.clone()), n.into(), p.into()],
                )
                .unwrap();
                for i in 0..a.len() {
                    let mut sample: Vec<_> = a[(i + 1).saturating_sub(n)..=i]
                        .iter()
                        .filter_map(Value::as_f64)
                        .collect();
                    let expected =
                        crate::sdbql::executor::builtins::math::percentile_of(&mut sample, p, true);
                    match (got[i].as_f64(), expected) {
                        (Some(a), Some(b)) => assert!((a - b).abs() < 1e-10),
                        (x, y) => assert_eq!(x, y),
                    }
                }
            }
        }
    }
}
