//! MAN-734: which NCDXF/IARU beacons a recording heard, and at what power.
//!
//! [`analyze`] reads a manta IQ recording and its `PATH.meta.jsonl`, places
//! the 18 beacons' 10-second slots ([`manta_spot::ncdxf`]) on the
//! recording's clock, and reports for each beacon and each of the five
//! beacon bands whether it was heard, its SNR, and the lowest of the 100,
//! 10, 1 and 0.1 W dashes heard with every higher dash heard.
//!
//! "Heard" comes from a decoded call (the decoder's observation records,
//! never the spot list) or from a schedule match (narrowband energy in the
//! call and dash windows). Dash power is measured with
//! [`manta_dsp::tone::ToneMeter`] against the noise beside the carrier,
//! never with the CW text decoder. The decision record is
//! docs/DECISIONS/2026-12-23-man734-ncdxf-beacon-report.md.

use crate::calibrate::{
    geometric_half_width, ppm_half_width, DEFAULT_SEARCH_PPM, MAX_SEARCH_PPM, MIN_SEARCH_PPM,
};
use anyhow::{bail, Context, Result};
use manta_dsp::tone::{snr_2500_offset_db, Downconverter, ToneMeter, NOISE_OUTER_HZ};
use manta_input::recording_format::MetadataRecord;
use manta_spot::ncdxf::{self, BANDS, DASH_WATTS, ROSTER};
use manta_spot::observation::Finding;
use num_complex::Complex32;
use std::collections::{BTreeMap, VecDeque};
use std::io::BufRead;
use std::path::Path;

/// The report's schema name.
pub const SCHEMA: &str = "manta-beacons.v1";
/// The SNR reference bandwidth, Hz (the pipeline's convention).
pub const SNR_REF_HZ: u32 = 2500;
/// Largest |clock offset| that still matches the schedule, seconds.
pub const CLOCK_TOLERANCE_S: f64 = 2.0;
/// A dash is heard at this reading over the neighbouring noise, dB.
pub const STEP_THRESHOLD_DB: f64 = 15.0;
/// The 100 W dash and the call window need this for a schedule match, dB.
pub const SCHEDULE_THRESHOLD_DB: f64 = 15.0;
/// A heard step is at least this far below the step above it, dB.
pub const STEP_DB_MIN: f64 = 5.0;
/// A heard step is at most this far below the step above it, dB.
pub const STEP_DB_MAX: f64 = 15.0;
/// Search half-width around the 100 W dash for the lower dashes, Hz.
pub const LOCKED_SEARCH_HZ: f64 = 2.0;
/// The call window's peak is within this of the dash frequency, Hz.
pub const CALL_FREQ_MATCH_HZ: f64 = 2.0;
/// Trimmed from each end of a dash before it is read, seconds.
pub const DASH_TRIM_S: f64 = 0.1;
/// The window slid to locate the 100 W dash, seconds.
pub const LOCATE_WINDOW_S: f64 = 1.0;
/// The locate step, seconds.
pub const LOCATE_STEP_S: f64 = 0.02;
/// How far either side of its expected start the 100 W dash is looked for.
pub const LOCATE_SEARCH_S: f64 = 2.0;
/// A located dash this close to either end of the search is "not located".
pub const LOCATE_EDGE_S: f64 = 0.05;
/// One dash pitch before the located 100 W dash, the call's last letters
/// read at least this at the locked frequency, dB. Below it, and more than
/// [`LEAD_DROP_DB`] under the located dash, the located dash may be the
/// 10 W dash after a lost 100 W dash, so nothing is read.
/// In AC13's 100 noise-only 0.8 s windows a +/-2 Hz search stays below it.
pub const LEAD_THRESHOLD_DB: f64 = 12.0;
/// A lead under [`LEAD_THRESHOLD_DB`] still passes within this of the
/// located dash, dB: a weak beacon's call end reads about 6 dB under its
/// 100 W dash, while a lost 100 W dash leaves noise far under the 10 W dash.
pub const LEAD_DROP_DB: f64 = 15.0;
/// A call window shorter than this is absent, seconds.
pub const MIN_CALL_WINDOW_S: f64 = 0.5;
/// A decoded call counts for its slot within this of the clock, seconds.
pub const CALL_SLOT_TOLERANCE_S: f64 = 2.0;
/// Track spawning is confined to each covered beacon frequency +/- (search
/// half-width + this), Hz: one channel's half-width.
pub const DECODE_MARGIN_HZ: f64 = 93.75;
/// Characters a decoder may fuse onto a call from the dashes after it.
const DASH_GLYPHS: [char; 3] = ['T', 'M', 'O'];
const READ_CHUNK: usize = 8192;

/// Options for [`analyze`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BeaconOptions {
    /// How far from each beacon frequency to look, parts per million.
    pub search_ppm: f64,
}

impl Default for BeaconOptions {
    fn default() -> Self {
        Self {
            search_ppm: DEFAULT_SEARCH_PPM,
        }
    }
}

/// Whether the recording's clock agrees with the beacon schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ClockState {
    /// Decoded beacon calls sit within [`CLOCK_TOLERANCE_S`] of their slots.
    Matches,
    /// Decoded beacon calls sit further off: nothing is measured.
    Mismatch,
    /// No beacon call was decoded; slots are placed by the start time.
    Unverified,
}

/// A cell's or a slot's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CellState {
    Heard,
    NotHeard,
    NotCovered,
    NotChecked,
}

/// Why a beacon counts as heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Evidence {
    /// Its call was decoded in its slot.
    Call,
    /// Its call and dashes were measured in its slot.
    Schedule,
}

/// How the power steps read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Steps {
    /// Every step down to the lowest heard was heard, each 5 to 15 dB below
    /// the one above, and no lower step was heard.
    Clear,
    /// A higher step was missed while a lower one was heard, or a step was
    /// the wrong size.
    Unclear,
    /// The clock does not match the schedule, so nothing was measured.
    Withheld,
}

/// The clock check.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Clock {
    pub state: ClockState,
    /// Median offset of decoded beacon calls from their slots, seconds; 0
    /// when unverified.
    pub offset_seconds: f64,
    /// Decoded beacon calls, each (call, band, slot) once.
    pub decoded_calls: u32,
}

/// Whether the recording covers one beacon band.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BandCoverage {
    pub band: String,
    pub freq_hz: f64,
    pub covered: bool,
}

/// One beacon's 10-second slot on one band.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Slot {
    /// The slot's scheduled start, Unix seconds.
    pub start_unix_seconds: i64,
    pub state: CellState,
    pub evidence: Option<Evidence>,
    /// The decoded call's offset from the slot, seconds.
    pub call_clock_offset_seconds: Option<f64>,
    /// The measured carrier frequency, Hz.
    pub freq_hz: Option<f64>,
    /// Each dash's peak over the neighbouring noise, dB.
    pub dash_over_noise_db: [Option<f64>; 4],
    pub dash_heard: [bool; 4],
    pub snr_db: Option<f64>,
    pub lowest_step_watts: Option<f64>,
    pub steps: Option<Steps>,
}

/// One beacon on one band.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cell {
    pub call: String,
    pub band: String,
    pub freq_hz: f64,
    pub state: CellState,
    pub evidence: Option<Evidence>,
    /// The 100 W dash's SNR, dB in [`SNR_REF_HZ`].
    pub snr_db: Option<f64>,
    pub snr_ref_hz: u32,
    pub lowest_step_watts: Option<f64>,
    pub steps: Option<Steps>,
    pub slots_covered: u32,
    pub slots_heard: u32,
    pub slots: Vec<Slot>,
}

/// What [`analyze`] found.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BeaconReport {
    pub schema: String,
    pub path: String,
    pub start_unix_seconds: i64,
    pub start_nanoseconds: u32,
    pub duration_seconds: f64,
    pub sample_rate_hz: f64,
    pub center_freq_hz: f64,
    pub covered_hz: [f64; 2],
    pub search_ppm: f64,
    pub clock: Clock,
    pub warnings: Vec<String>,
    pub bands: Vec<BandCoverage>,
    /// Roster order, then band order: always 18 x 5 entries.
    pub cells: Vec<Cell>,
}

impl BeaconReport {
    /// Whether any beacon band is covered.
    pub fn any_band_covered(&self) -> bool {
        self.bands.iter().any(|b| b.covered)
    }
}

/// P12: the steps the four dash readings show, and the lowest clear step's
/// power. A missing reading counts as not heard.
pub fn classify_steps(readings: [Option<f64>; 4]) -> (Steps, Option<f64>) {
    let heard: Vec<bool> = readings
        .iter()
        .map(|r| r.is_some_and(|x| x >= STEP_THRESHOLD_DB))
        .collect();
    let mut m = 0;
    while m < 4 && heard[m] {
        if m >= 1 {
            let (Some(above), Some(this)) = (readings[m - 1], readings[m]) else {
                break;
            };
            let step = above - this;
            if !(STEP_DB_MIN..=STEP_DB_MAX).contains(&step) {
                break;
            }
        }
        m += 1;
    }
    if m >= 1 && !heard[m..].iter().any(|h| *h) {
        (Steps::Clear, Some(DASH_WATTS[m - 1]))
    } else {
        (Steps::Unclear, None)
    }
}

/// The roster index of the beacon `word` names: the call itself, or the
/// call followed only by dash glyphs (`T`, `M`, `O`) the decoder fused on.
pub fn match_call(word: &str) -> Option<usize> {
    let mut end = word.len();
    loop {
        if let Some(i) = ncdxf::roster_index(&word[..end]) {
            return Some(i);
        }
        let last = word[..end].chars().next_back()?;
        if !DASH_GLYPHS.contains(&last) {
            return None;
        }
        end -= last.len_utf8();
        if end == 0 {
            return None;
        }
    }
}

/// `x` wrapped into a half cycle either side of zero: (-90, 90] seconds.
pub fn wrap_half_cycle(x: f64) -> f64 {
    let cycle = f64::from(ncdxf::CYCLE_S);
    let y = x.rem_euclid(cycle);
    if y > cycle / 2.0 {
        y - cycle
    } else {
        y
    }
}

/// P6: whether a recording centred at `center_hz` and delivering `passband`
/// (offsets from the centre, Hz) covers beacon band `band` with the search
/// and its noise bins inside the trimmed passband and off the DC guard.
pub fn band_covered(center_hz: f64, passband: (f64, f64), search_ppm: f64, band: usize) -> bool {
    let f = BANDS[band].freq_hz;
    geometric_half_width(center_hz, passband, f) >= ppm_half_width(search_ppm, f) + NOISE_OUTER_HZ
}

fn round_to(x: f64, step: f64) -> f64 {
    (x / step).round() * step
}

fn round_db(x: f64) -> f64 {
    round_to(x, 0.1)
}

/// One gap-free stretch of the recording: stored frames
/// `[stored_start, stored_end)`, the first at time index `time_start`.
#[derive(Debug, Clone, Copy)]
struct Stretch {
    stored_start: u64,
    stored_end: u64,
    time_start: u64,
}

impl Stretch {
    fn start_s(&self, fs: f64) -> f64 {
        self.time_start as f64 / fs
    }
    fn end_s(&self, fs: f64) -> f64 {
        (self.time_start + (self.stored_end - self.stored_start)) as f64 / fs
    }
}

/// The recording's gap records: (before stored sample, missing samples,
/// spliced), in order.
fn read_gaps(path: &Path) -> Result<Vec<(u64, u64, bool)>> {
    let meta = manta_input::metadata_path(path);
    let file = std::fs::File::open(&meta).with_context(|| format!("opening {}", meta.display()))?;
    let mut gaps = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        let line = line.with_context(|| format!("reading {}", meta.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        let record: MetadataRecord =
            serde_json::from_str(&line).with_context(|| format!("parsing {}", meta.display()))?;
        if let MetadataRecord::Gap {
            before_sample,
            missing_samples,
            spliced,
        } = record
        {
            gaps.push((before_sample, missing_samples, spliced));
        }
    }
    gaps.sort_unstable();
    Ok(gaps)
}

fn stretches(sample_count: u64, gaps: &[(u64, u64, bool)]) -> Vec<Stretch> {
    let mut out = Vec::new();
    let mut stored_start = 0u64;
    let mut missing = 0u64;
    for &(before, lost, _) in gaps {
        let before = before.min(sample_count);
        if before > stored_start {
            out.push(Stretch {
                stored_start,
                stored_end: before,
                time_start: stored_start + missing,
            });
        }
        stored_start = stored_start.max(before);
        missing += lost;
    }
    if sample_count > stored_start {
        out.push(Stretch {
            stored_start,
            stored_end: sample_count,
            time_start: stored_start + missing,
        });
    }
    out
}

/// The recording's time index of the decode pass's sample index `d`. The
/// decode pass's clock counts a break's missing samples but, with an
/// unscheduled coverage policy, not a splice's (`decode_source_observed`),
/// so each splice before `d` is added back.
fn decoder_to_time(d: u64, gaps: &[(u64, u64, bool)]) -> u64 {
    let mut t = d;
    let mut counted = 0u64;
    for &(before, missing, spliced) in gaps {
        if d < before + counted {
            break;
        }
        if spliced {
            t += missing;
        } else {
            counted += missing;
        }
    }
    t
}

/// Reads stored frames, stepping over a zero-length read a gap record at the
/// current position can cause. `Ok(0)` is the end of the payload.
fn read_stored(src: &mut dyn manta_input::IqSource, buf: &mut [Complex32]) -> Result<usize> {
    for _ in 0..4 {
        let n = src.read(buf)?;
        if n > 0 {
            return Ok(n);
        }
        let gap = src.take_discontinuity().is_some()
            | src.take_missing_samples().is_some()
            | src.take_unknown_gap();
        if !gap {
            break;
        }
    }
    Ok(0)
}

/// A slot to measure: beacon `beacon` on band `band`, scheduled at
/// `start_unix`, inside stretch `stretch`.
#[derive(Debug, Clone, Copy)]
struct SlotKey {
    beacon: usize,
    band: usize,
    start_unix: i64,
    stretch: usize,
}

/// What the decode pass found for one slot.
#[derive(Debug, Clone, Copy)]
struct CallHit {
    offset_s: f64,
}

/// What the measurement pass read for one slot.
#[derive(Debug, Clone, Copy, Default)]
struct Measured {
    located: bool,
    freq_offset_hz: Option<f64>,
    dashes: [Option<f64>; 4],
    dash_heard: [bool; 4],
    call_ok: bool,
}

/// Reads `path` and reports which NCDXF beacons it heard, and at what power.
pub fn analyze(path: &Path, opts: &BeaconOptions) -> Result<BeaconReport> {
    if !(MIN_SEARCH_PPM..=MAX_SEARCH_PPM).contains(&opts.search_ppm) {
        bail!(
            "search_ppm must be between {MIN_SEARCH_PPM} and {MAX_SEARCH_PPM}, got {}",
            opts.search_ppm
        );
    }
    let shown = path.display();
    if !manta_input::is_native_recording(path) {
        bail!(
            "{shown} is not a manta IQ recording (no {shown}.meta.jsonl next to it). manta beacons \
             needs the recording's start time and centre frequency; make one with manta run \
             --record-iq PATH"
        );
    }
    let summary = manta_input::read_recording_summary(path)?;
    let header = &summary.header;
    let center = header.center_freq_hz;
    if !(center.is_finite() && center > 0.0) {
        bail!(
            "{shown} has no centre frequency (center_freq_hz is 0 in its metadata); manta beacons \
             needs it to find the beacon frequencies"
        );
    }
    let fs = header.sample_rate_hz;
    let gaps = read_gaps(path)?;
    let runs = stretches(summary.sample_count, &gaps);
    let total_time = summary.sample_count + gaps.iter().map(|g| g.1).sum::<u64>();
    let start_wall = header.start_unix_seconds as f64 + f64::from(header.start_nanoseconds) / 1e9;
    let pb = header.trusted_band_hz.unwrap_or(header.rf_passband_hz);
    let passband = (pb[0], pb[1]);

    let covered: Vec<bool> = (0..BANDS.len())
        .map(|k| band_covered(center, passband, opts.search_ppm, k))
        .collect();
    let half_widths: Vec<f64> = BANDS
        .iter()
        .map(|b| ppm_half_width(opts.search_ppm, b.freq_hz))
        .collect();

    let cycle = i64::from(ncdxf::CYCLE_S);

    // The decode pass (P7) and the clock vote (P8).
    let mut hits: BTreeMap<(usize, usize, i64), CallHit> = BTreeMap::new();
    if covered.iter().any(|c| *c) {
        let ranges: Vec<(f64, f64)> = BANDS
            .iter()
            .enumerate()
            .filter(|(k, _)| covered[*k])
            .map(|(k, b)| {
                let w = half_widths[k] + DECODE_MARGIN_HZ;
                (b.freq_hz - w, b.freq_hz + w)
            })
            .collect();
        let cw_policy = crate::cw_segments::Policy::new(
            Some(crate::cw_segments::Ranges::new(ranges).map_err(anyhow::Error::msg)?),
            Vec::new(),
            Vec::new(),
        )
        .map_err(anyhow::Error::msg)?;
        let cfg = crate::PipelineConfig {
            cw_policy,
            ..crate::PipelineConfig::default()
        };
        let mut src = manta_input::open_iq_file(path, manta_input::IqFileOptions::default())?;
        let records = match crate::decode_source_observed(
            src.as_mut(),
            &cfg,
            manta_spot::ObservationPolicy::records(),
        ) {
            Ok((_, run)) => run.records,
            Err(e) if e.downcast_ref::<crate::NoSignal>().is_some() => Vec::new(),
            Err(e) => return Err(e),
        };
        for rec in &records {
            let draft = &rec.draft;
            let Some(beacon) = match_call(draft.call()) else {
                continue;
            };
            let Some(span) = draft.span else {
                continue;
            };
            let freq = match &draft.finding {
                Finding::Decided(d) => d.freq_hz,
                Finding::NotCandidate { freq_hz, .. } => *freq_hz,
            };
            let Some(band) = (0..BANDS.len())
                .find(|k| covered[*k] && (freq - BANDS[*k].freq_hz).abs() <= half_widths[*k])
            else {
                continue;
            };
            let Some(first) = ncdxf::first_char_dots(ROSTER[beacon]) else {
                continue;
            };
            let call_start = start_wall + decoder_to_time(span.start_ts, &gaps) as f64 / fs
                - f64::from(first) * ncdxf::DOT_S
                - f64::from(ncdxf::slot_start_s(beacon, band));
            let offset = wrap_half_cycle(call_start);
            let mark = ((call_start - offset) / cycle as f64).round() as i64 * cycle;
            let start_unix = mark + i64::from(ncdxf::slot_start_s(beacon, band));
            hits.entry((beacon, band, start_unix))
                .or_insert(CallHit { offset_s: offset });
        }
    }
    let mut offsets: Vec<f64> = hits.values().map(|h| h.offset_s).collect();
    offsets.sort_by(f64::total_cmp);
    let clock = if offsets.is_empty() {
        Clock {
            state: ClockState::Unverified,
            offset_seconds: 0.0,
            decoded_calls: 0,
        }
    } else {
        let n = offsets.len();
        let median = if n % 2 == 1 {
            offsets[n / 2]
        } else {
            (offsets[n / 2 - 1] + offsets[n / 2]) / 2.0
        };
        Clock {
            state: if median.abs() <= CLOCK_TOLERANCE_S {
                ClockState::Matches
            } else {
                ClockState::Mismatch
            },
            offset_seconds: median,
            decoded_calls: n as u32,
        }
    };
    let mut warnings = Vec::new();
    if clock.state == ClockState::Mismatch {
        let off = clock.offset_seconds;
        warnings.push(format!(
            "the recording's clock does not match the NCDXF beacon schedule: decoded beacon \
             calls are {:.2} s {}. No power steps are reported. Check the clock of the host \
             that made the recording.",
            off.abs(),
            if off > 0.0 { "late" } else { "early" }
        ));
    }
    let shift = if clock.state == ClockState::Matches {
        clock.offset_seconds
    } else {
        0.0
    };

    let placed = clock.offset_seconds;
    // Slot coverage: every scheduled slot that lies whole inside a stretch,
    // placed by the clock offset the decoded calls measured (0 when none
    // decoded), so a slot is covered where its beacon actually is. Marks run
    // one cycle early and up to `end_wall - placed`, so a slot the offset
    // moves into the recording from either side is enumerated.
    let mut slots: Vec<SlotKey> = Vec::new();
    let first_mark = (start_wall.floor() as i64).div_euclid(cycle) * cycle - cycle;
    let end_wall = start_wall + total_time as f64 / fs;
    for (k, _) in BANDS.iter().enumerate().filter(|(k, _)| covered[*k]) {
        let mut mark = first_mark;
        while (mark as f64) < end_wall - placed {
            for beacon in 0..ROSTER.len() {
                let start_unix = mark + i64::from(ncdxf::slot_start_s(beacon, k));
                let t0 = start_unix as f64 - start_wall + placed;
                let t1 = t0 + f64::from(ncdxf::SLOT_S);
                if let Some(stretch) = runs
                    .iter()
                    .position(|r| t0 >= r.start_s(fs) && t1 <= r.end_s(fs))
                {
                    slots.push(SlotKey {
                        beacon,
                        band: k,
                        start_unix,
                        stretch,
                    });
                }
            }
            mark += cycle;
        }
    }
    slots.sort_by_key(|s| (s.start_unix, s.band));

    // The measurement pass (P9), unless the clock does not match.
    let measured = if clock.state == ClockState::Mismatch || slots.is_empty() {
        vec![Measured::default(); slots.len()]
    } else {
        measure(
            path,
            fs,
            center,
            start_wall,
            shift,
            &runs,
            &slots,
            &half_widths,
        )?
    };

    // Slots and cells.
    let offset_db = snr_2500_offset_db(1.0 - 2.0 * DASH_TRIM_S);
    let mut per_cell: BTreeMap<(usize, usize), Vec<Slot>> = BTreeMap::new();
    for (key, m) in slots.iter().zip(&measured) {
        let hit = hits
            .get(&(key.beacon, key.band, key.start_unix))
            .filter(|h| (h.offset_s - clock.offset_seconds).abs() <= CALL_SLOT_TOLERANCE_S);
        let slot = if clock.state == ClockState::Mismatch {
            Slot {
                start_unix_seconds: key.start_unix,
                state: if hit.is_some() {
                    CellState::Heard
                } else {
                    CellState::NotChecked
                },
                evidence: hit.map(|_| Evidence::Call),
                call_clock_offset_seconds: hit.map(|h| round_to(h.offset_s, 0.01)),
                freq_hz: None,
                dash_over_noise_db: [None; 4],
                dash_heard: [false; 4],
                snr_db: None,
                lowest_step_watts: None,
                steps: hit.map(|_| Steps::Withheld),
            }
        } else {
            let d0_ok = m.dashes[0].is_some_and(|x| x >= SCHEDULE_THRESHOLD_DB);
            let d1_ok = match (m.dashes[0], m.dashes[1]) {
                (Some(a), Some(b)) if m.dash_heard[1] => {
                    (STEP_DB_MIN..=STEP_DB_MAX).contains(&(a - b))
                }
                _ => true,
            };
            let schedule = m.located && d0_ok && m.call_ok && d1_ok;
            let evidence = if hit.is_some() {
                Some(Evidence::Call)
            } else if schedule {
                Some(Evidence::Schedule)
            } else {
                None
            };
            let heard = evidence.is_some();
            let (steps, lowest) = if heard {
                let (s, w) = classify_steps(m.dashes);
                (Some(s), w)
            } else {
                (None, None)
            };
            let snr = if heard && m.dash_heard[0] {
                m.dashes[0].map(|x| round_db(x - offset_db))
            } else {
                None
            };
            Slot {
                start_unix_seconds: key.start_unix,
                state: if heard {
                    CellState::Heard
                } else {
                    CellState::NotHeard
                },
                evidence,
                call_clock_offset_seconds: hit.map(|h| round_to(h.offset_s, 0.01)),
                freq_hz: if heard {
                    m.freq_offset_hz
                        .map(|o| round_to(BANDS[key.band].freq_hz + o, 0.1))
                } else {
                    None
                },
                dash_over_noise_db: m.dashes.map(|r| r.map(round_db)),
                dash_heard: m.dash_heard,
                snr_db: snr,
                lowest_step_watts: lowest,
                steps,
            }
        };
        per_cell
            .entry((key.beacon, key.band))
            .or_default()
            .push(slot);
    }
    let mut cells = Vec::with_capacity(ROSTER.len() * BANDS.len());
    for (beacon, call) in ROSTER.iter().enumerate() {
        for (k, band) in BANDS.iter().enumerate() {
            let slots = per_cell.remove(&(beacon, k)).unwrap_or_default();
            cells.push(cell_of(call, band, &clock, slots));
        }
    }

    Ok(BeaconReport {
        schema: SCHEMA.to_string(),
        path: path.display().to_string(),
        start_unix_seconds: header.start_unix_seconds,
        start_nanoseconds: header.start_nanoseconds,
        duration_seconds: round_to(total_time as f64 / fs, 0.01),
        sample_rate_hz: fs,
        center_freq_hz: center,
        covered_hz: [center + pb[0], center + pb[1]],
        search_ppm: opts.search_ppm,
        clock: Clock {
            offset_seconds: round_to(clock.offset_seconds, 0.01),
            ..clock
        },
        warnings,
        bands: BANDS
            .iter()
            .enumerate()
            .map(|(k, b)| BandCoverage {
                band: b.band.to_string(),
                freq_hz: b.freq_hz,
                covered: covered[k],
            })
            .collect(),
        cells,
    })
}

/// P4: a cell from its slots. Heard when any slot was; it then carries the
/// heard slot with the highest SNR.
fn cell_of(call: &str, band: &ncdxf::BeaconBand, clock: &Clock, slots: Vec<Slot>) -> Cell {
    let slots_covered = slots.len() as u32;
    let slots_heard = slots.iter().filter(|s| s.state == CellState::Heard).count() as u32;
    let mut best: Option<&Slot> = None;
    for s in slots.iter().filter(|s| s.state == CellState::Heard) {
        let better = match best {
            None => true,
            Some(b) => {
                s.snr_db.unwrap_or(f64::NEG_INFINITY) > b.snr_db.unwrap_or(f64::NEG_INFINITY)
            }
        };
        if better {
            best = Some(s);
        }
    }
    let state = if slots.is_empty() {
        CellState::NotCovered
    } else if best.is_some() {
        CellState::Heard
    } else if clock.state == ClockState::Mismatch {
        CellState::NotChecked
    } else {
        CellState::NotHeard
    };
    Cell {
        call: call.to_string(),
        band: band.band.to_string(),
        freq_hz: band.freq_hz,
        state,
        evidence: best.and_then(|b| b.evidence),
        snr_db: best.and_then(|b| b.snr_db),
        snr_ref_hz: SNR_REF_HZ,
        lowest_step_watts: best.and_then(|b| b.lowest_step_watts),
        steps: best.and_then(|b| b.steps),
        slots_covered,
        slots_heard,
        slots,
    }
}

/// One covered band's downconverted stream, buffered while its slots are
/// measured.
struct BandStream {
    dc: Downconverter,
    buf: Vec<Complex32>,
    /// Output index (since the last reset) of `buf[0]`.
    buf_m0: u64,
    /// Time index of the stretch the stream is in.
    t0: u64,
    /// Seconds of the stretch's usable span.
    lo_s: f64,
    hi_s: f64,
    /// Slots of this band (indices into `slots`) not yet measured.
    pending: VecDeque<usize>,
}

impl BandStream {
    fn out_fs(&self) -> f64 {
        self.dc.fs_out()
    }

    fn index_of(&self, t: f64, fs: f64) -> f64 {
        (t - self.t0 as f64 / fs + self.dc.group_delay_s()) * self.out_fs()
    }

    fn buffered_end_s(&self, fs: f64) -> f64 {
        self.t0 as f64 / fs + (self.buf_m0 + self.buf.len() as u64) as f64 / self.out_fs()
            - self.dc.group_delay_s()
    }

    /// The samples of `[a, b]` seconds, when buffered and inside the stretch.
    fn window(&self, a: f64, b: f64, fs: f64) -> Option<&[Complex32]> {
        if a < self.lo_s || b > self.hi_s || b <= a {
            return None;
        }
        let ia = self.index_of(a, fs).round();
        let ib = self.index_of(b, fs).round();
        if ia < self.buf_m0 as f64 || ib > (self.buf_m0 + self.buf.len() as u64) as f64 {
            return None;
        }
        let ia = (ia as u64 - self.buf_m0) as usize;
        let ib = (ib as u64 - self.buf_m0) as usize;
        (ib > ia).then(|| &self.buf[ia..ib])
    }

    /// Drops buffered samples before `t` seconds.
    fn trim_before(&mut self, t: f64, fs: f64) {
        let keep_from = self.index_of(t, fs).floor().max(0.0) as u64;
        if keep_from > self.buf_m0 {
            let n = ((keep_from - self.buf_m0) as usize).min(self.buf.len());
            self.buf.drain(..n);
            self.buf_m0 += n as u64;
        }
    }
}

/// Seconds (file time) from a slot's start to its 100 W dash's expected start.
fn slot_times(key: &SlotKey, start_wall: f64, shift: f64) -> Option<(f64, f64)> {
    let t_slot = key.start_unix as f64 - start_wall + shift;
    let t1 = t_slot + ncdxf::first_dash_offset_s(ROSTER[key.beacon])?;
    Some((t_slot, t1))
}

/// The last second a slot's readings need.
fn slot_need_end(t1: f64) -> f64 {
    t1 + LOCATE_SEARCH_S + 3.0 * ncdxf::dash_pitch_s() + LOCATE_WINDOW_S
}

#[allow(clippy::too_many_arguments)]
fn measure(
    path: &Path,
    fs: f64,
    center: f64,
    start_wall: f64,
    shift: f64,
    runs: &[Stretch],
    slots: &[SlotKey],
    half_widths: &[f64],
) -> Result<Vec<Measured>> {
    let mut out = vec![Measured::default(); slots.len()];
    let mut meter = ToneMeter::new();
    let mut src = manta_input::open_iq_file(path, manta_input::IqFileOptions::default())?;
    let mut chunk = vec![Complex32::new(0.0, 0.0); READ_CHUNK];
    let mut stored = 0u64;
    let mut streams: BTreeMap<usize, BandStream> = BTreeMap::new();
    for (k, hw) in half_widths.iter().enumerate() {
        if slots.iter().any(|s| s.band == k) {
            let dc = Downconverter::new(fs, BANDS[k].freq_hz - center, hw + NOISE_OUTER_HZ)
                .map_err(anyhow::Error::msg)?;
            streams.insert(
                k,
                BandStream {
                    dc,
                    buf: Vec::new(),
                    buf_m0: 0,
                    t0: 0,
                    lo_s: 0.0,
                    hi_s: 0.0,
                    pending: VecDeque::new(),
                },
            );
        }
    }
    let mut mixed = Vec::new();
    for (ri, run) in runs.iter().enumerate() {
        if !slots.iter().any(|s| s.stretch == ri) {
            // No slot to measure here: read through to the next stretch.
            while stored < run.stored_end {
                let want = ((run.stored_end - stored) as usize).min(READ_CHUNK);
                let n = read_stored(src.as_mut(), &mut chunk[..want])?;
                if n == 0 {
                    return Ok(out);
                }
                stored += n as u64;
            }
            continue;
        }
        for (k, st) in streams.iter_mut() {
            st.dc.reset();
            st.buf.clear();
            st.buf_m0 = 0;
            st.t0 = run.time_start;
            let warm = 2.0 * st.dc.group_delay_s() + 1.0 / st.out_fs();
            st.lo_s = run.start_s(fs) + warm;
            st.hi_s = run.end_s(fs) - st.dc.group_delay_s();
            st.pending = slots
                .iter()
                .enumerate()
                .filter(|(_, s)| s.stretch == ri && s.band == *k)
                .map(|(i, _)| i)
                .collect();
        }
        while stored < run.stored_end {
            let want = ((run.stored_end - stored) as usize).min(READ_CHUNK);
            let n = read_stored(src.as_mut(), &mut chunk[..want])?;
            if n == 0 {
                break;
            }
            stored += n as u64;
            for (k, st) in streams.iter_mut() {
                mixed.clear();
                st.dc.push(&chunk[..n], &mut mixed);
                st.buf.extend_from_slice(&mixed);
                let end = st.buffered_end_s(fs);
                while let Some(&i) = st.pending.front() {
                    let Some((_, t1)) = slot_times(&slots[i], start_wall, shift) else {
                        st.pending.pop_front();
                        continue;
                    };
                    if slot_need_end(t1).min(st.hi_s) > end {
                        break;
                    }
                    st.pending.pop_front();
                    out[i] = measure_slot(
                        st,
                        &mut meter,
                        &slots[i],
                        fs,
                        start_wall,
                        shift,
                        half_widths[*k],
                    );
                }
                // P15: keep only what the next slot still needs.
                match st.pending.front() {
                    Some(&next) => {
                        if let Some((t_next, _)) = slot_times(&slots[next], start_wall, shift) {
                            st.trim_before(t_next - 1.0, fs);
                        }
                    }
                    None => {
                        st.buf_m0 += st.buf.len() as u64;
                        st.buf.clear();
                    }
                }
            }
        }
        // The stretch ended: measure what is left with what was read.
        for (k, st) in streams.iter_mut() {
            while let Some(i) = st.pending.pop_front() {
                out[i] = measure_slot(
                    st,
                    &mut meter,
                    &slots[i],
                    fs,
                    start_wall,
                    shift,
                    half_widths[*k],
                );
            }
        }
    }
    Ok(out)
}

fn measure_slot(
    st: &BandStream,
    meter: &mut ToneMeter,
    key: &SlotKey,
    fs: f64,
    start_wall: f64,
    shift: f64,
    hw: f64,
) -> Measured {
    let mut m = Measured::default();
    let Some((t_slot, t1)) = slot_times(key, start_wall, shift) else {
        return m;
    };
    let out_fs = st.out_fs();
    // Locate the 100 W dash.
    let steps = (2.0 * LOCATE_SEARCH_S / LOCATE_STEP_S).round() as i64;
    let mut best: Option<(f64, f64, f64)> = None; // (db, tau, offset)
    for s in 0..=steps {
        let tau = t1 - LOCATE_SEARCH_S + s as f64 * LOCATE_STEP_S;
        let Some(x) = st.window(tau, tau + LOCATE_WINDOW_S, fs) else {
            continue;
        };
        if let Some(r) = meter.reading(x, out_fs, 0.0, hw) {
            if best.is_none_or(|b| r.peak_over_noise_db > b.0) {
                best = Some((r.peak_over_noise_db, tau, r.offset_hz));
            }
        }
    }
    let Some((r0, tau, f_hat)) = best else {
        return m;
    };
    m.located =
        tau > t1 - LOCATE_SEARCH_S + LOCATE_EDGE_S && tau < t1 + LOCATE_SEARCH_S - LOCATE_EDGE_S;
    m.freq_offset_hz = Some(f_hat);
    let pitch = ncdxf::dash_pitch_s();
    // The search spans more than a dash pitch, so with the 100 W dash lost
    // the loudest window can be the 10 W dash. A real 100 W dash has the
    // call's end one pitch before it; the 10 W dash would have the silent
    // 100 W dash there. Silence there means the dashes cannot be told apart:
    // nothing is read, so no step is reported. A 100 W dash that faded below
    // the 10 W dash but stayed above the noise is not caught by this, and a
    // lost one may pass when the 10 W dash reads under 27 dB (12 + 15).
    let lead = st
        .window(
            tau - pitch + DASH_TRIM_S,
            tau - pitch + ncdxf::DASH_S - DASH_TRIM_S,
            fs,
        )
        .and_then(|x| meter.reading(x, out_fs, f_hat, LOCKED_SEARCH_HZ));
    if lead.is_none_or(|r| {
        r.peak_over_noise_db < LEAD_THRESHOLD_DB && r0 - r.peak_over_noise_db > LEAD_DROP_DB
    }) {
        m.located = false;
        return m;
    }
    for j in 0..4 {
        let a = tau + j as f64 * pitch + DASH_TRIM_S;
        let b = tau + j as f64 * pitch + ncdxf::DASH_S - DASH_TRIM_S;
        let reading = st.window(a, b, fs).and_then(|x| {
            if j == 0 {
                meter.reading(x, out_fs, 0.0, hw)
            } else {
                meter.reading(x, out_fs, f_hat, LOCKED_SEARCH_HZ)
            }
        });
        m.dashes[j] = reading.map(|r| r.peak_over_noise_db);
        m.dash_heard[j] = m.dashes[j].is_some_and(|x| x >= STEP_THRESHOLD_DB);
    }
    // The call window.
    let call_end = tau - f64::from(ncdxf::WORD_SPACE_DOTS) * ncdxf::DOT_S;
    // A slot at a stretch's start begins inside the filter's warm-up.
    let call_start = t_slot.max(st.lo_s);
    if call_end - call_start >= MIN_CALL_WINDOW_S {
        if let Some(r) = st
            .window(call_start, call_end, fs)
            .and_then(|x| meter.reading(x, out_fs, 0.0, hw))
        {
            m.call_ok = r.peak_over_noise_db >= SCHEDULE_THRESHOLD_DB
                && (r.offset_hz - f_hat).abs() <= CALL_FREQ_MATCH_HZ;
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_steps_never_skips_a_missed_step() {
        let s = |a: [Option<f64>; 4]| classify_steps(a);
        assert_eq!(
            s([Some(39.0), Some(29.0), Some(19.0), Some(12.0)]),
            (Steps::Clear, Some(1.0))
        );
        assert_eq!(
            s([Some(39.0), Some(29.0), Some(19.0), Some(26.0)]),
            (Steps::Unclear, None)
        );
        assert_eq!(
            s([Some(39.0), Some(10.0), Some(19.0), Some(9.0)]),
            (Steps::Unclear, None)
        );
        assert_eq!(
            s([Some(39.0), Some(36.0), Some(26.0), Some(16.0)]),
            (Steps::Unclear, None)
        );
        assert_eq!(s([Some(12.0), None, None, None]), (Steps::Unclear, None));
        assert_eq!(
            s([Some(39.0), None, Some(19.0), Some(9.0)]),
            (Steps::Unclear, None)
        );
        // The plan's table listed this one as 0.1 W, but its 0.1 W step is
        // only 3 dB below the 1 W step: P12 and AC5 make that unclear.
        assert_eq!(
            s([Some(39.0), Some(29.0), Some(19.0), Some(16.0)]),
            (Steps::Unclear, None)
        );
        assert_eq!(
            s([Some(49.0), Some(39.0), Some(29.0), Some(19.0)]),
            (Steps::Clear, Some(0.1))
        );
    }

    #[test]
    fn call_words_match_with_trailing_dashes() {
        assert_eq!(match_call("ZL6BT"), ncdxf::roster_index("ZL6B"));
        assert_eq!(match_call("4S7BTT"), ncdxf::roster_index("4S7B"));
        assert_eq!(match_call("4U1UN"), Some(0));
        assert_eq!(match_call("W6WX"), Some(2));
        assert_eq!(match_call("VE8ATT"), Some(1));
        for word in ["RR9OTA", "EZS6DNT", "4U1UNX", "W6WX/P", "T", ""] {
            assert_eq!(match_call(word), None, "{word}");
        }
    }

    #[test]
    fn clock_offset_wraps_to_half_a_cycle() {
        assert!((wrap_half_cycle(95.0) + 85.0).abs() < 1e-9);
        assert!((wrap_half_cycle(-91.0) - 89.0).abs() < 1e-9);
        assert!((wrap_half_cycle(90.0) - 90.0).abs() < 1e-9);
        assert!((wrap_half_cycle(-0.04) + 0.04).abs() < 1e-9);
    }

    #[test]
    fn coverage_follows_the_passband_and_dc_guard() {
        let ppm = DEFAULT_SEARCH_PPM;
        assert!(band_covered(14_098_000.0, (-8000.0, 12000.0), ppm, 0));
        assert!(!band_covered(14_100_000.0, (-8000.0, 12000.0), ppm, 0));
        assert!(!band_covered(14_090_000.0, (-12000.0, 12000.0), ppm, 0));
        for k in 1..5 {
            assert!(!band_covered(14_098_000.0, (-8000.0, 12000.0), ppm, k));
            assert!(!band_covered(14_100_000.0, (-96000.0, 96000.0), ppm, k));
        }
    }

    #[test]
    fn stretches_follow_the_gap_records() {
        let r = stretches(100, &[(40, 10, false)]);
        assert_eq!(r.len(), 2);
        assert_eq!(
            (r[0].stored_start, r[0].stored_end, r[0].time_start),
            (0, 40, 0)
        );
        assert_eq!(
            (r[1].stored_start, r[1].stored_end, r[1].time_start),
            (40, 100, 50)
        );
        assert_eq!(stretches(100, &[]).len(), 1);
        // A break is on the decode clock; a splice is not, so it is added.
        let gaps = [(40, 10, false), (60, 5, true)];
        assert_eq!(decoder_to_time(30, &gaps), 30);
        assert_eq!(decoder_to_time(55, &gaps), 55);
        assert_eq!(decoder_to_time(70, &gaps), 75);
    }
}
