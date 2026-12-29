//! MAN-674: cuts clips out of a recording in one sequential pass
//! (decision D7).
//!
//! Each clip is one window of stored samples moved to DC and decimated by
//! a [`Downconverter`] with a 400 Hz half-width, which lands on 1500 Hz for
//! every station rate (48000, 96000 and 192000 Hz). The pass reads the
//! recording once through [`RecordedIqSource`], counting stored samples,
//! with one downconverter per open clip, so overlapping clips cost one
//! read. A clip's first output sample is the first whose filter centre
//! falls at or after the window's first stored sample; its time is that
//! centre on the recording clock. Each clip also comes as real audio at
//! twice the rate with DC at a quarter of it, from
//! [`manta_dsp::tone::to_real_audio`].

use super::timeline::{Stretch, Timeline};
use super::Rules;
use anyhow::{bail, Context, Result};
use manta_dsp::tone::{to_real_audio, Downconverter};
use manta_input::{IqSource, RecordedIqSource};
use num_complex::Complex32;
use std::path::Path;

/// Stored samples read per call.
const READ_CHUNK: usize = 1 << 16;

/// One clip to cut.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipCut {
    pub id: String,
    /// The clip frequency's offset from the recording's centre, Hz, on the
    /// recording's own (uncalibrated) scale.
    pub offset_hz: f64,
    /// The window's first stored sample.
    pub stored_start: u64,
    /// Exclusive.
    pub stored_end: u64,
}

/// One cut clip.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipOut {
    pub id: String,
    /// The clip at `fs`, its frequency at DC.
    pub iq: Vec<Complex32>,
    /// Real audio at `2 * fs`, the clip frequency at `fs / 2`, unscaled.
    pub audio: Vec<f32>,
    /// The IQ rate, Hz: 1500.
    pub fs: f64,
    /// UTC nanoseconds of `iq[0]`'s centre.
    pub start_unix_ns: i128,
}

/// A cut being fed.
struct Open {
    /// Index into `cuts`.
    index: usize,
    stretch: Stretch,
    dc: Downconverter,
    out: Vec<Complex32>,
    /// The first stored sample fed.
    feed_start: u64,
    /// The first kept output.
    first: usize,
    /// Outputs kept.
    count: usize,
}

/// Cuts every clip in `cuts` out of the recording at `path` in one pass
/// and hands each to `on_clip` as soon as it is complete: in the order
/// the clips complete, clips completing in the same read in `cuts` order.
///
/// Errors when the recording's rate does not decimate to 1500 Hz with a
/// 400 Hz half-width, when a cut is empty or does not lie inside one
/// gap-free stretch with room for the filters, or when `on_clip` errors.
pub fn cut_clips(
    path: &Path,
    timeline: &Timeline,
    cuts: &[ClipCut],
    mut on_clip: impl FnMut(ClipOut) -> Result<()>,
) -> Result<()> {
    let rules = Rules::default();
    let mut src = RecordedIqSource::open(path)?;
    let fs = src.sample_rate();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let probe =
        Downconverter::new(fs, 0.0, rules.clip_half_width_hz).map_err(anyhow::Error::msg)?;
    if probe.fs_out() != rules.clip_rate_hz {
        bail!(
            "{name} runs at {fs} Hz; dataset export needs 1500 Hz times a power of two, \
             such as 48000, 96000 or 192000"
        );
    }
    let decimation = probe.decimation() as u64;
    let delay_in = probe.group_delay_s() * fs;
    let preroll = delay_in.ceil() as u64 + decimation;

    // Each cut's stretch and first fed sample, in feed order.
    let mut plan: Vec<(u64, usize, Stretch)> = Vec::with_capacity(cuts.len());
    for (index, cut) in cuts.iter().enumerate() {
        if cut.stored_end <= cut.stored_start || cut.stored_end - cut.stored_start < decimation {
            bail!("clip {} is empty", cut.id);
        }
        let stretch = timeline
            .stretches
            .iter()
            .copied()
            .find(|s| s.stored_start <= cut.stored_start && cut.stored_end <= s.stored_end)
            .with_context(|| format!("clip {} does not lie inside one gap-free stretch", cut.id))?;
        let feed_start = cut
            .stored_start
            .saturating_sub(preroll)
            .max(stretch.stored_start);
        plan.push((feed_start, index, stretch));
    }
    plan.sort_by_key(|&(feed_start, index, _)| (feed_start, index));

    let mut next = 0usize;
    let mut open: Vec<Open> = Vec::new();
    let mut buf = vec![Complex32::new(0.0, 0.0); READ_CHUNK];
    let mut pos = 0u64;
    while next < plan.len() || !open.is_empty() {
        let n = read_stored(&mut src, &mut buf)?;
        if n == 0 {
            break;
        }
        let end = pos + n as u64;
        // A read never crosses a gap, so a cut whose stretch ended before
        // this read can never be completed.
        if let Some(o) = open.iter().find(|o| o.stretch.stored_end <= pos) {
            bail!("clip {} runs into a gap in {name}", cuts[o.index].id);
        }
        while next < plan.len() && plan[next].0 < end {
            let (feed_start, index, stretch) = plan[next];
            next += 1;
            let cut = &cuts[index];
            let mut dc = Downconverter::new(fs, cut.offset_hz, rules.clip_half_width_hz)
                .map_err(anyhow::Error::msg)?;
            // The NCO's phase follows the recording clock.
            dc.reset_at(feed_start - stretch.stored_start + stretch.time_start);
            // Output k is centred at feed_start + k*decimation - delay_in.
            let lead = (cut.stored_start - feed_start) as f64 + delay_in;
            let first = (lead / decimation as f64).ceil().max(0.0) as usize;
            let count = ((cut.stored_end - cut.stored_start) / decimation) as usize;
            open.push(Open {
                index,
                stretch,
                dc,
                out: Vec::with_capacity(first + count + 1),
                feed_start,
                first,
                count,
            });
        }
        let mut done: Vec<usize> = Vec::new();
        for (slot, o) in open.iter_mut().enumerate() {
            let from = o.feed_start.max(pos);
            // Feed no further than the outputs still needed, plus one step.
            let wanted = (o.first + o.count + 1) as u64 * decimation;
            let to = end.min(o.feed_start + wanted).min(o.stretch.stored_end);
            if from < to {
                let a = (from - pos) as usize;
                let b = (to - pos) as usize;
                o.dc.push(&buf[a..b], &mut o.out);
            }
            if o.out.len() >= o.first + o.count {
                done.push(slot);
            } else if to >= o.stretch.stored_end && end >= o.stretch.stored_end {
                bail!("clip {} runs into a gap in {name}", cuts[o.index].id);
            }
        }
        let mut finished: Vec<Open> = Vec::with_capacity(done.len());
        for &slot in done.iter().rev() {
            finished.push(open.remove(slot));
        }
        finished.sort_by_key(|o| o.index);
        for o in finished {
            let cut = &cuts[o.index];
            let iq = o.out[o.first..o.first + o.count].to_vec();
            let centre = o.feed_start as f64 + (o.first as u64 * decimation) as f64 - delay_in;
            let time_index = centre - o.stretch.stored_start as f64 + o.stretch.time_start as f64;
            let whole = time_index.floor().max(0.0);
            let start_unix_ns = timeline.time_index_ns(whole as u64)
                + ((time_index - whole) * 1.0e9 / fs).round() as i128;
            let audio = to_real_audio(&iq);
            on_clip(ClipOut {
                id: cut.id.clone(),
                iq,
                audio,
                fs: rules.clip_rate_hz,
                start_unix_ns,
            })?;
        }
        pos = end;
    }
    if let Some(o) = open.first() {
        bail!("{name} ends inside clip {}", cuts[o.index].id);
    }
    if let Some(&(_, index, _)) = plan.get(next) {
        bail!("{name} ends before clip {}", cuts[index].id);
    }
    Ok(())
}

/// Reads stored samples, stepping over a zero-length read a gap record at
/// the current position can cause. `Ok(0)` is the end of the payload.
fn read_stored(src: &mut RecordedIqSource, buf: &mut [Complex32]) -> Result<usize> {
    for _ in 0..4 {
        let n = src.read(buf)?;
        // The gap's bookkeeping is the timeline's; clear it here.
        let gap = src.take_discontinuity().is_some() | src.take_missing_samples().is_some();
        if n > 0 {
            return Ok(n);
        }
        if !gap {
            break;
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use manta_dsp::tone::ToneMeter;
    use manta_testkit::beacon::{write_recording, RecordingSpec};

    const FS: f64 = 48_000.0;
    const T0: i64 = 1_797_512_400;

    fn spec(fs: f64) -> RecordingSpec {
        RecordingSpec {
            sample_rate_hz: fs,
            center_freq_hz: 14_000_000.0,
            start_unix_seconds: T0,
            start_nanoseconds: 0,
            rf_passband_hz: [-fs / 2.0, fs / 2.0],
            trusted_band_hz: None,
        }
    }

    /// `n` samples of a steady tone `tone_hz` above centre (phase on the
    /// stored index) over a seeded noise floor 40 dB down.
    fn tone(n: usize, tone_hz: f64) -> Vec<Complex32> {
        let mut seed: u64 = 42;
        let mut noise = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 40) as f64 / (1u64 << 24) as f64 - 0.5) * 0.02
        };
        (0..n)
            .map(|i| {
                let ph = 2.0 * std::f64::consts::PI * tone_hz * i as f64 / FS;
                Complex32::new(
                    (0.5 * ph.cos() + noise()) as f32,
                    (0.5 * ph.sin() + noise()) as f32,
                )
            })
            .collect()
    }

    /// 30 s stored at 48 kS/s with a 3000 Hz tone and a 5 s break before
    /// stored 10 s.
    fn broken_recording(dir: &Path) -> (std::path::PathBuf, Timeline) {
        let path = dir.join("rx.cf32");
        let gaps = [(480_000u64, 240_000u64)];
        write_recording(&path, &tone(30 * 48_000, 3000.0), &spec(FS), &gaps).unwrap();
        let timeline = Timeline::new(FS, T0, 0, 30 * 48_000, &[(480_000, 240_000, false)]);
        (path, timeline)
    }

    fn cut(id: &str, offset_hz: f64, from_s: u64, to_s: u64) -> ClipCut {
        ClipCut {
            id: id.into(),
            offset_hz,
            stored_start: from_s * 48_000,
            stored_end: to_s * 48_000,
        }
    }

    fn cut_all(path: &Path, t: &Timeline, cuts: &[ClipCut]) -> Vec<ClipOut> {
        let mut got = Vec::new();
        cut_clips(path, t, cuts, |c| {
            got.push(c);
            Ok(())
        })
        .unwrap();
        got
    }

    #[test]
    fn a_window_after_a_break_is_cut_on_the_recording_clock() {
        let dir = tempfile::tempdir().unwrap();
        let (path, t) = broken_recording(dir.path());
        // Stored 15 s to 25 s: recording time 20 s to 30 s.
        let got = cut_all(&path, &t, &[cut("a", 3000.0, 15, 25)]);
        assert_eq!(got.len(), 1);
        let c = &got[0];
        assert_eq!(c.id, "a");
        assert_eq!(c.fs, 1500.0);
        assert_eq!(c.iq.len(), 10 * 1500);
        assert_eq!(c.audio.len(), 2 * c.iq.len());
        let want_ns = i128::from(T0 + 20) * 1_000_000_000;
        assert!(
            (c.start_unix_ns - want_ns).abs() <= 1_000_000,
            "start {} ns from the window",
            c.start_unix_ns - want_ns
        );
        let r = ToneMeter::new()
            .reading(&c.iq, 1500.0, 0.0, 300.0)
            .expect("a reading");
        assert!(r.offset_hz.abs() <= 5.0, "tone at {} Hz", r.offset_hz);
    }

    #[test]
    fn overlapping_windows_come_from_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let (path, t) = broken_recording(dir.path());
        let a = cut("a", 3000.0, 15, 25);
        let b = cut("b", 3200.0, 18, 28);
        let both = cut_all(&path, &t, &[b.clone(), a.clone()]);
        let ids: Vec<&str> = both.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"], "in the order they complete");
        assert_eq!(both[0], cut_all(&path, &t, &[a])[0]);
        assert_eq!(both[1], cut_all(&path, &t, &[b])[0]);
        // b sits 200 Hz above the tone: the tone reads at -200 Hz.
        let r = ToneMeter::new()
            .reading(&both[1].iq, 1500.0, 0.0, 300.0)
            .expect("a reading");
        assert!(
            (r.offset_hz + 200.0).abs() <= 5.0,
            "tone at {} Hz",
            r.offset_hz
        );
        // A window before the break too, in the same pass.
        let early = cut("e", 3000.0, 2, 8);
        let got = cut_all(&path, &t, &[cut("a", 3000.0, 15, 25), early]);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "e");
        assert_eq!(
            got[0].start_unix_ns.div_euclid(1_000_000_000),
            i128::from(T0 + 2)
        );
        // One that would cross the break is refused.
        let err = cut_clips(&path, &t, &[cut("x", 3000.0, 8, 12)], |_| Ok(())).unwrap_err();
        assert!(err.to_string().contains("gap-free stretch"), "{err}");
    }

    #[test]
    fn a_rate_that_does_not_reach_1500_hz_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rx1.cf32");
        let fs = 250_000.0;
        write_recording(&path, &tone(1000, 3000.0), &spec(fs), &[]).unwrap();
        let t = Timeline::new(fs, T0, 0, 1000, &[]);
        let err = cut_clips(&path, &t, &[], |_| Ok(())).unwrap_err();
        assert_eq!(
            err.to_string(),
            "rx1.cf32 runs at 250000 Hz; dataset export needs 1500 Hz times a power of two, \
             such as 48000, 96000 or 192000"
        );
    }
}
