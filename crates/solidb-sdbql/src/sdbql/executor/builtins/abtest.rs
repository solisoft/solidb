//! A/B tests: `PROPORTION_TEST` (two conversion rates) and `T_TEST` (two
//! means, Welch's test), with the normal and Student laws they need.
//!
//! Both compare a variant `b` with a control `a`: the difference is
//! `b − a`, the lift `b / a − 1`, the p-value two-sided, and the confidence
//! interval is that of the difference.

use crate::error::{DbError, DbResult};
use serde_json::{json, Value};

pub fn evaluate(name: &str, args: &[Value]) -> DbResult<Option<Value>> {
    match name {
        "PROPORTION_TEST" => proportion_test(args).map(Some),
        "T_TEST" => t_test(args).map(Some),
        _ => Ok(None),
    }
}

fn err(text: String) -> DbError {
    DbError::ExecutionError(text)
}

fn num(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
}

fn opt(f: Option<f64>) -> Value {
    f.map_or(Value::Null, num)
}

// ---------------------------------------------------------------------------
// The laws
// ---------------------------------------------------------------------------

/// `ln Γ(x)` for `x > 0` (Lanczos, g = 7: about 15 digits).
fn ln_gamma(x: f64) -> f64 {
    const G: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        // Reflection: Γ(x)·Γ(1 − x) = π / sin(πx).
        let pi = std::f64::consts::PI;
        return (pi / (pi * x).sin()).ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let mut a = G[0];
    let t = x + 7.5;
    for (i, g) in G.iter().enumerate().skip(1) {
        a += g / (x + i as f64);
    }
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + a.ln()
}

/// The continued fraction of the incomplete beta function (modified Lentz).
fn beta_fraction(a: f64, b: f64, x: f64) -> f64 {
    const TINY: f64 = 1e-300;
    let (qab, qap, qam) = (a + b, a + 1.0, a - 1.0);
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < TINY {
        d = TINY;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..=300 {
        let m = f64::from(m);
        let m2 = 2.0 * m;
        let aa = m * (b - m) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa * d;
        d = if d.abs() < TINY { TINY } else { d };
        c = 1.0 + aa / c;
        c = if c.abs() < TINY { TINY } else { c };
        d = 1.0 / d;
        h *= d * c;
        let aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa * d;
        d = if d.abs() < TINY { TINY } else { d };
        c = 1.0 + aa / c;
        c = if c.abs() < TINY { TINY } else { c };
        d = 1.0 / d;
        let delta = d * c;
        h *= delta;
        if (delta - 1.0).abs() < 1e-15 {
            break;
        }
    }
    h
}

/// The regularized incomplete beta function `I_x(a, b)`.
fn incomplete_beta(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let front =
        (ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * (1.0 - x).ln()).exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        front * beta_fraction(a, b, x) / a
    } else {
        1.0 - front * beta_fraction(b, a, 1.0 - x) / b
    }
}

/// `P(|T| ≥ t)` for Student's law with `df` degrees of freedom.
fn student_two_sided(t: f64, df: f64) -> f64 {
    incomplete_beta(df / 2.0, 0.5, df / (df + t * t))
}

/// The regularized upper incomplete gamma function `Q(a, x)`.
fn upper_gamma(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 1.0;
    }
    let front = (-x + a * x.ln() - ln_gamma(a)).exp();
    if x < a + 1.0 {
        // The series of the lower function.
        let (mut ap, mut sum) = (a, 1.0 / a);
        let mut del = sum;
        for _ in 0..500 {
            ap += 1.0;
            del *= x / ap;
            sum += del;
            if del.abs() < sum.abs() * 1e-16 {
                break;
            }
        }
        1.0 - sum * front
    } else {
        // The continued fraction of the upper one (modified Lentz).
        const TINY: f64 = 1e-300;
        let mut b = x + 1.0 - a;
        let mut c = 1.0 / TINY;
        let mut d = 1.0 / b;
        let mut h = d;
        for i in 1..=500 {
            let i = f64::from(i);
            let an = -i * (i - a);
            b += 2.0;
            d = an * d + b;
            d = if d.abs() < TINY { TINY } else { d };
            c = b + an / c;
            c = if c.abs() < TINY { TINY } else { c };
            d = 1.0 / d;
            let delta = d * c;
            h *= delta;
            if (delta - 1.0).abs() < 1e-16 {
                break;
            }
        }
        front * h
    }
}

/// `P(|Z| ≥ z)` for the standard normal law: `erfc(z / √2)`.
fn normal_two_sided(z: f64) -> f64 {
    upper_gamma(0.5, z * z / 2.0)
}

/// The quantile of the standard normal law (Acklam's approximation, then
/// one Halley step on the exact law).
fn normal_quantile(p: f64) -> f64 {
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];
    let low = 0.024_25;
    let x = if p < low {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= 1.0 - low {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    // Φ(x) from the two-sided tail.
    let cdf = if x >= 0.0 {
        1.0 - normal_two_sided(x) / 2.0
    } else {
        normal_two_sided(-x) / 2.0
    };
    let e = cdf - p;
    let u = e * (2.0 * std::f64::consts::PI).sqrt() * (x * x / 2.0).exp();
    x - u / (1.0 + x * u / 2.0)
}

/// The `t` beyond which Student's law leaves `tail` on both sides: found by
/// bisection on the two-sided p-value, which falls as `t` grows.
fn student_quantile(tail: f64, df: f64) -> f64 {
    let (mut lo, mut hi) = (0.0, 1.0);
    while student_two_sided(hi, df) > tail && hi < 1e12 {
        hi *= 2.0;
    }
    for _ in 0..200 {
        let mid = (lo + hi) / 2.0;
        if student_two_sided(mid, df) > tail {
            lo = mid;
        } else {
            hi = mid;
        }
        if hi - lo <= hi * 1e-15 {
            break;
        }
    }
    (lo + hi) / 2.0
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

/// The confidence level of the options object (0.95 by default).
fn confidence(name: &str, options: Option<&Value>) -> DbResult<f64> {
    let level = match options {
        None | Some(Value::Null) => return Ok(0.95),
        Some(Value::Object(o)) => {
            for key in o.keys() {
                if key != "confidence" {
                    return Err(err(format!(
                        "{name}: unknown option '{key}' (known: confidence)"
                    )));
                }
            }
            o.get("confidence")
        }
        Some(_) => {
            return Err(err(format!(
                "{name}: the options are an object, such as {{ confidence: 0.99 }}"
            )))
        }
    };
    match level {
        None | Some(Value::Null) => Ok(0.95),
        Some(v) => v.as_f64().filter(|c| *c > 0.0 && *c < 1.0).ok_or_else(|| {
            err(format!(
                "{name}: option 'confidence' is a number between 0 and 1, such as 0.95"
            ))
        }),
    }
}

/// `PROPORTION_TEST(successes_a, trials_a, successes_b, trials_b,
/// [options])`: whether two rates differ more than chance would make them,
/// by the two-proportion z-test (pooled for the p-value, unpooled for the
/// interval).
fn proportion_test(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "PROPORTION_TEST";
    if !(4..=5).contains(&args.len()) {
        return Err(err(format!(
            "{NAME} requires 4-5 arguments: successes_a, trials_a, successes_b, trials_b, \
             [options]"
        )));
    }
    if args[..4].iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let level = confidence(NAME, args.get(4))?;
    let count = |i: usize, what: &str| -> DbResult<f64> {
        args[i]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0)
            .ok_or_else(|| err(format!("{NAME}: {what} is a whole number >= 0")))
    };
    let (sa, na) = (count(0, "successes_a")?, count(1, "trials_a")?);
    let (sb, nb) = (count(2, "successes_b")?, count(3, "trials_b")?);
    if na == 0.0 || nb == 0.0 {
        return Err(err(format!("{NAME}: each group needs at least one trial")));
    }
    if sa > na || sb > nb {
        return Err(err(format!(
            "{NAME}: a group cannot have more successes than trials"
        )));
    }
    let (pa, pb) = (sa / na, sb / nb);
    let difference = pb - pa;
    let pooled = (sa + sb) / (na + nb);
    let se_pooled = (pooled * (1.0 - pooled) * (1.0 / na + 1.0 / nb)).sqrt();
    let z = (se_pooled > 0.0).then_some(difference / se_pooled);
    let p_value = z.map(|z| normal_two_sided(z.abs()));
    let se = (pa * (1.0 - pa) / na + pb * (1.0 - pb) / nb).sqrt();
    let reach = normal_quantile((1.0 + level) / 2.0) * se;
    Ok(json!({
        "rate_a": num(pa),
        "rate_b": num(pb),
        "difference": num(difference),
        "lift": opt((pa > 0.0).then_some(pb / pa - 1.0)),
        "z": opt(z),
        "p_value": opt(p_value),
        "confidence_interval": [num(difference - reach), num(difference + reach)],
        "significant": p_value.is_some_and(|p| p < 1.0 - level),
    }))
}

/// The numbers of an array argument, nulls skipped.
fn sample(name: &str, which: &str, v: &Value) -> DbResult<Vec<f64>> {
    let Value::Array(items) = v else {
        return Err(err(format!("{name}: {which} is an array of numbers")));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::Null => {}
            Value::Number(n) => out.extend(n.as_f64()),
            _ => return Err(err(format!("{name}: {which} is an array of numbers"))),
        }
    }
    Ok(out)
}

/// Mean and sample variance, in two passes.
fn mean_and_variance(xs: &[f64]) -> (f64, f64) {
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    (mean, var)
}

/// `T_TEST(a, b, [options])`: whether two means differ more than chance
/// would make them, by Welch's t-test (no equal variances assumed).
fn t_test(args: &[Value]) -> DbResult<Value> {
    const NAME: &str = "T_TEST";
    if !(2..=3).contains(&args.len()) {
        return Err(err(format!(
            "{NAME} requires 2-3 arguments: a, b (two arrays of numbers), [options]"
        )));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    let level = confidence(NAME, args.get(2))?;
    let a = sample(NAME, "a", &args[0])?;
    let b = sample(NAME, "b", &args[1])?;
    if a.len() < 2 || b.len() < 2 {
        return Err(err(format!(
            "{NAME}: each group needs at least 2 numbers ({} and {} given)",
            a.len(),
            b.len()
        )));
    }
    let ((ma, va), (mb, vb)) = (mean_and_variance(&a), mean_and_variance(&b));
    let (wa, wb) = (va / a.len() as f64, vb / b.len() as f64);
    let se = (wa + wb).sqrt();
    let difference = mb - ma;
    let (t, df) = if se > 0.0 && se.is_finite() {
        let df = (wa + wb).powi(2)
            / (wa * wa / (a.len() as f64 - 1.0) + wb * wb / (b.len() as f64 - 1.0));
        (Some(difference / se), Some(df))
    } else {
        (None, None)
    };
    let p_value = t.zip(df).map(|(t, df)| student_two_sided(t.abs(), df));
    let interval = df.map(|df| {
        let reach = student_quantile(1.0 - level, df) * se;
        json!([num(difference - reach), num(difference + reach)])
    });
    Ok(json!({
        "mean_a": num(ma),
        "mean_b": num(mb),
        "difference": num(difference),
        "lift": opt((ma != 0.0).then_some(mb / ma - 1.0)),
        "t": opt(t),
        "df": opt(df),
        "p_value": opt(p_value),
        "confidence_interval": interval.unwrap_or(Value::Null),
        "significant": p_value.is_some_and(|p| p < 1.0 - level),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &[Value]) -> Value {
        evaluate(name, args).unwrap().unwrap()
    }

    fn near(got: f64, want: f64, within: f64) {
        assert!((got - want).abs() <= within, "{got} is not {want}");
    }

    #[test]
    fn laws() {
        near(ln_gamma(5.0), 24f64.ln(), 1e-13);
        near(ln_gamma(0.5), std::f64::consts::PI.sqrt().ln(), 1e-13);
        near(normal_two_sided(1.959_963_984_540_054), 0.05, 1e-14);
        near(normal_two_sided(0.0), 1.0, 1e-15);
        near(normal_two_sided(3.0), 0.002_699_796_063_260_19, 1e-15);
        near(normal_quantile(0.975), 1.959_963_984_540_054, 1e-12);
        near(normal_quantile(0.5), 0.0, 1e-15);
        near(normal_quantile(0.001), -3.090_232_306_167_813_5, 1e-11);
        // Student: t = 2.228139 leaves 5 % with 10 degrees of freedom.
        near(student_two_sided(2.228_138_851_986_274, 10.0), 0.05, 1e-12);
        near(student_two_sided(12.706_204_736_174_7, 1.0), 0.05, 1e-12);
        near(student_quantile(0.05, 10.0), 2.228_138_851_986_274, 1e-9);
        near(student_quantile(0.01, 30.0), 2.749_995_653_567_63, 1e-9);
    }

    #[test]
    fn proportions() {
        // 200 of 2000 against 260 of 2000.
        let r = call(
            "PROPORTION_TEST",
            &[json!(200), json!(2000), json!(260), json!(2000)],
        );
        near(r["rate_a"].as_f64().unwrap(), 0.1, 1e-15);
        near(r["rate_b"].as_f64().unwrap(), 0.13, 1e-15);
        near(r["lift"].as_f64().unwrap(), 0.3, 1e-12);
        // Pooled p = 0.115: z = 0.03 / sqrt(0.115·0.885·0.001).
        let z = 0.03 / (0.115f64 * 0.885 * 0.001).sqrt();
        near(r["z"].as_f64().unwrap(), z, 1e-12);
        near(r["p_value"].as_f64().unwrap(), 0.002_942_093_070_459, 1e-12);
        assert_eq!(r["significant"], json!(true));
        let ci = r["confidence_interval"].as_array().unwrap();
        let se = (0.1f64 * 0.9 / 2000.0 + 0.13 * 0.87 / 2000.0).sqrt();
        near(
            ci[0].as_f64().unwrap(),
            0.03 - 1.959_963_984_540_054 * se,
            1e-9,
        );
        // The same rates: nothing to see.
        let r = call(
            "PROPORTION_TEST",
            &[json!(10), json!(100), json!(10), json!(100)],
        );
        near(r["p_value"].as_f64().unwrap(), 1.0, 1e-12);
        assert_eq!(r["significant"], json!(false));
        // No success at all: no spread, no z.
        let r = call(
            "PROPORTION_TEST",
            &[json!(0), json!(50), json!(0), json!(50)],
        );
        assert_eq!(r["z"], Value::Null);
        assert_eq!(r["lift"], Value::Null);
        assert_eq!(
            call(
                "PROPORTION_TEST",
                &[Value::Null, json!(1), json!(1), json!(1)]
            ),
            Value::Null
        );
        for bad in [
            vec![json!(5), json!(4), json!(1), json!(2)],
            vec![json!(1), json!(0), json!(1), json!(2)],
            vec![json!(1.5), json!(4), json!(1), json!(2)],
            vec![json!(-1), json!(4), json!(1), json!(2)],
            vec![
                json!(1),
                json!(4),
                json!(1),
                json!(2),
                json!({"confidence": 1}),
            ],
            vec![
                json!(1),
                json!(4),
                json!(1),
                json!(2),
                json!({"level": 0.9}),
            ],
        ] {
            assert!(evaluate("PROPORTION_TEST", &bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn welch() {
        // Means 20.08 and 20.8, variances 0.077 and 0.075: t = 4.0632 on
        // 7.9841 degrees of freedom (Welch-Satterthwaite). The p-value and
        // the interval were checked by integrating Student's density.
        let a = json!([19.7, 20.1, 20.3, 19.9, 20.4]);
        let b = json!([20.6, 20.9, 20.5, 21.2, 20.8]);
        let r = call("T_TEST", &[a.clone(), b.clone()]);
        near(r["difference"].as_f64().unwrap(), 0.72, 1e-12);
        near(r["t"].as_f64().unwrap(), 4.063_195_065_478, 1e-9);
        near(r["df"].as_f64().unwrap(), 7.984_128_269_495, 1e-9);
        near(r["p_value"].as_f64().unwrap(), 0.003_632_478_217, 1e-9);
        assert_eq!(r["significant"], json!(true));
        // The interval of b − a at 95 %.
        let ci = r["confidence_interval"].as_array().unwrap();
        near(ci[0].as_f64().unwrap(), 0.311_233_589_55, 1e-8);
        near(ci[1].as_f64().unwrap(), 1.128_766_410_45, 1e-8);
        // A wider interval at 99 %.
        let r99 = call("T_TEST", &[a, b, json!({"confidence": 0.99})]);
        let ci99 = r99["confidence_interval"].as_array().unwrap();
        assert!(ci99[0].as_f64().unwrap() < 0.311);
        // Groups that do not vary: no t.
        let r = call("T_TEST", &[json!([1, 1]), json!([1, 1])]);
        assert_eq!(r["t"], Value::Null);
        assert_eq!(r["confidence_interval"], Value::Null);
        assert_eq!(call("T_TEST", &[Value::Null, json!([1, 2])]), Value::Null);
        assert!(evaluate("T_TEST", &[json!([1]), json!([1, 2])]).is_err());
        assert!(evaluate("T_TEST", &[json!([1, "x"]), json!([1, 2])]).is_err());
        assert!(evaluate("T_TEST", &[json!(1), json!([1, 2])]).is_err());
    }
}
