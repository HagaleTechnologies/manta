//! Scheduled IQ chunks share the same on-disk pair as a normal recording.
use anyhow::Result;
use manta_input::{
    metadata_path, read_recording_summary, start_chunked_recording, ChunkCommand, ChunkExtra,
    ChunkInfo, ChunkNamer, IqSource, RecordedIqSource, RecordingHeader, When,
};
use num_complex::Complex32;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

type Step = (f64, Option<u64>, Option<u64>, Vec<Complex32>);
struct Script {
    steps: VecDeque<Step>,
    centre: f64,
    gap: Option<u64>,
    missing: Option<u64>,
    stalled: bool,
}
impl Script {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: steps.into(),
            centre: 7_025_000.0,
            gap: None,
            missing: None,
            stalled: false,
        }
    }
}
impl IqSource for Script {
    fn sample_rate(&self) -> f64 {
        1000.0
    }
    fn center_freq_hz(&self) -> f64 {
        self.centre
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let Some((hz, gap, missing, samples)) = self.steps.pop_front() else {
            return Ok(0);
        };
        self.centre = hz;
        self.gap = gap;
        self.missing = missing;
        self.stalled = samples.is_empty();
        buf[..samples.len()].copy_from_slice(&samples);
        Ok(samples.len())
    }
    fn take_discontinuity(&mut self) -> Option<u64> {
        self.gap.take()
    }
    fn take_missing_samples(&mut self) -> Option<u64> {
        self.missing.take()
    }
    fn take_stalled(&mut self) -> bool {
        std::mem::take(&mut self.stalled)
    }
}
fn block(from: u32, n: u32) -> Vec<Complex32> {
    (from..from + n)
        .map(|i| Complex32::new(i as f32, -(i as f32)))
        .collect()
}
fn step(hz: f64, gap: Option<u64>, missing: Option<u64>, from: u32, n: u32) -> Step {
    (hz, gap, missing, block(from, n))
}
fn info() -> ChunkInfo {
    ChunkInfo {
        started_by: "startup".into(),
        chunk_start_utc: "2026-12-21T22:00:00Z".into(),
        chunk_minutes: 60,
        reason: "activity".into(),
        rank: 1,
        of: 2,
        max_bands: 1,
        spots_previous_period: 7,
        previous_period_s: 3600,
        recorded_seconds_window: 20.0,
        window_days: 7,
        contest_bands: vec!["40m".into()],
        summary: "7 spots".into(),
    }
}
fn extra() -> ChunkExtra {
    ChunkExtra {
        input: "rx1".into(),
        band: "40m".into(),
        chunk: info(),
    }
}
fn namer(dir: &Path) -> ChunkNamer {
    let dir = dir.to_path_buf();
    Arc::new(move |_, hz| Ok((dir.join(format!("retune-{hz}.cf32")), "20m".into())))
}
fn read_one(src: &mut dyn IqSource) -> usize {
    let mut buf = [Complex32::new(0.0, 0.0); 16];
    src.read(&mut buf).unwrap()
}
fn start(path: PathBuf) -> ChunkCommand {
    ChunkCommand::Start {
        path,
        extra: Box::new(extra()),
        when: When::Now,
    }
}
fn samples(path: &Path) -> Vec<f32> {
    std::fs::read(path)
        .unwrap()
        .as_chunks::<8>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(b[..4].try_into().unwrap()))
        .collect()
}
fn finish(handles: Vec<manta_input::RecordingHandle>) {
    for handle in handles {
        assert!(matches!(
            handle.finish(Duration::from_secs(5), Duration::ZERO),
            manta_input::RecordingOutcome::Finished { .. }
        ));
    }
}
#[test]
fn chunks_split_the_stream_without_losing_or_repeating_samples() {
    let dir = tempfile::tempdir().unwrap();
    let steps = vec![
        step(7_025_000.0, None, None, 0, 3),
        step(7_025_000.0, None, None, 3, 3),
        step(7_025_000.0, None, None, 6, 3),
    ];
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(steps)),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    for i in 0..3 {
        ctl.post(start(dir.path().join(format!("{i}.cf32"))));
        assert_eq!(read_one(&mut src), 3);
    }
    finish(ctl.close_all());
    let all: Vec<f32> = (0..3)
        .flat_map(|i| samples(&dir.path().join(format!("{i}.cf32"))))
        .collect();
    assert_eq!(all, (0..9).map(|i| i as f32).collect::<Vec<_>>());
    for i in 0..3 {
        assert_eq!(
            read_recording_summary(&dir.path().join(format!("{i}.cf32")))
                .unwrap()
                .sample_count,
            3
        );
    }
}
#[test]
fn a_stall_keeps_the_chunk_open_and_replays_as_a_break() {
    let dir = tempfile::tempdir().unwrap();
    let hz = 7_025_000.0;
    let steps = vec![
        step(hz, None, None, 0, 3),
        step(hz, None, None, 3, 0),
        step(hz, None, None, 3, 2),
    ];
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(steps)),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    let path = dir.path().join("stall.cf32");
    ctl.post(start(path.clone()));
    assert_eq!(read_one(&mut src), 3);
    assert_eq!(read_one(&mut src), 0);
    assert!(src.take_stalled());
    assert_eq!(src.take_discontinuity(), None);
    assert_eq!(read_one(&mut src), 2);
    finish(ctl.close_all());

    let mut replay = RecordedIqSource::open(&path).unwrap();
    assert_eq!(replay.summary().sample_count, 5);
    assert_eq!(read_one(&mut replay), 3);
    assert_eq!(replay.take_discontinuity(), None);
    assert_eq!(read_one(&mut replay), 2);
    assert_eq!(replay.take_discontinuity(), Some(0));
}
#[test]
fn chunk_start_times_follow_the_sample_clock_across_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let steps = vec![
        step(7_025_000.0, None, None, 0, 3),
        step(7_025_000.0, Some(2), Some(1), 3, 2),
    ];
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(steps)),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    ctl.post(start(dir.path().join("a.cf32")));
    read_one(&mut src);
    ctl.post(start(dir.path().join("b.cf32")));
    read_one(&mut src);
    finish(ctl.close_all());
    let b = read_recording_summary(&dir.path().join("b.cf32")).unwrap();
    assert_eq!(b.header.start_nanoseconds, 6_000_000);
}
#[test]
fn a_centre_change_rolls_the_chunk_and_the_new_header_has_the_new_centre() {
    let dir = tempfile::tempdir().unwrap();
    let steps = vec![
        step(7_025_000.0, None, None, 0, 2),
        step(14_025_000.0, Some(100), None, 2, 2),
    ];
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let base = namer(dir.path());
    let named: ChunkNamer = Arc::new(move |input, hz| {
        counter.fetch_add(1, Ordering::Relaxed);
        base(input, hz)
    });
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(steps)),
        SystemTime::UNIX_EPOCH,
        None,
        named,
    );
    ctl.post(start(dir.path().join("a.cf32")));
    read_one(&mut src);
    read_one(&mut src);
    finish(ctl.close_all());
    let b = read_recording_summary(&dir.path().join("retune-14025000.cf32")).unwrap();
    assert_eq!(b.header.center_freq_hz, 14_025_000.0);
    assert_eq!(b.header.chunk.unwrap().started_by, "retune");
    assert_eq!(b.sample_count, 2);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}
#[test]
fn a_planned_chunk_waits_for_its_target_centre_then_gives_up() {
    let dir = tempfile::tempdir().unwrap();
    let steps = vec![
        step(7_025_000.0, None, None, 0, 2),
        step(14_025_000.0, None, None, 2, 2),
    ];
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(steps)),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    ctl.post(ChunkCommand::Start {
        path: dir.path().join("a.cf32"),
        extra: Box::new(extra()),
        when: When::CentreIs {
            hz: 14_025_000.0,
            give_up_after: Duration::from_secs(2),
        },
    });
    read_one(&mut src);
    assert!(!dir.path().join("a.cf32").exists());
    read_one(&mut src);
    finish(ctl.close_all());
    assert_eq!(
        read_recording_summary(&dir.path().join("a.cf32"))
            .unwrap()
            .sample_count,
        2
    );

    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(vec![step(7_025_000.0, None, None, 0, 2)])),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    ctl.post(ChunkCommand::Start {
        path: dir.path().join("timeout.cf32"),
        extra: Box::new(extra()),
        when: When::CentreIs {
            hz: 14_025_000.0,
            give_up_after: Duration::ZERO,
        },
    });
    read_one(&mut src);
    finish(ctl.close_all());
    let timeout = read_recording_summary(&dir.path().join("timeout.cf32")).unwrap();
    assert_eq!(timeout.header.center_freq_hz, 7_025_000.0);
}
#[test]
fn a_timed_out_chunk_is_labelled_with_the_band_it_records() {
    let dir = tempfile::tempdir().unwrap();
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(vec![step(7_025_000.0, None, None, 0, 2)])),
        SystemTime::UNIX_EPOCH,
        None,
        Arc::new(|_, hz| {
            let band = if hz < 10e6 { "40m" } else { "20m" };
            Ok((PathBuf::from("unused.cf32"), band.into()))
        }),
    );
    let mut planned = extra();
    planned.band = "20m".into();
    ctl.post(ChunkCommand::Start {
        path: dir.path().join("timeout.cf32"),
        extra: Box::new(planned),
        when: When::CentreIs {
            hz: 14_025_000.0,
            give_up_after: Duration::ZERO,
        },
    });
    read_one(&mut src);
    finish(ctl.close_all());
    let header = read_recording_summary(&dir.path().join("timeout.cf32"))
        .unwrap()
        .header;
    assert_eq!(header.center_freq_hz, 7_025_000.0);
    assert_eq!(header.band.as_deref(), Some("40m"));
    let summary = header.chunk.unwrap().summary;
    assert!(summary.contains("planned 20m"), "{summary}");
    assert!(!dir.path().join("unused.cf32").exists());
}
#[test]
fn a_chunk_opened_on_a_stall_keeps_the_reconnect_gap() {
    let dir = tempfile::tempdir().unwrap();
    let hz = 7_025_000.0;
    let steps = vec![
        step(hz, None, None, 0, 3),
        step(hz, None, None, 3, 0),
        step(hz, Some(2000), None, 3, 2),
    ];
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(steps)),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    assert_eq!(read_one(&mut src), 3);
    let path = dir.path().join("empty-start.cf32");
    ctl.post(start(path.clone()));
    assert_eq!(read_one(&mut src), 0);
    assert_eq!(read_one(&mut src), 2);
    finish(ctl.close_all());

    let mut replay = RecordedIqSource::open(&path).unwrap();
    assert_eq!(replay.summary().sample_count, 2);
    assert_eq!(replay.summary().header.start_unix_seconds, 0);
    assert_eq!(replay.summary().header.start_nanoseconds, 3_000_000);
    assert_eq!(read_one(&mut replay), 2);
    assert_eq!(replay.take_discontinuity(), Some(2000));
}
#[test]
fn stop_ends_recording_until_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let steps = vec![
        step(7_025_000.0, None, None, 0, 2),
        step(7_025_000.0, None, None, 2, 2),
        step(7_025_000.0, None, None, 4, 2),
    ];
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(steps)),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    ctl.post(start(dir.path().join("a.cf32")));
    read_one(&mut src);
    ctl.post(ChunkCommand::Stop { when: When::Now });
    read_one(&mut src);
    ctl.post(start(dir.path().join("b.cf32")));
    read_one(&mut src);
    finish(ctl.close_all());
    assert_eq!(samples(&dir.path().join("a.cf32")), [0.0, 1.0]);
    assert_eq!(samples(&dir.path().join("b.cf32")), [4.0, 5.0]);
}

#[test]
fn a_chunk_closed_mid_block_keeps_its_held_samples() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.cf32");
    let steps = (0..100)
        .map(|i| step(7_025_000.0, None, None, i * 20, 20))
        .collect();
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(steps)),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    ctl.post(start(path.clone()));
    let mut buf = [Complex32::new(0.0, 0.0); 20];
    for _ in 0..100 {
        assert_eq!(src.read(&mut buf).unwrap(), 20);
    }
    ctl.post(ChunkCommand::Stop { when: When::Now });
    assert_eq!(src.read(&mut buf).unwrap(), 0);
    let closed = ctl.take_closed();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].samples, 2000);
    finish(closed.into_iter().map(|c| c.handle).collect());
    assert_eq!(samples(&path).len(), 2000);
    assert_eq!(read_recording_summary(&path).unwrap().sample_count, 2000);
}
#[test]
fn record_iq_headers_are_unchanged() {
    let header = RecordingHeader::for_source(&Script::new(vec![]), SystemTime::UNIX_EPOCH);
    let value = serde_json::to_value(header).unwrap();
    for key in ["input", "band", "chunk"] {
        assert!(value.get(key).is_none());
    }
}
#[test]
fn chunk_headers_parse_with_a_reader_that_ignores_new_fields() {
    #[derive(serde::Deserialize)]
    struct OldHeader {
        sample_rate_hz: f64,
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut src, ctl) = start_chunked_recording(
        Box::new(Script::new(vec![step(7_025_000.0, None, None, 0, 2)])),
        SystemTime::UNIX_EPOCH,
        None,
        namer(dir.path()),
    );
    let path = dir.path().join("a.cf32");
    ctl.post(start(path.clone()));
    read_one(&mut src);
    finish(ctl.close_all());
    let meta = std::fs::read_to_string(metadata_path(&path)).unwrap();
    let value: serde_json::Value = serde_json::from_str(meta.lines().next().unwrap()).unwrap();
    let old: OldHeader = serde_json::from_value(value).unwrap();
    assert_eq!(old.sample_rate_hz, 1000.0);
    assert_eq!(read_recording_summary(&path).unwrap().sample_count, 2);
}
