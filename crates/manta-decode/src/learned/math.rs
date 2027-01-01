//! MAN-645 (D4): the deterministic activation functions the learned
//! kernel serves with, and the deterministic `log10` its features use.
//!
//! Every operation is an IEEE-754 add, subtract, multiply, divide or
//! `from_bits` in a fixed order, with no libm call and no fused
//! multiply-add. The polynomials run in `f64` and narrow once at the
//! boundary, so the `f32` result carries one final rounding instead of a
//! chain of them: bit-identical on every platform (AC6's pinned hash
//! relies on this) and inside AC3's error bounds.
//!
//! Training (Phase 8, `ml/`) uses the platform's own `exp`/`tanh`:
//! `det_exp`'s 3e-7 relative bound is far inside AC7's 1e-4 per-logit
//! parity budget, so the train/serve gap is the rounding noise of two
//! different-but-accurate evaluators.

/// `ln 2`, the scaling constant of the Cody-Waite reduction.
const LN2: f64 = std::f64::consts::LN_2;
/// `ln 10`, for the final division of the deterministic `log10`.
const LN10: f64 = std::f64::consts::LN_10;
/// `log2(e)`, for choosing the power-of-two exponent.
const LOG2E: f64 = std::f64::consts::LOG2_E;
/// `1/7!` down to `1/1!` and the constant: the degree-7 Taylor
/// coefficients of `e^r`, highest power first, Horner order. Both the
/// `r^1` and the constant coefficient are 1.
const EXP_TAYLOR: [f64; 8] = [
    1.0 / 5040.0,
    1.0 / 720.0,
    1.0 / 120.0,
    1.0 / 24.0,
    1.0 / 6.0,
    1.0 / 2.0,
    1.0,
    1.0,
];

/// The input domain `det_exp` serves: beyond it the value is clamped.
/// `e^±30` spans the dynamic range the kernel and CTC need (a softmax
/// weight below `e^-30` cannot change an argmax at `f32` resolution).
const EXP_DOMAIN: f32 = 30.0;

/// Deterministic `e^x` for `x` in `[-30, 30]` (clamped beyond), within
/// 3e-7 relative of the exact value: Cody-Waite range reduction to
/// `r` in `[-ln2/2, ln2/2]`, a degree-7 Taylor polynomial in Horner
/// form, and scaling by `2^k` through exponent-bit construction.
pub(crate) fn det_exp(x: f32) -> f32 {
    if x.is_nan() {
        return f32::NAN;
    }
    let x = x.clamp(-EXP_DOMAIN, EXP_DOMAIN) as f64;
    let k = (x * LOG2E).round();
    let r = x - k * LN2;
    // Horner from the highest coefficient down, the constant 1 last.
    let mut p = 0.0_f64;
    for c in EXP_TAYLOR {
        p = p * r + c;
    }
    // 2^k by direct exponent construction: |k| <= 44 here, so the biased
    // exponent stays a normal float.
    let scale = f64::from_bits(((k as i64 + 1023) as u64) << 52);
    (p * scale) as f32
}

/// Deterministic `tanh(x)` within 2e-7 absolute of the exact value.
/// `tanh(x) = sign(x) * (1 - 2/(e^{2|x|} + 1))`, with `|x|` clamped at
/// 9 (past that the exact value is within 3e-8 of 1, so the clamp's own
/// error stays under the bound).
pub(crate) fn det_tanh(x: f32) -> f32 {
    if x.is_nan() {
        return f32::NAN;
    }
    let a = x.abs().min(9.0);
    let e2 = det_exp(2.0 * a) as f64;
    let t = 1.0 - 2.0 / (e2 + 1.0);
    if x < 0.0 {
        (-t) as f32
    } else {
        t as f32
    }
}

/// Deterministic `1/(1 + e^{-x})` within 2e-7 absolute of the exact
/// value, with `x` clamped at +-30 (both tails are flat to `f32`
/// resolution there).
pub(crate) fn det_sigmoid(x: f32) -> f32 {
    if x.is_nan() {
        return f32::NAN;
    }
    let x = x.clamp(-EXP_DOMAIN, EXP_DOMAIN);
    let e = det_exp(-x) as f64;
    (1.0 / (1.0 + e)) as f32
}

/// `2^52`, the subnormal rescue scale of `det_log10`.
const TWO_POW_52: f64 = 4_503_599_627_370_496.0;

/// Deterministic `log10(x)` for finite positive `x` (callers floor their
/// inputs, so the domain holds; non-positive and infinite inputs answer
/// NaN and infinity the way a caller would expect). The exponent is
/// split out by bit manipulation, then `ln(m)` for `m` in [1, 2) is
/// twice the `atanh` series of `(m-1)/(m+1)` in `f64`, and one division
/// by `ln 10` ends it. Features feed the pinned-hash kernel path (AC6),
/// so they cannot call the platform `log10`.
pub(crate) fn det_log10(x: f32) -> f32 {
    if x.is_nan() || x <= 0.0 {
        return f32::NAN;
    }
    if x.is_infinite() {
        return f32::INFINITY;
    }
    // Subnormals are scaled into the normal range first; the features
    // floor their inputs at 1e-20, so this branch is a domain guard.
    let (y, scaled) = if x < f32::MIN_POSITIVE {
        ((x as f64) * TWO_POW_52, 52.0)
    } else {
        (x as f64, 0.0)
    };
    let bits = y.to_bits();
    let biased = ((bits >> 52) & 0x7FF) as i32;
    let m = f64::from_bits((bits & 0x000F_FFFF_FFFF_FFFF) | 0x3FF0_0000_0000_0000);
    // ln(m) = 2 * (s + s^3/3 + ... + s^13/13); |s| <= 1/3 keeps the
    // truncation below 1e-10.
    let s = (m - 1.0) / (m + 1.0);
    let mut s2 = s;
    let mut acc = 0.0_f64;
    for k in (1..=13).step_by(2) {
        acc += s2 / f64::from(k);
        s2 *= s * s;
    }
    let ln = 2.0 * acc + f64::from(biased - 1023) * LN2 - scaled * LN2;
    (ln / LN10) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AC3: `det_tanh` within 2e-7 absolute of the f64 reference over
    /// 1,000,001 evenly spaced points on [-12, 12].
    #[test]
    fn det_tanh_is_within_2e7_of_f64() {
        const POINTS: u64 = 1_000_001;
        let mut worst = 0.0_f64;
        for i in 0..POINTS {
            // The argument is rounded to f32 before the call, so the
            // reference runs on the same rounded value: the difference
            // under test is the evaluator's, not the cast's.
            let x = (-12.0 + 24.0 * (i as f64) / (POINTS - 1) as f64) as f32;
            let got = det_tanh(x) as f64;
            let want = (x as f64).tanh();
            worst = worst.max((got - want).abs());
        }
        assert!(
            worst < 2e-7,
            "det_tanh drifted {worst} from the f64 reference (bound 2e-7)"
        );
    }

    /// AC3: `det_sigmoid` within 2e-7 absolute of the f64 reference over
    /// 1,000,001 evenly spaced points on [-12, 12].
    #[test]
    fn det_sigmoid_is_within_2e7_of_f64() {
        const POINTS: u64 = 1_000_001;
        let mut worst = 0.0_f64;
        for i in 0..POINTS {
            let x = (-12.0 + 24.0 * (i as f64) / (POINTS - 1) as f64) as f32;
            let got = det_sigmoid(x) as f64;
            let want = 1.0 / (1.0 + (-(x as f64)).exp());
            worst = worst.max((got - want).abs());
        }
        assert!(
            worst < 2e-7,
            "det_sigmoid drifted {worst} from the f64 reference (bound 2e-7)"
        );
    }

    /// AC3: `det_exp` within 3e-7 relative on [-30, 30].
    #[test]
    fn det_exp_relative_error_is_below_3e7() {
        const POINTS: u64 = 1_000_001;
        let mut worst = 0.0_f64;
        for i in 0..POINTS {
            let x = (-30.0 + 60.0 * (i as f64) / (POINTS - 1) as f64) as f32;
            let got = det_exp(x) as f64;
            let want = (x as f64).exp();
            let rel = ((got - want) / want).abs();
            worst = worst.max(rel);
        }
        assert!(
            worst < 3e-7,
            "det_exp drifted {worst} relative (bound 3e-7)"
        );
    }

    /// The whole family agrees at the exact points the kernel and CTC
    /// lean on: 0, the tails, and the clamps.
    #[test]
    fn family_agrees_at_the_exact_points() {
        assert_eq!(det_exp(0.0), 1.0);
        assert_eq!(det_tanh(0.0), 0.0);
        assert_eq!(det_sigmoid(0.0), 0.5);
        assert_eq!(det_log10(1.0), 0.0);
        assert_eq!(det_log10(10.0), 1.0);
        // Clamps, both sides, are the boundary values themselves.
        assert_eq!(det_exp(31.0), det_exp(30.0));
        assert_eq!(det_exp(-31.0), det_exp(-30.0));
        assert_eq!(det_tanh(12.0), det_tanh(9.0));
        // det_log10 tracks the exact log across powers of two.
        for k in -60..30 {
            let x = (2.0_f64).powi(k) as f32;
            let want = f64::from(k) * LN2 / LN10;
            assert!(
                (det_log10(x) as f64 - want).abs() < 1e-6,
                "log10(2^{k}) drifted"
            );
        }
        // Domain guards.
        assert!(det_log10(0.0).is_nan());
        assert!(det_log10(-1.0).is_nan());
        assert!(det_log10(f32::INFINITY).is_infinite());
        // Subnormals stay on the line too.
        let tiny = 1.0e-40_f32;
        let want = -40.0_f64;
        assert!((det_log10(tiny) as f64 - want).abs() < 1e-5);
    }

    /// Determinism contract in miniature: the same input, the same bits,
    /// every call (the full cross-platform pin is AC6's hash test).
    #[test]
    fn repeated_calls_are_bit_identical() {
        for x in [-12.0, -3.7, -0.5, 0.0, 0.25, 6.1, 11.9, 30.0] {
            for f in [
                det_exp as fn(f32) -> f32,
                det_tanh as fn(f32) -> f32,
                det_sigmoid as fn(f32) -> f32,
                det_log10 as fn(f32) -> f32,
            ] {
                let a = f(x);
                let b = f(x);
                assert_eq!(a.to_bits(), b.to_bits());
            }
        }
    }
}
