//! MAN-680: the agreement stage of an ensemble of decoder settings.
//!
//! MAN-672 ran the decoder at three settings and kept a call only when at
//! least two settings agreed on it, which found 7% more RBN-confirmed calls
//! than the best single setting at the same precision. This stage applies
//! that rule to a stream of spots from several members, each member being
//! one setting's own validator.
//!
//! The rule (plan decision D7):
//!
//! - Per call, a cluster holds the frequency of its first report, the
//!   sample time of its latest report and the set of members that reported
//!   it. A member spot joins the first cluster for its call, in creation
//!   order, that lies within `freq_hz` of the cluster's first report and
//!   within `window_s` of its latest report. Both bounds are inclusive.
//!   Otherwise the spot opens a new cluster. Distance, not the bench's
//!   150 Hz bins, so a pair 10 Hz apart never splits at a bin edge.
//! - A spot's level is `canonical` once its cluster holds at least `agree`
//!   distinct members, else `permissive`, and never above the member's own
//!   level (W1AW stays `permissive`, MAN-635).
//! - The stage's own [`Dedupe`] then decides whether to publish, with the
//!   validator's 600 s window. That reuses the promotion, repeat,
//!   SNR-improvement and cross-input rules: the first single-member report
//!   publishes at `permissive`, the report that completes agreement
//!   publishes once at `canonical`, and further reports are repeats.
//! - A `canonical` spot the dedupe publishes pins the frequency it was
//!   judged at, reachable from that frequency and from the spot's own.
//!   Only a published canonical spot refreshes a pin, with the sample time
//!   the dedupe stored for it. A pin is live for a report while the report
//!   is younger than the dedupe's 600 s window from that time, the test
//!   the dedupe applies, and a pin is kept `window_s` past that window, so
//!   a report up to `window_s` late still meets every pin live at its own
//!   sample time. A report whose cluster has no live pin (below) and that
//!   lies within `2 × freq_hz` (the widest span one cluster covers) of a
//!   frequency a live pin of its call is reachable from is judged at such
//!   a pin: one judged in the report's own 300 Hz dedupe bucket first,
//!   else the most recently published. That pin leads to an in-window
//!   canonical spot, so the report cannot promote its own bucket's earlier
//!   `permissive` spot to a second `canonical` one. A report farther from
//!   every live pin is judged at its own frequency.
//! - A cluster keeps the frequency its first `canonical` report was judged
//!   at while a canonical spot judged there is inside the dedupe's window,
//!   and the dedupe judges every later report of that cluster there,
//!   whatever pins lie nearer. So all of one cluster's `canonical` reports
//!   in that time meet one dedupe entry, and the cluster publishes
//!   `canonical` again only when the dedupe's own rules re-spot a report:
//!   at least 6 dB louder, a changed spot type, or past the 600 s window.
//!   Once that window has passed, the cluster picks a pin again as a
//!   report with no pin does.
//! - Clusters whose latest report is more than `window_s` older than the
//!   newest spot seen are pruned.
//!
//! MAN-618: a `heard` spot (a MASTER.SCP call copied bare, never framed)
//! passes through at `permissive` without joining a cluster, so it never
//! counts toward `agree` and never becomes `canonical`, however many
//! members hear it. A call the stage already published near here withholds
//! it, and heard reports have their own dedupe, so they never change how a
//! framed report is judged.
//!
//! The spot that completes agreement is the one published (plan decision
//! D8): a live stream cannot wait to learn which member copies a call most.
//! Callers offer spots in member order within each batch, so the output is
//! deterministic for a deterministic input.

use crate::context::SpotType;
use crate::dedupe::{Dedupe, DedupeOutcome, SUPPRESSION_SECONDS};
use crate::validator::{Spot, SpotPolicy};
use std::collections::BTreeMap;

/// The most members an ensemble may hold: the main config plus seven
/// profiles (plan decision D17).
pub const MAX_MEMBERS: usize = 8;

/// The agreement rule's settings (`[ensemble]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgreementConfig {
    /// Members feeding the stage, the main config's own settings included.
    pub members: usize,
    /// Distinct members that must spot a call before it is canonical.
    pub agree: usize,
    /// Furthest a report may sit from its cluster's first report, in Hz.
    pub freq_hz: f64,
    /// Longest gap from a cluster's latest report, in seconds.
    pub window_s: u32,
}

impl Default for AgreementConfig {
    /// The MAN-672 rule: two of three settings, 150 Hz, 120 s.
    fn default() -> Self {
        Self {
            members: 3,
            agree: 2,
            freq_hz: 150.0,
            window_s: 120,
        }
    }
}

/// What the stage has done with the spots offered to it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgreementCounts {
    /// Spots published at `canonical`.
    pub canonical: u64,
    /// Spots published at `permissive`.
    pub permissive: u64,
    /// Spots offered and not published.
    pub withheld: u64,
}

struct Cluster {
    first_freq_hz: f64,
    latest_ts: u64,
    /// Bit `k` is set once member `k` has reported this cluster.
    members: u64,
    /// The frequency the dedupe judged this cluster's first `canonical`
    /// report at, once one was offered.
    pin_hz: Option<f64>,
}

/// Where one of a call's `canonical` spots was published, and the frequency
/// the dedupe judged it at.
struct Pin {
    /// The spot's own frequency, or the frequency the dedupe judged it at.
    /// A report within `2 × freq_hz` of it is judged at `freq_hz`.
    at_hz: f64,
    /// The frequency the dedupe judged the canonical spot at.
    freq_hz: f64,
    /// The latest sample time of a canonical spot published at this pin.
    latest_ts: u64,
}

/// The agreement stage: offer each member's spots and publish what it
/// returns.
pub struct Agreement {
    agree: u32,
    members: usize,
    freq_hz: f64,
    window_samples: u64,
    /// Per call, clusters in creation order. `BTreeMap`, never `HashMap`
    /// (SPEC-decode-core.md §6 rule 3).
    clusters: BTreeMap<String, Vec<Cluster>>,
    /// Per call, the frequencies its canonical spots were published at.
    pins: BTreeMap<String, Vec<Pin>>,
    pin_window_samples: u64,
    newest_ts: u64,
    dedupe: Dedupe,
    /// MAN-618: heard spots' own dedupe, apart from `dedupe`, so a heard
    /// report never changes the stored type a framed report is judged
    /// against and turning `heard_call_copies` on changes no other spot.
    heard_dedupe: Dedupe,
    counts: AgreementCounts,
}

impl Agreement {
    /// A stage for `cfg` at sample rate `fs`.
    ///
    /// # Panics
    ///
    /// When `cfg.members` is 0 or above [`MAX_MEMBERS`], `cfg.agree` is not
    /// between 1 and `cfg.members`, or `cfg.freq_hz` is not a finite
    /// number above 0. The config loader refuses each of these first.
    pub fn new(cfg: AgreementConfig, fs: f64) -> Self {
        assert!(
            (1..=MAX_MEMBERS).contains(&cfg.members),
            "an ensemble holds 1 to {MAX_MEMBERS} members, not {}",
            cfg.members
        );
        assert!(
            (1..=cfg.members).contains(&cfg.agree),
            "agree = {} must be between 1 and {}",
            cfg.agree,
            cfg.members
        );
        assert!(
            cfg.freq_hz.is_finite() && cfg.freq_hz > 0.0,
            "freq_hz must be a finite number above 0"
        );
        Self {
            // `agree <= MAX_MEMBERS`, so the conversion cannot truncate.
            agree: cfg.agree as u32,
            members: cfg.members,
            freq_hz: cfg.freq_hz,
            window_samples: (f64::from(cfg.window_s) * fs).round() as u64,
            clusters: BTreeMap::new(),
            pins: BTreeMap::new(),
            // The dedupe's own window, computed as the dedupe computes it.
            pin_window_samples: (SUPPRESSION_SECONDS * fs) as u64,
            newest_ts: 0,
            dedupe: Dedupe::new(fs),
            heard_dedupe: Dedupe::new(fs),
            counts: AgreementCounts::default(),
        }
    }

    /// Offer member `member`'s spot, heard on input `input` (0 with one
    /// input). Returns the spot, its `policy_level` stamped, when it should
    /// be published, or `None` when it adds nothing to what was published.
    ///
    /// # Panics
    ///
    /// When `member` is not below the configured member count.
    pub fn offer(&mut self, member: usize, mut spot: Spot, input: u32) -> Option<Spot> {
        assert!(
            member < self.members,
            "member {member} is outside an ensemble of {}",
            self.members
        );
        let ts = spot.sample_ts;
        self.newest_ts = self.newest_ts.max(ts);
        self.prune();
        // MAN-618: a heard spot is permissive only, so it joins no cluster
        // and never counts toward agreement.
        if spot.spot_type == SpotType::Heard {
            let level = SpotPolicy::Permissive;
            // A call the stage already published near here covers the
            // heard report. Read-only, so the main dedupe is exactly as
            // with the rule off.
            if self
                .dedupe
                .holds_in_window(&spot.callsign, spot.freq_hz, ts)
            {
                self.counts.withheld += 1;
                return None;
            }
            let outcome = self.heard_dedupe.assess_at(
                &spot.callsign,
                spot.freq_hz,
                spot.snr_db,
                spot.spot_type,
                ts,
                input,
                level,
            );
            if outcome != DedupeOutcome::Emit {
                self.counts.withheld += 1;
                return None;
            }
            self.counts.permissive += 1;
            spot.policy_level = level;
            return Some(spot);
        }
        let (cluster, agreed) = self.join(member, &spot);
        let level = if agreed {
            SpotPolicy::Canonical
        } else {
            SpotPolicy::Permissive
        }
        .min(spot.policy_level);
        let dedupe_freq_hz = self.pin(cluster, &spot, level);
        let outcome = self.dedupe.assess_at(
            &spot.callsign,
            dedupe_freq_hz,
            spot.snr_db,
            spot.spot_type,
            ts,
            input,
            level,
        );
        if outcome != DedupeOutcome::Emit {
            self.counts.withheld += 1;
            return None;
        }
        match level {
            SpotPolicy::Canonical => {
                self.counts.canonical += 1;
                // The dedupe stores the newer of this spot's time and its
                // entry's previous one, so a late spot's pin takes that.
                let stored_ts = self
                    .dedupe
                    .last_sample_ts(&spot.callsign, dedupe_freq_hz, input)
                    .map_or(ts, |stored| stored.max(ts));
                self.hold_pin(&spot.callsign, dedupe_freq_hz, spot.freq_hz, stored_ts);
            }
            SpotPolicy::Permissive => self.counts.permissive += 1,
        }
        spot.policy_level = level;
        Some(spot)
    }

    /// What the stage has published and withheld so far.
    pub fn counts(&self) -> AgreementCounts {
        self.counts
    }

    /// The frequency the dedupe judges `spot` at: the pin of `spot`'s
    /// cluster (index `cluster` in its call's list) while a canonical spot
    /// judged there is younger, at `spot`'s own sample time, than the
    /// dedupe's window; else, of the call's live pins whose `at_hz` lies
    /// within `2 × freq_hz`, one judged in `spot`'s own 300 Hz bucket, then
    /// the most recently published; else the spot's own. When `level` is
    /// `canonical` and the cluster's pin is unset or no longer live, that
    /// frequency becomes the cluster's pin, whether the dedupe then
    /// publishes the report or withholds it.
    /// A canonical report is withheld only against an in-window canonical
    /// spot in that frequency's 300 Hz dedupe bucket, or within one channel
    /// of it across the bucket's edge (nothing ranks above `canonical`), so
    /// the cluster's later reports, judged at the same frequency, meet that
    /// spot too.
    fn pin(&mut self, cluster: usize, spot: &Spot, level: SpotPolicy) -> f64 {
        let span_hz = 2.0 * self.freq_hz;
        let (ts, window) = (spot.sample_ts, self.pin_window_samples);
        let cluster = &mut self
            .clusters
            .get_mut(&spot.callsign)
            .expect("join recorded the spot's cluster")[cluster];
        // Live at this report's own sample time, as the dedupe tests its
        // window: `prune` keeps a pin `window_s` past it, so a report up to
        // `window_s` late still meets every pin live at its own time.
        let pins = self.pins.get(&spot.callsign);
        let live = || {
            pins.into_iter()
                .flatten()
                .filter(move |p| ts.saturating_sub(p.latest_ts) < window)
        };
        if let Some(hz) = cluster.pin_hz.filter(|&hz| live().any(|p| p.freq_hz == hz)) {
            return hz;
        }
        // A pin judged in this report's own 300 Hz bucket first: there the
        // dedupe meets the same entry it would meet at the report's own
        // frequency. Then the most recently published pin.
        let bucket = Dedupe::bucket(spot.freq_hz);
        let freq_hz = live()
            .filter(|p| (spot.freq_hz - p.at_hz).abs() <= span_hz)
            .max_by_key(|p| (Dedupe::bucket(p.freq_hz) == bucket, p.latest_ts))
            .map_or(spot.freq_hz, |p| p.freq_hz);
        if level == SpotPolicy::Canonical {
            cluster.pin_hz = Some(freq_hz);
        }
        freq_hz
    }

    /// Record that a `canonical` spot of `call` at `spot_hz` was published,
    /// judged at `freq_hz`, sample time `ts`: pins at both frequencies that
    /// lead to `freq_hz`, added or refreshed. A spot judged at an older pin
    /// can lie more than `2 × freq_hz` from it, so the pin at its own
    /// frequency keeps a later report there from opening another dedupe
    /// entry. Only a published canonical spot refreshes a pin, so a pin is
    /// live for a report only while the report is inside the dedupe's
    /// window of `ts`, the time the dedupe stored for that spot.
    fn hold_pin(&mut self, call: &str, freq_hz: f64, spot_hz: f64, ts: u64) {
        let pins = self.pins.entry(call.to_string()).or_default();
        for at_hz in [freq_hz, spot_hz] {
            match pins
                .iter_mut()
                .find(|p| p.at_hz == at_hz && p.freq_hz == freq_hz)
            {
                Some(pin) => pin.latest_ts = pin.latest_ts.max(ts),
                None => pins.push(Pin {
                    at_hz,
                    freq_hz,
                    latest_ts: ts,
                }),
            }
        }
    }

    /// Record `member`'s report of `spot` in its cluster, opening one when
    /// none matches. Returns the cluster's index in its call's list and
    /// whether the cluster now holds enough members.
    fn join(&mut self, member: usize, spot: &Spot) -> (usize, bool) {
        let (freq_hz, window) = (self.freq_hz, self.window_samples);
        let ts = spot.sample_ts;
        let clusters = self.clusters.entry(spot.callsign.clone()).or_default();
        let found = clusters.iter().position(|c| {
            (spot.freq_hz - c.first_freq_hz).abs() <= freq_hz && ts.abs_diff(c.latest_ts) <= window
        });
        let index = found.unwrap_or_else(|| {
            clusters.push(Cluster {
                first_freq_hz: spot.freq_hz,
                latest_ts: ts,
                members: 0,
                pin_hz: None,
            });
            clusters.len() - 1
        });
        let cluster = &mut clusters[index];
        cluster.latest_ts = cluster.latest_ts.max(ts);
        cluster.members |= 1u64 << member;
        (index, cluster.members.count_ones() >= self.agree)
    }

    /// Forget clusters whose latest report is more than the window older
    /// than the newest spot seen, pins no canonical spot has refreshed for
    /// the dedupe's window plus that window, and the dedupe entries no spot
    /// that could still join a cluster can need.
    fn prune(&mut self) {
        let cutoff = self.newest_ts.saturating_sub(self.window_samples);
        self.clusters.retain(|_, clusters| {
            clusters.retain(|c| c.latest_ts >= cutoff);
            !clusters.is_empty()
        });
        // `pin` tests liveness at each report's own time. A report up to
        // `window_s` older than the newest spot can still join a cluster,
        // so a pin is kept that much past its window, as the dedupe keeps
        // its entries (`sweep`).
        let (newest_ts, keep) = (
            self.newest_ts,
            self.pin_window_samples + self.window_samples,
        );
        self.pins.retain(|_, pins| {
            pins.retain(|p| newest_ts.saturating_sub(p.latest_ts) < keep);
            !pins.is_empty()
        });
        self.dedupe.sweep(cutoff);
        self.heard_dedupe.sweep(cutoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validator::{EmissionState, SpotMode};

    const FS: f64 = 96_000.0;
    const PRIMARY: usize = 0;
    const V10DW: usize = 1;
    const V11DW: usize = 2;

    fn secs(s: u64) -> u64 {
        s * FS as u64
    }

    fn spot(call: &str, freq_hz: f64, sample_ts: u64) -> Spot {
        Spot {
            callsign: call.to_string(),
            freq_hz,
            snr_db: 12.0,
            wpm: 22.0,
            spot_type: SpotType::Cq,
            confidence: 0.5,
            emission_state: EmissionState::Confirmed,
            policy_level: SpotPolicy::Canonical,
            track_id: 1,
            sample_ts,
            rst: None,
            qrl_query: false,
            mode: SpotMode::Cw,
            baud: None,
        }
    }

    fn stage(agree: usize) -> Agreement {
        Agreement::new(
            AgreementConfig {
                members: 3,
                agree,
                freq_hz: 150.0,
                window_s: 120,
            },
            FS,
        )
    }

    fn level(published: Option<Spot>) -> Option<SpotPolicy> {
        published.map(|s| s.policy_level)
    }

    const P: Option<SpotPolicy> = Some(SpotPolicy::Permissive);
    const C: Option<SpotPolicy> = Some(SpotPolicy::Canonical);

    /// MAN-618 (AC8): every member hears W3VD bare and spots it `heard`. The
    /// first report publishes at `permissive` (a forged `canonical` level is
    /// capped too), the rest are repeats, and no report joins agreement, so
    /// W3VD is never `canonical`. A later framed `de` spot from one member
    /// still needs a second member to agree before it is `canonical`.
    #[test]
    fn man618_heard_spots_never_join_agreement() {
        let mut a = stage(2);
        let heard = |freq_hz, ts| Spot {
            spot_type: SpotType::Heard,
            ..spot("W3VD", freq_hz, ts)
        };
        let published = [
            a.offer(V10DW, heard(14_025_000.0, 0), 0),
            a.offer(V11DW, heard(14_025_010.0, secs(5)), 0),
            a.offer(PRIMARY, heard(14_025_020.0, secs(10)), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, None, None]);
        assert_eq!(published[0].as_ref().unwrap().spot_type, SpotType::Heard);
        assert_eq!(
            a.counts(),
            AgreementCounts {
                canonical: 0,
                permissive: 1,
                withheld: 2
            }
        );
        assert!(
            !a.clusters.contains_key("W3VD"),
            "a heard spot opens no cluster"
        );
        // The heard reports counted toward nothing: one member's framed
        // spot is still permissive, and a second member's makes it canonical.
        let de = |freq_hz, ts| Spot {
            spot_type: SpotType::De,
            ..spot("W3VD", freq_hz, ts)
        };
        assert_eq!(level(a.offer(V10DW, de(14_025_000.0, secs(20)), 0)), P);
        assert_eq!(level(a.offer(V11DW, de(14_025_010.0, secs(25)), 0)), C);
    }

    /// MAN-618: a heard report between two framed reports of one call from
    /// one member changes nothing. The second `de` is still a repeat, as
    /// with no heard report, and the heard report itself is covered by the
    /// `de` already published.
    #[test]
    fn man618_a_heard_report_never_reopens_a_framed_repeat() {
        let mut a = stage(2);
        let de = |ts| Spot {
            spot_type: SpotType::De,
            ..spot("W3VD", 14_025_000.0, ts)
        };
        let heard = Spot {
            spot_type: SpotType::Heard,
            ..spot("W3VD", 14_025_010.0, secs(10))
        };
        assert_eq!(level(a.offer(V10DW, de(0), 0)), P);
        assert_eq!(level(a.offer(V11DW, heard, 0)), None);
        assert_eq!(level(a.offer(V10DW, de(secs(30)), 0)), None);
    }

    /// AC1: `v10dw` and `v11dw` both spot K9JB within 150 Hz and 120 s. The
    /// first report goes out at `permissive`, the second at `canonical`,
    /// and `primary`'s later report in the same cluster publishes nothing.
    #[test]
    fn two_members_agreeing_within_150_hz_and_120_s_spot_canonically_once() {
        let mut a = stage(2);
        // Array elements are evaluated in order, so this is arrival order.
        let published = [
            a.offer(V10DW, spot("K9JB", 14_025_000.0, 0), 0),
            a.offer(V11DW, spot("K9JB", 14_025_140.0, secs(119)), 0),
            a.offer(PRIMARY, spot("K9JB", 14_025_020.0, secs(125)), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, C, None]);
        let canonical = published
            .iter()
            .flatten()
            .filter(|s| s.callsign == "K9JB" && s.policy_level == SpotPolicy::Canonical)
            .count();
        assert_eq!(canonical, 1);
        let k9jb = published[1].as_ref().expect("the canonical K9JB");
        assert_eq!(k9jb.freq_hz, 14_025_140.0, "the completing spot's fields");
        assert_eq!(
            a.counts(),
            AgreementCounts {
                canonical: 1,
                permissive: 1,
                withheld: 1
            }
        );
    }

    /// One cluster publishes `canonical` once even when its reports span
    /// two 300 Hz dedupe buckets: the third report sits in the first
    /// report's bucket and must not promote that `permissive` spot again.
    #[test]
    fn a_cluster_spanning_two_dedupe_buckets_spots_canonically_once() {
        let mut a = stage(2);
        let published = [
            a.offer(V10DW, spot("K9JB", 14_025_050.0, 0), 0),
            a.offer(V11DW, spot("K9JB", 14_025_200.0, secs(10)), 0),
            a.offer(PRIMARY, spot("K9JB", 14_024_900.0, secs(20)), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, C, None]);
        assert_eq!(a.counts().canonical, 1);
        // Past the 600 s dedupe window, a new cluster publishes again.
        assert_eq!(
            level(a.offer(PRIMARY, spot("K9JB", 14_024_900.0, secs(620)), 0)),
            P
        );
        assert_eq!(
            level(a.offer(V10DW, spot("K9JB", 14_024_950.0, secs(630)), 0)),
            C
        );
        assert_eq!(a.counts().canonical, 2);
    }

    /// A later cluster, opened after the first one is pruned but inside the
    /// 600 s dedupe window, is judged against the call's canonical spot
    /// too: it lands in the bucket that holds only the first `permissive`
    /// spot, and must not promote it.
    #[test]
    fn a_later_cluster_in_the_other_bucket_does_not_spot_canonically_again() {
        let mut a = stage(2);
        assert_eq!(level(a.offer(V10DW, spot("K9JB", 14_025_050.0, 0), 0)), P);
        assert_eq!(
            level(a.offer(V11DW, spot("K9JB", 14_025_200.0, secs(10)), 0)),
            C
        );
        // More than 120 s of silence: the first cluster is pruned.
        assert_eq!(
            level(a.offer(PRIMARY, spot("K9JB", 14_024_900.0, secs(150)), 0)),
            None
        );
        assert_eq!(
            level(a.offer(V10DW, spot("K9JB", 14_025_000.0, secs(160)), 0)),
            None
        );
        assert_eq!(a.counts().canonical, 1);
    }

    /// Codex review on PR #741: an older pin survives into a later cluster.
    /// That cluster's first canonical report (+350 Hz) is more than 300 Hz
    /// from the old pin and opens its own; its next report (+100 Hz) is
    /// near both. Judged at the old pin, it would promote that bucket's
    /// `permissive` spot to a second `canonical` one for the same cluster.
    #[test]
    fn a_cluster_keeps_the_pin_its_first_canonical_report_was_judged_at() {
        let mut a = stage(2);
        let f = |offset: f64| 14_025_000.0 + offset;
        let published = [
            a.offer(PRIMARY, spot("K9JB", f(0.0), 0), 0),
            a.offer(V10DW, spot("K9JB", f(0.0), secs(1)), 0),
            a.offer(PRIMARY, spot("K9JB", f(0.0), secs(500)), 0),
            a.offer(PRIMARY, spot("K9JB", f(200.0), secs(650)), 0),
            a.offer(V10DW, spot("K9JB", f(350.0), secs(660)), 0),
            a.offer(V11DW, spot("K9JB", f(100.0), secs(670)), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, C, None, P, C, None]);
        assert_eq!(a.counts().canonical, 2, "one per cluster");
    }

    /// A pin lives only as long as the canonical spot behind it. The first
    /// canonical K9JB (t = 1 s) has passed the 600 s window and a
    /// `permissive` spot (t = 650 s) has replaced it at its frequency, so a
    /// new cluster beside both pins must be judged at the live one (+350 Hz,
    /// t = 660 s), not promote that `permissive` spot 145 s later.
    #[test]
    fn a_pin_whose_canonical_spot_expired_steers_no_report() {
        let mut a = stage(2);
        let f = |offset: f64| 14_025_000.0 + offset;
        let published = [
            a.offer(PRIMARY, spot("K9JB", f(0.0), 0), 0),
            a.offer(V10DW, spot("K9JB", f(0.0), secs(1)), 0),
            a.offer(PRIMARY, spot("K9JB", f(0.0), secs(500)), 0),
            a.offer(PRIMARY, spot("K9JB", f(200.0), secs(650)), 0),
            a.offer(V10DW, spot("K9JB", f(350.0), secs(660)), 0),
            a.offer(PRIMARY, spot("K9JB", f(50.0), secs(800)), 0),
            a.offer(V10DW, spot("K9JB", f(60.0), secs(805)), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, C, None, P, C, None, None]);
        assert_eq!(a.counts().canonical, 2);
    }

    /// The same defect when the cluster's first canonical report is judged
    /// at an older pin: a later report 460 Hz from that pin, but 280 Hz from
    /// the cluster's canonical spot, must not promote its own bucket's
    /// `permissive` spot.
    #[test]
    fn a_cluster_judged_at_an_older_pin_spots_canonically_once() {
        let mut a = stage(2);
        assert_eq!(level(a.offer(PRIMARY, spot("K9JB", 14_024_530.0, 0), 0)), P);
        assert_eq!(
            level(a.offer(V10DW, spot("K9JB", 14_024_540.0, secs(5)), 0)),
            C
        );
        // A new cluster after the first is pruned: 320 Hz from the pin.
        assert_eq!(
            level(a.offer(PRIMARY, spot("K9JB", 14_024_860.0, secs(200)), 0)),
            P
        );
        // Agreement, judged at the older pin; 6.5 dB louder, so it re-spots.
        let louder = Spot {
            snr_db: 18.5,
            ..spot("K9JB", 14_024_720.0, secs(205))
        };
        assert_eq!(level(a.offer(V10DW, louder, 0)), C);
        assert_eq!(
            level(a.offer(V11DW, spot("K9JB", 14_025_000.0, secs(210)), 0)),
            None
        );
        assert_eq!(a.counts().canonical, 2);
    }

    /// A cluster judged at an older pin publishes `canonical` once that
    /// pin's spot has passed the 600 s window, 400 Hz from the pin. A new
    /// cluster at the published spot's own frequency must be judged against
    /// that spot, not publish K9JB at 14,025,400 Hz again 129 s later.
    #[test]
    fn a_new_cluster_at_a_published_spot_is_judged_against_it() {
        let mut a = stage(2);
        let f = |offset: f64| 14_025_000.0 + offset;
        let mut published = vec![
            a.offer(PRIMARY, spot("K9JB", f(0.0), 0), 0),
            a.offer(V10DW, spot("K9JB", f(0.0), secs(1)), 0),
            a.offer(PRIMARY, spot("K9JB", f(290.0), secs(200)), 0),
            a.offer(V10DW, spot("K9JB", f(290.0), secs(201)), 0),
        ];
        for t in [320, 440, 560, 602] {
            published.push(a.offer(PRIMARY, spot("K9JB", f(400.0), secs(t)), 0));
        }
        // 120 s of silence prunes that cluster; a new one opens at +400 Hz.
        published.push(a.offer(PRIMARY, spot("K9JB", f(400.0), secs(730)), 0));
        published.push(a.offer(V10DW, spot("K9JB", f(400.0), secs(731)), 0));
        let levels: Vec<_> = published.into_iter().map(level).collect();
        assert_eq!(levels, [P, C, None, None, None, None, None, C, None, None]);
        assert_eq!(a.counts().canonical, 2);
    }

    /// A cluster between two live pins is judged at the more recent one.
    /// Judged at the older pin (+0 Hz, t = 0), it would publish `canonical`
    /// at t = 601 s, 160 Hz and 301 s from the canonical spot at +400 Hz.
    #[test]
    fn a_cluster_between_two_pins_is_judged_at_the_newer_one() {
        let mut a = stage(2);
        let f = |offset: f64| 14_025_000.0 + offset;
        let mut published = vec![
            a.offer(PRIMARY, spot("K9JB", f(0.0), 0), 0),
            a.offer(V10DW, spot("K9JB", f(0.0), 0), 0),
            a.offer(PRIMARY, spot("K9JB", f(400.0), secs(299)), 0),
            a.offer(V10DW, spot("K9JB", f(400.0), secs(300)), 0),
            a.offer(PRIMARY, spot("K9JB", f(240.0), secs(310)), 0),
            a.offer(V10DW, spot("K9JB", f(240.0), secs(311)), 0),
        ];
        for t in [420, 530, 601] {
            published.push(a.offer(PRIMARY, spot("K9JB", f(240.0), secs(t)), 0));
        }
        let levels: Vec<_> = published.into_iter().map(level).collect();
        assert_eq!(levels, [P, C, P, C, None, None, None, None, None]);
        assert_eq!(a.counts().canonical, 2);
    }

    /// A cluster whose pin's canonical spot has passed the 600 s window
    /// picks a pin again. Cluster K (+100 Hz) is pinned at +0 Hz; cluster L
    /// (+400 Hz) publishes `canonical` after that pin expires; K's next
    /// report (+250 Hz) must be judged at L's spot, in its 300 Hz bucket,
    /// not publish `canonical` again 5 s later at the expired pin.
    #[test]
    fn a_cluster_whose_pin_expired_picks_a_live_one() {
        let mut a = stage(2);
        let f = |offset: f64| 14_025_000.0 + offset;
        let published = [
            a.offer(PRIMARY, spot("K9JB", f(0.0), 0), 0),
            a.offer(V10DW, spot("K9JB", f(0.0), secs(1)), 0),
            a.offer(PRIMARY, spot("K9JB", f(100.0), secs(500)), 0),
            a.offer(V10DW, spot("K9JB", f(250.0), secs(505)), 0),
            a.offer(PRIMARY, spot("K9JB", f(400.0), secs(560)), 0),
            a.offer(V10DW, spot("K9JB", f(400.0), secs(610)), 0),
            a.offer(V11DW, spot("K9JB", f(250.0), secs(615)), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, C, None, None, P, C, None]);
        assert_eq!(a.counts().canonical, 2);
    }

    /// Self-review: a report that arrives late is judged against the pins
    /// live at its own sample time. Another call's spot at 603 s would
    /// otherwise expire the canonical K9JB's pin (2 s) before the late
    /// report (590 s, 588 s after that spot) promotes the `permissive`
    /// K9JB at +200 Hz.
    #[test]
    fn a_late_report_meets_the_pin_live_at_its_own_time() {
        let mut a = stage(2);
        let f = |offset: f64| 14_025_000.0 + offset;
        let published = [
            a.offer(PRIMARY, spot("K9JB", f(200.0), 0), 0),
            a.offer(PRIMARY, spot("K9JB", f(0.0), secs(1)), 0),
            a.offer(V10DW, spot("K9JB", f(0.0), secs(2)), 0),
            a.offer(PRIMARY, spot("K9JB", f(200.0), secs(500)), 0),
            a.offer(PRIMARY, spot("N0CALL", 7_025_000.0, secs(603)), 0),
            a.offer(V10DW, spot("K9JB", f(200.0), secs(590)), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, P, C, None, P, None]);
        assert_eq!(a.counts().canonical, 1);
    }

    /// Self-review: a late canonical spot (50 s) that promotes a newer
    /// `permissive` entry (100 s) is stored by the dedupe at 100 s, so its
    /// pin lives as long as that entry and still steers the +250 Hz
    /// cluster at 660 s.
    #[test]
    fn a_late_canonical_spot_pins_the_time_the_dedupe_stored() {
        let mut a = stage(2);
        let f = |offset: f64| 14_025_000.0 + offset;
        let published = [
            a.offer(PRIMARY, spot("K9JB", f(250.0), secs(90)), 0),
            a.offer(V11DW, spot("K9JB", f(0.0), secs(100)), 0),
            a.offer(V10DW, spot("K9JB", f(50.0), secs(50)), 0),
            a.offer(PRIMARY, spot("K9JB", f(250.0), secs(600)), 0),
            a.offer(V10DW, spot("K9JB", f(250.0), secs(660)), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, P, C, None, None]);
        assert_eq!(a.counts().canonical, 1);
    }

    /// Self-review: of two live pins, the one in the report's own 300 Hz
    /// bucket. The +140 Hz cluster shares a bucket with the 25 dB canonical
    /// spot at +0 Hz; judged at the newer 10 dB one at +400 Hz, its 17 dB
    /// report would re-spot `canonical`.
    #[test]
    fn a_pin_in_the_reports_own_bucket_comes_first() {
        let mut a = stage(2);
        let f = |offset: f64| 14_025_000.0 + offset;
        let s = |hz: f64, t: u64, snr_db: f32| Spot {
            snr_db,
            ..spot("K9JB", hz, t)
        };
        let published = [
            a.offer(PRIMARY, s(f(0.0), 0, 25.0), 0),
            a.offer(V10DW, s(f(0.0), secs(1), 25.0), 0),
            a.offer(PRIMARY, s(f(400.0), secs(200), 10.0), 0),
            a.offer(V10DW, s(f(400.0), secs(201), 10.0), 0),
            a.offer(PRIMARY, s(f(140.0), secs(250), 17.0), 0),
            a.offer(V10DW, s(f(140.0), secs(251), 17.0), 0),
        ];
        let levels: Vec<_> = published.iter().cloned().map(level).collect();
        assert_eq!(levels, [P, C, P, C, None, None]);
        assert_eq!(a.counts().canonical, 2);
    }

    /// AC2: a call only `v11dw` spots is published at `permissive` and
    /// never at `canonical`, also once the dedupe window has passed.
    #[test]
    fn a_call_one_member_spots_stays_permissive() {
        let mut a = stage(2);
        let first = level(a.offer(V11DW, spot("W6RIF", 14_005_000.0, 0), 0));
        let later = level(a.offer(V11DW, spot("W6RIF", 14_005_000.0, secs(700)), 0));
        assert_eq!((first, later), (P, P));
        assert_eq!(a.counts().canonical, 0);
    }

    /// AC2: agreement counts distinct members; a member's own repeat is
    /// not a second opinion.
    #[test]
    fn the_same_member_twice_is_not_agreement() {
        let mut a = stage(2);
        assert_eq!(level(a.offer(V11DW, spot("W6RIF", 14_005_000.0, 0), 0)), P);
        let again = spot("W6RIF", 14_005_010.0, secs(10));
        assert_eq!(level(a.offer(V11DW, again.clone(), 0)), None);
        // Louder by the dedupe's SNR margin: re-published, still permissive.
        let louder = Spot {
            snr_db: 20.0,
            sample_ts: secs(20),
            ..again
        };
        assert_eq!(level(a.offer(V11DW, louder, 0)), P);
        assert_eq!(a.counts().canonical, 0);
        // A second member completes the agreement.
        assert_eq!(
            level(a.offer(V10DW, spot("W6RIF", 14_005_000.0, secs(30)), 0)),
            C
        );
    }

    /// AC2: 150 Hz and exactly 120 s agree; 150.1 Hz, or 120 s plus one
    /// sample, do not.
    #[test]
    fn agreement_bounds_are_inclusive() {
        let mut a = stage(2);
        assert_eq!(level(a.offer(V10DW, spot("K9JB", 14_025_000.0, 0), 0)), P);
        assert_eq!(
            level(a.offer(V11DW, spot("K9JB", 14_025_150.0, secs(120)), 0)),
            C
        );

        let mut a = stage(2);
        assert_eq!(level(a.offer(V10DW, spot("K9JB", 14_025_000.0, 0), 0)), P);
        // A different 300 Hz dedupe bucket and more than one channel away,
        // so the report publishes, at `permissive`.
        assert_eq!(
            level(a.offer(V11DW, spot("K9JB", 14_025_150.1, secs(10)), 0)),
            P
        );
        assert_eq!(a.counts().canonical, 0);

        let mut a = stage(2);
        assert_eq!(level(a.offer(V10DW, spot("K9JB", 14_025_000.0, 0), 0)), P);
        assert_ne!(
            level(a.offer(V11DW, spot("K9JB", 14_025_000.0, secs(120) + 1), 0)),
            C
        );
        assert_eq!(a.counts().canonical, 0);
    }

    /// AC2: the member's own level caps the agreed level, so W1AW, which
    /// every validator stamps `permissive` (MAN-635), stays there.
    #[test]
    fn w1aw_stays_permissive_after_agreement() {
        let mut a = stage(2);
        let w1aw = |ts| Spot {
            policy_level: SpotPolicy::Permissive,
            ..spot("W1AW", 14_047_500.0, ts)
        };
        assert_eq!(level(a.offer(V10DW, w1aw(0), 0)), P);
        assert_eq!(level(a.offer(V11DW, w1aw(secs(5)), 0)), None);
        assert_eq!(level(a.offer(PRIMARY, w1aw(secs(9)), 0)), None);
        assert_eq!(a.counts().canonical, 0);
    }

    #[test]
    fn agree_three_needs_three_members() {
        let mut a = stage(3);
        assert_eq!(level(a.offer(V10DW, spot("K9JB", 14_025_000.0, 0), 0)), P);
        assert_eq!(
            level(a.offer(V11DW, spot("K9JB", 14_025_000.0, secs(5)), 0)),
            None
        );
        assert_eq!(
            level(a.offer(PRIMARY, spot("K9JB", 14_025_000.0, secs(9)), 0)),
            C
        );
    }

    /// After a canonical K9JB, a new cluster 300 s later is withheld at
    /// `permissive` (below the stored level) and at `canonical` (a repeat
    /// inside the 600 s dedupe window).
    #[test]
    fn a_later_cluster_inside_the_dedupe_window_publishes_nothing_new() {
        let mut a = stage(2);
        assert_eq!(level(a.offer(V10DW, spot("K9JB", 14_025_000.0, 0), 0)), P);
        assert_eq!(
            level(a.offer(V11DW, spot("K9JB", 14_025_000.0, secs(10)), 0)),
            C
        );
        assert_eq!(
            level(a.offer(V10DW, spot("K9JB", 14_025_000.0, secs(300)), 0)),
            None
        );
        assert_eq!(
            level(a.offer(V11DW, spot("K9JB", 14_025_000.0, secs(310)), 0)),
            None
        );
        assert_eq!(a.counts().canonical, 1);
    }

    /// A member's report older than the cluster's latest, but inside the
    /// window, still joins it and completes agreement.
    #[test]
    fn spots_out_of_time_order_join_their_cluster() {
        let mut a = stage(2);
        assert_eq!(
            level(a.offer(V11DW, spot("K9JB", 14_025_000.0, secs(100)), 0)),
            P
        );
        let late = a
            .offer(V10DW, spot("K9JB", 14_025_050.0, secs(50)), 0)
            .expect("the agreeing report publishes");
        assert_eq!(late.policy_level, SpotPolicy::Canonical);
        assert_eq!(late.sample_ts, secs(50));
    }

    #[test]
    fn expired_clusters_are_pruned() {
        let mut a = stage(2);
        assert_eq!(level(a.offer(V10DW, spot("K9JB", 14_025_000.0, 0), 0)), P);
        assert!(a.clusters.contains_key("K9JB"));
        assert_eq!(
            level(a.offer(V10DW, spot("N0CALL", 7_025_000.0, secs(120)), 0)),
            P
        );
        assert!(a.clusters.contains_key("K9JB"), "exactly the window: kept");
        assert_eq!(
            level(a.offer(V10DW, spot("N0CALL", 7_025_000.0, secs(120) + 1), 0)),
            None
        );
        assert!(!a.clusters.contains_key("K9JB"), "past the window: pruned");
        assert_eq!(a.clusters.len(), 1);
    }

    /// Several inputs: a report heard on another input of the same call is
    /// still a second member's opinion, but the dedupe keeps the
    /// cross-input rule for the published stream.
    #[test]
    fn the_input_reaches_the_dedupe() {
        let mut a = stage(2);
        assert_eq!(level(a.offer(V10DW, spot("K9JB", 14_025_000.0, 0), 1)), P);
        let agreed = a
            .offer(V11DW, spot("K9JB", 14_025_000.0, secs(1)), 1)
            .expect("same input: a promotion");
        assert_eq!(agreed.policy_level, SpotPolicy::Canonical);
        assert_eq!(
            level(a.offer(PRIMARY, spot("K9JB", 14_025_000.0, secs(2)), 0)),
            None,
            "a canonical copy from another input is a cross-input duplicate"
        );
    }

    #[test]
    #[should_panic(expected = "agree = 4 must be between 1 and 3")]
    fn agree_above_the_member_count_is_refused() {
        let _ = stage(4);
    }

    #[test]
    #[should_panic(expected = "member 3 is outside an ensemble of 3")]
    fn an_unknown_member_is_refused() {
        let mut a = stage(2);
        let _ = a.offer(3, spot("K9JB", 14_025_000.0, 0), 0);
    }
}
