//! Statistics of two variables: `CORR`, `COVAR_POP`, `COVAR_SAMP`,
//! `REGR_SLOPE`, `REGR_INTERCEPT`, `REGR_R2`, `WEIGHTED_AVG`; and of the
//! shape of one: `MAD`, `SKEWNESS`, `KURTOSIS`.
//!
//! Each exists twice, from the same [`Comoments`]: as a function of two
//! arrays here (`CORR(ys, xs)`), and as a `COLLECT AGGREGATE` function of two
//! expressions read on every row (`CORR(doc.y, doc.x)`, in `aggregation.rs`).
//! As in SQL the dependent variable comes first, and a pair is only counted
//! when both of its values are numbers.

use crate::error::{DbError, DbResult};
use crate::sdbql::executor::exact_sum::ExactSum;
use serde_json::Value;

/// Which statistic of the pairs is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Bivariate {
    /// Pearson's correlation coefficient, from -1 to 1.
    Corr,
    /// Population covariance.
    CovarPop,
    /// Sample covariance (needs two pairs).
    CovarSamp,
    /// Slope of the least-squares line `y = slope · x + intercept`.
    Slope,
    /// Where that line crosses `x = 0`.
    Intercept,
    /// Share of the variance of `y` the line explains, from 0 to 1.
    R2,
    /// The mean of `y` weighted by `x`: `Σ(x·y) / Σx`.
    WeightedAvg,
    SumProduct,
}

impl Bivariate {
    /// The statistic a function name (upper-case) stands for.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "CORR" => Self::Corr,
            "COVAR_POP" => Self::CovarPop,
            "COVAR_SAMP" => Self::CovarSamp,
            "REGR_SLOPE" => Self::Slope,
            "REGR_INTERCEPT" => Self::Intercept,
            "REGR_R2" => Self::R2,
            "SUM_PRODUCT" => Self::SumProduct,
            "WEIGHTED_AVG" => Self::WeightedAvg,
            _ => return None,
        })
    }
}

/// What the statistics of pairs `(y, x)` are computed from: how many pairs,
/// and the exact sums of `x`, `y`, `x²`, `y²` and `x·y` ([`ExactSum`]).
///
/// As [`super::math::Moments`] does for the variance: `n·Σxy − Σx·Σy` has no
/// cancellation when the sums are exact and the subtraction is too, so the
/// result is rounded once and is the same for any order of the pairs and any
/// split of them — which is what lets a parallel scan merge partial results.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Comoments {
    n: u64,
    x: ExactSum,
    y: ExactSum,
    xx: ExactSum,
    yy: ExactSum,
    xy: ExactSum,
}

impl Comoments {
    /// One more pair.
    #[inline]
    pub fn push(&mut self, y: f64, x: f64) {
        self.n += 1;
        self.x.add(x);
        self.y.add(y);
        self.xx.add_square(x);
        self.yy.add_square(y);
        self.xy.add_product(x, y);
    }

    /// The pairs of `other` too.
    pub fn merge(&mut self, other: &Comoments) {
        self.n += other.n;
        self.x.merge(&other.x);
        self.y.merge(&other.y);
        self.xx.merge(&other.xx);
        self.yy.merge(&other.yy);
        self.xy.merge(&other.xy);
    }

    /// `n·Σab − Σa·Σb`, every product added exactly, rounded once. `None`
    /// when a sum left the range of a double.
    fn spread(n: f64, ab: &ExactSum, a: &ExactSum, b: &ExactSum) -> Option<f64> {
        let (ab, a, b) = (ab.parts()?, a.parts()?, b.parts()?);
        let mut spread = ExactSum::default();
        for part in ab {
            spread.add_product(n, part);
        }
        for p in a {
            for q in b {
                spread.add_product(-p, q);
            }
        }
        Some(spread.value()).filter(|v| v.is_finite())
    }

    /// The statistic, or `None` where it is not defined: no pair at all, a
    /// single pair for the sample covariance, an `x` that never varies for
    /// the regression, an `x` or a `y` that never varies for the
    /// correlation. `REGR_R2` is 1 when `y` never varies (the line fits it
    /// exactly), as in SQL.
    pub fn result(&self, what: Bivariate) -> Option<f64> {
        if self.n == 0 {
            return None;
        }
        if what == Bivariate::SumProduct {
            return Some(self.xy.value());
        }
        if what == Bivariate::WeightedAvg {
            // Both sums are exact. The quotient is taken from them and
            // not from their rounded values: a first quotient, then the
            // exact remainder `Σwx − q·Σw` divided in turn corrects it, so
            // that 0.1 weighted three times gives 0.1.
            let weights = self.x.value();
            if weights == 0.0 || !weights.is_finite() {
                return None;
            }
            let first = self.xy.value() / weights;
            if !first.is_finite() {
                return None;
            }
            let mut rest = self.xy.clone();
            for part in self.x.parts()? {
                rest.add_product(-first, part);
            }
            let value = first + rest.value() / weights;
            return value.is_finite().then_some(value);
        }
        let n = self.n as f64;
        let sxy = Self::spread(n, &self.xy, &self.x, &self.y)?;
        // (Below zero only when squares so small that they are rounded.)
        let sxx = Self::spread(n, &self.xx, &self.x, &self.x)?.max(0.0);
        let syy = Self::spread(n, &self.yy, &self.y, &self.y)?.max(0.0);
        // One product under one root: points on a line give exactly 1
        // where the two spreads multiply to a square, which two roots
        // multiplied miss by a digit. Kept for when the product leaves the
        // range of a float.
        let both = sxx * syy;
        let value = match what {
            Bivariate::CovarPop => sxy / (n * n),
            Bivariate::CovarSamp => {
                if self.n < 2 {
                    return None;
                }
                sxy / (n * (n - 1.0))
            }
            Bivariate::Corr => {
                if sxx == 0.0 || syy == 0.0 {
                    return None;
                }
                if both.is_normal() {
                    (sxy / both.sqrt()).clamp(-1.0, 1.0)
                } else {
                    (sxy / (sxx.sqrt() * syy.sqrt())).clamp(-1.0, 1.0)
                }
            }
            Bivariate::Slope => {
                if sxx == 0.0 {
                    return None;
                }
                sxy / sxx
            }
            Bivariate::Intercept => {
                if sxx == 0.0 {
                    return None;
                }
                (self.y.value() - sxy / sxx * self.x.value()) / n
            }
            Bivariate::WeightedAvg | Bivariate::SumProduct => return None,
            Bivariate::R2 => {
                if sxx == 0.0 {
                    return None;
                }
                if syy == 0.0 {
                    1.0
                } else if both.is_normal() && (sxy * sxy).is_finite() {
                    (sxy * sxy / both).clamp(0.0, 1.0)
                } else {
                    ((sxy / sxx) * (sxy / syy)).clamp(0.0, 1.0)
                }
            }
        };
        value.is_finite().then_some(value)
    }
}

/// A statistic of the shape of one variable, computed from all its values
/// (as `MEDIAN` is): the function of an array, and the `COLLECT AGGREGATE`
/// function of a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Shape {
    GeometricMean,
    HarmonicMean,
    /// The median of the distances to the median.
    Mad,
    /// The sample skewness (adjusted Fisher-Pearson), as Excel's `SKEW`.
    Skewness,
    /// The sample excess kurtosis, as Excel's `KURT`: 0 for a normal law.
    Kurtosis,
}

impl Shape {
    /// The statistic a function name (upper-case) stands for.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "GEOMETRIC_MEAN" => Self::GeometricMean,
            "HARMONIC_MEAN" => Self::HarmonicMean,
            "MAD" => Self::Mad,
            "SKEWNESS" => Self::Skewness,
            "KURTOSIS" => Self::Kurtosis,
            _ => return None,
        })
    }

    /// The statistic of `nums` (reordered), or `None` where it is not
    /// defined: no value for MAD, fewer than 3 values for the skewness or 4
    /// for the kurtosis, values that do not vary.
    pub fn of(self, nums: &mut [f64]) -> Option<f64> {
        let value = match self {
            Self::GeometricMean | Self::HarmonicMean => {
                if nums.is_empty() || nums.iter().any(|&v| v <= 0.0) {
                    return None;
                }
                let n = nums.len() as f64;
                if self == Self::GeometricMean {
                    (nums.iter().map(|x| x.ln()).sum::<f64>() / n).exp()
                } else {
                    let min = nums.iter().copied().fold(f64::INFINITY, f64::min);
                    min * (n / nums.iter().map(|x| min / x).sum::<f64>())
                }
            }
            Self::Mad => {
                let middle = median(nums)?;
                let mut gaps: Vec<f64> = nums.iter().map(|x| (x - middle).abs()).collect();
                median(&mut gaps)?
            }
            Self::Skewness | Self::Kurtosis => {
                let n = nums.len() as f64;
                if nums.len() < if self == Self::Skewness { 3 } else { 4 } {
                    return None;
                }
                // In ascending order, so that the sums, and their last
                // digit, do not depend on the order the rows came in nor
                // on another aggregate of the same values.
                nums.sort_unstable_by(f64::total_cmp);
                // Two passes: the mean, then the moments about it.
                let mean = nums.iter().sum::<f64>() / n;
                let (mut m2, mut m3, mut m4) = (0.0, 0.0, 0.0);
                for x in nums.iter() {
                    let d = x - mean;
                    let d2 = d * d;
                    m2 += d2;
                    m3 += d2 * d;
                    m4 += d2 * d2;
                }
                let (m2, m3, m4) = (m2 / n, m3 / n, m4 / n);
                if m2 <= 0.0 || !m2.is_normal() {
                    return None;
                }
                if self == Self::Skewness {
                    let g1 = m3 / m2.powf(1.5);
                    g1 * (n * (n - 1.0)).sqrt() / (n - 2.0)
                } else {
                    let g2 = m4 / (m2 * m2) - 3.0;
                    ((n + 1.0) * g2 + 6.0) * (n - 1.0) / ((n - 2.0) * (n - 3.0))
                }
            }
        };
        value.is_finite().then_some(value)
    }
}

/// The median of `nums` (reordered); `None` when there is none.
fn median(nums: &mut [f64]) -> Option<f64> {
    if nums.is_empty() {
        return None;
    }
    nums.sort_unstable_by(f64::total_cmp);
    let mid = nums.len() / 2;
    Some(if nums.len() % 2 == 1 {
        nums[mid]
    } else {
        nums[mid - 1] / 2.0 + nums[mid] / 2.0
    })
}

/// `MAD(values)`, `SKEWNESS(values)`, `KURTOSIS(values)`: what is not a
/// number is skipped, as MEDIAN and the aggregate forms do; a null array
/// gives null.
fn shape(name: &str, what: Shape, args: &[Value]) -> DbResult<Value> {
    if args.len() != 1 {
        return Err(DbError::ExecutionError(format!(
            "{name} requires 1 argument: an array of numbers"
        )));
    }
    let items = match &args[0] {
        Value::Null => return Ok(Value::Null),
        Value::Array(items) => items,
        _ => {
            return Err(DbError::ExecutionError(format!(
                "{name}: expects an array of numbers"
            )))
        }
    };
    let mut nums: Vec<f64> = items.iter().filter_map(Value::as_f64).collect();
    Ok(float_or_null(what.of(&mut nums)))
}

/// A float as a document holds it; null when there is none.
pub fn float_or_null(f: Option<f64>) -> Value {
    f.and_then(serde_json::Number::from_f64)
        .map_or(Value::Null, Value::Number)
}

/// `CORR(ys, xs)` and its kin over two arrays of the same length, paired by
/// position. A null array gives null.
pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    if let Some(what) = Shape::named(name) {
        return shape(name, what, args).map(Some);
    }
    if let Some(v) = super::abtest::evaluate(name, args)? {
        return Ok(Some(v));
    }
    let Some(what) = Bivariate::named(name) else {
        return Ok(None);
    };
    if args.len() != 2 {
        return Err(DbError::ExecutionError(if what == Bivariate::WeightedAvg {
            format!("{name} requires 2 arguments: the values and their weights, two arrays of the same length")
        } else {
            format!(
                "{name} requires 2 arguments: the dependent values (y) and the independent values \
                 (x), two arrays of the same length"
            )
        }));
    }
    let (ys, xs) = match (&args[0], &args[1]) {
        (Value::Null, _) | (_, Value::Null) => return Ok(Some(Value::Null)),
        (Value::Array(ys), Value::Array(xs)) => (ys, xs),
        _ => {
            return Err(DbError::ExecutionError(if what == Bivariate::WeightedAvg {
                format!("{name}: expects two arrays of numbers, the values then their weights")
            } else {
                format!("{name}: expects two arrays of numbers, y then x")
            }))
        }
    };
    if ys.len() != xs.len() {
        return Err(DbError::ExecutionError(format!(
            "{name}: the two arrays must have the same length ({} and {})",
            ys.len(),
            xs.len()
        )));
    }
    let mut acc = Comoments::default();
    for (y, x) in ys.iter().zip(xs) {
        if let (Value::Number(y), Value::Number(x)) = (y, x) {
            if let (Some(y), Some(x)) = (y.as_f64(), x.as_f64()) {
                acc.push(y, x);
            }
        }
    }
    Ok(Some(float_or_null(acc.result(what))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    fn close(v: &Value, want: f64) {
        let got = v.as_f64().unwrap_or(f64::NAN);
        assert!((got - want).abs() < 1e-12, "{got} is not {want}");
    }

    #[test]
    fn a_line_is_found_exactly() {
        // y = 2x + 1
        let xs = json!([1, 2, 3, 4, 5]);
        let ys = json!([3, 5, 7, 9, 11]);
        close(&call("CORR", &[ys.clone(), xs.clone()]), 1.0);
        close(&call("REGR_SLOPE", &[ys.clone(), xs.clone()]), 2.0);
        close(&call("REGR_INTERCEPT", &[ys.clone(), xs.clone()]), 1.0);
        close(&call("REGR_R2", &[ys.clone(), xs.clone()]), 1.0);
        close(&call("COVAR_POP", &[ys.clone(), xs.clone()]), 4.0);
        close(&call("COVAR_SAMP", &[ys, xs]), 5.0);
    }

    #[test]
    fn known_values() {
        // Anscombe's first set: r = 0.81642, y = 0.5001x + 3.0001.
        let xs = json!([10, 8, 13, 9, 11, 14, 6, 4, 12, 7, 5]);
        let ys = json!([8.04, 6.95, 7.58, 8.81, 8.33, 9.96, 7.24, 4.26, 10.84, 4.82, 5.68]);
        let r = call("CORR", &[ys.clone(), xs.clone()]).as_f64().unwrap();
        assert!((r - 0.816_420_516).abs() < 1e-8, "{r}");
        let slope = call("REGR_SLOPE", &[ys.clone(), xs.clone()])
            .as_f64()
            .unwrap();
        assert!((slope - 0.500_090_909).abs() < 1e-8, "{slope}");
        let at = call("REGR_INTERCEPT", &[ys.clone(), xs.clone()])
            .as_f64()
            .unwrap();
        assert!((at - 3.000_090_909).abs() < 1e-8, "{at}");
        let r2 = call("REGR_R2", &[ys, xs]).as_f64().unwrap();
        assert!((r2 - r * r).abs() < 1e-12, "{r2}");
    }

    #[test]
    fn a_falling_line_correlates_at_minus_one() {
        close(&call("CORR", &[json!([3, 2, 1]), json!([1, 2, 3])]), -1.0);
        close(
            &call("REGR_SLOPE", &[json!([3, 2, 1]), json!([1, 2, 3])]),
            -1.0,
        );
    }

    #[test]
    fn what_is_not_defined_is_null() {
        // No pair, or a single one for a sample.
        assert_eq!(call("CORR", &[json!([]), json!([])]), Value::Null);
        assert_eq!(call("COVAR_SAMP", &[json!([1]), json!([1])]), Value::Null);
        close(&call("COVAR_POP", &[json!([1]), json!([1])]), 0.0);
        // x never varies: no line; y never varies: no correlation, R2 of 1.
        let flat = json!([2, 2, 2]);
        let up = json!([1, 2, 3]);
        assert_eq!(call("REGR_SLOPE", &[up.clone(), flat.clone()]), Value::Null);
        assert_eq!(
            call("REGR_INTERCEPT", &[up.clone(), flat.clone()]),
            Value::Null
        );
        assert_eq!(call("REGR_R2", &[up.clone(), flat.clone()]), Value::Null);
        assert_eq!(call("CORR", &[up.clone(), flat.clone()]), Value::Null);
        assert_eq!(call("CORR", &[flat.clone(), up.clone()]), Value::Null);
        close(&call("REGR_R2", &[flat.clone(), up.clone()]), 1.0);
        close(&call("REGR_SLOPE", &[flat, up]), 0.0);
        // A null array.
        assert_eq!(call("CORR", &[Value::Null, json!([1])]), Value::Null);
    }

    #[test]
    fn pairs_without_two_numbers_are_skipped() {
        let ys = json!([3, null, 7, "9", 11, 100]);
        let xs = json!([1, 2, 3, 4, 5, null]);
        // (3,1), (7,3), (11,5) are left: y = 2x + 1.
        close(&call("REGR_SLOPE", &[ys.clone(), xs.clone()]), 2.0);
        close(&call("REGR_INTERCEPT", &[ys, xs]), 1.0);
    }

    #[test]
    fn errors() {
        assert!(evaluate("CORR", &[json!([1, 2])]).is_err());
        assert!(evaluate("CORR", &[json!([1, 2]), json!([1])]).is_err());
        assert!(evaluate("CORR", &[json!(1), json!([1])]).is_err());
    }

    #[test]
    fn the_order_of_the_pairs_does_not_change_the_answer() {
        let pairs: Vec<(f64, f64)> = (0..200)
            .map(|i| {
                let x = f64::from(i) * 0.37 + 1e9;
                (x * 1.5 - 7.25 + f64::from(i % 7) * 1e-3, x)
            })
            .collect();
        let fold = |order: &mut dyn Iterator<Item = &(f64, f64)>| {
            let mut acc = Comoments::default();
            for (y, x) in order {
                acc.push(*y, *x);
            }
            acc
        };
        let forward = fold(&mut pairs.iter());
        let backward = fold(&mut pairs.iter().rev());
        // Two halves, merged.
        let mut merged = fold(&mut pairs[120..].iter());
        merged.merge(&fold(&mut pairs[..120].iter()));
        for what in [
            Bivariate::Corr,
            Bivariate::CovarPop,
            Bivariate::CovarSamp,
            Bivariate::Slope,
            Bivariate::Intercept,
            Bivariate::R2,
        ] {
            let a = forward.result(what).map(f64::to_bits);
            assert_eq!(a, backward.result(what).map(f64::to_bits), "{what:?}");
            assert_eq!(a, merged.result(what).map(f64::to_bits), "{what:?}");
        }
        // And it is the right one, large offset or not.
        let slope = forward.result(Bivariate::Slope).unwrap();
        assert!((slope - 1.5).abs() < 1e-4, "{slope}");
    }

    #[test]
    fn weighted_average() {
        // Two books at 10 and one at 4: (2·10 + 1·4) / 3 = 8.
        close(&call("WEIGHTED_AVG", &[json!([10, 4]), json!([2, 1])]), 8.0);
        // A pair without two numbers is skipped.
        close(
            &call("WEIGHTED_AVG", &[json!([10, 4, null]), json!([2, 1, 5])]),
            8.0,
        );
        // No weight at all: nothing to divide by.
        assert_eq!(
            call("WEIGHTED_AVG", &[json!([1, 2]), json!([0, 0])]),
            Value::Null
        );
        assert_eq!(call("WEIGHTED_AVG", &[json!([]), json!([])]), Value::Null);
        // Exact sums: 0.1 weighted three times is 0.1, to the last bit.
        assert_eq!(
            call("WEIGHTED_AVG", &[json!([0.1, 0.1, 0.1]), json!([1, 1, 1])]),
            json!(0.1)
        );
        close(
            &call("WEIGHTED_AVG", &[json!([0.1, 0.1, 0.1]), json!([1, 1, 1])]),
            0.1,
        );
        assert!(evaluate("WEIGHTED_AVG", &[json!([1]), json!([1, 2])]).is_err());
        assert!(evaluate("WEIGHTED_AVG", &[json!([1])]).is_err());
    }

    #[test]
    fn shape_of_one_variable() {
        // MAD of [1, 1, 2, 2, 4, 6, 9]: median 2, distances [1,1,0,0,2,4,7].
        close(&call("MAD", &[json!([1, 1, 2, 2, 4, 6, 9])]), 1.0);
        close(&call("MAD", &[json!([1, 2, 3, 4])]), 1.0);
        close(&call("MAD", &[json!([5])]), 0.0);
        assert_eq!(call("MAD", &[json!([])]), Value::Null);
        assert_eq!(call("MAD", &[Value::Null]), Value::Null);
        // Values of Excel's SKEW and KURT on 3, 4, 5, 2, 3, 4, 5, 6, 4, 7.
        let xs = json!([3, 4, 5, 2, 3, 4, 5, 6, 4, 7]);
        let skew = call("SKEWNESS", std::slice::from_ref(&xs))
            .as_f64()
            .unwrap();
        assert!((skew - 0.359_543_071_7).abs() < 1e-9, "{skew}");
        let kurt = call("KURTOSIS", &[xs]).as_f64().unwrap();
        assert!((kurt - (-0.151_799_637)).abs() < 1e-8, "{kurt}");
        // A symmetric set has no skew.
        close(&call("SKEWNESS", &[json!([1, 2, 3])]), 0.0);
        // Too few values, or values that do not vary.
        assert_eq!(call("SKEWNESS", &[json!([1, 2])]), Value::Null);
        assert_eq!(call("KURTOSIS", &[json!([1, 2, 3])]), Value::Null);
        assert_eq!(call("SKEWNESS", &[json!([4, 4, 4])]), Value::Null);
        // Nulls are skipped, text is refused.
        close(&call("MAD", &[json!([1, null, 2, 3])]), 1.0);
        close(&call("MAD", &[json!([1, "x", true, 2, 3])]), 1.0);
        // The order of the values does not change the last digit.
        let a = call("SKEWNESS", &[json!([3, 4, 5, 2, 3, 4, 5, 6, 4, 7])]);
        let b = call("SKEWNESS", &[json!([2, 3, 3, 4, 4, 4, 5, 5, 6, 7])]);
        assert_eq!(a, b);
        assert!(evaluate("MAD", &[json!(3)]).is_err());
    }
}
