//! MAN-742: the weak-signal report end to end on a testkit scene. Its own
//! traced pass emits exactly the spots `decode_source` emits; the per-step
//! rules are unit-tested in `funnel/weak.rs`.

use anyhow::Result;
use manta_engine::funnel::{run_weak_report, TrackFound, WeakStation, WeakStep, WeakTolerances};
use manta_engine::PipelineConfig;
use num_complex::Complex32;

struct VecSource {
    samples: Vec<Complex32>,
    cursor: usize,
    fs: f64,
    center_freq_hz: f64,
}

impl manta_input::IqSource for VecSource {
    fn sample_rate(&self) -> f64 {
        self.fs
    }
    fn center_freq_hz(&self) -> f64 {
        self.center_freq_hz
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let n = buf.len().min(self.samples.len() - self.cursor);
        buf[..n].copy_from_slice(&self.samples[self.cursor..self.cursor + n]);
        self.cursor += n;
        Ok(n)
    }
}

/// V1 (W1AW looped at 20 WPM, 14012.34 kHz, 96 kS/s around 14.000 MHz),
/// shortened to 30 s: W1AW's first CQ spot lands about 21 s in.
#[test]
fn run_weak_report_emits_the_spots_decode_source_emits() {
    let mut spec = manta_testkit::vectors::v1();
    spec.duration_s = 30.0;
    let rendered = manta_testkit::vectors::render(&spec).unwrap();
    let source = |samples: Vec<Complex32>| VecSource {
        samples,
        cursor: 0,
        fs: spec.fs,
        center_freq_hz: spec.center_freq_hz,
    };
    let cfg = PipelineConfig::default();
    let mut decode_src = source(rendered.samples.clone());
    let decoded = manta_engine::decode_source(&mut decode_src, &cfg).unwrap();

    let stations = [WeakStation {
        call: "W1AW".into(),
        freq_hz: 14_012_340.0,
        start_s: 0.0,
        end_s: 30.0,
        end_estimated: false,
        wpm: 20.0,
        snr_db: 20.0,
    }];
    let report = run_weak_report(
        Box::new(source(rendered.samples)),
        &cfg,
        &stations,
        &WeakTolerances::default(),
    )
    .unwrap();

    assert!(!decoded.spots.is_empty(), "V1 spots W1AW within 30 s");
    assert_eq!(report.spots, decoded.spots);
    assert_eq!(report.rows.len(), 1);
    let row = &report.rows[0];
    assert_eq!(row.track, TrackFound::Born);
    assert_eq!(row.decoder, Some(true));
    assert_eq!(row.chars_copied, Some(4));
    assert_eq!(row.lost_at, None);
    assert_eq!(report.all.stations, 1);
    assert_eq!(report.all.copied, 1);
}

/// Serves `samples` with a discontinuity of `gap` samples at `gap_at`:
/// no read spans the gap, and the gap is reported once, with the first
/// post-gap read, as a manta IQ recording replays its recorded breaks.
struct GappedSource {
    samples: Vec<Complex32>,
    gap_at: usize,
    gap: u64,
    cursor: usize,
    pending: Option<u64>,
    reported: bool,
    fs: f64,
    center_freq_hz: f64,
}

impl manta_input::IqSource for GappedSource {
    fn sample_rate(&self) -> f64 {
        self.fs
    }
    fn center_freq_hz(&self) -> f64 {
        self.center_freq_hz
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let boundary = if self.cursor < self.gap_at {
            self.gap_at
        } else {
            self.samples.len()
        };
        let end = boundary.min(self.cursor + buf.len());
        let n = end - self.cursor;
        buf[..n].copy_from_slice(&self.samples[self.cursor..end]);
        self.cursor = end;
        if !self.reported && self.cursor > self.gap_at && n > 0 {
            self.pending = Some(self.gap);
            self.reported = true;
        }
        Ok(n)
    }
    fn take_discontinuity(&mut self) -> Option<u64> {
        self.pending.take()
    }
}

/// The fixture replays its break the way a recording does: exactly one
/// discontinuity, with the first post-gap read, never again after.
#[test]
fn gapped_source_reports_its_gap_once() {
    use manta_input::IqSource;
    let mut src = GappedSource {
        samples: vec![Complex32::new(0.0, 0.0); 40],
        gap_at: 10,
        gap: 7,
        cursor: 0,
        pending: None,
        reported: false,
        fs: 1.0,
        center_freq_hz: 0.0,
    };
    let mut buf = [Complex32::new(0.0, 0.0); 8];
    let mut gaps = Vec::new();
    while src.read(&mut buf).unwrap() > 0 {
        if let Some(g) = src.take_discontinuity() {
            gaps.push(g);
        }
    }
    assert_eq!(gaps, vec![7]);
}

/// A track closed at a recording gap must not satisfy a later station's
/// track-start step: the station after the gap is lost at `track-start`,
/// not at decoder or copy (its dead track is not `pre-existing`).
#[test]
fn a_station_after_a_gap_is_lost_at_track_start() {
    let fs = 96_000.0;
    // W1AW strong for 20 s, then a 5 s outage, then 10 s of noise only.
    // The post-gap samples are stamped 25 s to 35 s (the clock advances
    // over the gap), so a station keyed at 26 s has nothing on the air.
    let mut spec = manta_testkit::vectors::v1();
    spec.duration_s = 20.0;
    let pre = manta_testkit::vectors::render(&spec).unwrap().samples;
    let mut post = vec![Complex32::new(0.0, 0.0); (10.0 * fs) as usize];
    manta_testkit::noise::add_unit_awgn(&mut post, 43);
    for s in post.iter_mut() {
        *s *= manta_testkit::scene::MASTER_SCALE;
    }
    let mut samples = pre;
    samples.extend_from_slice(&post);
    let src = GappedSource {
        samples,
        gap_at: (20.0 * fs) as usize,
        gap: (5.0 * fs) as u64,
        cursor: 0,
        pending: None,
        reported: false,
        fs,
        center_freq_hz: spec.center_freq_hz,
    };
    let cfg = PipelineConfig::default();
    let stations = [
        WeakStation {
            call: "W1AW".into(),
            freq_hz: 14_012_340.0,
            start_s: 0.0,
            end_s: 20.0,
            end_estimated: false,
            wpm: 20.0,
            snr_db: 20.0,
        },
        WeakStation {
            call: "W1AW".into(),
            freq_hz: 14_012_340.0,
            start_s: 26.0,
            end_s: 28.0,
            end_estimated: false,
            wpm: 20.0,
            snr_db: 20.0,
        },
    ];
    let report =
        run_weak_report(Box::new(src), &cfg, &stations, &WeakTolerances::default()).unwrap();

    assert_eq!(report.rows.len(), 2);
    let (before, after) = (&report.rows[0], &report.rows[1]);
    // The pre-gap transmission copied its call.
    assert_eq!(before.track, TrackFound::Born);
    assert_eq!(before.lost_at, None);
    // The post-gap station: no track started inside its window.
    assert_eq!(after.track, TrackFound::None);
    assert_eq!(after.decoder, None);
    assert_eq!(after.chars_copied, None);
    assert_eq!(after.lost_at, Some(WeakStep::TrackStart));
}

/// A recording shorter than the runner's 2 s startup calibration still
/// reports: the decode succeeds on it, so the report's pass must too.
#[test]
fn run_weak_report_processes_files_shorter_than_the_startup_calibration() {
    let mut spec = manta_testkit::vectors::v1();
    spec.duration_s = 1.5;
    let rendered = manta_testkit::vectors::render(&spec).unwrap();
    let source = |samples: Vec<Complex32>| VecSource {
        samples,
        cursor: 0,
        fs: spec.fs,
        center_freq_hz: spec.center_freq_hz,
    };
    let cfg = PipelineConfig::default();
    let mut decode_src = source(rendered.samples.clone());
    let decoded = manta_engine::decode_source(&mut decode_src, &cfg).unwrap();

    let stations = [WeakStation {
        call: "W1AW".into(),
        freq_hz: 14_012_340.0,
        start_s: 0.0,
        end_s: 1.5,
        end_estimated: false,
        wpm: 20.0,
        snr_db: 20.0,
    }];
    let report = run_weak_report(
        Box::new(source(rendered.samples)),
        &cfg,
        &stations,
        &WeakTolerances::default(),
    )
    .unwrap();

    assert_eq!(report.spots, decoded.spots);
    assert_eq!(report.rows.len(), 1);
    assert_eq!(report.rows[0].track, TrackFound::Born);
}
