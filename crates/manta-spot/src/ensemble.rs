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
//! - The first report of a call offered to the dedupe at `canonical` pins
//!   that frequency. The dedupe judges every later report of the call
//!   within `2 × freq_hz` of the pin (the widest span one cluster covers)
//!   at the pin, so a report in another 300 Hz dedupe bucket cannot
//!   promote that bucket's earlier `permissive` spot to a second
//!   `canonical` one. The repeat, SNR-improvement and window rules still
//!   apply against the pinned spot. A pin no report has used for the
//!   dedupe's 600 s window is dropped.
//! - Clusters whose latest report is more than `window_s` older than the
//!   newest spot seen are pruned.
//!
//! The spot that completes agreement is the one published (plan decision
//! D8): a live stream cannot wait to learn which member copies a call most.
//! Callers offer spots in member order within each batch, so the output is
//! deterministic for a deterministic input.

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
}

/// Where the dedupe judges a call's reports once one was offered to it at
/// `canonical`.
struct Pin {
    freq_hz: f64,
    /// The latest sample time of a report judged at this pin.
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
    /// Per call, the frequencies its canonical reports are judged at.
    pins: BTreeMap<String, Vec<Pin>>,
    pin_window_samples: u64,
    newest_ts: u64,
    dedupe: Dedupe,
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
        let agreed = self.join(member, &spot);
        let level = if agreed {
            SpotPolicy::Canonical
        } else {
            SpotPolicy::Permissive
        }
        .min(spot.policy_level);
        let dedupe_freq_hz = self.pin(&spot, level);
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
            SpotPolicy::Canonical => self.counts.canonical += 1,
            SpotPolicy::Permissive => self.counts.permissive += 1,
        }
        spot.policy_level = level;
        Some(spot)
    }

    /// What the stage has published and withheld so far.
    pub fn counts(&self) -> AgreementCounts {
        self.counts
    }

    /// The frequency the dedupe judges `spot` at: the call's pin within
    /// `2 × freq_hz`, refreshed, or else the spot's own, which becomes a pin
    /// when `level` is `canonical`. A canonical report is either published
    /// or withheld against an in-window canonical spot near its frequency
    /// (nothing ranks above `canonical`), so pinning it is safe either way.
    fn pin(&mut self, spot: &Spot, level: SpotPolicy) -> f64 {
        let span_hz = 2.0 * self.freq_hz;
        let ts = spot.sample_ts;
        if let Some(pin) = self.pins.get_mut(&spot.callsign).and_then(|pins| {
            pins.iter_mut()
                .find(|p| (spot.freq_hz - p.freq_hz).abs() <= span_hz)
        }) {
            pin.latest_ts = pin.latest_ts.max(ts);
            return pin.freq_hz;
        }
        if level == SpotPolicy::Canonical {
            self.pins
                .entry(spot.callsign.clone())
                .or_default()
                .push(Pin {
                    freq_hz: spot.freq_hz,
                    latest_ts: ts,
                });
        }
        spot.freq_hz
    }

    /// Record `member`'s report of `spot` in its cluster, opening one when
    /// none matches, and say whether the cluster now holds enough members.
    fn join(&mut self, member: usize, spot: &Spot) -> bool {
        let (freq_hz, window) = (self.freq_hz, self.window_samples);
        let ts = spot.sample_ts;
        let clusters = self.clusters.entry(spot.callsign.clone()).or_default();
        let found = clusters.iter_mut().find(|c| {
            (spot.freq_hz - c.first_freq_hz).abs() <= freq_hz && ts.abs_diff(c.latest_ts) <= window
        });
        let cluster = match found {
            Some(cluster) => cluster,
            None => {
                clusters.push(Cluster {
                    first_freq_hz: spot.freq_hz,
                    latest_ts: ts,
                    members: 0,
                });
                clusters.last_mut().expect("a cluster was just pushed")
            }
        };
        cluster.latest_ts = cluster.latest_ts.max(ts);
        cluster.members |= 1u64 << member;
        cluster.members.count_ones() >= self.agree
    }

    /// Forget clusters whose latest report is more than the window older
    /// than the newest spot seen, pins unused for the dedupe's window, and
    /// the dedupe entries no spot that could still join a cluster can need.
    fn prune(&mut self) {
        let cutoff = self.newest_ts.saturating_sub(self.window_samples);
        self.clusters.retain(|_, clusters| {
            clusters.retain(|c| c.latest_ts >= cutoff);
            !clusters.is_empty()
        });
        let pin_cutoff = self.newest_ts.saturating_sub(self.pin_window_samples);
        self.pins.retain(|_, pins| {
            pins.retain(|p| p.latest_ts >= pin_cutoff);
            !pins.is_empty()
        });
        self.dedupe.sweep(cutoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::SpotType;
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
