//! Standalone comparison of the dense integer SUM kernel and its scalar oracle.
//! See docs/internals/query-execution.md for the build commands.
use solidb_types::ExactSum;
use std::hint::black_box;
use std::time::Instant;

fn run(xs: &[i64], batch: bool) -> (f64, u64) {
    let start = Instant::now();
    let mut sum = ExactSum::default();
    for _ in 0..32 {
        if batch {
            sum.add_i64_slice(black_box(xs));
        } else {
            for &x in black_box(xs) {
                sum.add_i64(x);
            }
        }
    }
    let ms = start.elapsed().as_secs_f64() * 1000.0 / 32.0;
    (ms, sum.value().to_bits())
}

fn main() {
    for base in [0, 1_800_000_000_000, 1_i64 << 54] {
        let xs: Vec<_> = (0..100_000).map(|i| base + i - 50_000).collect();
        let mut times = [Vec::new(), Vec::new()];
        for i in 0..16 {
            let first = run(&xs, i % 2 == 1);
            let second = run(&xs, i % 2 == 0);
            assert_eq!(first.1, second.1);
            if i > 0 {
                times[i % 2].push(first.0);
                times[1 - i % 2].push(second.0);
            }
        }
        let [old, new] = times.map(|mut v| {
            v.sort_by(f64::total_cmp);
            v[7]
        });
        println!("{base}: {old:.4} ms -> {new:.4} ms ({:.2}x)", old / new);
    }
}
