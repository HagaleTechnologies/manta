//! MAN-674: one transmission per RBN-spotted call, from the reports that
//! agree within 50 Hz, and the clip window each one gets.
//!
//! One call's reports, in time order, join the open transmission while
//! they lie within `cluster_hz` (500 Hz) of its running median frequency
//! and within `transmission_gap_s` (900 s) of its previous report, the
//! funnel's episode rule; otherwise they open a new one. Reports more than
//! `agree_hz` (50 Hz) from the transmission's median are dropped and
//! counted as off frequency; the transmission's frequency, SNR and speed
//! are medians of the rest.
//!
//! A window is `[first - lead_s, min(last + tail_s, first - lead_s +
//! max_s, stretch end - margin_s)]` on whole UTC seconds. RBN times are
//! report times, after key-down, so the window opens well before the first
//! report. Skips are charged once each, in a fixed order.

use super::timeline::Timeline;
use super::{day_start, Rules};
use std::collections::BTreeSet;

const NS_PER_S: i128 = 1_000_000_000;

/// A frequency comparison's slack, Hz: kHz figures parsed from text are
/// not exact in binary, and an inclusive 50 Hz boundary must stay
/// inclusive.
const FREQ_EPS_HZ: f64 = 1.0e-6;

/// One RBN report the export uses: a CW CQ or DX row inside the recording.
#[derive(Debug, Clone, PartialEq)]
pub struct RbnReport {
    /// The reporting skimmer, normalised.
    pub spotter: String,
    /// The spotted call, upper case.
    pub call: String,
    /// The reported frequency, Hz.
    pub freq_hz: f64,
    pub unix_s: i64,
    /// RBN's SNR, dB in 500 Hz; `None` when blank.
    pub snr_db: Option<f64>,
    /// RBN's speed, WPM; `None` when blank.
    pub wpm: Option<f64>,
}

/// One call's transmission: the reports that agree within `agree_hz`.
#[derive(Debug, Clone, PartialEq)]
pub struct Transmission {
    pub call: String,
    /// Median of the kept reports' frequencies, Hz.
    pub freq_hz: f64,
    pub first_unix_s: i64,
    pub last_unix_s: i64,
    /// Median of the kept reports' SNRs (500 Hz); `None` when none had one.
    pub snr_db: Option<f64>,
    /// Median of the kept reports' speeds; `None` when none had one.
    pub wpm: Option<f64>,
    /// Distinct spotters among the kept reports.
    pub spotters: usize,
    /// Kept reports.
    pub reports: usize,
}

/// The median of `v` (the mean of the middle two for an even count);
/// `None` when empty.
fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

/// Groups reports into transmissions (see the module docs). Returns them
/// in `(first_unix_s, freq_hz, call)` order, and how many reports were
/// dropped as more than `agree_hz` off their transmission's median.
pub fn build_transmissions(reports: &[RbnReport], rules: &Rules) -> (Vec<Transmission>, usize) {
    let mut sorted: Vec<&RbnReport> = reports.iter().collect();
    sorted.sort_by(|a, b| {
        a.call
            .cmp(&b.call)
            .then(a.unix_s.cmp(&b.unix_s))
            .then(a.freq_hz.total_cmp(&b.freq_hz))
            .then(a.spotter.cmp(&b.spotter))
    });
    // Clusters, each one call's reports in time order.
    let mut clusters: Vec<Vec<&RbnReport>> = Vec::new();
    for r in sorted {
        let joins = clusters.last().is_some_and(|c| {
            let last = c[c.len() - 1];
            if last.call != r.call || r.unix_s - last.unix_s > rules.transmission_gap_s {
                return false;
            }
            let mut freqs: Vec<f64> = c.iter().map(|x| x.freq_hz).collect();
            median(&mut freqs)
                .is_some_and(|m| (r.freq_hz - m).abs() <= rules.cluster_hz + FREQ_EPS_HZ)
        });
        if joins {
            if let Some(c) = clusters.last_mut() {
                c.push(r);
            }
        } else {
            clusters.push(vec![r]);
        }
    }
    let mut out = Vec::new();
    let mut off = 0usize;
    for c in clusters {
        let mut freqs: Vec<f64> = c.iter().map(|x| x.freq_hz).collect();
        let Some(m) = median(&mut freqs) else {
            continue;
        };
        let (kept, dropped): (Vec<&RbnReport>, Vec<&RbnReport>) = c
            .into_iter()
            .partition(|x| (x.freq_hz - m).abs() <= rules.agree_hz + FREQ_EPS_HZ);
        off += dropped.len();
        if kept.is_empty() {
            continue;
        }
        let mut f: Vec<f64> = kept.iter().map(|x| x.freq_hz).collect();
        let mut snr: Vec<f64> = kept.iter().filter_map(|x| x.snr_db).collect();
        let mut wpm: Vec<f64> = kept.iter().filter_map(|x| x.wpm).collect();
        let spotters: BTreeSet<&str> = kept.iter().map(|x| x.spotter.as_str()).collect();
        out.push(Transmission {
            call: kept[0].call.clone(),
            freq_hz: median(&mut f).unwrap_or(m),
            first_unix_s: kept.iter().map(|x| x.unix_s).min().unwrap_or(0),
            last_unix_s: kept.iter().map(|x| x.unix_s).max().unwrap_or(0),
            snr_db: median(&mut snr),
            wpm: median(&mut wpm),
            spotters: spotters.len(),
            reports: kept.len(),
        });
    }
    out.sort_by(|a, b| {
        a.first_unix_s
            .cmp(&b.first_unix_s)
            .then(a.freq_hz.total_cmp(&b.freq_hz))
            .then(a.call.cmp(&b.call))
    });
    (out, off)
}

/// A transmission's clip window, in whole UTC seconds and stored samples
/// (`stored_end` exclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub start_unix_s: i64,
    pub end_unix_s: i64,
    pub stored_start: u64,
    pub stored_end: u64,
}

/// Why a transmission got no clip, in the order the checks run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Skip {
    /// `[first - lead_s, last + tail_s]` crosses 00:00 UTC, so the
    /// transmission could reach two days.
    AcrossMidnight,
    /// The window's start lies outside this recording: it belongs to
    /// another recording, or to none.
    NotInRecording,
    /// The clip's ±`clip_half_width_hz` leaves the usable band.
    OutsidePassband,
    /// `[first - core_s - margin_s, first + core_s + margin_s]` is not
    /// inside one gap-free stretch.
    CutShort,
}

impl Skip {
    /// The summary key that counts this skip.
    pub fn key(self) -> &'static str {
        match self {
            Skip::AcrossMidnight => "acrossMidnight",
            Skip::NotInRecording => "notInRecording",
            Skip::OutsidePassband => "outsidePassband",
            Skip::CutShort => "cutShort",
        }
    }
}

/// Places a transmission's clip window in `timeline`, or says why it gets
/// none. `usable_hz` is the calibrated usable band, absolute.
pub fn place_window(
    tx: &Transmission,
    timeline: &Timeline,
    usable_hz: (f64, f64),
    rules: &Rules,
) -> Result<Window, Skip> {
    let first = tx.first_unix_s;
    let last = tx.last_unix_s;
    let start = first - rules.lead_s;
    if day_start(start) != day_start(last + rules.tail_s) {
        return Err(Skip::AcrossMidnight);
    }
    let ns = |s: i64| i128::from(s) * NS_PER_S;
    let start_ns = ns(start);
    if start_ns < timeline.start_unix_ns || start_ns >= timeline.end_unix_ns() {
        return Err(Skip::NotInRecording);
    }
    if tx.freq_hz - rules.clip_half_width_hz < usable_hz.0
        || tx.freq_hz + rules.clip_half_width_hz > usable_hz.1
    {
        return Err(Skip::OutsidePassband);
    }
    let reach = rules.core_s + rules.margin_s;
    let Some(stretch) = timeline.stretch_holding(ns(first - reach), ns(first + reach)) else {
        return Err(Skip::CutShort);
    };
    let (stretch_from, stretch_to) = timeline.stretch_span_ns(&stretch);
    if start_ns < stretch_from + ns(rules.margin_s) {
        return Err(Skip::CutShort);
    }
    let stretch_end_s = i64::try_from(stretch_to.div_euclid(NS_PER_S)).unwrap_or(i64::MAX);
    let end = (last + rules.tail_s)
        .min(start + rules.max_s)
        .min(stretch_end_s - rules.margin_s);
    if end <= start {
        return Err(Skip::CutShort);
    }
    let (Some(stored_start), Some(stored_end)) =
        (timeline.stored_at(start_ns), timeline.stored_at(ns(end)))
    else {
        return Err(Skip::CutShort);
    };
    Ok(Window {
        start_unix_s: start,
        end_unix_s: end,
        stored_start,
        stored_end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-17 13:00:00 UTC.
    const T0: i64 = 1_797_512_400;

    fn rep(spotter: &str, call: &str, khz: f64, t: i64, snr: f64, wpm: f64) -> RbnReport {
        RbnReport {
            spotter: spotter.into(),
            call: call.into(),
            freq_hz: khz * 1000.0,
            unix_s: T0 + t,
            snr_db: Some(snr),
            wpm: Some(wpm),
        }
    }

    /// The acceptance fixture's clock: 48 kS/s from 13:00:00, 150 s stored,
    /// 10 s lost before stored sample 3 360 000 (13:01:10 to 13:01:20).
    fn fixture() -> Timeline {
        Timeline::new(48_000.0, T0, 0, 7_200_000, &[(3_360_000, 480_000, false)])
    }

    const USABLE: (f64, f64) = (13_978_400.0, 14_021_600.0);

    fn tx(call: &str, khz: f64, first: i64, last: i64) -> Transmission {
        Transmission {
            call: call.into(),
            freq_hz: khz * 1000.0,
            first_unix_s: T0 + first,
            last_unix_s: T0 + last,
            snr_db: None,
            wpm: None,
            spotters: 1,
            reports: 1,
        }
    }

    #[test]
    fn reports_cluster_by_call_500_hz_and_900_s() {
        let rules = Rules::default();
        let reports = vec![
            rep("K5TR", "W1AW", 14005.0, 30, 18.0, 20.0),
            // 500 Hz from the running median: same transmission.
            rep("W3LPL", "W1AW", 14005.5, 60, 20.0, 20.0),
            // 900 s after the previous report: same transmission.
            rep("K5TR", "W1AW", 14005.0, 960, 20.0, 20.0),
            // 901 s after the previous: a new one.
            rep("K5TR", "W1AW", 14005.0, 1861, 20.0, 20.0),
            // 600 Hz away: a new one.
            rep("K5TR", "W1AW", 14005.6, 1870, 20.0, 20.0),
            // Another call at the same time and frequency stays apart.
            rep("K5TR", "K1KBC", 14005.0, 30, 12.0, 20.0),
        ];
        let (txs, off) = build_transmissions(&reports, &rules);
        let got: Vec<(&str, i64, i64)> = txs
            .iter()
            .map(|t| (t.call.as_str(), t.first_unix_s - T0, t.last_unix_s - T0))
            .collect();
        // The first W1AW cluster's median is 14005.0 kHz; its 14005.5 kHz
        // report is 500 Hz off it, so it is dropped as off frequency.
        assert_eq!(
            got,
            vec![
                ("K1KBC", 30, 30),
                ("W1AW", 30, 960),
                ("W1AW", 1861, 1861),
                ("W1AW", 1870, 1870),
            ]
        );
        assert_eq!(off, 1);
    }

    #[test]
    fn reports_more_than_50_hz_off_are_dropped_and_counted() {
        let rules = Rules::default();
        let reports = vec![
            rep("K5TR", "W1AW", 14005.0, 30, 18.0, 20.0),
            rep("W3LPL", "W1AW", 14005.0, 35, 24.0, 21.0),
            rep("VE7CC", "W1AW", 14005.2, 36, 15.0, 20.0),
            // 50 Hz off the median is kept (inclusive).
            rep("N1MM", "W1AW", 14004.95, 37, 10.0, 20.0),
        ];
        let (txs, off) = build_transmissions(&reports, &rules);
        assert_eq!(off, 1);
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].reports, 3);
        assert_eq!(txs[0].last_unix_s, T0 + 37);
        let (txs, off) = build_transmissions(&reports[..3], &rules);
        assert_eq!(off, 1);
        assert_eq!(txs[0].reports, 2);
        assert_eq!(txs[0].last_unix_s, T0 + 35);
    }

    #[test]
    fn medians_and_spotters_come_from_kept_reports() {
        let rules = Rules::default();
        let reports = vec![
            rep("K5TR", "W1AW", 14005.0, 30, 18.0, 20.0),
            rep("W3LPL", "W1AW", 14005.0, 35, 24.0, 21.0),
            rep("VE7CC", "W1AW", 14005.2, 36, 15.0, 20.0),
            rep("K5TR", "K1KBC", 13995.0, 32, 12.0, 20.0),
            rep("W3LPL", "K1KBC", 13995.0, 34, 14.0, 22.0),
            RbnReport {
                snr_db: None,
                wpm: None,
                ..rep("K5TR", "AC3AGO", 14010.0, 40, 0.0, 0.0)
            },
            rep("K5TR", "N1GAP", 13990.0, 125, 20.0, 20.0),
            rep("K5TR", "N1GAP", 13990.0, 128, 22.0, 20.0),
        ];
        let (txs, off) = build_transmissions(&reports, &rules);
        assert_eq!(off, 1);
        let w1aw = &txs[0];
        assert_eq!(w1aw.call, "W1AW");
        assert_eq!(w1aw.freq_hz, 14_005_000.0);
        assert_eq!(w1aw.wpm, Some(20.5));
        assert_eq!(w1aw.snr_db, Some(21.0));
        assert_eq!((w1aw.spotters, w1aw.reports), (2, 2));
        let k1kbc = &txs[1];
        assert_eq!(k1kbc.call, "K1KBC");
        assert_eq!((k1kbc.snr_db, k1kbc.wpm), (Some(13.0), Some(21.0)));
        let ac3ago = &txs[2];
        assert_eq!((ac3ago.snr_db, ac3ago.wpm), (None, None));
        // One spotter reporting twice is one spotter.
        let n1gap = &txs[3];
        assert_eq!((n1gap.spotters, n1gap.reports), (1, 2));
    }

    #[test]
    fn windows_are_capped_at_60_s_and_one_second_inside_a_stretch() {
        let rules = Rules::default();
        let t = fixture();
        // The fixture's four clips.
        let w = place_window(&tx("W1AW", 14005.0, 30, 35), &t, USABLE, &rules).unwrap();
        assert_eq!(
            w,
            Window {
                start_unix_s: T0 + 10,
                end_unix_s: T0 + 55,
                stored_start: 480_000,
                stored_end: 2_640_000
            }
        );
        let w = place_window(&tx("K1KBC", 13995.0, 32, 34), &t, USABLE, &rules).unwrap();
        assert_eq!((w.stored_start, w.stored_end), (576_000, 2_592_000));
        let w = place_window(&tx("AC3AGO", 14010.0, 40, 40), &t, USABLE, &rules).unwrap();
        assert_eq!((w.start_unix_s - T0, w.end_unix_s - T0), (20, 60));
        assert_eq!((w.stored_start, w.stored_end), (960_000, 2_880_000));
        // After the gap: 95 s of stored samples for a window 105 s in.
        let w = place_window(&tx("N1GAP", 13990.0, 125, 128), &t, USABLE, &rules).unwrap();
        assert_eq!((w.start_unix_s - T0, w.end_unix_s - T0), (105, 148));
        assert_eq!((w.stored_start, w.stored_end), (4_560_000, 6_624_000));
        // Reports spanning 70 s: capped at 60 s.
        let long = Timeline::new(48_000.0, T0, 0, 48_000 * 600, &[]);
        let w = place_window(&tx("W1AW", 14005.0, 30, 100), &long, USABLE, &rules).unwrap();
        assert_eq!((w.start_unix_s - T0, w.end_unix_s - T0), (10, 70));
        // A stretch ending at 70 s: the window ends 1 s inside it.
        let w = place_window(&tx("W1AW", 14005.0, 40, 60), &t, USABLE, &rules).unwrap();
        assert_eq!(w.end_unix_s - T0, 69);
        // A window opening at the recording's first sample is cut short:
        // its core starts 1 s before the recording.
        assert_eq!(
            place_window(&tx("W1AW", 14005.0, 20, 20), &t, USABLE, &rules),
            Err(Skip::CutShort)
        );
        assert_eq!(
            place_window(&tx("W1AW", 14005.0, 21, 21), &t, USABLE, &rules)
                .map(|w| w.start_unix_s - T0),
            Ok(1)
        );
    }

    #[test]
    fn skips_are_charged_in_order() {
        let rules = Rules::default();
        let t = fixture();
        // Reports at 23:59:50 and 00:00:30: the span crosses midnight,
        // which is charged before anything else (here the window is also
        // outside the recording and the passband).
        let midnight = T0 + 11 * 3600;
        let across = Transmission {
            first_unix_s: midnight - 10,
            last_unix_s: midnight + 30,
            ..tx("W1AW", 14030.0, 0, 0)
        };
        assert_eq!(
            place_window(&across, &t, USABLE, &rules),
            Err(Skip::AcrossMidnight)
        );
        // W9OLD at 12:58:20: before the recording, though outside the
        // passband too.
        assert_eq!(
            place_window(&tx("W9OLD", 14030.0, -100, -100), &t, USABLE, &rules),
            Err(Skip::NotInRecording)
        );
        // After the recording's end.
        assert_eq!(
            place_window(&tx("W9LATE", 14012.0, 1200, 1200), &t, USABLE, &rules),
            Err(Skip::NotInRecording)
        );
        // N0XYZ at 14023.5 kHz, inside the recording.
        assert_eq!(
            place_window(&tx("N0XYZ", 14023.5, 50, 50), &t, USABLE, &rules),
            Err(Skip::OutsidePassband)
        );
        // 400 Hz inside the band edge is in; 1 Hz further is out.
        let edge = |hz: f64| Transmission {
            freq_hz: hz,
            ..tx("EDGE", 14000.0, 30, 30)
        };
        assert!(place_window(&edge(14_021_200.0), &t, USABLE, &rules).is_ok());
        assert_eq!(
            place_window(&edge(14_021_201.0), &t, USABLE, &rules),
            Err(Skip::OutsidePassband)
        );
        // K9GAP reported inside the gap: its window starts in the
        // recording, but its core crosses the gap.
        assert_eq!(
            place_window(&tx("K9GAP", 14001.0, 75, 75), &t, USABLE, &rules),
            Err(Skip::CutShort)
        );
        // Outside the passband and cut short: the passband is charged.
        assert_eq!(
            place_window(&tx("K9GAP", 14030.0, 75, 75), &t, USABLE, &rules),
            Err(Skip::OutsidePassband)
        );
        assert_eq!(Skip::CutShort.key(), "cutShort");
    }
}
