//! MAN-742: the per-station weak-signal report behind
//! `manta decode --weak-report`. For each injected station of an answer key
//! it says which step lost the call: no track started within the tolerance
//! inside the station's window (track start), a track started but no
//! decoder was leased to it (decoder), or a decoder ran but copied less than
//! the whole call (copy). The evidence comes from one production
//! `listen_with_observers` pass with the write-only [`FunnelTrace`]
//! attached; decoding and spots are unchanged. Diagnostic only. See
//! docs/DECISIONS/2026-12-23-man742-weak-signal-report.md.

use super::attribute::VetoFact;
use super::trace::{FunnelTrace, SpawnVeto, TraceLog, TrackCloseReason, TrackTraceRecord};
use crate::{ListenObservers, PipelineConfig};
use anyhow::Result;
use manta_decode::events::{ClosureKind, DecoderEvent};
use manta_input::IqSource;
use num_complex::Complex32;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// The startup calibration fill `listen_with_observers` reads before it
/// decodes anything: `listen`'s private `CALIBRATION_SECONDS`. The
/// report's pass pads a shorter file with silence up to this length, so
/// it processes what the file holds instead of failing the live-source
/// startup check the way `manta decode`'s own offline pass never does.
const STARTUP_CALIBRATION_S: f64 = 2.0;

/// One injected station from an answer key. Times are seconds from the
/// first sample of the file; `freq_hz` is the absolute RF carrier.
#[derive(Debug, Clone, PartialEq)]
pub struct WeakStation {
    /// Upper-case call.
    pub call: String,
    pub freq_hz: f64,
    pub start_s: f64,
    pub end_s: f64,
    /// The key gave no end: `end_s` is the keyed length of the station's
    /// payload at `wpm`.
    pub end_estimated: bool,
    pub wpm: f64,
    /// The SNR the key quotes; used only to band the station.
    pub snr_db: f64,
}

/// The report's fixed tolerances, printed in its second header line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeakTolerances {
    /// A track matches within this distance of the station's carrier.
    pub track_tol_hz: f64,
    /// A birth may lead the station's start by this much.
    pub start_slack_s: f64,
    /// Characters count until this long after the station's end.
    pub copy_tail_s: f64,
    /// A track-start loss names the nearest birth within this distance.
    pub nearest_birth_hz: f64,
}

impl Default for WeakTolerances {
    fn default() -> Self {
        Self {
            track_tol_hz: 50.0,
            start_slack_s: 0.5,
            copy_tail_s: 3.0,
            nearest_birth_hz: 200.0,
        }
    }
}

/// One traced track, calibrated, with the characters its decoder
/// committed. A word boundary is stored as `' '`.
#[derive(Debug, Clone, PartialEq)]
pub struct WeakTrack {
    pub track_id: u32,
    /// The birth channel centre, calibrated.
    pub birth_freq_hz: f64,
    pub born_s: f64,
    /// When the track closed; `None` while it was open (or dormant) at the
    /// end of the file.
    pub closed_s: Option<f64>,
    pub close: Option<TrackCloseReason>,
    /// The detector confirmed it (CANDIDATE -> ACTIVE).
    pub confirmed: bool,
    /// The decoder frequency `TrackPromoted` carried; `None` when no
    /// decoder was ever leased to the track.
    pub leased_freq_hz: Option<f64>,
    /// `(seconds, character)` in decode order.
    pub text: Vec<(f64, char)>,
    /// MAN-674: `(seconds, snr)` from each `TrackMeta` the track's decoder
    /// reported, in stream order; the SNR is 2500 Hz-referenced.
    pub snr_db: Vec<(f64, f32)>,
}

/// Everything the report's pass left for the attribution to read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WeakEvidence {
    pub tracks: Vec<WeakTrack>,
    /// The refused-rise census, calibrated.
    pub vetoes: Vec<VetoFact>,
    /// The source's RF passband, absolute and calibrated.
    pub passband_hz: (f64, f64),
}

/// Whether a track satisfied the track-start step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackFound {
    /// A matching track was born inside the station's window.
    Born,
    /// No birth inside the window, but a matching track born before it was
    /// still open (or dormant) when the window opened.
    PreExisting,
    None,
}

impl TrackFound {
    pub fn label(self) -> &'static str {
        match self {
            TrackFound::Born => "born",
            TrackFound::PreExisting => "pre-existing",
            TrackFound::None => "no",
        }
    }
}

/// The step that lost a station; each station is charged to at most one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeakStep {
    TrackStart,
    Decoder,
    Copy,
}

impl WeakStep {
    pub fn label(self) -> &'static str {
        match self {
            WeakStep::TrackStart => "track-start",
            WeakStep::Decoder => "decoder",
            WeakStep::Copy => "copy",
        }
    }
}

/// One station's row.
#[derive(Debug, Clone, PartialEq)]
pub struct WeakRow {
    pub station: WeakStation,
    /// The station's carrier lies outside the source's passband.
    pub outside_passband: bool,
    /// Matching tracks born inside the window.
    pub births: usize,
    pub track: TrackFound,
    /// Birth time of the earliest pre-existing track, when `track` is
    /// `PreExisting`.
    pub pre_existing_born_s: Option<f64>,
    /// Every track behind `track` matched on its decoder frequency only.
    pub matched_on_decoder_freq: bool,
    /// `None` when `track` is `None`.
    pub confirmed: Option<bool>,
    /// `None` when `track` is `None`.
    pub decoder: Option<bool>,
    /// `None` unless a decoder ran.
    pub chars_copied: Option<usize>,
    pub call_len: usize,
    /// `None` when the call was copied in full.
    pub lost_at: Option<WeakStep>,
    /// Signed offset of the nearest birth inside the window within
    /// `nearest_birth_hz`.
    pub nearest_birth_hz: Option<f64>,
    /// The two largest refused-rise counts within the tolerance inside the
    /// window, largest first, ties by label.
    pub refused: Vec<(SpawnVeto, u32)>,
    /// Close reasons over the tracks behind `track`.
    pub closes: BTreeMap<TrackCloseReason, usize>,
    /// Tracks behind `track` still open at the end of the file.
    pub open_at_end: usize,
    /// The best leased track's windowed text, word spaces kept.
    pub best_text: Option<String>,
}

/// Step totals over one SNR band, or over every station.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WeakBand {
    /// The band is `[lower_db, lower_db + 3)`; `None` is every station.
    pub lower_db: Option<i32>,
    pub stations: usize,
    pub track: usize,
    pub pre_existing: usize,
    pub decoder: usize,
    pub copied: usize,
    pub lost_track_start: usize,
    pub lost_decoder: usize,
    pub lost_copy: usize,
}

/// What `run_weak_report` found: one row per station in
/// `(start_s, freq_hz, call)` order, the band totals lowest band first,
/// the total over all stations, and the spots the report's own pass emitted.
#[derive(Debug, Clone, PartialEq)]
pub struct WeakReport {
    pub rows: Vec<WeakRow>,
    pub bands: Vec<WeakBand>,
    pub all: WeakBand,
    pub spots: Vec<crate::Spot>,
}

/// How many characters of `call` a decoder copied in `text`: the call's
/// length minus the fewest edits (insert, delete, substitute) that turn some
/// substring of `text` into the call, floored at 0. Word spaces in `text`
/// are dropped first and letters compare case-insensitively. A subsequence
/// count would credit scattered characters of noise; a substring does not.
pub fn chars_copied(call: &str, text: &str) -> usize {
    let call: Vec<char> = call.chars().map(|c| c.to_ascii_uppercase()).collect();
    let text: Vec<char> = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let m = call.len();
    if m == 0 {
        return 0;
    }
    // prev[j]: fewest edits turning a substring of text ending before
    // position j into call[..i]; a free start makes row 0 all zero.
    let mut prev = vec![0usize; text.len() + 1];
    let mut cur = vec![0usize; text.len() + 1];
    for (i, &c) in call.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &t) in text.iter().enumerate() {
            let sub = prev[j] + usize::from(c != t);
            let ins = prev[j + 1] + 1;
            let del = cur[j] + 1;
            cur[j + 1] = sub.min(ins).min(del);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let best = prev.iter().copied().min().unwrap_or(m);
    m.saturating_sub(best)
}

/// The lower edge of a station's 3 dB SNR band, `3 * floor(snr_db / 3)`:
/// 0 dB is in `[0,3)`, -0.1 dB in `[-3,0)`.
pub fn snr_band_lower_db(snr_db: f64) -> i32 {
    // Clamped so an absurd key value cannot overflow the band edges.
    3 * (snr_db / 3.0).floor().clamp(-1.0e8, 1.0e8) as i32
}

fn within(a: f64, b: f64, tol: f64) -> bool {
    (a - b).abs() <= tol
}

/// The matching tracks behind a station, split into those born inside its
/// window (opened `start_slack_s` early) and those born before it and still
/// alive when it opened. A track matches on its birth or decoder frequency.
fn born_and_pre_existing<'a>(
    st: &WeakStation,
    ev: &'a WeakEvidence,
    tol: &WeakTolerances,
) -> (Vec<&'a WeakTrack>, Vec<&'a WeakTrack>) {
    let open_s = st.start_s - tol.start_slack_s;
    let in_window = |t: f64| t >= open_s && t <= st.end_s;
    let matches = |t: &WeakTrack| {
        within(t.birth_freq_hz, st.freq_hz, tol.track_tol_hz)
            || t.leased_freq_hz
                .is_some_and(|f| within(f, st.freq_hz, tol.track_tol_hz))
    };
    let born = ev
        .tracks
        .iter()
        .filter(|t| matches(t) && in_window(t.born_s))
        .collect();
    let pre = ev
        .tracks
        .iter()
        .filter(|t| matches(t) && t.born_s < open_s && t.closed_s.is_none_or(|c| c >= open_s))
        .collect();
    (born, pre)
}

/// MAN-674: every matching track live in a station's window, the tracks
/// [`attribute_station`] stands behind its track-start step: born inside
/// the window, then those already alive when it opened, each in track
/// order. The dataset export labels its clips on the same rule.
pub fn matching_tracks<'a>(
    st: &WeakStation,
    ev: &'a WeakEvidence,
    tol: &WeakTolerances,
) -> Vec<&'a WeakTrack> {
    let (mut born, pre) = born_and_pre_existing(st, ev, tol);
    born.extend(pre);
    born
}

/// MAN-674: a track's committed characters stamped in `[from_s, to_s]`,
/// word spaces kept, trimmed.
pub fn window_text(t: &WeakTrack, from_s: f64, to_s: f64) -> String {
    let text: String = t
        .text
        .iter()
        .filter(|(s, _)| *s >= from_s && *s <= to_s)
        .map(|&(_, c)| c)
        .collect();
    text.trim().to_string()
}

/// Charges one station to the first step that lost it (the rules in
/// docs/DECISIONS/2026-12-23-man742-weak-signal-report.md).
pub fn attribute_station(st: &WeakStation, ev: &WeakEvidence, tol: &WeakTolerances) -> WeakRow {
    let open_s = st.start_s - tol.start_slack_s;
    let in_window = |t: f64| t >= open_s && t <= st.end_s;
    let on_birth = |t: &WeakTrack| within(t.birth_freq_hz, st.freq_hz, tol.track_tol_hz);
    // `matching_tracks` lists those born in the window, then those alive
    // when it opened.
    let (born, pre): (Vec<&WeakTrack>, Vec<&WeakTrack>) = matching_tracks(st, ev, tol)
        .into_iter()
        .partition(|t| in_window(t.born_s));
    let births = born.len();
    let track = if births > 0 {
        TrackFound::Born
    } else if !pre.is_empty() {
        TrackFound::PreExisting
    } else {
        TrackFound::None
    };
    let pre_existing_born_s = (track == TrackFound::PreExisting)
        .then(|| pre.iter().map(|t| t.born_s).fold(f64::INFINITY, f64::min));
    // Every matching track live in the window stands behind `track`: one
    // born in it, and one already alive when it opened. A noise candidate
    // born beside a live track that copied the call must not hide it.
    let mut behind = born;
    behind.extend(pre);
    let matched_on_decoder_freq = !behind.is_empty() && behind.iter().all(|t| !on_birth(t));

    let found = track != TrackFound::None;
    let confirmed = found.then(|| behind.iter().any(|t| t.confirmed));
    let decoder = found.then(|| behind.iter().any(|t| t.leased_freq_hz.is_some()));

    // The copy: the best leased track's characters inside the copy window.
    let copy_end = st.end_s + tol.copy_tail_s;
    let mut best: Option<(usize, String)> = None;
    if decoder == Some(true) {
        for t in behind.iter().filter(|t| t.leased_freq_hz.is_some()) {
            let text = window_text(t, open_s, copy_end);
            let n = chars_copied(&st.call, &text);
            if best.as_ref().is_none_or(|(b, _)| n > *b) {
                best = Some((n, text));
            }
        }
    }
    let call_len = st.call.chars().count();
    let chars_copied = best.as_ref().map(|(n, _)| *n);
    // The first failed step; a station is charged to exactly one.
    let lost_at = if track == TrackFound::None {
        Some(WeakStep::TrackStart)
    } else if decoder != Some(true) {
        Some(WeakStep::Decoder)
    } else if chars_copied.is_none_or(|n| n < call_len) {
        Some(WeakStep::Copy)
    } else {
        None
    };

    // Diagnostics for the failed step.
    let nearest_birth_hz = ev
        .tracks
        .iter()
        .filter(|t| in_window(t.born_s))
        .map(|t| t.birth_freq_hz - st.freq_hz)
        .filter(|d| d.abs() <= tol.nearest_birth_hz)
        .min_by(|a, b| a.abs().total_cmp(&b.abs()).then(a.total_cmp(b)));
    let mut census: BTreeMap<SpawnVeto, u32> = BTreeMap::new();
    for v in &ev.vetoes {
        // A census second covers [t_s, t_s + 1).
        if within(v.freq_hz, st.freq_hz, tol.track_tol_hz)
            && v.t_s + 1.0 > open_s
            && v.t_s <= st.end_s
        {
            *census.entry(v.veto).or_insert(0) += v.count;
        }
    }
    let mut refused: Vec<(SpawnVeto, u32)> = census.into_iter().collect();
    refused.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.label().cmp(b.0.label())));
    refused.truncate(2);
    let mut closes: BTreeMap<TrackCloseReason, usize> = BTreeMap::new();
    for reason in behind.iter().filter_map(|t| t.close) {
        *closes.entry(reason).or_insert(0) += 1;
    }
    let open_at_end = behind.iter().filter(|t| t.close.is_none()).count();
    let outside_passband = st.freq_hz < ev.passband_hz.0 || st.freq_hz > ev.passband_hz.1;

    WeakRow {
        station: st.clone(),
        outside_passband,
        births,
        track,
        pre_existing_born_s,
        matched_on_decoder_freq,
        confirmed,
        decoder,
        chars_copied,
        call_len,
        lost_at,
        nearest_birth_hz,
        refused,
        closes,
        open_at_end,
        best_text: best.map(|(_, text)| text),
    }
}

/// Totals each step per 3 dB SNR band, lowest band first, plus the total
/// over every row. `copied + lost_track_start + lost_decoder + lost_copy`
/// equals `stations` in every band.
pub fn band_totals(rows: &[WeakRow]) -> (Vec<WeakBand>, WeakBand) {
    let mut bands: BTreeMap<i32, WeakBand> = BTreeMap::new();
    let mut all = WeakBand::default();
    for row in rows {
        let lower = snr_band_lower_db(row.station.snr_db);
        let band = bands.entry(lower).or_insert(WeakBand {
            lower_db: Some(lower),
            ..WeakBand::default()
        });
        for b in [band, &mut all] {
            b.stations += 1;
            if row.track != TrackFound::None {
                b.track += 1;
            }
            if row.track == TrackFound::PreExisting {
                b.pre_existing += 1;
            }
            if row.decoder == Some(true) {
                b.decoder += 1;
            }
            match row.lost_at {
                None => b.copied += 1,
                Some(WeakStep::TrackStart) => b.lost_track_start += 1,
                Some(WeakStep::Decoder) => b.lost_decoder += 1,
                Some(WeakStep::Copy) => b.lost_copy += 1,
            }
        }
    }
    (bands.into_values().collect(), all)
}

/// Sorts rows by `(start_s, freq_hz, call)`.
fn sort_rows(rows: &mut [WeakRow]) {
    rows.sort_by(|a, b| {
        a.station
            .start_s
            .total_cmp(&b.station.start_s)
            .then(a.station.freq_hz.total_cmp(&b.station.freq_hz))
            .then(a.station.call.cmp(&b.station.call))
    });
}

/// Per-track facts from the event stream.
#[derive(Default)]
struct EventTrack {
    promoted_freq_hz: Option<f64>,
    text: Vec<(u64, char)>,
    /// `(sample_ts, snr)` from each `TrackMeta`, 2500 Hz-referenced.
    snr: Vec<(u64, f32)>,
    /// Termination time of a track closed with no trace record: a
    /// discontinuity's `close_all` clears the tracker's tracks without a
    /// `TrackTraceRecord::Closed`, so the report learns of that close
    /// from the `TrackClosed` event instead.
    closed_ts: Option<u64>,
}

/// The event stream's sample time, when the variant carries one.
fn sample_ts_of(e: &DecoderEvent) -> Option<u64> {
    match e {
        DecoderEvent::ReadingsHeld { sample_ts, .. }
        | DecoderEvent::CharDecoded { sample_ts, .. }
        | DecoderEvent::WordBoundary { sample_ts, .. }
        | DecoderEvent::TrackMeta { sample_ts, .. }
        | DecoderEvent::TimingUpdate { sample_ts, .. }
        | DecoderEvent::KeyTransition { sample_ts, .. }
        | DecoderEvent::TrackPromoted { sample_ts, .. } => Some(*sample_ts),
        _ => None,
    }
}

/// Collects per-track facts from the run's events, plus the newest
/// sample time seen: a `TrackClosed` carries no time of its own, so a
/// termination is stamped with the stream clock at the moment it
/// arrives. Events arrive in `(sample_ts, track_id)` order with
/// `TrackClosed` last in its batch (its synthetic timestamp is
/// `u64::MAX`), so that clock is the newest time before the close.
#[derive(Default)]
struct EventCollector {
    tracks: BTreeMap<u32, EventTrack>,
    clock: u64,
}

impl EventCollector {
    fn observe(&mut self, e: &DecoderEvent) {
        if let Some(ts) = sample_ts_of(e) {
            self.clock = self.clock.max(ts);
        }
        let Self { tracks, clock } = self;
        match e {
            DecoderEvent::TrackPromoted {
                track_id, freq_hz, ..
            } => {
                tracks.entry(*track_id).or_default().promoted_freq_hz = Some(*freq_hz);
            }
            DecoderEvent::CharDecoded {
                track_id,
                sample_ts,
                glyph,
                ..
            } => {
                if let Some(c) = glyph.text_char() {
                    tracks
                        .entry(*track_id)
                        .or_default()
                        .text
                        .push((*sample_ts, c));
                }
            }
            DecoderEvent::TrackMeta {
                track_id,
                sample_ts,
                snr_2500_db,
                ..
            } => {
                tracks
                    .entry(*track_id)
                    .or_default()
                    .snr
                    .push((*sample_ts, *snr_2500_db));
            }
            DecoderEvent::WordBoundary {
                track_id,
                sample_ts,
                ..
            } => {
                let t = tracks.entry(*track_id).or_default();
                if t.text.last().is_some_and(|&(_, c)| c != ' ') {
                    t.text.push((*sample_ts, ' '));
                }
            }
            DecoderEvent::TrackClosed {
                track_id, closure, ..
            } => {
                // A bookkeeping close with no successor terminated the
                // track: on the untraced `close_all` path that is a
                // source discontinuity, whose tracks must stop matching
                // stations beyond their segment (an end-of-stream
                // `SignalEnded` leaves the track open at the end, and a
                // merge loser's close is traced, with its identity on
                // the survivor).
                if matches!(
                    closure,
                    ClosureKind::Bookkeeping {
                        survivor_track_id: None
                    }
                ) {
                    tracks
                        .entry(*track_id)
                        .or_default()
                        .closed_ts
                        .get_or_insert(*clock);
                }
            }
            _ => {}
        }
    }
}

/// Builds the report's evidence from a run's trace and events. Birth and
/// census frequencies are multiplied by `factor`; event frequencies arrive
/// calibrated. Times are seconds from the first sample.
fn weak_evidence(
    trace: TraceLog,
    events: BTreeMap<u32, EventTrack>,
    fs: f64,
    factor: f64,
    passband_hz: (f64, f64),
) -> WeakEvidence {
    let secs = |ts: u64| ts as f64 / fs;
    let mut tracks: BTreeMap<u32, WeakTrack> = BTreeMap::new();
    let TraceLog { records, vetoes } = trace;
    for r in records {
        match r {
            TrackTraceRecord::Spawned {
                track_id,
                freq_hz,
                sample_ts,
            } => {
                tracks.insert(
                    track_id,
                    WeakTrack {
                        track_id,
                        birth_freq_hz: freq_hz * factor,
                        born_s: secs(sample_ts),
                        closed_s: None,
                        close: None,
                        confirmed: false,
                        leased_freq_hz: None,
                        text: Vec::new(),
                        snr_db: Vec::new(),
                    },
                );
            }
            TrackTraceRecord::Confirmed { track_id, .. } => {
                if let Some(t) = tracks.get_mut(&track_id) {
                    t.confirmed = true;
                }
            }
            TrackTraceRecord::Closed {
                track_id,
                sample_ts,
                reason,
            } => {
                if let Some(t) = tracks.get_mut(&track_id) {
                    t.closed_s = Some(secs(sample_ts));
                    t.close = Some(reason);
                }
            }
        }
    }
    for (id, e) in events {
        let Some(t) = tracks.get_mut(&id) else {
            continue;
        };
        t.leased_freq_hz = e.promoted_freq_hz;
        t.text = e.text.into_iter().map(|(ts, c)| (secs(ts), c)).collect();
        t.snr_db = e.snr.into_iter().map(|(ts, v)| (secs(ts), v)).collect();
        // A close the trace never recorded (a discontinuity's
        // `close_all`): terminate the track at the event stream's clock,
        // so it stops matching stations beyond its segment. The trace's
        // own `Closed` records, processed above, keep precedence.
        if t.closed_s.is_none() {
            t.closed_s = e.closed_ts.map(secs);
        }
    }
    WeakEvidence {
        tracks: tracks.into_values().collect(),
        vetoes: vetoes
            .into_iter()
            .map(|((second, centi_hz, veto), count)| VetoFact {
                t_s: second as f64,
                freq_hz: centi_hz as f64 / 100.0 * factor,
                veto,
                count,
            })
            .collect(),
        passband_hz,
    }
}

/// Serves `inner` until it ends, then enough silence to reach the startup
/// calibration length, so a recording shorter than that still decodes
/// under `listen_with_observers` (offline sources only: a live source's
/// reconnect-under-EOF would be padded over). A source at least the
/// calibration length long is served unchanged, and the gap hooks are
/// forwarded, so a recording's reported discontinuities still reach the
/// engine. A discontinuity before the fill completes restarts the count
/// at the post-gap read, as `listen_with_observers` discards the pre-gap
/// fill and keeps that read.
struct CalibrationPadSource {
    inner: Box<dyn IqSource>,
    /// `sample_rate * STARTUP_CALIBRATION_S`, the calibration fill's
    /// length in samples.
    threshold: u64,
    /// Samples since the last discontinuity, including the post-gap read
    /// (the runner's calibration fill).
    served: u64,
    /// The most recent inner read's length, the post-gap read when a
    /// discontinuity is taken after it.
    last_n: u64,
    pad: u64,
    inner_ended: bool,
}

impl CalibrationPadSource {
    fn new(inner: Box<dyn IqSource>, fs: f64) -> Self {
        Self {
            threshold: (fs * STARTUP_CALIBRATION_S).round() as u64,
            inner,
            served: 0,
            last_n: 0,
            pad: 0,
            inner_ended: false,
        }
    }
}

impl IqSource for CalibrationPadSource {
    fn sample_rate(&self) -> f64 {
        self.inner.sample_rate()
    }
    fn center_freq_hz(&self) -> f64 {
        self.inner.center_freq_hz()
    }
    fn rf_passband_hz(&self) -> (f64, f64) {
        self.inner.rf_passband_hz()
    }
    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.inner.trusted_band_hz()
    }
    fn analytic_guard_hz(&self) -> f64 {
        self.inner.analytic_guard_hz()
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        if !self.inner_ended {
            let n = self.inner.read(buf)?;
            self.served += n as u64;
            self.last_n = n as u64;
            if n > 0 {
                return Ok(n);
            }
            self.inner_ended = true;
            self.pad = self.threshold.saturating_sub(self.served);
        }
        let n = buf.len().min(self.pad as usize);
        buf[..n].fill(Complex32::new(0.0, 0.0));
        self.pad -= n as u64;
        Ok(n)
    }
    fn take_discontinuity(&mut self) -> Option<u64> {
        let gap = self.inner.take_discontinuity();
        // Once the fill is complete the runner never recalibrates, so a
        // later gap leaves the count (and so the pad) alone.
        if gap.is_some() && self.served - self.last_n < self.threshold {
            self.served = self.last_n;
        }
        gap
    }
    fn take_missing_samples(&mut self) -> Option<u64> {
        self.inner.take_missing_samples()
    }
    fn take_unknown_gap(&mut self) -> bool {
        self.inner.take_unknown_gap()
    }
    fn take_stalled(&mut self) -> bool {
        self.inner.take_stalled()
    }
}

/// Runs `src` once through the production pipeline (`listen_with_observers`)
/// with only the write-only [`FunnelTrace`] attached, then charges each
/// station to the first step that lost it. The spots are those
/// `decode_source` would emit for the same source and config; nothing here
/// changes them. A source shorter than the runner's startup calibration is
/// padded with silence to that length, so a short file reports instead of
/// failing the live-source startup check.
pub fn run_weak_report(
    src: Box<dyn IqSource>,
    cfg: &PipelineConfig,
    stations: &[WeakStation],
    tol: &WeakTolerances,
) -> Result<WeakReport> {
    let (ev, spots) = collect_weak_evidence(src, cfg)?;
    let mut rows: Vec<WeakRow> = stations
        .iter()
        .map(|st| attribute_station(st, &ev, tol))
        .collect();
    sort_rows(&mut rows);
    let (bands, all) = band_totals(&rows);
    Ok(WeakReport {
        rows,
        bands,
        all,
        spots,
    })
}

/// MAN-674: the evidence and spots of [`run_weak_report`]'s one traced
/// production pass, before any station is attributed. The dataset export
/// labels its clips from the same evidence. A source shorter than the
/// runner's startup calibration is padded with silence to that length.
pub fn collect_weak_evidence(
    src: Box<dyn IqSource>,
    cfg: &PipelineConfig,
) -> Result<(WeakEvidence, Vec<crate::Spot>)> {
    let factor = manta_spot::calibration_factor_from_ppm(cfg.freq_correction_ppm)
        .map_err(|e| anyhow::anyhow!(e))?;
    let fs = src.sample_rate();
    let center = src.center_freq_hz();
    // Relative to the centre, as `IqSource::rf_passband_hz` reports it.
    let passband = src.rf_passband_hz();
    let passband_hz = (
        (center + passband.0) * factor,
        (center + passband.1) * factor,
    );
    let src = Box::new(CalibrationPadSource::new(src, fs));
    let trace = FunnelTrace::new();
    let observers = ListenObservers {
        funnel_trace: Some(trace.clone()),
        ..Default::default()
    };
    let mut collector = EventCollector::default();
    let mut spots: Vec<crate::Spot> = Vec::new();
    crate::listen_with_observers(
        src,
        cfg,
        Arc::new(AtomicBool::new(false)),
        observers,
        |e| collector.observe(e),
        |s| spots.push(s.clone()),
        |_| {},
    )?;
    let ev = weak_evidence(trace.take(), collector.tracks, fs, factor, passband_hz);
    Ok((ev, spots))
}

#[cfg(test)]
mod tests {
    use super::*;
    use manta_decode::tree::Glyph;

    const F: f64 = 14_012_340.0;

    fn station(call: &str, freq_hz: f64, start_s: f64, end_s: f64, snr_db: f64) -> WeakStation {
        WeakStation {
            call: call.into(),
            freq_hz,
            start_s,
            end_s,
            end_estimated: false,
            wpm: 20.0,
            snr_db,
        }
    }

    fn track(id: u32, birth_freq_hz: f64, born_s: f64) -> WeakTrack {
        WeakTrack {
            track_id: id,
            birth_freq_hz,
            born_s,
            closed_s: None,
            close: None,
            confirmed: true,
            leased_freq_hz: None,
            text: Vec::new(),
            snr_db: Vec::new(),
        }
    }

    /// A confirmed, leased track at `freq` whose characters `text` are
    /// spread one per 0.1 s from `t0`.
    fn leased(id: u32, freq: f64, born_s: f64, t0: f64, text: &str) -> WeakTrack {
        WeakTrack {
            leased_freq_hz: Some(freq),
            text: text
                .chars()
                .enumerate()
                .map(|(i, c)| (t0 + i as f64 * 0.1, c))
                .collect(),
            ..track(id, freq, born_s)
        }
    }

    fn evidence(tracks: Vec<WeakTrack>) -> WeakEvidence {
        WeakEvidence {
            tracks,
            vetoes: Vec::new(),
            passband_hz: (13_952_000.0, 14_048_000.0),
        }
    }

    fn row(st: &WeakStation, tracks: Vec<WeakTrack>) -> WeakRow {
        attribute_station(st, &evidence(tracks), &WeakTolerances::default())
    }

    #[test]
    fn track_match_tolerances_are_inclusive_at_50_hz_and_half_a_second() {
        let st = station("W1AW", F, 10.0, 20.0, 10.0);
        assert_eq!(
            row(&st, vec![track(1, F + 50.0, 12.0)]).track,
            TrackFound::Born
        );
        assert_eq!(
            row(&st, vec![track(1, F - 50.0, 12.0)]).track,
            TrackFound::Born
        );
        assert_eq!(
            row(&st, vec![track(1, F + 50.5, 12.0)]).track,
            TrackFound::None
        );
        assert_eq!(row(&st, vec![track(1, F, 9.5)]).track, TrackFound::Born);
        let early = row(&st, vec![track(1, F, 9.4)]);
        assert_eq!(early.births, 0);
        // Born 0.6 s early and still open: pre-existing, not born.
        assert_eq!(early.track, TrackFound::PreExisting);
        let mut closed_early = track(1, F, 9.4);
        closed_early.closed_s = Some(9.45);
        assert_eq!(row(&st, vec![closed_early]).track, TrackFound::None);
        assert_eq!(row(&st, vec![track(1, F, 20.0)]).track, TrackFound::Born);
        let late = row(&st, vec![track(1, F, 20.01)]);
        assert_eq!(late.track, TrackFound::None);
        assert_eq!(late.births, 0);
    }

    #[test]
    fn a_decoder_frequency_inside_the_tolerance_matches() {
        let st = station("W1AW", F, 10.0, 20.0, 10.0);
        let mut t = leased(1, F, 10.0, 10.5, "W1AW");
        t.birth_freq_hz = F + 80.0;
        t.leased_freq_hz = Some(F + 20.0);
        let r = row(&st, vec![t.clone()]);
        assert_eq!(r.track, TrackFound::Born);
        assert!(r.matched_on_decoder_freq);
        assert_eq!(r.decoder, Some(true));
        assert_eq!(r.chars_copied, Some(4));
        assert_eq!(r.lost_at, None);
        // On its birth channel: not noted.
        t.birth_freq_hz = F + 10.0;
        assert!(!row(&st, vec![t.clone()]).matched_on_decoder_freq);
        // Neither inside: no track.
        t.birth_freq_hz = F + 80.0;
        t.leased_freq_hz = Some(F + 60.0);
        assert_eq!(row(&st, vec![t]).track, TrackFound::None);
    }

    #[test]
    fn a_live_track_at_window_start_is_pre_existing() {
        let st = station("W1AW", F, 30.0, 40.0, 20.0);
        // Born at 0.024 s and never closed (a dormant track has no close).
        let live = leased(1, F, 0.024, 30.2, "CQ DE W1AW K");
        let r = row(&st, vec![live.clone()]);
        assert_eq!(r.track, TrackFound::PreExisting);
        assert_eq!(r.births, 0);
        assert_eq!(r.pre_existing_born_s, Some(0.024));
        assert_eq!(r.decoder, Some(true));
        assert_eq!(r.chars_copied, Some(4));
        assert_eq!(r.lost_at, None);
        assert_eq!(r.open_at_end, 1);
        // An unleased noise birth inside the window does not hide the live
        // track that copied the call.
        let mut noise = track(2, F + 30.0, 30.2);
        noise.confirmed = false;
        noise.closed_s = Some(30.6);
        noise.close = Some(TrackCloseReason::Unconfirmed);
        let r = row(&st, vec![live.clone(), noise]);
        assert_eq!(r.track, TrackFound::Born);
        assert_eq!(r.births, 1);
        assert_eq!(r.decoder, Some(true));
        assert_eq!(r.chars_copied, Some(4));
        assert_eq!(r.lost_at, None);
        // Closed exactly as the window opens: still alive then.
        let mut at_open = live.clone();
        at_open.closed_s = Some(29.5);
        assert_eq!(row(&st, vec![at_open]).track, TrackFound::PreExisting);
        // Closed before the window opens: not pre-existing.
        let mut closed = live;
        closed.closed_s = Some(29.0);
        closed.close = Some(TrackCloseReason::Silent);
        let r = row(&st, vec![closed]);
        assert_eq!(r.track, TrackFound::None);
        assert_eq!(r.lost_at, Some(WeakStep::TrackStart));
    }

    #[test]
    fn births_and_refused_rises_are_calibrated() {
        let factor = manta_spot::calibration_factor_from_ppm(2.0).unwrap();
        let mut trace = TraceLog::default();
        trace.records.push(TrackTraceRecord::Spawned {
            track_id: 7,
            freq_hz: 14_000_000.0,
            sample_ts: 96_000,
        });
        trace
            .vetoes
            .insert((1, 1_400_000_000, SpawnVeto::CoolingDown), 3);
        let ev = weak_evidence(trace, BTreeMap::new(), 96_000.0, factor, (0.0, 1e9));
        // 2 ppm moves a 14 MHz birth by 28 Hz.
        assert!((ev.tracks[0].birth_freq_hz - 14_000_028.0).abs() < 1e-6);
        assert!((ev.tracks[0].born_s - 1.0).abs() < 1e-12);
        assert!((ev.vetoes[0].freq_hz - 14_000_028.0).abs() < 1e-6);
        assert_eq!(ev.vetoes[0].count, 3);
        // A station on the calibrated frequency matches the calibrated
        // birth only 28 Hz away; an uncalibrated birth 60 Hz off would not.
        let st = station("K1ABC", 14_000_060.0, 1.0, 5.0, 0.0);
        let r = attribute_station(&st, &ev, &WeakTolerances::default());
        assert_eq!(r.track, TrackFound::Born);
    }

    #[test]
    fn a_station_with_no_track_is_lost_at_track_start_only() {
        let st = station("AC3AGO", F, 12.0, 26.8, -12.0);
        // A leased track that copied the call 60 Hz away, and one on the
        // carrier born after the window: neither is the station's track.
        let beside = leased(1, F + 60.0, 12.0, 13.0, "CQ DE AC3AGO AC3AGO K");
        let after = leased(2, F, 27.0, 27.5, "AC3AGO");
        let mut ev = evidence(vec![beside, after]);
        ev.vetoes = vec![
            VetoFact {
                t_s: 12.0,
                freq_hz: F + 10.0,
                veto: SpawnVeto::OwnedByTrack,
                count: 3,
            },
            VetoFact {
                t_s: 13.0,
                freq_hz: F - 10.0,
                veto: SpawnVeto::CoolingDown,
                count: 1885,
            },
            VetoFact {
                t_s: 14.0,
                freq_hz: F,
                veto: SpawnVeto::NotLocalPeak,
                count: 2,
            },
            // Outside the window and outside the tolerance: not counted.
            VetoFact {
                t_s: 40.0,
                freq_hz: F,
                veto: SpawnVeto::Rtty,
                count: 9999,
            },
            VetoFact {
                t_s: 13.0,
                freq_hz: F + 51.0,
                veto: SpawnVeto::Rtty,
                count: 9999,
            },
        ];
        let r = attribute_station(&st, &ev, &WeakTolerances::default());
        assert_eq!(r.track, TrackFound::None);
        assert_eq!(r.births, 0);
        assert_eq!(r.confirmed, None);
        assert_eq!(r.decoder, None);
        assert_eq!(r.chars_copied, None);
        assert_eq!(r.lost_at, Some(WeakStep::TrackStart));
        assert_eq!(r.nearest_birth_hz, Some(60.0));
        assert_eq!(
            r.refused,
            vec![(SpawnVeto::CoolingDown, 1885), (SpawnVeto::OwnedByTrack, 3)]
        );
        assert!(!r.outside_passband);
        let (bands, all) = band_totals(std::slice::from_ref(&r));
        assert_eq!(bands.len(), 1);
        for b in [bands[0], all] {
            assert_eq!(b.lost_track_start, 1);
            assert_eq!(b.lost_decoder, 0);
            assert_eq!(b.lost_copy, 0);
            assert_eq!(b.track, 0);
            assert_eq!(b.decoder, 0);
            assert_eq!(b.copied, 0);
        }
        let far = station("AC3AGO", 15_000_000.0, 12.0, 26.8, -12.0);
        let r = attribute_station(&far, &ev, &WeakTolerances::default());
        assert!(r.outside_passband);
        assert_eq!(r.nearest_birth_hz, None);
    }

    #[test]
    fn a_confirmed_track_without_a_decoder_is_lost_at_decoder() {
        let st = station("K9CAR", F, 10.0, 25.0, 12.0);
        let mut carrier = track(1, F + 5.0, 10.02);
        carrier.closed_s = Some(14.0);
        carrier.close = Some(TrackCloseReason::NotCw);
        let r = row(&st, vec![carrier]);
        assert_eq!(r.track, TrackFound::Born);
        assert_eq!(r.confirmed, Some(true));
        assert_eq!(r.decoder, Some(false));
        assert_eq!(r.chars_copied, None);
        assert_eq!(r.lost_at, Some(WeakStep::Decoder));
        assert_eq!(r.closes.get(&TrackCloseReason::NotCw), Some(&1));
        assert_eq!(r.open_at_end, 0);
    }

    #[test]
    fn an_unconfirmed_burst_is_lost_at_decoder_with_its_closes() {
        let st = station("K1ABC", F, 10.0, 25.0, -1.5);
        let mut burst = Vec::new();
        for (i, born) in [10.1, 12.0, 15.0].into_iter().enumerate() {
            let mut t = track(i as u32 + 1, F + 3.0, born);
            t.confirmed = false;
            t.closed_s = Some(born + 0.5);
            t.close = Some(TrackCloseReason::Unconfirmed);
            burst.push(t);
        }
        let mut open = track(9, F - 3.0, 20.0);
        open.confirmed = false;
        burst.push(open);
        let r = row(&st, burst);
        assert_eq!(r.births, 4);
        assert_eq!(r.confirmed, Some(false));
        assert_eq!(r.decoder, Some(false));
        assert_eq!(r.lost_at, Some(WeakStep::Decoder));
        assert_eq!(r.closes.get(&TrackCloseReason::Unconfirmed), Some(&3));
        assert_eq!(r.open_at_end, 1);
    }

    /// A deterministic noise-like string: a 64-bit LCG over the characters a
    /// CW decoder emits.
    fn noise_text(len: usize) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789/?=.,  ";
        let mut x: u64 = 0x5eed_0742;
        (0..len)
            .map(|_| {
                x = x
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ALPHABET[((x >> 33) % ALPHABET.len() as u64) as usize] as char
            })
            .collect()
    }

    #[test]
    fn chars_copied_is_the_best_substring_edit_match() {
        assert_eq!(chars_copied("AC3GYH", "C767 DE AC3G(5 AC3G(H K"), 5);
        assert_eq!(chars_copied("AC3ECY", "CQ CQ BE AC3ECY AC3EC= KE"), 6);
        assert_eq!(chars_copied("AC3GYH", "AC3G YH"), 6);
        assert_eq!(chars_copied("W1AW", "w1aw"), 4);
        assert_eq!(chars_copied("W1AW", ""), 0);
        assert_eq!(chars_copied("W1AW", "EEEEEEEE"), 0);
        // One deletion inside the call.
        assert_eq!(chars_copied("AB2KLK", "DE AB2LK K"), 5);
        // Scattered characters of the call are not a copy.
        assert!(chars_copied("AB2KLK", "A X B X 2 X K X L X K") < 3);
        let noise = noise_text(1000);
        assert_eq!(noise.len(), 1000);
        assert!(chars_copied("AB2KLK", &noise) < 6);
    }

    #[test]
    fn copy_counts_only_leased_matching_tracks_inside_the_window() {
        let st = station("AB2KLK", F, 8.0, 23.0, 12.0);
        // Text before the window, then text after end + 3 s: neither counts.
        let mut t = leased(1, F, 8.0, 6.0, "AB2KLK");
        t.text.extend(
            "AB2KLK"
                .chars()
                .enumerate()
                .map(|(i, c)| (26.5 + i as f64 * 0.1, c)),
        );
        let r = row(&st, vec![t]);
        assert_eq!(r.decoder, Some(true));
        assert_eq!(r.chars_copied, Some(0));
        assert_eq!(r.lost_at, Some(WeakStep::Copy));
        // Inside the tail: counts.
        let r = row(&st, vec![leased(1, F, 8.0, 25.0, "AB2KLK")]);
        assert_eq!(r.chars_copied, Some(6));
        assert_eq!(r.lost_at, None);
        // A matching track that is not leased adds nothing, a leased track
        // that does not match adds nothing, and the best leased track wins.
        let mut unleased = leased(1, F, 8.0, 9.0, "AB2KLK");
        unleased.leased_freq_hz = None;
        let elsewhere = leased(2, F + 70.0, 8.0, 9.0, "AB2KLK");
        let poor = leased(3, F + 5.0, 8.1, 9.0, "AB2 XX");
        let good = leased(4, F - 5.0, 8.2, 9.0, "CQ AB2KLM");
        let r = row(&st, vec![unleased, elsewhere, poor, good]);
        assert_eq!(r.births, 3);
        assert_eq!(r.chars_copied, Some(5));
        assert_eq!(r.best_text.as_deref(), Some("CQ AB2KLM"));
        assert_eq!(r.lost_at, Some(WeakStep::Copy));
    }

    #[test]
    fn snr_bands_are_three_db_wide_and_anchored_at_zero() {
        assert_eq!(snr_band_lower_db(-12.0), -12);
        assert_eq!(snr_band_lower_db(-3.0), -3);
        assert_eq!(snr_band_lower_db(-0.1), -3);
        assert_eq!(snr_band_lower_db(0.0), 0);
        assert_eq!(snr_band_lower_db(2.999), 0);
        assert_eq!(snr_band_lower_db(3.0), 3);
        assert_eq!(snr_band_lower_db(20.0), 18);
        // Absurd values saturate instead of overflowing.
        assert_eq!(snr_band_lower_db(1e10), 300_000_000);
        assert_eq!(snr_band_lower_db(-1e10), -300_000_000);
    }

    #[test]
    fn band_totals_sum_each_step() {
        let copied = row(
            &station("W1AW", F, 0.0, 10.0, 20.0),
            vec![leased(1, F, 0.0, 1.0, "W1AW")],
        );
        let pre = row(
            &station("W1AW", F, 30.0, 40.0, 19.0),
            vec![leased(1, F, 0.0, 31.0, "W1AW")],
        );
        let copy = row(
            &station("N0XYZ", F, 0.0, 10.0, 12.0),
            vec![leased(1, F, 0.0, 1.0, "K1KBC")],
        );
        let decoder = row(
            &station("K9CAR", F, 0.0, 10.0, 13.0),
            vec![track(1, F, 0.0)],
        );
        let start = row(&station("AC3AGO", F, 0.0, 10.0, -12.0), vec![]);
        let rows = vec![copied, pre, copy, decoder, start];
        let (bands, all) = band_totals(&rows);
        let lowers: Vec<Option<i32>> = bands.iter().map(|b| b.lower_db).collect();
        assert_eq!(lowers, vec![Some(-12), Some(12), Some(18)]);
        assert_eq!(all.lower_db, None);
        let counts = |b: &WeakBand| {
            [
                b.stations,
                b.track,
                b.decoder,
                b.copied,
                b.lost_track_start,
                b.lost_decoder,
                b.lost_copy,
                b.pre_existing,
            ]
        };
        assert_eq!(counts(&bands[0]), [1, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(counts(&bands[1]), [2, 2, 1, 0, 0, 1, 1, 0]);
        assert_eq!(counts(&bands[2]), [2, 2, 2, 2, 0, 0, 0, 1]);
        assert_eq!(counts(&all), [5, 4, 3, 2, 1, 1, 1, 1]);
        for b in bands.iter().chain([&all]) {
            assert_eq!(
                b.copied + b.lost_track_start + b.lost_decoder + b.lost_copy,
                b.stations
            );
            assert_eq!(b.track, b.stations - b.lost_track_start);
            assert_eq!(b.decoder, b.track - b.lost_decoder);
            assert_eq!(b.copied, b.decoder - b.lost_copy);
        }
    }

    #[test]
    fn rows_sort_by_start_frequency_and_call() {
        let ev = evidence(Vec::new());
        let tol = WeakTolerances::default();
        let mut rows: Vec<WeakRow> = [
            station("W1AW", F, 30.0, 40.0, 20.0),
            station("K2NIL", F - 16_000.0, 12.0, 22.0, 3.0),
            station("AC3AGO", F - 24_000.0, 12.0, 26.0, -12.0),
            station("ZZ9ZZ", F, 0.0, 45.0, 20.0),
            station("AA1AA", F, 0.0, 45.0, 20.0),
        ]
        .iter()
        .map(|s| attribute_station(s, &ev, &tol))
        .collect();
        sort_rows(&mut rows);
        let calls: Vec<&str> = rows.iter().map(|r| r.station.call.as_str()).collect();
        assert_eq!(calls, vec!["AA1AA", "ZZ9ZZ", "AC3AGO", "K2NIL", "W1AW"]);
    }

    #[test]
    fn the_event_collector_keeps_promotions_characters_and_word_spaces() {
        let mut collector = EventCollector::default();
        for e in [
            DecoderEvent::word_boundary(3, 5),
            DecoderEvent::TrackPromoted {
                track_id: 3,
                sample_ts: 10,
                freq_hz: F,
            },
            DecoderEvent::char_decoded(3, 20, Glyph::Char('D'), 1.0),
            DecoderEvent::char_decoded(3, 30, Glyph::Char('E'), 1.0),
            DecoderEvent::word_boundary(3, 40),
            DecoderEvent::word_boundary(3, 45),
            DecoderEvent::char_decoded(3, 50, Glyph::Char('K'), 1.0),
        ] {
            collector.observe(&e);
        }
        let t = &collector.tracks[&3];
        assert_eq!(t.promoted_freq_hz, Some(F));
        let text: String = t.text.iter().map(|&(_, c)| c).collect();
        assert_eq!(text, "DE K");
    }

    #[test]
    fn the_event_collector_keeps_track_meta_snr() {
        let meta = |track_id: u32, sample_ts: u64, snr: f32| DecoderEvent::TrackMeta {
            track_id,
            sample_ts,
            snr_2500_db: snr,
            freq_hz: F,
            last_char_ts: 0,
        };
        let mut collector = EventCollector::default();
        for e in [
            meta(3, 96_000, 4.5),
            meta(7, 120_000, -2.0),
            meta(3, 192_000, 6.0),
        ] {
            collector.observe(&e);
        }
        assert_eq!(
            collector.tracks[&3].snr,
            vec![(96_000, 4.5), (192_000, 6.0)]
        );
        assert_eq!(collector.tracks[&7].snr, vec![(120_000, -2.0)]);

        // The evidence carries them in seconds on the track they belong to.
        let mut trace = TraceLog::default();
        for id in [3, 7] {
            trace.records.push(TrackTraceRecord::Spawned {
                track_id: id,
                freq_hz: F,
                sample_ts: 0,
            });
        }
        let ev = weak_evidence(trace, collector.tracks, 96_000.0, 1.0, (0.0, 1.0e9));
        assert_eq!(ev.tracks[0].snr_db, vec![(1.0, 4.5), (2.0, 6.0)]);
        assert_eq!(ev.tracks[1].snr_db, vec![(1.25, -2.0)]);
    }

    #[test]
    fn a_track_terminated_at_a_discontinuity_is_not_pre_existing() {
        let fs = 96_000.0;
        let mut trace = TraceLog::default();
        trace.records.push(TrackTraceRecord::Spawned {
            track_id: 1,
            freq_hz: F,
            sample_ts: (5.0 * fs) as u64,
        });
        let mut collector = EventCollector::default();
        // The track decodes; the newest event before the gap, from any
        // track, is what times the close.
        collector.observe(&DecoderEvent::TrackPromoted {
            track_id: 1,
            sample_ts: (5.5 * fs) as u64,
            freq_hz: F,
        });
        collector.observe(&DecoderEvent::char_decoded(
            1,
            (6.0 * fs) as u64,
            Glyph::Char('W'),
            1.0,
        ));
        collector.observe(&DecoderEvent::TrackPromoted {
            track_id: 2,
            sample_ts: (20.0 * fs) as u64,
            freq_hz: F + 1000.0,
        });
        // The gap's `close_all`: a bookkeeping close, no trace record.
        collector.observe(&DecoderEvent::TrackClosed {
            track_id: 1,
            closure: ClosureKind::Bookkeeping {
                survivor_track_id: None,
            },
        });
        let ev = weak_evidence(trace, collector.tracks, fs, 1.0, (0.0, 1e9));
        assert_eq!(ev.tracks.len(), 1);
        assert_eq!(ev.tracks[0].closed_s, Some(20.0));

        // A station keyed after the gap: its track-start step is lost.
        let after = station("W1AW", F, 25.0, 30.0, 10.0);
        let r = attribute_station(&after, &ev, &WeakTolerances::default());
        assert_eq!(r.track, TrackFound::None);
        assert_eq!(r.decoder, None);
        assert_eq!(r.lost_at, Some(WeakStep::TrackStart));
        // A station the track was alive through: still credited.
        let during = station("W1AW", F, 10.0, 15.0, 10.0);
        let r = attribute_station(&during, &ev, &WeakTolerances::default());
        assert_eq!(r.track, TrackFound::PreExisting);
        assert_eq!(r.decoder, Some(true));
        assert_eq!(r.lost_at, Some(WeakStep::Copy));
    }

    #[test]
    fn an_end_of_stream_close_leaves_a_track_open_at_the_end() {
        let fs = 96_000.0;
        let mut trace = TraceLog::default();
        trace.records.push(TrackTraceRecord::Spawned {
            track_id: 1,
            freq_hz: F,
            sample_ts: 0,
        });
        let mut collector = EventCollector::default();
        collector.observe(&DecoderEvent::TrackPromoted {
            track_id: 1,
            sample_ts: (5.0 * fs) as u64,
            freq_hz: F,
        });
        // The stream's `finish()`: not a termination mid-file.
        collector.observe(&DecoderEvent::TrackClosed {
            track_id: 1,
            closure: ClosureKind::SignalEnded,
        });
        let ev = weak_evidence(trace, collector.tracks, fs, 1.0, (0.0, 1e9));
        assert_eq!(ev.tracks[0].closed_s, None);
        let st = station("W1AW", F, 10.0, 15.0, 10.0);
        let r = attribute_station(&st, &ev, &WeakTolerances::default());
        assert_eq!(r.track, TrackFound::PreExisting);
        assert_eq!(r.open_at_end, 1);
    }

    #[test]
    fn a_padded_short_source_reaches_the_startup_calibration_length() {
        // 1.5 s of samples: the pad brings the stream to 2.0 s, then EOF.
        let fs = 96_000.0;
        let mut buf = vec![Complex32::new(1.0, 1.0); 4096];
        let drain = |mut src: CalibrationPadSource, buf: &mut [Complex32]| -> usize {
            let mut total = 0usize;
            loop {
                let n = src.read(buf).unwrap();
                if n == 0 {
                    break;
                }
                total += n;
                assert!(
                    buf[..n].iter().all(|&s| s == Complex32::new(0.0, 0.0)),
                    "the stream is silence"
                );
            }
            total
        };
        let short = ZeroSource {
            samples: vec![Complex32::new(0.0, 0.0); (1.5 * fs) as usize],
            cursor: 0,
            fs,
        };
        let total = drain(CalibrationPadSource::new(Box::new(short), fs), &mut buf);
        assert_eq!(total, (2.0 * fs) as usize);
        // A source at least the calibration length long is served
        // unchanged.
        let long = ZeroSource {
            samples: vec![Complex32::new(0.0, 0.0); (2.5 * fs) as usize],
            cursor: 0,
            fs,
        };
        let total = drain(CalibrationPadSource::new(Box::new(long), fs), &mut buf);
        assert_eq!(total, (2.5 * fs) as usize);
    }

    #[test]
    fn a_gap_during_calibration_pads_from_the_post_gap_samples() {
        // 3.0 s split into two 1.5 s segments: the runner discards the
        // pre-gap fill, so the pad must bring the post-gap stream to 2.0 s.
        let fs = 96_000.0;
        let half = (1.5 * fs) as usize;
        let split = SplitSource {
            samples: vec![Complex32::new(0.0, 0.0); 2 * half],
            gap_at: half,
            cursor: 0,
            pending: None,
            reported: false,
            fs,
        };
        let mut src = CalibrationPadSource::new(Box::new(split), fs);
        let mut buf = vec![Complex32::new(1.0, 1.0); 4096];
        let mut since_gap = 0usize;
        let mut gaps = 0;
        loop {
            let n = src.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            if src.take_discontinuity().is_some() {
                gaps += 1;
                since_gap = 0;
            }
            since_gap += n;
        }
        assert_eq!(gaps, 1);
        assert_eq!(since_gap, (2.0 * fs) as usize);
    }

    /// `samples` with one reported break at `gap_at`, delivered with the
    /// first post-gap read, as a recording replays its gaps.
    struct SplitSource {
        samples: Vec<Complex32>,
        gap_at: usize,
        cursor: usize,
        pending: Option<u64>,
        reported: bool,
        fs: f64,
    }

    impl IqSource for SplitSource {
        fn sample_rate(&self) -> f64 {
            self.fs
        }
        fn center_freq_hz(&self) -> f64 {
            0.0
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            let end = if self.cursor < self.gap_at {
                self.gap_at
            } else {
                self.samples.len()
            };
            let n = buf.len().min(end - self.cursor);
            buf[..n].copy_from_slice(&self.samples[self.cursor..self.cursor + n]);
            self.cursor += n;
            if !self.reported && self.cursor > self.gap_at && n > 0 {
                self.pending = Some(1);
                self.reported = true;
            }
            Ok(n)
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            self.pending.take()
        }
    }

    struct ZeroSource {
        samples: Vec<Complex32>,
        cursor: usize,
        fs: f64,
    }

    impl IqSource for ZeroSource {
        fn sample_rate(&self) -> f64 {
            self.fs
        }
        fn center_freq_hz(&self) -> f64 {
            0.0
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            let n = buf.len().min(self.samples.len() - self.cursor);
            buf[..n].copy_from_slice(&self.samples[self.cursor..self.cursor + n]);
            self.cursor += n;
            Ok(n)
        }
    }
}
