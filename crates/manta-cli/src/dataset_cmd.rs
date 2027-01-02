//! MAN-674: `manta dataset export`, which cuts labelled clips for a learned
//! reader from one station recording and the RBN reports for its time, and
//! assigns whole UTC days to train or test in the dataset's `split.json`.
//! The rules live in `manta_engine::dataset`; this module reads the inputs,
//! writes the files and prints the summary. Nothing here publishes
//! anything, and the output folder may not sit inside a git work tree. See
//! docs/DECISIONS/2026-12-29-man674-learned-reader-clip-set.md.

mod files;
mod rbn;

use crate::stdio::outln;
use anyhow::{bail, Context, Result};
use files::{Lock, Written};
use manta_engine::dataset::schema::{
    ClipLine, DaySide, LabelCounts, ManifestHeader, SplitSummary, Summary, TransmissionCounts,
    MANIFEST_SCHEMA,
};
use manta_engine::dataset::split::{SplitState, SplitStatus};
use manta_engine::dataset::{
    assign_split, build_transmissions, cut_clips, label_clip, place_window, quiet_cells, utc_day,
    ClipCut, LabelClass, Rules, Side, Skip, Timeline,
};
use manta_engine::funnel::{collect_weak_evidence, WeakTolerances};
use manta_input::recording_format::MetadataRecord;
use manta_input::{EndReason, RecordingHeader, RecordingMetadata};
use num_complex::Complex32;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

// MAN-674: the flags of `manta dataset export`. Help text stays free of
// ticket and process names (help_text_is_free_of_internal_process_jargon).
/// Cut labelled clips for a learned reader from one recording and the RBN reports for its time.
///
/// Writes one clip per RBN-spotted call whose reports agree within 50 Hz,
/// labelled decoded, misread or missed from manta's own reading of it, and
/// one quiet clip from empty passband per spotted clip. Each clip is a
/// 1500 Hz IQ recording `manta decode` reads, plus a 3000 Hz WAV. Once the
/// dataset holds three UTC days, whole days go to train or test in
/// split.json, and an assigned day never moves.
#[derive(clap::Args)]
pub(crate) struct ExportArgs {
    /// A manta IQ recording, with its .meta.jsonl next to it.
    #[arg(value_name = "RECORDING")]
    recording: PathBuf,
    /// RBN reports covering the recording: RBN's daily CSV, or any CSV with its columns.
    #[arg(long, value_name = "PATH")]
    rbn: PathBuf,
    /// The dataset folder. Created when missing. Refused inside a git work tree.
    #[arg(long, value_name = "DIR")]
    out: PathBuf,
    /// Ignore this spotter's reports, such as this station's own node. Repeatable.
    #[arg(long = "exclude-spotter", value_name = "CALL")]
    exclude_spotter: Vec<String>,
    /// Put this UTC day on the test side, now or when it first arrives. Repeatable.
    #[arg(long = "test-day", value_name = "YYYY-MM-DD", value_parser = parse_day)]
    test_day: Vec<String>,
    /// The receiver's frequency correction in parts per million.
    #[arg(long = "freq-correction-ppm", value_name = "PPM", default_value_t = 0.0, value_parser = crate::cli_parse::parse_freq_correction_ppm)]
    freq_correction_ppm: f64,
    /// A manta config file. Its [decode], [detector] and [spot] tables apply.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Print the summary as one JSON object instead of text.
    #[arg(long)]
    json: bool,
}

/// Days since 1970-01-01 of a proleptic Gregorian date; `None` for a date
/// that does not exist.
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    if !(1..=12).contains(&m) || d < 1 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let len = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if d > len[(m - 1) as usize] {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// A `--test-day` value: a real `YYYY-MM-DD` date.
fn parse_day(s: &str) -> std::result::Result<String, String> {
    let bad = || format!("{s} is not a date in the form YYYY-MM-DD");
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return Err(bad());
    }
    let num = |p: &str| p.parse::<i64>().map_err(|_| bad());
    let days = days_from_civil(num(parts[0])?, num(parts[1])?, num(parts[2])?).ok_or_else(bad)?;
    Ok(utc_day(days * 86_400))
}

/// `2026-12-17T13:00:00Z`.
fn utc_iso(unix_s: i64) -> String {
    crate::funnel_cmd::utc_iso(unix_s)
}

/// The recording id: the header start in UTC, whole seconds, then `-` and
/// the file stem with anything outside `A-Za-z0-9_-` replaced by `_`.
fn recording_id(start_unix_s: i64, path: &Path) -> String {
    let t: String = utc_iso(start_unix_s)
        .chars()
        .filter(|c| *c != '-' && *c != ':')
        .collect();
    let stem: String = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{t}-{stem}")
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Runs `manta dataset export`.
pub(crate) fn run_export(args: ExportArgs) -> Result<()> {
    let rec = &args.recording;
    if !manta_input::is_native_recording(rec) {
        bail!(
            "{} is not a manta IQ recording; dataset export needs the .meta.jsonl next to it for the time of each sample",
            file_name(rec)
        );
    }
    let (mut metadata, sidecar_sha256) = RecordingMetadata::open_with_sidecar_sha256(rec)?;
    let fs = metadata.summary().header.sample_rate_hz;
    let reaches_1500 = manta_dsp::tone::Downconverter::new(fs, 0.0, 400.0)
        .map(|d| d.fs_out() == 1500.0)
        .unwrap_or(false);
    if !reaches_1500 {
        bail!(
            "{} runs at {fs} Hz; dataset export needs 1500 Hz times a power of two, such as 48000, 96000 or 192000",
            file_name(rec)
        );
    }
    if let Some(git) = files::git_work_tree(&args.out)? {
        bail!(
            "{} is inside a git work tree ({}); recording-derived clips stay out of repositories",
            args.out.display(),
            git.display()
        );
    }
    let mut written = Written::default();
    written.create_dir_all(&args.out)?;
    let lock = match Lock::take(&args.out) {
        Ok(l) => l,
        Err(e) => {
            written.remove_all();
            return Err(e);
        }
    };
    let result = export(&args, &mut metadata, sidecar_sha256, &mut written);
    if result.is_err() {
        written.remove_all();
    } else {
        written.keep();
    }
    lock.release();
    let text = result?;
    for line in text {
        outln!("{line}")?;
    }
    Ok(())
}

/// The export after the lock: returns the lines to print.
fn export(
    args: &ExportArgs,
    metadata: &mut RecordingMetadata,
    sidecar_sha256: String,
    written: &mut Written,
) -> Result<Vec<String>> {
    let rules = Rules::default();
    let tol = WeakTolerances::default();
    let rec = &args.recording;
    let out = &args.out;
    let summary = metadata.summary().clone();
    let header = &summary.header;

    // The split first: a --test-day naming a train day is refused before
    // any work.
    let split_path = out.join("split.json");
    let prev = if split_path.exists() {
        let body = std::fs::read_to_string(&split_path)
            .with_context(|| format!("cannot read {}", split_path.display()))?;
        serde_json::from_str::<SplitState>(&body)
            .with_context(|| format!("cannot parse {}", split_path.display()))?
    } else {
        SplitState::empty()
    };
    manta_engine::dataset::split::check_test_days(&prev, &args.test_day).map_err(|e| {
        anyhow::anyhow!(e.replacen("split.json", &split_path.display().to_string(), 1))
    })?;

    let id = recording_id(header.start_unix_seconds, rec);
    let manifest_rel = format!("manifest/{id}.jsonl");
    written.create_dir_all(&out.join("manifest"))?;
    let manifest_path = out.join(&manifest_rel);
    if manifest_path.exists() {
        bail!(
            "{} already exists; this recording is already in the dataset",
            manifest_path.display()
        );
    }
    let manifest_file = written.create_new(&manifest_path)?;

    // The recording's clock, bands and calibration.
    let timeline = Timeline::from_metadata(metadata)?;
    let factor = manta_spot::calibration_factor_from_ppm(args.freq_correction_ppm)
        .map_err(|e| anyhow::anyhow!(e))?;
    let center = header.center_freq_hz;
    let center_cal = center * factor;
    let passband = (
        (center + header.rf_passband_hz[0]) * factor,
        (center + header.rf_passband_hz[1]) * factor,
    );
    let base = header.trusted_band_hz.unwrap_or(header.rf_passband_hz);
    let (lo, hi) = ((center + base[0]) * factor, (center + base[1]) * factor);
    let edge = (hi - lo) * rules.edge_fraction;
    let usable = (lo + edge, hi - edge);
    let start_s = header.start_unix_seconds;
    let end_ns = timeline.end_unix_ns();
    let end_s = end_ns.div_euclid(1_000_000_000) as i64;

    // RBN reports to transmissions to windows.
    let read = rbn::read_rbn(
        &args.rbn,
        &args.exclude_spotter,
        &rbn::Reach {
            span_s: (start_s, end_s),
            passband_hz: passband,
        },
        &rules,
    )?;
    let mut reports = read.counts;
    let (txs, off) = build_transmissions(&read.used, &rules);
    reports.off_frequency = off;
    let mut tx_counts = TransmissionCounts {
        total: txs.len(),
        ..Default::default()
    };
    let mut positives = Vec::new();
    for tx in &txs {
        match place_window(tx, &timeline, usable, &rules) {
            Ok(w) => positives.push((tx, w)),
            Err(Skip::AcrossMidnight) => tx_counts.across_midnight += 1,
            Err(Skip::NotInRecording) => tx_counts.not_in_recording += 1,
            Err(Skip::OutsidePassband) => tx_counts.outside_passband += 1,
            Err(Skip::CutShort) => tx_counts.cut_short += 1,
        }
    }
    positives.sort_by(|a, b| {
        a.1.start_unix_s
            .cmp(&b.1.start_unix_s)
            .then(a.0.freq_hz.total_cmp(&b.0.freq_hz))
            .then(a.0.call.cmp(&b.0.call))
    });
    tx_counts.clipped = positives.len();

    // One traced production pass, as `oracle` configures it.
    let cfg = pipeline_config(args)?;
    let src = manta_input::open_iq_file(rec, manta_input::IqFileOptions::default())?;
    let (ev, _spots) = collect_weak_evidence(src, &cfg)?;

    // Labels, negatives, cuts.
    let ns = |s: i64| i128::from(s) * 1_000_000_000;
    let mut lines: BTreeMap<String, ClipLine> = BTreeMap::new();
    let mut cuts = Vec::new();
    let mut labels = LabelCounts::default();
    for (i, (tx, w)) in positives.iter().enumerate() {
        let clip_id = format!("{id}-p{:04}", i + 1);
        let l = label_clip(
            &tx.call,
            tx.freq_hz,
            timeline.seconds_at(ns(w.start_unix_s)),
            timeline.seconds_at(ns(w.end_unix_s)),
            &ev,
            &tol,
            &rules,
        );
        match l.class {
            LabelClass::Decoded => labels.decoded += 1,
            LabelClass::Misread => labels.misread += 1,
            LabelClass::Missed => labels.missed += 1,
        }
        let day = utc_day(w.start_unix_s);
        cuts.push(ClipCut {
            id: clip_id.clone(),
            offset_hz: tx.freq_hz / factor - center,
            stored_start: w.stored_start,
            stored_end: w.stored_end,
            quiet: false,
        });
        lines.insert(
            clip_id.clone(),
            ClipLine {
                kind_tag: "clip".into(),
                clip_id: clip_id.clone(),
                kind: "positive".into(),
                iq: format!("clips/{day}/{clip_id}.cf32"),
                wav: format!("clips/{day}/{clip_id}.wav"),
                day,
                start_utc: utc_iso(w.start_unix_s),
                end_utc: utc_iso(w.end_unix_s),
                freq_hz: tx.freq_hz,
                label: l.class.label().into(),
                call: Some(tx.call.clone()),
                rbn_wpm: tx.wpm,
                rbn_snr_db: tx.snr_db,
                spotters: Some(tx.spotters),
                reports: Some(tx.reports),
                first_report_utc: Some(utc_iso(tx.first_unix_s)),
                last_report_utc: Some(utc_iso(tx.last_unix_s)),
                edits: l.edits,
                call_len: Some(l.call_len),
                track_found: l.track_found.label().into(),
                decoder: l.decoder,
                lost_at: l.lost_at.map(|s| s.label().to_string()),
                manta_text: l.manta_text,
                track_freq_hz: l.track_freq_hz,
                track_snr_db: l.track_snr_db,
                nearest_activity_hz: None,
                source_start_sample: w.stored_start,
                source_end_sample: w.stored_end,
                clip_samples: 0,
                wav_gain: 0.0,
            },
        );
    }
    let want = positives.len() * rules.negatives_per_positive;
    let cells = quiet_cells(
        &id, &timeline, center_cal, usable, &ev, &read.all, want, &rules,
    );
    for (i, c) in cells.iter().enumerate() {
        let clip_id = format!("{id}-n{:04}", i + 1);
        let day = utc_day(c.start_unix_s);
        cuts.push(ClipCut {
            id: clip_id.clone(),
            offset_hz: c.freq_hz / factor - center,
            stored_start: c.stored_start,
            stored_end: c.stored_end,
            quiet: true,
        });
        lines.insert(
            clip_id.clone(),
            ClipLine {
                kind_tag: "clip".into(),
                clip_id: clip_id.clone(),
                kind: "negative".into(),
                iq: format!("clips/{day}/{clip_id}.cf32"),
                wav: format!("clips/{day}/{clip_id}.wav"),
                day,
                start_utc: utc_iso(c.start_unix_s),
                end_utc: utc_iso(c.end_unix_s),
                freq_hz: c.freq_hz,
                label: "quiet".into(),
                call: None,
                rbn_wpm: None,
                rbn_snr_db: None,
                spotters: None,
                reports: None,
                first_report_utc: None,
                last_report_utc: None,
                edits: None,
                call_len: None,
                track_found: "no".into(),
                decoder: false,
                lost_at: None,
                manta_text: None,
                track_freq_hz: None,
                track_snr_db: None,
                nearest_activity_hz: c.nearest_activity_hz,
                source_start_sample: c.stored_start,
                source_end_sample: c.stored_end,
                clip_samples: 0,
                wav_gain: 0.0,
            },
        );
    }

    // Cut every clip in one pass over the recording and write its files.
    let days: BTreeSet<String> = lines.values().map(|l| l.day.clone()).collect();
    for day in &days {
        written.create_dir_all(&out.join("clips").join(day))?;
    }
    cut_clips(rec, &timeline, &cuts, |clip| {
        let line = lines
            .get_mut(&clip.id)
            .with_context(|| format!("no clip line for {}", clip.id))?;
        let iq_path = out.join(&line.iq);
        let clip_header = RecordingHeader {
            schema: manta_input::recording_format::RECORDING_SCHEMA.into(),
            sample_format: manta_input::recording_format::RECORDING_SAMPLE_FORMAT.into(),
            sample_rate_hz: clip.fs,
            center_freq_hz: (center + cuts_offset(&cuts, &clip.id)).max(0.0),
            start_unix_seconds: clip.start_unix_ns.div_euclid(1_000_000_000) as i64,
            start_nanoseconds: clip.start_unix_ns.rem_euclid(1_000_000_000) as u32,
            rf_passband_hz: if line.kind == "negative" {
                [-rules.clip_half_width_hz, rules.clip_half_width_hz]
            } else {
                rf_half(clip.fs)
            },
            trusted_band_hz: None,
            analytic_guard_hz: 0.0,
            iq_swapped: false,
            input: header.input.clone(),
            band: header.band.clone(),
            chunk: None,
        };
        write_iq(written, &iq_path, &clip_header, &clip.iq)?;
        line.wav_gain = write_wav(written, &out.join(&line.wav), &clip.audio, 2.0 * clip.fs)?;
        line.clip_samples = clip.iq.len();
        Ok(())
    })?;

    // The split over every manifest's days plus this recording's.
    let mut all_days = days.clone();
    for entry in std::fs::read_dir(out.join("manifest"))
        .with_context(|| format!("cannot read {}", out.join("manifest").display()))?
    {
        let p = entry?.path();
        if p == manifest_path || p.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let body =
            std::fs::read_to_string(&p).with_context(|| format!("cannot read {}", p.display()))?;
        for l in body.lines() {
            let v: serde_json::Value = serde_json::from_str(l)
                .with_context(|| format!("cannot parse a line of {}", p.display()))?;
            if v["type"] == "clip" {
                if let Some(d) = v["day"].as_str() {
                    all_days.insert(d.to_string());
                }
            }
        }
    }
    let state = assign_split(&prev, &all_days, &args.test_day).map_err(|e| anyhow::anyhow!(e))?;
    let count = |side: Side| state.days.iter().filter(|d| d.side == Some(side)).count();
    let split = SplitSummary {
        status: state.status,
        days: state.days.len(),
        train: count(Side::Train),
        test: count(Side::Test),
        this_recording: days
            .iter()
            .map(|d| DaySide {
                day: d.clone(),
                side: state.side_of(d),
            })
            .collect(),
    };

    let manifest_header = ManifestHeader {
        kind: "header".into(),
        schema: MANIFEST_SCHEMA.into(),
        recording_id: id.clone(),
        recording: file_name(rec),
        recording_meta_sha256: sidecar_sha256,
        payload_bytes: std::fs::metadata(rec)
            .with_context(|| format!("cannot read {}", rec.display()))?
            .len(),
        start_utc: format!(
            "{}.{:09}Z",
            utc_iso(start_s).trim_end_matches('Z'),
            header.start_nanoseconds
        ),
        duration_s: (timeline.stored_samples + timeline.missing_samples) as f64 / timeline.fs,
        gaps: summary.gap_count,
        missing_s: timeline.missing_samples as f64 / timeline.fs,
        sample_rate_hz: header.sample_rate_hz,
        center_freq_hz: center,
        passband_hz: [passband.0, passband.1],
        usable_hz: [usable.0, usable.1],
        rbn_file: file_name(&args.rbn),
        rbn_sha256: crate::funnel_cmd::sha256_file(&args.rbn)?,
        excluded_spotters: args.exclude_spotter.clone(),
        test_days: args.test_day.clone(),
        config_sha256: args
            .config
            .as_deref()
            .map(crate::funnel_cmd::sha256_file)
            .transpose()?,
        build: crate::build_info::DECODER_VERSION.into(),
        engine: serde_json::to_value(cfg.decode.engine)?
            .as_str()
            .unwrap_or("legacy")
            .into(),
        freq_correction_ppm: args.freq_correction_ppm,
        rules,
    };
    let positives_n = positives.len();
    let summary_line = Summary {
        kind: "summary".into(),
        recording_id: id.clone(),
        reports,
        transmissions: tx_counts,
        labels,
        negatives: cells.len(),
        clips: lines.len(),
        days: days.iter().cloned().collect(),
        manifest: manifest_rel.clone(),
        split,
    };
    let mut w = BufWriter::new(manifest_file);
    writeln!(w, "{}", serde_json::to_string(&manifest_header)?)?;
    // Positives first, then negatives: the map's id order puts `-n` before `-p`.
    for kind in ["positive", "negative"] {
        for l in lines.values().filter(|l| l.kind == kind) {
            writeln!(w, "{}", serde_json::to_string(l)?)?;
        }
    }
    let summary_json = serde_json::to_string(&summary_line)?;
    writeln!(w, "{summary_json}")?;
    w.into_inner()
        .map_err(|e| e.into_error())
        .and_then(|f| f.sync_all())
        .with_context(|| format!("cannot write {}", manifest_path.display()))?;
    let mut split_json = serde_json::to_string(&state)?;
    split_json.push('\n');
    files::replace_atomically(&split_path, split_json.as_bytes())?;

    if args.json {
        return Ok(vec![summary_json]);
    }
    let r = &summary_line.reports;
    let t = &summary_line.transmissions;
    let l = &summary_line.labels;
    let (date, time) = crate::grade_cmd::utc_date_time(start_s);
    let mut text = vec![
        format!(
            "recording: {id}, {date} {time} UTC, {:.1} s, gaps {} ({:.1} s), {:.1} to {:.1} kHz",
            manifest_header.duration_s,
            manifest_header.gaps,
            manifest_header.missing_s,
            passband.0 / 1000.0,
            passband.1 / 1000.0
        ),
        format!(
            "RBN reports: used {} from {} spotters, not CW CQ/DX {}, excluded {}, outside the recording {}, bad call {}, more than 50 Hz off {}",
            r.used, r.spotters, r.not_cw, r.excluded, r.outside_recording, r.bad_call, r.off_frequency
        ),
        format!(
            "transmissions: {}, clipped {}, outside the usable passband {}, not starting here {}, cut short {}, across midnight {}",
            t.total, t.clipped, t.outside_passband, t.not_in_recording, t.cut_short, t.across_midnight
        ),
        format!(
            "labels: decoded {}, misread {}, missed {}",
            l.decoded, l.misread, l.missed
        ),
        format!("negative clips: {}", summary_line.negatives),
    ];
    let s = &summary_line.split;
    let totals = format!("days {}: train {}, test {}", s.days, s.train, s.test);
    text.push(match (s.status, s.this_recording.is_empty()) {
        (SplitStatus::NeedsThreeDays, _) => {
            format!("split: waiting for 3 days (this dataset holds {})", s.days)
        }
        (SplitStatus::Assigned, true) => format!("split: no clips, so no day added ({totals})"),
        (SplitStatus::Assigned, false) => {
            let sides: Vec<String> = s
                .this_recording
                .iter()
                .map(|d| {
                    let side = match d.side {
                        Some(Side::Train) => "train",
                        Some(Side::Test) => "test",
                        None => "unassigned",
                    };
                    format!("{} is {side}", d.day)
                })
                .collect();
            format!("split: {} ({totals})", sides.join(", "))
        }
    });
    let under: Vec<String> = days.iter().map(|d| format!("clips/{d}")).collect();
    text.push(if under.is_empty() {
        format!("wrote 0 clips and {manifest_rel}")
    } else {
        format!(
            "wrote {} clips under {} and {manifest_rel}",
            summary_line.clips,
            under.join(", ")
        )
    });
    debug_assert!(positives_n <= summary_line.clips);
    Ok(text)
}

/// The recording-scale offset of clip `id`.
fn cuts_offset(cuts: &[ClipCut], id: &str) -> f64 {
    cuts.iter()
        .find(|c| c.id == id)
        .map(|c| c.offset_hz)
        .unwrap_or(0.0)
}

/// A clip's RF passband: the decimators' trusted fraction of its rate.
fn rf_half(fs: f64) -> [f64; 2] {
    let h = (manta_dsp::decimate::TRUSTED_HALF_BAND_FRACTION * fs * 10.0).round() / 10.0;
    [-h, h]
}

/// The pipeline `oracle` builds: the config's [decode], [detector] and
/// [spot] tables, the frequency correction, nothing else.
fn pipeline_config(args: &ExportArgs) -> Result<manta_engine::PipelineConfig> {
    let loaded = crate::config::load(args.config.as_deref(), crate::config::Env::Ignore)?;
    crate::note_ignored_tables(&loaded, "dataset export", &["decode", "detector", "spot"]);
    let decode = crate::merge_cli_prior(
        None,
        crate::merge_cli_engine(None, loaded.decode.clone()),
        &loaded.origin,
    )?;
    let spot = crate::resolve::resolve_spot_pinned(
        vec![],
        None,
        None,
        None,
        None,
        crate::resolve::CliPins::default(),
        None,
        &loaded.spot,
    );
    let (mut pipeline, _) = crate::build_pipeline_config(
        args.freq_correction_ppm,
        &spot,
        loaded.detector,
        decode.engine,
    )?;
    pipeline.decode = decode;
    crate::attach_language_prior(&mut pipeline, &spot, None)?;
    // MAN-645: the reader loads wherever the prior attaches, so the
    // dataset exports honor `[decode.refine] learned`.
    let _ = crate::attach_learned_reader(&mut pipeline.decode, &loaded.origin)?;
    Ok(pipeline)
}

/// Writes a clip as a manta IQ recording: the payload, then its metadata.
fn write_iq(
    written: &mut Written,
    path: &Path,
    header: &RecordingHeader,
    iq: &[Complex32],
) -> Result<()> {
    let mut payload = Vec::with_capacity(iq.len() * 8);
    for z in iq {
        payload.extend_from_slice(&z.re.to_le_bytes());
        payload.extend_from_slice(&z.im.to_le_bytes());
    }
    written.write_new(path, &payload)?;
    let mut meta = MetadataRecord::Header(header.clone()).to_line();
    meta.push_str(
        &MetadataRecord::End {
            sample_count: iq.len() as u64,
            reason: EndReason::Eof,
        }
        .to_line(),
    );
    written.write_new(&manta_input::metadata_path(path), meta.as_bytes())
}

/// Writes mono 16-bit audio scaled so its largest sample is half of full
/// scale; returns that scale.
fn write_wav(written: &mut Written, path: &Path, audio: &[f32], rate: f64) -> Result<f64> {
    let peak = audio.iter().fold(0.0f64, |m, &x| m.max(f64::from(x).abs()));
    let gain = if peak > 0.0 { 0.5 / peak } else { 1.0 };
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate.round() as u32,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let f = written.create_new(path)?;
    let mut w = hound::WavWriter::new(BufWriter::new(f), spec)
        .with_context(|| format!("cannot write {}", path.display()))?;
    for &x in audio {
        let v = (f64::from(x) * gain * f64::from(i16::MAX)).round();
        w.write_sample(v.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16)
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    w.finalize()
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(gain)
}

#[cfg(test)]
mod tests;
