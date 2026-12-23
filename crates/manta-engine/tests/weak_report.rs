//! MAN-742: the weak-signal report end to end on a testkit scene. Its own
//! traced pass emits exactly the spots `decode_source` emits; the per-step
//! rules are unit-tested in `funnel/weak.rs`.

use anyhow::Result;
use manta_engine::funnel::{run_weak_report, TrackFound, WeakStation, WeakTolerances};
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
