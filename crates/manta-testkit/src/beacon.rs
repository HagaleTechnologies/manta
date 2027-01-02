//! MAN-734: synthetic NCDXF/IARU beacon transmissions, and a writer for the
//! manta IQ recording format, so `manta beacons` can be tested end to end.
//!
//! The layout is the beacon controller's
//! (<https://www.ncdxf.org/beacon/beaconcontroller.html>): the call at a
//! 54 ms dot, a 7-dot word space, then four one-second dashes separated by
//! 3-dot letter spaces, at 100, 10, 1 and 0.1 W (0, -10, -20 and -30 dB
//! relative to the call). The roster, bands, schedule and keying constants
//! come from `manta_spot::ncdxf`. Additive: no existing generator changes.

use crate::keyer::{key_text, KeyerSpec};
use crate::scene::{accumulate, finish, place_envelope};
use anyhow::{bail, Context, Result};
use manta_input::recording_format::{
    metadata_path, EndReason, MetadataRecord, RecordingHeader, RECORDING_SAMPLE_FORMAT,
    RECORDING_SCHEMA,
};
use manta_spot::ncdxf;
use num_complex::Complex32;
use std::io::Write;
use std::path::Path;

/// The published dash levels relative to the call: 100, 10, 1 and 0.1 W.
pub const NOMINAL_DASH_DB: [Option<f32>; 4] = [Some(0.0), Some(-10.0), Some(-20.0), Some(-30.0)];

/// Raised-cosine edge of each power dash, ms (the keyer's default edge).
const DASH_EDGE_MS: f64 = 5.0;

/// One beacon transmission: a call and its four power dashes.
#[derive(Debug, Clone, PartialEq)]
pub struct Transmission {
    /// The call sent.
    pub call: String,
    /// File time of the call's first mark, seconds.
    pub start_s: f64,
    /// Carrier offset from the recording's centre, Hz.
    pub offset_hz: f64,
    /// SNR of the call (the 100 W level), dB in 2500 Hz.
    pub snr_2500_db: f32,
    /// Each dash's level relative to the call, dB; `None` drops the dash.
    pub dash_db: [Option<f32>; 4],
}

/// The keyer that sends the call: a 54 ms dot (`1200 / wpm` ms).
fn call_keyer() -> KeyerSpec {
    KeyerSpec::new((1200.0 / (ncdxf::DOT_S * 1000.0)) as f32)
}

/// Raised-cosine-edged plateau of `level` from `t0_s` for `len_s`, added
/// into `env`. The edges lie inside the span, so the plateau's middle is
/// exactly `level` and everything outside the span is untouched.
fn add_plateau(env: &mut [f32], fs: f64, t0_s: f64, len_s: f64, level: f32) {
    let rise = (DASH_EDGE_MS / 1000.0).min(len_s / 2.0);
    let first = (t0_s * fs).ceil().max(0.0) as usize;
    for (i, v) in env.iter_mut().enumerate().skip(first) {
        let t_in = i as f64 / fs - t0_s;
        if t_in >= len_s {
            break;
        }
        if t_in < 0.0 {
            continue;
        }
        let up = if t_in < rise {
            0.5 * (1.0 - (std::f64::consts::PI * t_in / rise).cos())
        } else {
            1.0
        };
        let t_rem = len_s - t_in;
        let down = if t_rem < rise {
            0.5 * (1.0 - (std::f64::consts::PI * t_rem / rise).cos())
        } else {
            1.0
        };
        *v += level * up.min(down) as f32;
    }
}

/// `n` samples of `t`'s amplitude envelope at `fs`, on the whole file's
/// timeline (zero outside the train), in units of the call's level.
pub fn envelope(t: &Transmission, fs: f64, n: usize) -> Vec<f32> {
    let mut env = vec![0.0f32; n];
    let (call_env, _) = key_text(&t.call, &call_keyer(), fs).expect("beacon call keys");
    let at = (t.start_s * fs).round();
    if at >= 0.0 {
        let at = at as usize;
        for (o, &a) in env.iter_mut().skip(at).zip(call_env.iter()) {
            *o += a;
        }
    }
    let first = t.start_s + ncdxf::first_dash_offset_s(&t.call).expect("beacon call has Morse");
    for (j, db) in t.dash_db.iter().enumerate() {
        if let Some(db) = db {
            let level = 10f32.powf(*db / 20.0);
            let t0 = first + j as f64 * ncdxf::dash_pitch_s();
            add_plateau(&mut env, fs, t0, ncdxf::DASH_S, level);
        }
    }
    env
}

/// Every listed roster call in its slot on `band` (an `ncdxf::BANDS`
/// index), for each whole 10 s slot inside `[0, duration_s]`, when a cycle
/// starts at file time `cycle_start_s` (earlier and later cycles included).
/// Nominal dash levels; sorted by start time.
pub fn slots(
    band: usize,
    cycle_start_s: f64,
    duration_s: f64,
    calls: &[&str],
    offset_hz: f64,
    snr_2500_db: f32,
) -> Vec<Transmission> {
    let cycle = f64::from(ncdxf::CYCLE_S);
    let slot = f64::from(ncdxf::SLOT_S);
    let k_min = (-cycle_start_s / cycle).floor() as i64 - 1;
    let k_max = ((duration_s - cycle_start_s) / cycle).ceil() as i64 + 1;
    let mut out = Vec::new();
    for call in calls {
        let idx = ncdxf::roster_index(call)
            .unwrap_or_else(|| panic!("{call} is not an NCDXF roster call"));
        for k in k_min..=k_max {
            let start =
                cycle_start_s + k as f64 * cycle + f64::from(ncdxf::slot_start_s(idx, band));
            if start >= -1e-9 && start + slot <= duration_s + 1e-9 {
                out.push(Transmission {
                    call: (*call).to_string(),
                    start_s: start,
                    offset_hz,
                    snr_2500_db,
                    dash_db: NOMINAL_DASH_DB,
                });
            }
        }
    }
    out.sort_by(|a, b| a.start_s.total_cmp(&b.start_s));
    out
}

/// Complex baseband of `transmissions` plus unit AWGN (seeded), at `fs`
/// for `duration_s`: the arithmetic of `scene::mix`, one transmission at a
/// time, so a long fixture holds one contribution at once. A transmission
/// at `snr_2500_db` X measures X dB in 2500 Hz against the noise.
pub fn render(
    transmissions: &[Transmission],
    fs: f64,
    duration_s: f64,
    noise_seed: u64,
) -> Vec<Complex32> {
    let n = (duration_s * fs).round() as usize;
    let mut acc = vec![Complex32::new(0.0, 0.0); n];
    for t in transmissions {
        let env = envelope(t, fs, n);
        let placed = place_envelope(&env, t.offset_hz, t.snr_2500_db, fs);
        accumulate(&mut acc, &placed);
    }
    finish(&mut acc, Some(noise_seed));
    acc
}

/// The header fields a synthetic recording carries.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordingSpec {
    pub sample_rate_hz: f64,
    pub center_freq_hz: f64,
    pub start_unix_seconds: i64,
    pub start_nanoseconds: u32,
    pub rf_passband_hz: [f64; 2],
    pub trusted_band_hz: Option<[f64; 2]>,
}

/// Writes `samples` as a manta IQ recording: the cf32_le payload at `path`
/// and `PATH.meta.jsonl` holding a header, one break `gap` per entry of
/// `gaps` (`(before_sample, missing_samples)`: `missing_samples` were lost
/// immediately before stored sample `before_sample`), and an `end` record.
pub fn write_recording(
    path: &Path,
    samples: &[Complex32],
    spec: &RecordingSpec,
    gaps: &[(u64, u64)],
) -> Result<()> {
    let count = samples.len() as u64;
    let mut last: Option<u64> = None;
    for &(before, _) in gaps {
        if before > count || last.is_some_and(|l| before <= l) {
            bail!("gap positions must strictly increase and lie within the samples");
        }
        last = Some(before);
    }
    let file = std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut w = std::io::BufWriter::new(file);
    for s in samples {
        w.write_all(&s.re.to_le_bytes())?;
        w.write_all(&s.im.to_le_bytes())?;
    }
    w.flush()?;
    let header = RecordingHeader {
        schema: RECORDING_SCHEMA.to_string(),
        sample_format: RECORDING_SAMPLE_FORMAT.to_string(),
        sample_rate_hz: spec.sample_rate_hz,
        center_freq_hz: spec.center_freq_hz,
        start_unix_seconds: spec.start_unix_seconds,
        start_nanoseconds: spec.start_nanoseconds,
        rf_passband_hz: spec.rf_passband_hz,
        trusted_band_hz: spec.trusted_band_hz,
        analytic_guard_hz: 0.0,
        iq_swapped: false,
        input: None,
        band: None,
        chunk: None,
    };
    let mut meta = MetadataRecord::Header(header).to_line();
    for &(before_sample, missing_samples) in gaps {
        meta.push_str(
            &MetadataRecord::Gap {
                before_sample,
                missing_samples,
                spliced: false,
            }
            .to_line(),
        );
    }
    meta.push_str(
        &MetadataRecord::End {
            sample_count: count,
            reason: EndReason::Stopped,
        }
        .to_line(),
    );
    let meta_path = metadata_path(path);
    std::fs::write(&meta_path, meta).with_context(|| format!("write {}", meta_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repro::samples_digest;

    const FS: f64 = 24_000.0;

    fn tx(dash_db: [Option<f32>; 4]) -> Transmission {
        Transmission {
            call: "4U1UN".to_string(),
            start_s: 2.0,
            offset_hz: 0.0,
            snr_2500_db: 8.0,
            dash_db,
        }
    }

    fn at(t_s: f64) -> usize {
        (t_s * FS).round() as usize
    }

    #[test]
    fn envelope_follows_the_published_layout() {
        let env = envelope(&tx(NOMINAL_DASH_DB), FS, at(12.0));
        let first = env.iter().position(|&v| v != 0.0).unwrap();
        assert!(first.abs_diff(at(2.0)) <= 1, "first mark at sample {first}");
        // The call's last mark: the last non-zero sample before the word space.
        let last_call = (0..at(5.4)).rev().find(|&i| env[i] != 0.0).unwrap();
        let end_s = (last_call + 1) as f64 / FS;
        assert!(
            (end_s - (2.0 + 3.186)).abs() <= 0.001,
            "call ends at {end_s}"
        );
        // The word space is silent.
        assert!(env[at(5.2)..at(5.56)].iter().all(|&v| v == 0.0));
        let levels = [1.0f32, 0.316_228, 0.1, 0.031_623];
        for (j, level) in levels.iter().enumerate() {
            let t0 = 5.564 + j as f64 * 1.162;
            let mid = env[at(t0 + 0.5)];
            assert!((mid - level).abs() <= 1e-5, "dash {j}: {mid}");
            // The plateau holds from just after the edge to just before it.
            let plateau = &env[at(t0 + 0.006)..at(t0 + 0.994)];
            assert!(
                plateau.iter().all(|v| (v - level).abs() <= 1e-5),
                "dash {j} plateau"
            );
            // Nothing before the dash's start, after its end.
            assert_eq!(env[at(t0) - 2], 0.0, "dash {j} start");
            assert_eq!(env[at(t0 + 1.0) + 2], 0.0, "dash {j} end");
            if j < 3 {
                // The letter space up to the next dash is zero.
                let gap = &env[at(t0 + 1.0) + 2..at(t0 + 1.162) - 2];
                assert!(gap.iter().all(|&v| v == 0.0), "space after dash {j}");
            }
        }
        // Nothing after the train.
        let train_end = 5.564 + 3.0 * 1.162 + 1.0;
        assert!(env[at(train_end) + 2..].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn a_dropped_dash_is_silent() {
        let mut dash_db = NOMINAL_DASH_DB;
        dash_db[1] = None;
        let env = envelope(&tx(dash_db), FS, at(12.0));
        let t0 = 5.564 + 1.162;
        assert!(env[at(t0) - 2..at(t0 + 1.0) + 2].iter().all(|&v| v == 0.0));
        assert!((env[at(5.564 + 0.5)] - 1.0).abs() <= 1e-5);
        assert!((env[at(5.564 + 2.0 * 1.162 + 0.5)] - 0.1).abs() <= 1e-5);
    }

    #[test]
    fn slots_place_each_call_in_its_published_slot() {
        // A cycle at file time 2 s: 4U1UN at 2 s, VE8AT at 12 s on 20m;
        // the previous cycle's YV5B at 2 - 10 = -8 s is cut.
        let t = slots(0, 2.0, 24.0, &["VE8AT", "4U1UN", "YV5B"], 0.0, 8.0);
        let got: Vec<(&str, f64)> = t.iter().map(|t| (t.call.as_str(), t.start_s)).collect();
        assert_eq!(got, vec![("4U1UN", 2.0), ("VE8AT", 12.0)]);
        // 17m runs one slot later; a cycle starting before the file counts.
        let t = slots(1, -170.0, 24.0, &["YV5B", "4U1UN"], 0.0, 8.0);
        let got: Vec<(&str, f64)> = t.iter().map(|t| (t.call.as_str(), t.start_s)).collect();
        assert_eq!(got, vec![("YV5B", 10.0)]);
    }

    #[test]
    fn render_is_byte_stable() {
        let t = Transmission {
            call: "4U1UN".to_string(),
            start_s: 1.0,
            offset_hz: 2000.0,
            snr_2500_db: 8.0,
            dash_db: NOMINAL_DASH_DB,
        };
        let iq = render(&[t], FS, 12.0, 0x4E43_4458);
        assert_eq!(iq.len(), at(12.0));
        // Pinned when this generator was written (MAN-734); the direct
        // route, so one value on every target, as scene.rs's direct pins.
        let digest = samples_digest(&iq);
        assert_eq!(digest, 0x700f_855e_92ea_aabb, "{digest:#x}");
    }

    fn spec() -> RecordingSpec {
        RecordingSpec {
            sample_rate_hz: FS,
            center_freq_hz: 14_098_000.0,
            start_unix_seconds: 1_797_399_898,
            start_nanoseconds: 250_000_000,
            rf_passband_hz: [-8000.0, 12_000.0],
            trusted_band_hz: Some([-7000.0, 11_000.0]),
        }
    }

    #[test]
    fn write_recording_round_trips_with_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let samples: Vec<Complex32> = (0..1000)
            .map(|i| Complex32::new(i as f32 * 0.5, -(i as f32) * 0.25))
            .collect();

        let path = dir.path().join("plain.cf32");
        write_recording(&path, &samples, &spec(), &[]).unwrap();
        let summary = manta_input::read_recording_summary(&path).unwrap();
        let h = &summary.header;
        assert_eq!(h.sample_rate_hz, FS);
        assert_eq!(h.center_freq_hz, 14_098_000.0);
        assert_eq!(h.start_unix_seconds, 1_797_399_898);
        assert_eq!(h.start_nanoseconds, 250_000_000);
        assert_eq!(h.rf_passband_hz, [-8000.0, 12_000.0]);
        assert_eq!(h.trusted_band_hz, Some([-7000.0, 11_000.0]));
        assert_eq!(summary.sample_count, 1000);
        assert_eq!(summary.reason, Some(EndReason::Stopped));
        assert!(!summary.has_gaps());
        let mut src =
            manta_input::open_iq_file(&path, manta_input::IqFileOptions::default()).unwrap();
        assert_eq!(src.center_freq_hz(), 14_098_000.0);
        assert_eq!(manta_input::read_all(src.as_mut()).unwrap(), samples);

        let path = dir.path().join("gap.cf32");
        write_recording(&path, &samples, &spec(), &[(400, 240)]).unwrap();
        let summary = manta_input::read_recording_summary(&path).unwrap();
        assert!(summary.has_gaps());
        assert_eq!(summary.gap_count, 1);
        assert_eq!(summary.sample_count, 1000);
        let mut src =
            manta_input::open_iq_file(&path, manta_input::IqFileOptions::default()).unwrap();
        let mut got = Vec::new();
        let mut breaks = Vec::new();
        let mut buf = vec![Complex32::new(0.0, 0.0); 256];
        loop {
            let n = src.read(&mut buf).unwrap();
            if let Some(missing) = src.take_discontinuity() {
                breaks.push((got.len(), missing));
            }
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, samples);
        assert_eq!(breaks, vec![(400, 240)]);

        assert!(write_recording(&path, &samples, &spec(), &[(1001, 1)]).is_err());
        assert!(write_recording(&path, &samples, &spec(), &[(5, 1), (5, 1)]).is_err());
    }
}
