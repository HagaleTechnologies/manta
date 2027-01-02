//! MAN-645 (AC4, MAN-620's five features): the per-hop feature vector the
//! learned kernel consumes, computed over a whole window at once because
//! two of the five features (the reference fallback and the median) are
//! window statistics.
//!
//! Everything is deterministic: percentile selection is
//! `sorted[floor(q * (n - 1))]`, the dB conversions go through
//! `det_log10`, and no allocation happens beyond
//! the returned vector.

use crate::learned::math::det_log10;
use crate::learned::Hop;

/// How many features each hop carries.
pub const FEATURES_PER_HOP: usize = 5;

/// The fixed power floor, so `log10` never sees zero and a dead window
/// still yields finite features.
pub const POWER_FLOOR: f32 = 1e-20;

/// The amplitude feature's clip range.
pub const AMP_CLIP_MAX: f32 = 1.5;

/// The SNR and median-dB features' fixed scale.
const SCALE_30: f32 = 30.0;

/// `sorted[floor(q * (n - 1))]` over a sorted copy of `values`: the
/// percentile rule MAN-620 fixed, deterministic and reproducible by hand.
fn percentile(values: &[f32], q: f64) -> f32 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let idx = (q * (n - 1) as f64).floor();
    let idx = idx as usize;
    sorted[idx.min(n - 1)]
}

/// `10 * log10(p)`, deterministic, with `p` floored at
/// [`POWER_FLOOR`] and non-finite values treated as the floor.
fn db(p: f32) -> f32 {
    let p = if p.is_finite() && p > 0.0 {
        p.max(POWER_FLOOR)
    } else {
        POWER_FLOOR
    };
    10.0 * det_log10(p)
}

/// The five per-hop features over the whole window, oldest first:
///
/// 0. dB of the hop's power over the reference (its `spectral_ref` when
///    that is finite and above the floor, else the window's 20th-percentile
///    power).
/// 1. the hop's amplitude over the window's 95th-percentile amplitude,
///    clipped to `[0, 1.5]`.
/// 2. the two-hop difference of feature 0, `0.0` for the first two hops.
/// 3. `snr_db / 30`.
/// 4. the hop's dB minus the window's median dB, over 30.
///
/// An empty window yields no features.
pub fn window_features(hops: &[Hop]) -> Vec<[f32; FEATURES_PER_HOP]> {
    let n = hops.len();
    if n == 0 {
        return Vec::new();
    }
    let powers: Vec<f32> = hops.iter().map(|h| h.power).collect();
    let amps: Vec<f32> = hops.iter().map(|h| h.amp).collect();
    let p20 = percentile(&powers, 0.2);
    let p95 = percentile(&amps, 0.95);
    let dbs: Vec<f32> = powers.iter().copied().map(db).collect();
    let median_db = percentile(&dbs, 0.5);
    let p20_db = db(p20);
    let mut out: Vec<[f32; FEATURES_PER_HOP]> = Vec::with_capacity(n);
    for (i, h) in hops.iter().enumerate() {
        // Feature 0: dB over the reference. An absent, non-finite or
        // at-or-below-floor spectral_ref falls back to the window's
        // 20th-percentile power.
        let valid_ref = h
            .spectral_ref
            .is_some_and(|r| r.is_finite() && r > POWER_FLOOR);
        let ref_db = if valid_ref {
            db(h.spectral_ref.expect("checked above"))
        } else {
            p20_db
        };
        let over_ref = dbs[i] - ref_db;
        // Feature 1: amplitude over p95, clipped.
        let rel_amp = if p95 > 0.0 && p95.is_finite() {
            (h.amp / p95).clamp(0.0, AMP_CLIP_MAX)
        } else {
            0.0
        };
        // Feature 2: the two-hop difference of feature 0.
        let diff2 = if i >= 2 {
            over_ref - out[i - 2][0]
        } else {
            0.0
        };
        out.push([
            over_ref,
            rel_amp,
            diff2,
            h.snr_db / SCALE_30,
            (dbs[i] - median_db) / SCALE_30,
        ]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window of one-keyed hops with hand-chosen numbers, so every
    /// feature is checkable with a calculator.
    fn hop(amp: f32, power: f32, spectral_ref: Option<f32>, snr_db: f32) -> Hop {
        Hop {
            amp,
            power,
            spectral_ref,
            sample_ts: 0,
            snr_db,
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    /// AC4: features match hand-computed values on a fixed 12-hop window.
    #[test]
    fn features_match_a_hand_computed_window() {
        // Twelve hops: power 1, 2, ..., 12 (so dB is log10 of each times
        // 10); amp alternating 0.5 and 1.0; a valid spectral ref of 1.0
        // (dB 0); snr_db 15 everywhere.
        let hops: Vec<Hop> = (0..12)
            .map(|i| {
                hop(
                    if i % 2 == 0 { 0.5 } else { 1.0 },
                    (i + 1) as f32,
                    Some(1.0),
                    15.0,
                )
            })
            .collect();
        let f = window_features(&hops);
        assert_eq!(f.len(), 12);
        // Reference = spectral_ref = 1.0, so dB-ref = 10*log10(power).
        // Hop 0: power 1 -> 0 dB; hop 3: power 4 -> 6.0206 dB.
        assert!(close(f[0][0], 0.0), "{}", f[0][0]);
        assert!(close(f[3][0], 6.0206), "{}", f[3][0]);
        // Amplitudes: 0.5, 1.0, ... 12 values -> sorted has six 0.5s then
        // six 1.0s; p95 = sorted[floor(0.95*11)] = sorted[10] = 1.0.
        // So amp features are 0.5 and 1.0 exactly, no clipping.
        assert_eq!(f[0][1], 0.5);
        assert_eq!(f[1][1], 1.0);
        // Two-hop difference, 0 for the first two hops: hop 2 is
        // 10*log10(3) - 0, hop 3 is 10*log10(4) - 10*log10(2).
        assert!(close(f[0][2], 0.0));
        assert!(close(f[1][2], 0.0));
        assert!(close(f[2][2], 4.7712), "{}", f[2][2]);
        assert!(close(f[3][2], 6.0206 - 3.0103), "{}", f[3][2]);
        // snr_db / 30.
        assert!(close(f[7][3], 0.5), "{}", f[7][3]);
        // dB minus the window median, over 30: median of
        // {10*log10(1..12)} = 10*log10(6.5)~8.1291? No: with 12 values the
        // percentile rule at q=0.5 takes sorted[floor(0.5*11)]=sorted[5],
        // the 6th smallest = 10*log10(6) = 7.7815.
        let median = 10.0 * 6.0_f32.log10();
        assert!(
            close(f[11][4], (10.0 * 12.0_f32.log10() - median) / 30.0),
            "{}",
            f[11][4]
        );
    }

    /// AC4: a `None`, non-finite or at-or-below-floor `spectral_ref`
    /// falls back to the window's 20th-percentile power.
    #[test]
    fn invalid_reference_falls_back_to_the_p20_power() {
        let mk = |r: Option<f32>| vec![hop(1.0, 10.0, r, 0.0), hop(1.0, 100.0, Some(10.0), 0.0)];
        // Valid ref 10.0 on hop 0: dB over ref = 10 - 10 = 0.
        let valid = window_features(&mk(Some(10.0)));
        assert!(close(valid[0][0], 0.0));
        // The three invalid shapes all equal the p20 fallback. p20 of
        // {10, 100} = sorted[floor(0.2*1)] = sorted[0] = 10, so dB over
        // p20 for hop 0 is 0 too -- use a ref that differs to tell the
        // branches apart: ref 100.0 vs p20 10.0.
        let mk2 = |r: Option<f32>| vec![hop(1.0, 10.0, r, 0.0), hop(1.0, 100.0, Some(100.0), 0.0)];
        let none = window_features(&mk2(None));
        let nan = window_features(&mk2(Some(f32::NAN)));
        let at_floor = window_features(&mk2(Some(1e-20)));
        let zero = window_features(&mk2(Some(0.0)));
        // Over p20 (10.0): hop 0 dB is 10 dB, ref dB is 10 dB -> 0.
        for f in [&none, &nan, &at_floor, &zero] {
            assert!(close(f[0][0], 0.0), "fallback expected, got {}", f[0][0]);
            assert_eq!(f[0][0], none[0][0], "every invalid ref agrees");
        }
        // With the valid ref 100.0 the answer differs, proving the
        // fallback above is the p20 branch, not the ref branch.
        let refd = window_features(&mk2(Some(100.0)));
        assert!(close(refd[0][0], -10.0), "{}", refd[0][0]);
        assert_ne!(refd[0][0], none[0][0]);
    }

    /// AC4: the `1e-20` power floor keeps dB finite on a dead window.
    /// A valid `spectral_ref` of 1.0 (dB 0) makes the floor visible as
    /// the absolute -200 dB difference.
    #[test]
    fn zero_power_uses_the_fixed_floor() {
        let hops = vec![
            hop(0.0, 0.0, Some(1.0), 0.0),
            hop(0.0, -1.0, Some(1.0), 0.0),
        ];
        let f = window_features(&hops);
        // 10*log10(1e-20) = -200 dB over the 1.0 reference, finite and
        // identical for both the zero and the negative power.
        assert!(close(f[0][0], -200.0), "{}", f[0][0]);
        assert!(close(f[1][0], -200.0), "{}", f[1][0]);
        assert!(f[0][0].is_finite());
        assert!(f[0][4].is_finite());
        // Without any reference the p20 fallback floors too, so a fully
        // dead window still yields finite features.
        let dead = vec![hop(0.0, 0.0, None, 0.0), hop(0.0, 0.0, None, 0.0)];
        for feat in window_features(&dead) {
            assert!(feat[0].is_finite());
            assert!(feat[4].is_finite());
        }
        // A non-finite reference (NaN) is also the fallback path.
        let hops = vec![hop(0.0, 0.0, Some(f32::NAN), 0.0)];
        assert!(window_features(&hops)[0][0].is_finite());
    }

    /// AC4: an empty window yields no features.
    #[test]
    fn empty_window_has_no_features() {
        assert!(window_features(&[]).is_empty());
    }

    /// The percentile rule itself, on a hand-checked table.
    #[test]
    fn percentile_is_sorted_floor_q_times_n_minus_one() {
        let v = [1.0, 2.0, 3.0, 4.0];
        // n = 4: q=0 -> idx 0; q=0.2 -> floor(0.6)=0; q=0.34 ->
        // floor(1.02)=1; q=0.5 -> floor(1.5)=1; q=0.99 -> floor(2.97)=2;
        // q=1.0 -> 3.
        assert_eq!(percentile(&v, 0.0), 1.0);
        assert_eq!(percentile(&v, 0.2), 1.0);
        assert_eq!(percentile(&v, 0.34), 2.0);
        assert_eq!(percentile(&v, 0.5), 2.0);
        assert_eq!(percentile(&v, 0.99), 3.0);
        assert_eq!(percentile(&v, 1.0), 4.0);
    }
}
