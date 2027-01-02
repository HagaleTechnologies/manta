//! One broadcast channel of validated spots, fanned out to the telnet and
//! JSON/WebSocket servers. ARCHITECTURE §7: "Both servers are thin fan-out
//! consumers of one broadcast channel; slow clients are disconnected,
//! never back-pressure the pipeline." A `tokio::sync::broadcast` channel
//! gives us that for free: `publish` never blocks the (synchronous)
//! decode pipeline, and a subscriber that falls too far behind gets
//! `RecvError::Lagged` instead of stalling the sender -- callers should
//! treat `Lagged` as "disconnect this client," not "catch up."
//!
//! Telnet and the RBN uplink read [`SpotBus::subscribe`], canonical spots
//! only (MAN-301, MAN-635). The JSON stream reads
//! [`SpotBus::subscribe_json`], which carries each spot at or above
//! `[server] json_spot_policy` plus, with `[rbn_compare]` enabled, each
//! `spotGrade` record in publish order. With no grades published and the
//! default canonical policy, the JSON channel carries exactly the spots
//! [`SpotBus::subscribe`] carries.
//! FT8/FT4 spots decoded from the IQ streams (MAN-323,
//! [`SpotBus::publish_ftx`]) are JSON-only records too: they share the
//! stream's `seq` and resume history and never reach telnet or the uplink.
//!
//! Another channel carries relayed spots (MAN-320) to the RBN uplink only:
//! [`SpotBus::publish_relay`] / [`SpotBus::subscribe_relay`]. Telnet, the
//! JSON stream and the live-state stream never read it, so another local
//! program's spots never appear on manta's own outputs.
//!
//! MAN-635: CW spots carry an admission level ([`SpotPolicy`]). Telnet,
//! the RBN uplink, live RBN comparison and PSKReporter read canonical spots
//! only; the JSON stream carries spots at or above `[server]
//! json_spot_policy` (canonical by default); local WSJT-X reads every
//! admitted spot through [`SpotBus::subscribe_permissive`].

use crate::relay::RelaySpot;
use crate::spot_message::FtxSpot;
use manta_spot::{Spot, SpotMode, SpotPolicy, SpotType};
use std::collections::{HashMap, VecDeque};
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};
use tokio::sync::broadcast;

/// Bounds how many unconsumed spots a subscriber may lag behind before
/// it starts missing spots (and its next `recv()` returns `Lagged`).
const CHANNEL_CAPACITY: usize = 1024;

/// MAN-324: the live-state channel's capacity -- how many records a live
/// subscriber may fall behind before it is disconnected. Larger than the
/// spot channels' because the live stream carries roughly 290 times the
/// spot rate (docs/DECISIONS/2026-10-12-man324-live-state-stream.md).
pub const LIVE_CHANNEL_CAPACITY: usize = 4096;

/// Default `[server].history_minutes` (MAN-93).
pub const DEFAULT_HISTORY_MINUTES: u32 = 30;
/// Largest accepted `[server].history_minutes`: one day.
pub const MAX_HISTORY_MINUTES: u32 = 1440;
/// Keep at least this many newest publications, even on quiet bands.
/// Also the minimum number of JSON resume records, including grades.
pub const MIN_HISTORY_SPOTS: usize = 50;
/// Bound history memory and the size of one telnet replay.
/// Also bounds JSON resume history, counting spots and grades together.
pub const MAX_HISTORY_SPOTS: usize = 10_000;

/// Bounds how many distinct callsigns `occurrence_counts` tracks at once
/// (MAN-62). `docs/DECISIONS/2026-09-02-man23-threat-model.md` finding 2
/// already accepts, as inherent to OpenHPSDR/Hermes having no
/// cryptographic framing, that a source able to spoof the HPSDR input can
/// inject fabricated-but-decodable CW -- an unbounded sequence of distinct
/// SYNTHETIC callsigns from that source would otherwise grow this map for
/// the life of the process, with no bound tied to real-world callsign
/// space at all. Real over-the-air traffic, even an unusually busy
/// multi-band contest weekend, plausibly logs on the order of a few
/// thousand distinct callsigns in one session -- 20,000 is generous
/// headroom over any realistic legitimate count while still bounding
/// memory to a small, fixed footprint against adversarial input.
const MAX_OCCURRENCE_ENTRIES: usize = 20_000;

/// One published spot plus its occurrence count *at the moment it was
/// published* -- captured here, not recomputed by a subscriber later, so
/// a subscriber applying an occurrence-based filter (e.g. the telnet
/// server's `set dx filter unique > n`) sees the count each spot actually
/// had when it was published, not whatever the running total has grown to
/// by the time a lagging subscriber gets around to draining it. Querying
/// `SpotBus` for the "current" count of a callsign at filter-evaluation
/// time is exactly the bug this type exists to make impossible to
/// reintroduce: two back-to-back publications for the same callsign would
/// otherwise both observe the *later* count.
#[derive(Debug, Clone)]
pub struct BusSpot {
    pub spot: Spot,
    pub occurrence_count: u32,
}

/// One item on the JSON stream's channel (MAN-301): a spot, or one already
/// serialised `spotGrade` line, written to clients verbatim.
#[derive(Debug, Clone)]
pub enum JsonItem {
    Spot {
        seq: u64,
        spot: BusSpot,
        /// The line this spot was first rendered as, shared by the live
        /// broadcast and the resume history (MAN-137): a replay resends it
        /// byte for byte, even after a `cty.dat` swap (MAN-316) changed
        /// what a fresh rendering would say.
        rendered: Arc<OnceLock<Arc<str>>>,
    },
    Grade {
        seq: u64,
        line: Arc<str>,
    },
    /// MAN-323: one FT8/FT4 spot, rendered as a 29-key spot line. JSON
    /// stream only; `rendered` works as for [`JsonItem::Spot`].
    Ftx {
        seq: u64,
        spot: FtxSpot,
        rendered: Arc<OnceLock<Arc<str>>>,
    },
    /// MAN-324: one serialized live-state record, sent verbatim. Only ever
    /// on the live channel, never on the spot stream's.
    Live(Arc<str>),
}

/// Bounded, LRU-on-touch tracker for `SpotBus::occurrence_counts` (MAN-62).
/// Each entry carries the callsign's running count plus a monotonic
/// `last_touched` tick, bumped on every publish for that callsign
/// (whether it's a fresh key or an existing one). Once at
/// `MAX_OCCURRENCE_ENTRIES` capacity, inserting a genuinely NEW callsign
/// evicts whichever tracked callsign has gone longest untouched -- a real,
/// currently-active station keeps getting touched (and so stays
/// protected), while adversarial synthetic callsigns that each appear
/// once and never again are exactly what gets evicted first under
/// sustained flood pressure. The eviction scan is O(capacity), but only
/// runs on the rare "insert while full" path, never on an ordinary
/// touch -- deliberately simple over a doubly-linked-list LRU, since
/// eviction pressure here is inherently rare (real callsign cardinality
/// sits far under capacity; sustained floods are the exception, not the
/// steady state).
///
/// Keyed on `(callsign, mode)` (MAN-322 D9): each telnet listener serves
/// one mode, so `set dx filter unique` counts a call's occurrences in that
/// listener's own mode.
struct OccurrenceTracker {
    counts: HashMap<(String, SpotMode), (u32, u64)>,
    next_touch: u64,
}

impl OccurrenceTracker {
    fn new() -> Self {
        Self {
            counts: HashMap::new(),
            next_touch: 0,
        }
    }

    /// Records one occurrence of `callsign` in `mode` and returns its new
    /// count.
    fn touch(&mut self, callsign: &str, mode: SpotMode) -> u32 {
        self.next_touch += 1;
        let touch = self.next_touch;
        let key = (callsign.to_string(), mode);
        if let Some(entry) = self.counts.get_mut(&key) {
            entry.0 += 1;
            entry.1 = touch;
            return entry.0;
        }
        if self.counts.len() >= MAX_OCCURRENCE_ENTRIES {
            if let Some(lru_key) = self
                .counts
                .iter()
                .min_by_key(|(_, (_, last_touched))| *last_touched)
                .map(|(key, _)| key.clone())
            {
                self.counts.remove(&lru_key);
            }
        }
        self.counts.insert(key, (1, touch));
        1
    }
}

impl JsonItem {
    /// Per-session stream position; live-state records have none.
    pub fn seq(&self) -> Option<u64> {
        match self {
            Self::Spot { seq, .. } | Self::Grade { seq, .. } | Self::Ftx { seq, .. } => Some(*seq),
            Self::Live(_) => None,
        }
    }
}

trait Aged {
    fn heard_ts(&self) -> u64;
}
impl Aged for BusSpot {
    fn heard_ts(&self) -> u64 {
        self.spot.sample_ts
    }
}
struct StreamRecord {
    heard_ts: u64,
    item: JsonItem,
}
impl Aged for StreamRecord {
    fn heard_ts(&self) -> u64 {
        self.heard_ts
    }
}
struct StreamHistory {
    records: History<StreamRecord>,
    last_seq: u64,
}

/// In-window ceiling evictions in the independent telnet and JSON histories.
pub struct PublishOutcome {
    pub history_truncated: usize,
    pub stream_history_truncated: usize,
}

/// Whether a resume request can recover every missing record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    NoRequest,
    Resumed,
    Gap,
    Reset,
}

/// Classify a cursor against the snapshot and the retained history (MAN-137).
pub fn resume_outcome(
    session_matches: bool,
    since: Option<u64>,
    upto: u64,
    history_from: u64,
) -> ResumeOutcome {
    match since {
        None => ResumeOutcome::NoRequest,
        Some(n) if !session_matches || n > upto => ResumeOutcome::Reset,
        Some(n) if n < history_from.saturating_sub(1) => ResumeOutcome::Gap,
        Some(_) => ResumeOutcome::Resumed,
    }
}

/// One atomic resume decision and its retained records, in send order.
pub struct Resume {
    pub outcome: ResumeOutcome,
    pub history_from: u64,
    pub records: Vec<JsonItem>,
}

struct History<T> {
    entries: VecDeque<T>,
    /// Highest heard timestamp ever published; late entries cannot rewind it.
    newest_sample_ts: u64,
}

impl<T: Aged> History<T> {
    fn push(&mut self, entry: T, window_samples: u64) -> usize {
        self.newest_sample_ts = self.newest_sample_ts.max(entry.heard_ts());
        self.entries.push_back(entry);
        let mut truncated = 0;
        while self.entries.len() > MIN_HISTORY_SPOTS {
            let front = self.entries.front().expect("history is nonempty");
            let in_window =
                self.newest_sample_ts.saturating_sub(front.heard_ts()) <= window_samples;
            let over_ceiling = self.entries.len() > MAX_HISTORY_SPOTS;
            // Zero restores the old count-only history even for equal timestamps.
            if window_samples != 0 && in_window && !over_ceiling {
                break;
            }
            if over_ceiling && in_window && window_samples != 0 {
                truncated += 1;
            }
            self.entries.pop_front();
        }
        truncated
    }
}

pub struct SpotBus {
    /// Canonical spots: telnet, RBN uplink, live RBN comparison and
    /// PSKReporter (MAN-635).
    tx: broadcast::Sender<BusSpot>,
    /// MAN-635: every admitted spot, canonical or permissive: local WSJT-X.
    permissive_tx: broadcast::Sender<BusSpot>,
    /// MAN-635: the lowest admission level the JSON stream carries
    /// (`[server] json_spot_policy`). Canonical by default.
    json_policy: SpotPolicy,
    json_tx: broadcast::Sender<JsonItem>,
    /// MAN-324: the live-state stream's own channel.
    live_tx: broadcast::Sender<JsonItem>,
    /// MAN-320: relayed spots, read by the RBN uplink only.
    relay_tx: broadcast::Sender<RelaySpot>,
    epoch: SystemTime,
    session_nonce: u128,
    sample_rate_hz: f64,
    recent: Mutex<History<BusSpot>>,
    stream: Mutex<StreamHistory>,
    history_minutes: u32,
    window_samples: u64,
    occurrence_counts: Mutex<OccurrenceTracker>,
}

impl SpotBus {
    /// `epoch` is the wall-clock instant corresponding to `sample_ts == 0`
    /// in the decode pipeline (session start); `sample_rate_hz` converts a
    /// spot's sample-count timestamp to elapsed seconds since `epoch`.
    /// `epoch` must always be a genuine wall-clock instant -- it feeds
    /// `unix_ts_for`, which becomes the JSON stream's `timestamp` and the
    /// telnet stream's RBN Zulu time, both observed by real clients as
    /// "when this was heard." `session_nonce` is a SEPARATE concern: an
    /// opaque value used only for spot-`id` uniqueness (see
    /// `session_nonce()`). Deliberately two parameters, not one derived
    /// from the other -- an earlier version derived both from the same
    /// value (a content hash of the replayed file, for deterministic
    /// reruns), which produced a technically-unique but *fabricated*
    /// wall-clock timestamp with no relation to real time. Don't
    /// reconflate them.
    pub fn new(sample_rate_hz: f64, epoch: SystemTime, session_nonce: u128) -> Self {
        let (tx, _rx) = broadcast::channel(CHANNEL_CAPACITY);
        let (permissive_tx, _permissive_rx) = broadcast::channel(CHANNEL_CAPACITY);
        let (json_tx, _json_rx) = broadcast::channel(CHANNEL_CAPACITY);
        let (live_tx, _live_rx) = broadcast::channel(LIVE_CHANNEL_CAPACITY);
        let (relay_tx, _relay_rx) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            tx,
            permissive_tx,
            json_policy: SpotPolicy::Canonical,
            json_tx,
            live_tx,
            relay_tx,
            epoch,
            session_nonce,
            sample_rate_hz,
            recent: Mutex::new(History {
                entries: VecDeque::with_capacity(MIN_HISTORY_SPOTS),
                newest_sample_ts: 0,
            }),
            stream: Mutex::new(StreamHistory {
                records: History {
                    entries: VecDeque::with_capacity(MIN_HISTORY_SPOTS),
                    newest_sample_ts: 0,
                },
                last_seq: 0,
            }),
            history_minutes: DEFAULT_HISTORY_MINUTES,
            window_samples: 0,
            occurrence_counts: Mutex::new(OccurrenceTracker::new()),
        }
        .with_history_minutes(DEFAULT_HISTORY_MINUTES)
    }

    /// Retain the heard-time window plus the floor, up to the ceiling.
    /// Config bounds minutes to 0..=MAX_HISTORY_MINUTES; larger values saturate.
    pub fn with_history_minutes(mut self, minutes: u32) -> Self {
        self.history_minutes = minutes;
        self.window_samples =
            (f64::from(self.history_minutes()) * 60.0 * self.sample_rate_hz).ceil() as u64;
        self
    }

    pub fn history_minutes(&self) -> u32 {
        self.history_minutes
    }

    /// MAN-635: the lowest admission level the JSON stream (raw TCP,
    /// WebSocket and resume alike) carries. A spot below it takes no
    /// sequence number and no JSON history slot.
    pub fn with_json_policy(mut self, policy: SpotPolicy) -> Self {
        self.json_policy = policy;
        self
    }

    /// Publishes one validated spot to the subscribers its admission level
    /// reaches (MAN-635). [`SpotBus::subscribe_permissive`] (local WSJT-X)
    /// gets every spot. [`SpotBus::subscribe`] and the `sh/dx` history get
    /// canonical spots only, so a W1AW spot never reaches them. The JSON
    /// stream, live and resume, gets a spot at or above `[server]
    /// json_spot_policy`, and only such a spot takes a `seq`. No-op
    /// (not an error) when there are zero subscribers -- a spot server
    /// with no connected clients is the common case, not a failure.
    /// Returns ceiling evictions still inside the window, for the caller to count.
    /// Ordinary window ageing and zero-minute count-only eviction are not loss.
    pub fn publish(&self, spot: Spot) -> PublishOutcome {
        // MAN-635: canonical outputs (telnet live and `sh/dx` history, the
        // RBN uplink, live RBN comparison, PSKReporter) see canonical spots
        // only; the JSON stream applies its configured policy; the
        // permissive subscription (local WSJT-X) sees every admitted spot.
        // MAN-618: a `heard` spot is permissive whatever level it carries,
        // so no canonical output ever receives one (defence in depth: the
        // validator already caps it).
        let level = if spot.spot_type == SpotType::Heard {
            SpotPolicy::Permissive
        } else {
            spot.policy_level
        };
        let canonical = level >= SpotPolicy::Canonical;
        let to_json = level >= self.json_policy;
        // Increment and read back under one lock acquisition -- this *is*
        // the fix: the occurrence count a spot carries is fixed at the
        // instant of this publish, before any subscriber can observe it.
        let occurrence_count = {
            let mut counts = lock_recovering(&self.occurrence_counts);
            counts.touch(&spot.callsign, spot.mode)
        };
        let bus_spot = BusSpot {
            spot,
            occurrence_count,
        };
        let truncated = if canonical {
            let mut recent = lock_recovering(&self.recent);
            // `recent` retains the SAME occurrence_count as the live
            // broadcast, not just the bare Spot -- otherwise a caller
            // replaying history (`sh/dx`) has no way to apply the same
            // occurrence-based filter the live stream already honors, and
            // a spot suppressed live could leak through history replay,
            // uncounted (round-11 review finding).
            recent.push(bus_spot.clone(), self.window_samples)
        } else {
            0
        };
        // Seq assignment, history push and nonblocking send share one lock.
        // Subscribe snapshots under this same lock: replay ends exactly where
        // the receiver starts. No other lock is acquired while this is held.
        let stream_history_truncated = if to_json {
            let mut stream = lock_recovering(&self.stream);
            stream.last_seq += 1;
            let item = JsonItem::Spot {
                seq: stream.last_seq,
                spot: bus_spot.clone(),
                rendered: Arc::default(),
            };
            let n = stream.records.push(
                StreamRecord {
                    heard_ts: bus_spot.spot.sample_ts,
                    item: item.clone(),
                },
                self.window_samples,
            );
            let _ = self.json_tx.send(item);
            n
        } else {
            0
        };
        let _ = self.permissive_tx.send(bus_spot.clone());
        if canonical {
            let _ = self.tx.send(bus_spot);
        }
        PublishOutcome {
            history_truncated: truncated,
            stream_history_truncated,
        }
    }

    /// Publishes one serialised `spotGrade` line (MAN-301) to JSON-stream
    /// subscribers only. Telnet and the uplink never see it.
    /// The renderer must not call back into this bus: it runs under the
    /// stream lock, with seq assignment, history push and nonblocking send.
    /// A panicking renderer consumes no sequence number.
    pub fn publish_grade(&self, render: impl FnOnce(u64) -> Arc<str>) -> usize {
        let mut stream = lock_recovering(&self.stream);
        let seq = stream.last_seq + 1;
        let line = render(seq);
        stream.last_seq = seq;
        let item = JsonItem::Grade { seq, line };
        let heard_ts = stream.records.newest_sample_ts;
        let n = stream.records.push(
            StreamRecord {
                heard_ts,
                item: item.clone(),
            },
            self.window_samples,
        );
        let _ = self.json_tx.send(item);
        n
    }

    /// MAN-323: publishes one FT8/FT4 spot to JSON-stream subscribers only,
    /// with the next `seq` and a place in the resume history. Telnet, the
    /// uplink and `recent()` never see it. The record ages by its slot's
    /// start time. Returns ceiling evictions, as `publish_grade` does.
    pub fn publish_ftx(&self, spot: FtxSpot) -> usize {
        let heard_ts = self.sample_ts_for_unix_ms(spot.slot_start_ms);
        let mut stream = lock_recovering(&self.stream);
        stream.last_seq += 1;
        let item = JsonItem::Ftx {
            seq: stream.last_seq,
            spot,
            rendered: Arc::default(),
        };
        let n = stream.records.push(
            StreamRecord {
                heard_ts,
                item: item.clone(),
            },
            self.window_samples,
        );
        let _ = self.json_tx.send(item);
        n
    }

    /// The inverse of [`SpotBus::unix_ts_for`] for a Unix-millisecond
    /// instant: samples since `epoch`, 0 for an instant before it.
    fn sample_ts_for_unix_ms(&self, unix_ms: i64) -> u64 {
        let Some(at) =
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(unix_ms.max(0) as u64))
        else {
            return u64::MAX;
        };
        let elapsed = at.duration_since(self.epoch).unwrap_or(Duration::ZERO);
        (elapsed.as_secs_f64() * self.sample_rate_hz).round() as u64
    }

    /// Subscribe and snapshot under the publication lock, so every live
    /// record has seq greater than the snapshot. Broadcast send never blocks.
    pub fn subscribe_json_with_seq(&self) -> (broadcast::Receiver<JsonItem>, u64) {
        let stream = lock_recovering(&self.stream);
        (self.json_tx.subscribe(), stream.last_seq)
    }

    /// Decimal session identity shared with the spot IDs.
    pub fn session_id(&self) -> String {
        self.session_nonce.to_string()
    }

    /// Decide and copy a resume suffix under one lock; eviction cannot race
    /// the decision. Never replay beyond the connection's subscription snapshot.
    pub fn json_resume(&self, session: Option<&str>, since: Option<u64>, upto: u64) -> Resume {
        let stream = lock_recovering(&self.stream);
        let history_from = stream
            .records
            .entries
            .front()
            .and_then(|r| r.item.seq())
            .unwrap_or(stream.last_seq.saturating_add(1))
            .min(upto.saturating_add(1));
        let outcome = resume_outcome(
            session == Some(self.session_id().as_str()),
            since,
            upto,
            history_from,
        );
        let records = stream
            .records
            .entries
            .iter()
            .filter(|r| {
                let seq = r.item.seq().expect("only spot stream records in history");
                outcome != ResumeOutcome::NoRequest
                    && seq <= upto
                    && (outcome != ResumeOutcome::Resumed || seq > since.unwrap_or(0))
            })
            .map(|r| r.item.clone())
            .collect();
        Resume {
            outcome,
            history_from,
            records,
        }
    }

    /// Spots only: the telnet server, the RBN uplink and the comparator.
    /// MAN-324: publishes one serialized live-state record to the live
    /// channel. Never blocks; with no subscriber the line is dropped and
    /// this returns false.
    pub fn publish_live(&self, line: Arc<str>) -> bool {
        self.live_tx.send(JsonItem::Live(line)).is_ok()
    }

    /// MAN-324: a receiver on the live-state channel.
    pub fn subscribe_live(&self) -> broadcast::Receiver<JsonItem> {
        self.live_tx.subscribe()
    }

    /// MAN-324: live-state subscribers right now; the decode loop builds
    /// records only when this is nonzero.
    pub fn live_receiver_count(&self) -> usize {
        self.live_tx.receiver_count()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BusSpot> {
        self.tx.subscribe()
    }

    /// MAN-635: every admitted spot, canonical or permissive, for local
    /// outputs (WSJT-X). Canonical outputs use [`SpotBus::subscribe`].
    pub fn subscribe_permissive(&self) -> broadcast::Receiver<BusSpot> {
        self.permissive_tx.subscribe()
    }

    /// MAN-320: publishes one relayed spot to the RBN uplink's relay
    /// receivers. No history, no occurrence count, no sequence number: a
    /// relayed spot is another decoder's output and touches none of manta's
    /// own spot state. Returns false (not an error) with no subscriber.
    pub fn publish_relay(&self, spot: RelaySpot) -> bool {
        self.relay_tx.send(spot).is_ok()
    }

    /// MAN-320: a receiver on the relay channel. Only the RBN uplink
    /// subscribes.
    pub fn subscribe_relay(&self) -> broadcast::Receiver<RelaySpot> {
        self.relay_tx.subscribe()
    }

    /// Spots (CW and, MAN-323, FT8/FT4) and grades in publish order: the
    /// JSON/WebSocket stream.
    pub fn subscribe_json(&self) -> broadcast::Receiver<JsonItem> {
        self.json_tx.subscribe()
    }

    /// Opaque session identity -- combined (alongside `track_id`/
    /// `sample_ts`) into JSON spot `id`s to keep them unique across
    /// stations and restarts, not just within one session (see
    /// `spot_message::SpotMessage::from_spot`). Deliberately independent
    /// of `epoch`/`unix_ts_for` -- this value need only be unlikely to
    /// repeat, never truthful as a point in time, so callers are free to
    /// derive it from something with no wall-clock meaning at all (e.g. a
    /// content hash of a replayed file, for deterministic reruns).
    pub fn session_nonce(&self) -> u128 {
        self.session_nonce
    }

    /// The last `n` published spots, oldest first (`sh/dx` backing store),
    /// each carrying the occurrence_count it had when published -- see
    /// `publish`'s doc comment for why history must retain this, not just
    /// the bare `Spot`.
    pub fn recent(&self, n: usize) -> Vec<BusSpot> {
        self.select_recent(|_| true, n)
    }

    /// Newest `limit` matching retained entries, in publication order (oldest first).
    /// Filters under the history lock and clones only selected entries. `keep`
    /// must not call a method that locks history; keep it a cheap comparison.
    pub fn select_recent(
        &self,
        mut keep: impl FnMut(&BusSpot) -> bool,
        limit: usize,
    ) -> Vec<BusSpot> {
        let recent = lock_recovering(&self.recent);
        let mut selected: Vec<_> = recent
            .entries
            .iter()
            .rev()
            .filter(|entry| keep(entry))
            .take(limit)
            .cloned()
            .collect();
        selected.reverse();
        selected
    }

    /// Converts samples since session start to Unix seconds. Times beyond the
    /// clock saturate at `i64::MAX`; times before 1970 read as zero.
    pub fn unix_ts_for(&self, sample_ts: u64) -> i64 {
        let at = Duration::try_from_secs_f64(sample_ts as f64 / self.sample_rate_hz)
            .ok()
            .and_then(|elapsed| self.epoch.checked_add(elapsed));
        match at {
            None => i64::MAX,
            Some(at) => at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)),
        }
    }

    /// Inclusive sample range for a Unix-second window. Searching the
    /// monotone conversion itself preserves its whole-second boundaries.
    pub(crate) fn sample_ts_range_for(
        &self,
        oldest: i64,
        newest: i64,
    ) -> Option<RangeInclusive<u64>> {
        if oldest > newest {
            return None;
        }
        let lo = self.first_sample_heard_from(oldest)?;
        let hi = match newest
            .checked_add(1)
            .and_then(|next| self.first_sample_heard_from(next))
        {
            Some(0) => return None,
            Some(s) => s - 1,
            None => u64::MAX,
        };
        (lo <= hi).then_some(lo..=hi)
    }

    fn first_sample_heard_from(&self, unix_secs: i64) -> Option<u64> {
        if self.unix_ts_for(u64::MAX) < unix_secs {
            return None;
        }
        let (mut lo, mut hi) = (0_u64, u64::MAX);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.unix_ts_for(mid) < unix_secs {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Some(lo)
    }
}

/// A panic in a bus critical section leaves its guarded state usable, so one
/// failed query or renderer must not stop later publications (MAN-791).
fn lock_recovering<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Total items (spots, or on the JSON channel spots and grades) a subscriber will never receive once disconnected right
/// after a `Lagged(n)` error: `n` (already evicted from the channel) plus
/// whatever's still retained in `rx`'s own buffer (`rx.len()`) that a
/// caller choosing to disconnect (ARCHITECTURE §7: slow clients are
/// disconnected, never back-pressured) will never drain. Recording only
/// `n` under-counts real loss -- ARCHITECTURE §8 requires every dropped
/// item counted, not just the evicted portion (round-9 review finding).
/// Shared by the telnet, JSON/TCP, and WebSocket handlers so all three
/// count loss the same way.
pub fn total_lag_loss<T: Clone>(n: u64, rx: &broadcast::Receiver<T>) -> u64 {
    n + rx.len() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use manta_spot::SpotType;

    fn live_bus() -> SpotBus {
        SpotBus::new(96_000.0, SystemTime::UNIX_EPOCH, 1)
    }

    #[test]
    fn json_records_carry_consecutive_seq_across_spots_and_grades() {
        let bus = live_bus();
        let mut rx = bus.subscribe_json();
        bus.publish(sample_spot(0));
        bus.publish_grade(|_| Arc::from("grade"));
        bus.publish(sample_spot(1));
        for seq in 1..=3 {
            assert_eq!(rx.try_recv().unwrap().seq(), Some(seq));
        }
    }

    fn w1aw_permissive(sample_ts: u64) -> Spot {
        Spot {
            callsign: "W1AW".to_string(),
            freq_hz: 18_097_502.0,
            policy_level: SpotPolicy::Permissive,
            ..sample_spot(sample_ts)
        }
    }

    /// MAN-635: canonical outputs (telnet live and `sh/dx`, the uplink)
    /// never see a permissive spot; the JSON stream follows its policy,
    /// live and on resume, and an excluded spot takes no `seq`; the
    /// permissive subscription (local WSJT-X) sees every spot.
    #[test]
    fn man635_policy_applies_to_live_and_replay() {
        // Canonical JSON (the default).
        let bus = live_bus();
        let mut spots = bus.subscribe();
        let mut json = bus.subscribe_json();
        let mut local = bus.subscribe_permissive();
        bus.publish(sample_spot(0));
        bus.publish(w1aw_permissive(1));
        bus.publish(sample_spot(2));
        let calls = |rx: &mut broadcast::Receiver<BusSpot>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .map(|b| b.spot.callsign)
                .collect::<Vec<_>>()
        };
        assert_eq!(calls(&mut spots), ["K5ARH", "K5ARH"]);
        assert_eq!(calls(&mut local), ["K5ARH", "W1AW", "K5ARH"]);
        let live: Vec<_> = std::iter::from_fn(|| json.try_recv().ok())
            .map(|item| match item {
                JsonItem::Spot { seq, spot, .. } => (seq, spot.spot.callsign),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            live,
            [(1, "K5ARH".to_string()), (2, "K5ARH".to_string())],
            "W1AW consumes no seq"
        );
        let history: Vec<_> = bus
            .recent(10)
            .into_iter()
            .map(|b| b.spot.callsign)
            .collect();
        assert_eq!(history, ["K5ARH", "K5ARH"], "sh/dx history");
        let (_, upto) = bus.subscribe_json_with_seq();
        assert_eq!(upto, 2);
        let resumed = bus.json_resume(Some(&bus.session_id()), Some(0), upto);
        assert_eq!(resumed.outcome, ResumeOutcome::Resumed);
        assert_eq!(resumed.records.len(), 2);

        // Permissive JSON keeps W1AW live and on resume; canonical outputs
        // still omit it.
        let bus = live_bus().with_json_policy(SpotPolicy::Permissive);
        let mut spots = bus.subscribe();
        let mut json = bus.subscribe_json();
        bus.publish(sample_spot(0));
        bus.publish(w1aw_permissive(1));
        assert_eq!(calls(&mut spots), ["K5ARH"]);
        let live: Vec<_> = std::iter::from_fn(|| json.try_recv().ok())
            .filter_map(|item| match item {
                JsonItem::Spot { seq, spot, .. } => Some((seq, spot.spot.callsign)),
                _ => None,
            })
            .collect();
        assert_eq!(live, [(1, "K5ARH".to_string()), (2, "W1AW".to_string())]);
        let resumed = bus.json_resume(Some(&bus.session_id()), Some(1), 2);
        assert_eq!(resumed.records.len(), 1);
        assert!(matches!(
            &resumed.records[0],
            JsonItem::Spot { seq: 2, spot, .. } if spot.spot.callsign == "W1AW"
        ));
        assert_eq!(
            bus.recent(10)
                .into_iter()
                .map(|b| b.spot.callsign)
                .collect::<Vec<_>>(),
            ["K5ARH"]
        );
    }

    /// MAN-618 (AC2): a `heard` spot reaches the permissive subscription and
    /// a `json_spot_policy = "permissive"` stream, and never the canonical
    /// subscription, `sh/dx` history or the default (canonical) JSON stream,
    /// even when forged at `Canonical`.
    #[test]
    fn man618_heard_spots_route_permissive_only() {
        let heard = |ts, policy_level| Spot {
            callsign: "W3VD".to_string(),
            spot_type: SpotType::Heard,
            policy_level,
            ..sample_spot(ts)
        };
        let calls = |rx: &mut broadcast::Receiver<BusSpot>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .map(|b| b.spot.callsign)
                .collect::<Vec<_>>()
        };
        let json_calls = |rx: &mut broadcast::Receiver<JsonItem>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|item| match item {
                    JsonItem::Spot { spot, .. } => Some(spot.spot.callsign),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for json_policy in [SpotPolicy::Canonical, SpotPolicy::Permissive] {
            let bus = live_bus().with_json_policy(json_policy);
            let mut spots = bus.subscribe();
            let mut json = bus.subscribe_json();
            let mut local = bus.subscribe_permissive();
            bus.publish(heard(0, SpotPolicy::Permissive));
            bus.publish(heard(1, SpotPolicy::Canonical));
            bus.publish(sample_spot(2));
            assert_eq!(calls(&mut spots), ["K5ARH"], "{json_policy:?}");
            assert_eq!(
                calls(&mut local),
                ["W3VD", "W3VD", "K5ARH"],
                "{json_policy:?}"
            );
            let history: Vec<_> = bus
                .recent(10)
                .into_iter()
                .map(|b| b.spot.callsign)
                .collect();
            assert_eq!(history, ["K5ARH"], "sh/dx history, {json_policy:?}");
            let expected: &[&str] = if json_policy == SpotPolicy::Permissive {
                &["W3VD", "W3VD", "K5ARH"]
            } else {
                &["K5ARH"]
            };
            assert_eq!(json_calls(&mut json), expected, "{json_policy:?}");
        }
    }

    /// MAN-680 (AC7): an ensemble's agreement stage publishes a call one
    /// member spotted at `permissive` and promotes it once a second member
    /// agrees. On the bus that sequence (K9JB permissive, K9JB canonical,
    /// W6RIF permissive) reaches the canonical subscription and the default
    /// JSON stream as K9JB only, once, like W1AW (MAN-635); the permissive
    /// subscription receives all three.
    #[test]
    fn man680_ensemble_levels_route_like_w1aw() {
        let mut agreement =
            manta_spot::Agreement::new(manta_spot::AgreementConfig::default(), 96_000.0);
        let (v10dw, v11dw) = (1, 2);
        let k9jb = |ts| Spot {
            callsign: "K9JB".to_string(),
            freq_hz: 13_990_000.0,
            ..sample_spot(ts)
        };
        let w6rif = Spot {
            callsign: "W6RIF".to_string(),
            freq_hz: 14_005_000.0,
            ..sample_spot(2_000)
        };
        let published: Vec<Spot> = [(v11dw, k9jb(0)), (v10dw, k9jb(1_000)), (v11dw, w6rif)]
            .into_iter()
            .filter_map(|(member, spot)| agreement.offer(member, spot, 0))
            .collect();
        let levels: Vec<_> = published
            .iter()
            .map(|s| (s.callsign.as_str(), s.policy_level))
            .collect();
        assert_eq!(
            levels,
            [
                ("K9JB", SpotPolicy::Permissive),
                ("K9JB", SpotPolicy::Canonical),
                ("W6RIF", SpotPolicy::Permissive),
            ]
        );

        let bus = live_bus();
        let mut canonical = bus.subscribe();
        let mut json = bus.subscribe_json();
        let mut local = bus.subscribe_permissive();
        for spot in published {
            bus.publish(spot);
        }
        let calls = |rx: &mut broadcast::Receiver<BusSpot>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .map(|b| (b.spot.callsign, b.spot.policy_level))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            calls(&mut canonical),
            [("K9JB".to_string(), SpotPolicy::Canonical)]
        );
        let live: Vec<_> = std::iter::from_fn(|| json.try_recv().ok())
            .filter_map(|item| match item {
                JsonItem::Spot { seq, spot, .. } => Some((seq, spot.spot.callsign)),
                _ => None,
            })
            .collect();
        assert_eq!(live, [(1, "K9JB".to_string())]);
        assert_eq!(
            calls(&mut local)
                .into_iter()
                .map(|(call, _)| call)
                .collect::<Vec<_>>(),
            ["K9JB", "K9JB", "W6RIF"]
        );
        assert_eq!(
            bus.recent(10)
                .into_iter()
                .map(|b| b.spot.callsign)
                .collect::<Vec<_>>(),
            ["K9JB"],
            "sh/dx history"
        );
    }

    #[test]
    fn subscribe_json_with_seq_reports_the_newest_seq_before_subscribing() {
        let bus = live_bus();
        bus.publish(sample_spot(0));
        bus.publish(sample_spot(1));
        let (mut rx, s0) = bus.subscribe_json_with_seq();
        assert_eq!(s0, 2);
        bus.publish(sample_spot(2));
        assert_eq!(rx.try_recv().unwrap().seq(), Some(3));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn json_resume_replays_retained_records_after_since_in_seq_order() {
        let bus = live_bus();
        bus.publish(sample_spot(0));
        bus.publish_grade(|_| Arc::from("grade"));
        bus.publish(sample_spot(1));
        bus.publish(sample_spot(2));
        let r = bus.json_resume(Some(&bus.session_id()), Some(1), 4);
        assert_eq!(r.outcome, ResumeOutcome::Resumed);
        assert_eq!(
            r.records
                .iter()
                .filter_map(JsonItem::seq)
                .collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert!(matches!(&r.records[0], JsonItem::Grade { line, .. } if &**line == "grade"));
    }

    #[test]
    fn resume_outcome_table() {
        use ResumeOutcome::*;
        for (matches, since, upto, first, expected) in [
            (false, None, 0, 1, NoRequest),
            (true, Some(0), 0, 1, Resumed),
            (true, Some(4), 8, 5, Resumed),
            (true, Some(8), 8, 5, Resumed),
            (true, Some(3), 8, 5, Gap),
            (false, Some(5), 8, 5, Reset),
            (true, Some(9), 8, 5, Reset),
        ] {
            assert_eq!(resume_outcome(matches, since, upto, first), expected);
        }
    }

    #[test]
    fn json_history_holds_spots_and_grades_under_one_ten_thousand_record_ceiling() {
        let bus = live_bus();
        let mut truncated = 0;
        for _ in 0..6000 {
            truncated += bus.publish(sample_spot(0)).stream_history_truncated;
            truncated += bus.publish_grade(|_| Arc::from("grade"));
        }
        let r = bus.json_resume(None, Some(0), 12000);
        assert_eq!(r.history_from, 2001);
        assert_eq!(r.records.len(), 10000);
        assert_eq!(truncated, 2000);
    }

    #[test]
    fn json_history_keeps_the_fifty_newest_records_outside_the_window() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0).with_history_minutes(1);
        for ts in 0..60 {
            bus.publish(sample_spot(ts * 3600));
            bus.publish_grade(|_| Arc::from("grade"));
        }
        let r = bus.json_resume(Some("0"), Some(0), 120);
        assert_eq!(r.records.len(), 50);
        assert_eq!(r.history_from, 71);
    }

    #[test]
    fn a_grade_ages_with_the_newest_heard_time_at_its_publish() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0).with_history_minutes(1);
        bus.publish(sample_spot(0));
        bus.publish_grade(|_| Arc::from("grade"));
        assert_eq!(
            bus.stream
                .lock()
                .unwrap()
                .records
                .entries
                .back()
                .unwrap()
                .heard_ts,
            0
        );
        for ts in 3600..3660 {
            bus.publish(sample_spot(ts));
        }
        let r = bus.json_resume(None, Some(0), 62);
        assert_eq!(r.history_from, 3);
        assert!(r
            .records
            .iter()
            .all(|item| matches!(item, JsonItem::Spot { .. })));
    }

    fn ftx_spot(slot_start_ms: i64) -> FtxSpot {
        FtxSpot {
            mode: crate::spot_message::FtxMode::Ft8,
            callsign: "W1AW".to_string(),
            grid: Some("FN31".to_string()),
            freq_hz: 14_075_234.0,
            snr_db: -10,
            slot_start_ms,
        }
    }

    /// MAN-323: an FTx spot is a JSON-only record.
    #[tokio::test]
    async fn ftx_spots_reach_the_json_channel_only() {
        let bus = live_bus();
        let mut json = bus.subscribe_json();
        let mut spots = bus.subscribe();
        let mut relay = bus.subscribe_relay();
        assert_eq!(bus.publish_ftx(ftx_spot(15_000)), 0);
        match json.recv().await.unwrap() {
            JsonItem::Ftx { seq, spot, .. } => {
                assert_eq!(seq, 1);
                assert_eq!(spot, ftx_spot(15_000));
            }
            other => panic!("expected an FTx record, got {other:?}"),
        }
        assert!(matches!(
            spots.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            relay.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(bus.recent(usize::MAX).is_empty());
    }

    #[test]
    fn ftx_spots_share_the_seq_and_resume_history_with_cw_spots() {
        let bus = live_bus();
        bus.publish(sample_spot(0));
        bus.publish_ftx(ftx_spot(15_000));
        bus.publish(sample_spot(1));
        let r = bus.json_resume(Some(&bus.session_id()), Some(1), 3);
        assert_eq!(r.outcome, ResumeOutcome::Resumed);
        let seqs: Vec<u64> = r.records.iter().filter_map(JsonItem::seq).collect();
        assert_eq!(seqs, vec![2, 3]);
        assert!(matches!(&r.records[0], JsonItem::Ftx { spot, .. } if spot.callsign == "W1AW"));
        assert!(matches!(&r.records[1], JsonItem::Spot { .. }));
    }

    /// The record's heard time is its slot start, so it ages out of the
    /// one-minute window like a CW spot heard at that instant.
    #[test]
    fn ftx_history_ages_by_slot_time() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0).with_history_minutes(1);
        bus.publish_ftx(ftx_spot(0));
        assert_eq!(
            bus.stream
                .lock()
                .unwrap()
                .records
                .entries
                .back()
                .unwrap()
                .heard_ts,
            0
        );
        for ts in 120..120 + MIN_HISTORY_SPOTS as u64 {
            bus.publish(sample_spot(ts));
        }
        let r = bus.json_resume(None, Some(0), u64::MAX);
        assert!(r
            .records
            .iter()
            .all(|item| matches!(item, JsonItem::Spot { .. })));
        assert_eq!(r.records.len(), MIN_HISTORY_SPOTS);
    }

    #[test]
    fn an_ftx_slot_before_the_epoch_is_heard_at_zero() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH + Duration::from_secs(60), 0);
        assert_eq!(bus.sample_ts_for_unix_ms(15_000), 0);
        assert_eq!(bus.sample_ts_for_unix_ms(-5), 0);
        assert_eq!(bus.sample_ts_for_unix_ms(75_000), 15);
    }

    #[test]
    fn sh_dx_history_never_holds_grades_and_keeps_fifty_spots() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0).with_history_minutes(1);
        for ts in 0..100 {
            bus.publish(sample_spot(ts * 3600));
            bus.publish_grade(|_| Arc::from("grade"));
        }
        assert_eq!(
            retained_times(&bus),
            (50..100).map(|ts| ts * 3600).collect::<Vec<_>>()
        );
    }

    #[test]
    fn history_from_is_clamped_to_one_past_the_snapshot() {
        let bus = live_bus().with_history_minutes(0);
        for ts in 0..60 {
            bus.publish(sample_spot(ts));
        }
        let r = bus.json_resume(None, None, 0);
        assert_eq!(r.history_from, 1);
        assert!(r.records.is_empty());
    }

    #[test]
    fn live_subscribers_receive_live_lines_only() {
        let bus = live_bus();
        let mut live = bus.subscribe_live();
        bus.publish(sample_spot(1));
        bus.publish_grade(|_| Arc::from("{\"kind\":\"spotGrade\"}"));
        bus.publish_live(Arc::from("{\"kind\":\"bandState\"}"));
        match live.try_recv() {
            Ok(JsonItem::Live(line)) => assert_eq!(&*line, "{\"kind\":\"bandState\"}"),
            other => panic!("{other:?}"),
        }
        assert!(live.try_recv().is_err());
    }

    #[test]
    fn spot_and_json_subscribers_never_receive_live_lines() {
        let bus = live_bus();
        let mut spots = bus.subscribe();
        let mut json = bus.subscribe_json();
        bus.publish_live(Arc::from("{}"));
        assert!(spots.try_recv().is_err());
        assert!(json.try_recv().is_err());
    }

    #[test]
    fn live_receiver_count_follows_subscribers() {
        let bus = live_bus();
        assert_eq!(bus.live_receiver_count(), 0);
        let a = bus.subscribe_live();
        let b = bus.subscribe_live();
        assert_eq!(bus.live_receiver_count(), 2);
        drop(a);
        assert_eq!(bus.live_receiver_count(), 1);
        drop(b);
        assert_eq!(bus.live_receiver_count(), 0);
        let _json = bus.subscribe_json();
        assert_eq!(bus.live_receiver_count(), 0);
    }

    #[test]
    fn a_lagging_live_subscriber_is_told_to_disconnect_after_4096() {
        let bus = live_bus();
        let mut rx = bus.subscribe_live();
        let published = LIVE_CHANNEL_CAPACITY + 10;
        for i in 0..published {
            bus.publish_live(Arc::from(format!("{i}")));
        }
        match rx.try_recv() {
            Err(broadcast::error::TryRecvError::Lagged(n)) => {
                assert_eq!(n, 10);
                assert_eq!(total_lag_loss(n, &rx), published as u64);
            }
            other => panic!("{other:?}"),
        }
    }

    fn sample_spot(sample_ts: u64) -> Spot {
        Spot {
            callsign: "K5ARH".to_string(),
            freq_hz: 14_027_100.0,
            snr_db: 20.0,
            wpm: 25.0,
            spot_type: SpotType::De,
            confidence: 0.9,
            emission_state: manta_spot::EmissionState::Confirmed,
            policy_level: manta_spot::SpotPolicy::Canonical,
            track_id: 1,
            sample_ts,
            rst: None,
            qrl_query: false,
            mode: manta_spot::SpotMode::Cw,
            baud: None,
        }
    }

    #[tokio::test]
    async fn a_subscriber_receives_a_published_spot() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx = bus.subscribe();

        bus.publish(sample_spot(0));

        let received = rx.recv().await.unwrap();
        assert_eq!(received.spot.callsign, "K5ARH");
    }

    #[tokio::test]
    async fn publishing_with_no_subscribers_does_not_panic_or_block() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        bus.publish(sample_spot(0));
    }

    #[tokio::test]
    async fn each_subscriber_gets_its_own_copy() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx1 = bus.subscribe();
        let mut rx2 = bus.subscribe();

        bus.publish(sample_spot(0));

        assert_eq!(rx1.recv().await.unwrap().spot.callsign, "K5ARH");
        assert_eq!(rx2.recv().await.unwrap().spot.callsign, "K5ARH");
    }

    #[tokio::test]
    async fn a_lagging_subscriber_is_told_to_disconnect_instead_of_stalling_the_sender() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx = bus.subscribe();

        // Publish well past the channel capacity without the subscriber
        // ever draining -- this must not block `publish`.
        for i in 0..(CHANNEL_CAPACITY as u64 + 10) {
            bus.publish(sample_spot(i));
        }

        match rx.recv().await {
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            other => panic!("expected Lagged, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn total_lag_loss_includes_spots_still_retained_after_a_lagged_disconnect() {
        // Regression (round-9 review): `Lagged(n)` only reports the count
        // already EVICTED past the broadcast channel's capacity -- a
        // subscriber this far behind can still have up to
        // (CHANNEL_CAPACITY - n) more spots retained in the buffer that
        // it will never see once the caller disconnects it (ARCHITECTURE
        // §7: slow clients are disconnected, never back-pressured).
        // Recording only `n` under-counts total loss; ARCHITECTURE §8
        // requires every dropped item counted, not just the evicted
        // portion.
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx = bus.subscribe();

        // Publish exactly 10 past capacity: 10 evicted, CHANNEL_CAPACITY
        // (1024) still retained -- total loss for a client about to be
        // disconnected without ever having read anything is exactly the
        // 1034 spots published.
        let total_published = CHANNEL_CAPACITY as u64 + 10;
        for i in 0..total_published {
            bus.publish(sample_spot(i));
        }

        let n = match rx.recv().await {
            Err(broadcast::error::RecvError::Lagged(n)) => n,
            other => panic!("expected Lagged, got {other:?}"),
        };
        assert_eq!(total_lag_loss(n, &rx), total_published);
    }

    #[tokio::test]
    async fn json_subscribers_receive_spots_and_grades_in_publish_order() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx = bus.subscribe_json();

        bus.publish(sample_spot(0));
        bus.publish_grade(|_| Arc::from("{\"kind\":\"spotGrade\",\"n\":1}"));
        bus.publish(sample_spot(1));
        bus.publish_grade(|_| Arc::from("{\"kind\":\"spotGrade\",\"n\":2}"));

        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(match rx.recv().await.unwrap() {
                JsonItem::Spot { spot: s, .. } => format!("spot:{}", s.spot.sample_ts),
                JsonItem::Grade { line, .. } => format!("grade:{line}"),
                JsonItem::Ftx { spot, .. } => format!("ftx:{}", spot.callsign),
                JsonItem::Live(line) => format!("live:{line}"),
            });
        }
        assert_eq!(
            seen,
            vec![
                "spot:0".to_string(),
                "grade:{\"kind\":\"spotGrade\",\"n\":1}".to_string(),
                "spot:1".to_string(),
                "grade:{\"kind\":\"spotGrade\",\"n\":2}".to_string(),
            ]
        );
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn spot_subscribers_never_receive_grades() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx = bus.subscribe();

        bus.publish_grade(|_| Arc::from("{\"kind\":\"spotGrade\"}"));
        bus.publish(sample_spot(7));
        bus.publish_grade(|_| Arc::from("{\"kind\":\"spotGrade\"}"));

        assert_eq!(rx.recv().await.unwrap().spot.sample_ts, 7);
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn with_no_grades_published_the_json_channel_carries_exactly_the_spots() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut spots = bus.subscribe();
        let mut json = bus.subscribe_json();

        for i in 0..5u64 {
            bus.publish(sample_spot(i));
        }

        for _ in 0..5 {
            let a = spots.recv().await.unwrap();
            let b = match json.recv().await.unwrap() {
                JsonItem::Spot { spot: s, .. } => s,
                JsonItem::Grade { line, .. } | JsonItem::Live(line) => {
                    panic!("unexpected line {line}")
                }
                JsonItem::Ftx { spot, .. } => panic!("unexpected FTx spot {spot:?}"),
            };
            assert_eq!(a.spot, b.spot);
            assert_eq!(a.occurrence_count, b.occurrence_count);
        }
        assert!(matches!(
            json.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn recent_returns_the_last_n_published_spots_oldest_first() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        for i in 0..5u64 {
            let mut spot = sample_spot(i);
            spot.track_id = i as u32;
            bus.publish(spot);
        }

        let recent = bus.recent(3);
        assert_eq!(recent.len(), 3);
        assert_eq!(
            recent.iter().map(|s| s.spot.track_id).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
    }

    #[tokio::test]
    async fn recent_caps_at_the_available_history() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        bus.publish(sample_spot(0));
        bus.publish(sample_spot(1));

        assert_eq!(bus.recent(10).len(), 2);
    }

    #[tokio::test]
    async fn recent_spots_carry_their_publish_time_occurrence_count() {
        // Regression (round-11 review): `sh/dx` replays history from
        // `recent()` with no occurrence-count information, so the telnet
        // server couldn't apply `set dx filter unique > n` to history the
        // same way it already applies it to the live stream -- a spot
        // suppressed live could leak through `sh/dx` immediately after,
        // uncounted. `recent()` must carry the SAME occurrence_count each
        // spot had when published (see `BusSpot`'s own doc comment on why
        // that has to be captured at publish time, not recomputed later).
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut first = sample_spot(0);
        first.callsign = "K5ARH".to_string();
        let mut second = sample_spot(1);
        second.callsign = "K5ARH".to_string();
        bus.publish(first);
        bus.publish(second);

        let recent = bus.recent(2);
        assert_eq!(recent[0].occurrence_count, 1);
        assert_eq!(recent[1].occurrence_count, 2);
    }

    #[tokio::test]
    async fn published_spot_carries_its_occurrence_count_at_publish_time() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx = bus.subscribe();

        bus.publish(sample_spot(0));
        assert_eq!(rx.recv().await.unwrap().occurrence_count, 1);

        bus.publish(sample_spot(1));
        assert_eq!(rx.recv().await.unwrap().occurrence_count, 2);
    }

    #[tokio::test]
    async fn occurrence_count_is_fixed_at_publish_even_if_the_subscriber_hasnt_drained_yet() {
        // The bug this type exists to make impossible: two back-to-back
        // publications for the same callsign, drained together by a
        // subscriber that was momentarily behind. Each must still carry
        // the count it actually had *when published*, not the running
        // total by the time the subscriber gets to it.
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx = bus.subscribe();

        bus.publish(sample_spot(0));
        bus.publish(sample_spot(1));

        assert_eq!(rx.recv().await.unwrap().occurrence_count, 1);
        assert_eq!(rx.recv().await.unwrap().occurrence_count, 2);
    }

    fn cw(callsign: &str) -> (String, SpotMode) {
        (callsign.to_string(), SpotMode::Cw)
    }

    /// MAN-322 D9: a call's CW and RTTY occurrences are counted apart, on
    /// the tracker and on the spots the bus publishes.
    #[tokio::test]
    async fn occurrence_counts_are_kept_per_mode() {
        let mut tracker = OccurrenceTracker::new();
        assert_eq!(tracker.touch("W1AW", SpotMode::Cw), 1);
        assert_eq!(tracker.touch("W1AW", SpotMode::Cw), 2);
        assert_eq!(tracker.touch("W1AW", SpotMode::Rtty), 1);
        assert_eq!(tracker.touch("W1AW", SpotMode::Cw), 3);
        assert_eq!(tracker.touch("W1AW", SpotMode::Rtty), 2);

        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut rx = bus.subscribe();
        let rtty = Spot {
            mode: SpotMode::Rtty,
            baud: Some(45.45),
            ..sample_spot(0)
        };
        bus.publish(sample_spot(0));
        bus.publish(sample_spot(1));
        bus.publish(rtty);
        let counts: Vec<(SpotMode, u32)> = [
            rx.recv().await.unwrap(),
            rx.recv().await.unwrap(),
            rx.recv().await.unwrap(),
        ]
        .iter()
        .map(|b| (b.spot.mode, b.occurrence_count))
        .collect();
        assert_eq!(
            counts,
            [(SpotMode::Cw, 1), (SpotMode::Cw, 2), (SpotMode::Rtty, 1)]
        );
    }

    #[test]
    fn occurrence_tracker_stays_bounded_under_an_unbounded_sequence_of_distinct_callsigns() {
        // MAN-62's core scenario: a source able to inject fabricated CW
        // for an unbounded sequence of distinct synthetic callsigns must
        // not grow this map without bound.
        let mut tracker = OccurrenceTracker::new();
        for i in 0..(MAX_OCCURRENCE_ENTRIES + 5_000) {
            tracker.touch(&format!("SYNTH{i}"), SpotMode::Cw);
        }
        assert_eq!(tracker.counts.len(), MAX_OCCURRENCE_ENTRIES);
    }

    #[test]
    fn occurrence_tracker_evicts_the_least_recently_touched_entry_first() {
        let mut tracker = OccurrenceTracker::new();
        for i in 0..MAX_OCCURRENCE_ENTRIES {
            tracker.touch(&format!("FILL{i}"), SpotMode::Cw);
        }
        assert_eq!(tracker.counts.get(&cw("FILL0")).unwrap().0, 1);

        // One more distinct callsign past capacity must evict the
        // longest-untouched entry (FILL0, touched first and never since),
        // not some other arbitrary one.
        tracker.touch("NEWCOMER", SpotMode::Cw);
        assert_eq!(tracker.counts.len(), MAX_OCCURRENCE_ENTRIES);
        assert!(
            !tracker.counts.contains_key(&cw("FILL0")),
            "the least-recently-touched entry must be evicted first"
        );
        assert!(tracker.counts.contains_key(&cw("NEWCOMER")));
    }

    #[test]
    fn occurrence_tracker_protects_a_repeatedly_touched_callsign_during_a_flood() {
        // A genuinely-active real callsign that keeps getting touched must
        // survive sustained eviction pressure from a flood of one-shot
        // synthetic callsigns -- this IS the trade-off the ticket's own
        // technical notes called out as needing a real design decision:
        // LRU-on-touch (not FIFO-by-insertion) is what makes it hold.
        let mut tracker = OccurrenceTracker::new();
        tracker.touch("REAL_STATION", SpotMode::Cw); // inserted first -- FIFO would evict it first

        for i in 0..MAX_OCCURRENCE_ENTRIES {
            tracker.touch(&format!("FLOOD{i}"), SpotMode::Cw);
            if i % 100 == 0 {
                tracker.touch("REAL_STATION", SpotMode::Cw); // stays fresh throughout
            }
        }

        assert!(
            tracker.counts.contains_key(&cw("REAL_STATION")),
            "a repeatedly-touched real callsign must survive sustained flood eviction pressure"
        );
        assert!(tracker.counts.get(&cw("REAL_STATION")).unwrap().0 > 1);
    }

    #[test]
    fn occurrence_tracker_counts_correctly_alongside_bounded_eviction() {
        let mut tracker = OccurrenceTracker::new();
        assert_eq!(tracker.touch("K5ARH", SpotMode::Cw), 1);
        assert_eq!(tracker.touch("K5ARH", SpotMode::Cw), 2);
        assert_eq!(tracker.touch("JA1ABC", SpotMode::Cw), 1);
        assert_eq!(tracker.touch("K5ARH", SpotMode::Cw), 3);
    }

    #[test]
    fn unix_ts_for_saturates_a_time_no_clock_can_hold() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0);
        for sample in [1 << 63, u64::MAX] {
            assert_eq!(bus.unix_ts_for(sample), i64::MAX);
        }
        if let Some(epoch) =
            SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(i64::MAX as u64 - 10))
        {
            let near = SpotBus::new(1.0, epoch, 0);
            assert_eq!(near.unix_ts_for(11), i64::MAX);
        }
        for rate in [0.0, f64::NAN] {
            assert_eq!(
                SpotBus::new(rate, SystemTime::UNIX_EPOCH, 0).unix_ts_for(1),
                i64::MAX
            );
        }
        let before = SpotBus::new(1.0, SystemTime::UNIX_EPOCH - Duration::from_secs(10), 0);
        assert_eq!(before.unix_ts_for(0), 0);
        assert_eq!(before.unix_ts_for(15), 5);
    }

    #[test]
    fn sample_ts_range_for_selects_exactly_what_unix_ts_for_puts_in_the_window() {
        for (rate, nanos) in [
            (96_000.0, 370_000_000),
            (48_000.0, 500),
            (1.0, 0),
            (192_000.0, 999_999_999),
        ] {
            let bus = SpotBus::new(
                rate,
                SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, nanos),
                0,
            );
            let base = bus.unix_ts_for(0);
            for (oldest, newest) in [
                (base, base),
                (base + 5, base + 65),
                (base - 100, base + 3),
                (base + 3599, base + 3600),
                (base + 10, base + 9),
                (i64::MIN, i64::MAX),
                (0, i64::MAX),
            ] {
                let range = bus.sample_ts_range_for(oldest, newest);
                let check = |sample| {
                    assert_eq!(
                        range.as_ref().is_some_and(|r| r.contains(&sample)),
                        (oldest..=newest).contains(&bus.unix_ts_for(sample)),
                        "rate={rate}, window={oldest}..={newest}, sample={sample}"
                    )
                };
                if let Some(r) = &range {
                    for edge in [*r.start(), *r.end()] {
                        for offset in 0..=2_000 {
                            check(edge.saturating_sub(offset));
                            check(edge.saturating_add(offset));
                        }
                    }
                }
                let step = ((rate as usize) / 7).max(1);
                for sample in (0..(rate as u64 * 4_000)).step_by(step) {
                    check(sample);
                }
                check(u64::MAX);
            }
        }
    }

    #[test]
    fn a_poisoned_bus_lock_does_not_stop_later_publishes() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0);
        let mut canonical = bus.subscribe();
        let mut json = bus.subscribe_json();
        bus.publish(sample_spot(1));
        assert_eq!(canonical.try_recv().unwrap().spot.sample_ts, 1);
        assert_eq!(json.try_recv().unwrap().seq(), Some(1));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || bus.select_recent(|_| panic!("history"), 10)
        ))
        .is_err());
        assert!(bus.recent.is_poisoned());
        bus.publish(sample_spot(2));
        assert_eq!(canonical.try_recv().unwrap().spot.sample_ts, 2);
        let previous = json.try_recv().unwrap().seq().unwrap();
        assert_eq!(previous, 2);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || bus.publish_grade(|_| panic!("grade"))
        ))
        .is_err());
        assert!(bus.stream.is_poisoned());
        bus.publish(sample_spot(3));
        assert_eq!(canonical.try_recv().unwrap().spot.sample_ts, 3);
        assert_eq!(json.try_recv().unwrap().seq(), Some(previous + 1));
        assert_eq!(bus.recent(10).len(), 3);
    }

    #[test]
    fn an_ftx_slot_past_the_clock_ceiling_does_not_panic() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0);
        assert!(
            bus.sample_ts_for_unix_ms(i64::MAX) >= bus.sample_ts_for_unix_ms(4_102_444_800_000)
        );
    }

    #[test]
    fn unix_ts_for_converts_sample_count_using_sample_rate_and_epoch() {
        let epoch = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let bus = SpotBus::new(1000.0, epoch, 0); // 1000 Hz -> 1 sample = 1 ms
                                                  // 5000 samples at 1000 Hz = 5 seconds past epoch.
        assert_eq!(bus.unix_ts_for(5000), 1_700_000_005);
    }

    #[test]
    fn session_nonce_returns_exactly_what_the_caller_supplied() {
        // session_nonce is opaque and independent of epoch/unix_ts_for --
        // a caller may derive it from anything (a content hash, a random
        // value, nanoseconds-since-epoch for a live session), and SpotBus
        // must never reinterpret or recompute it.
        let bus = SpotBus::new(1000.0, SystemTime::now(), 0xDEAD_BEEF_u128);
        assert_eq!(bus.session_nonce(), 0xDEAD_BEEF_u128);
    }

    #[test]
    fn unix_ts_for_is_unaffected_by_session_nonce() {
        // Regression: an earlier version derived session_nonce FROM epoch,
        // so the two could never vary independently. A caller replaying a
        // file must be able to hold epoch fixed (real wall-clock time)
        // while session_nonce varies (content-derived), or vice versa.
        let epoch = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let a = SpotBus::new(1000.0, epoch, 111);
        let b = SpotBus::new(1000.0, epoch, 222);
        assert_ne!(a.session_nonce(), b.session_nonce());
        assert_eq!(a.unix_ts_for(0), b.unix_ts_for(0));
    }

    fn retained_times(bus: &SpotBus) -> Vec<u64> {
        bus.recent(usize::MAX)
            .iter()
            .map(|e| e.spot.sample_ts)
            .collect()
    }

    #[test]
    fn history_keeps_every_spot_heard_within_the_window() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0);
        for ts in 0..3600 {
            bus.publish(sample_spot(ts));
        }
        assert_eq!(retained_times(&bus), (1799..3600).collect::<Vec<_>>());
    }

    #[test]
    fn history_never_drops_below_the_fifty_newest_spots() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0).with_history_minutes(1);
        for ts in 0..60 {
            bus.publish(sample_spot(ts * 3600));
        }
        assert_eq!(
            retained_times(&bus),
            (10..60).map(|ts| ts * 3600).collect::<Vec<_>>()
        );
    }

    #[test]
    fn zero_minutes_keeps_exactly_the_fifty_newest_like_before_man93() {
        for spacing in [0, 1] {
            let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0).with_history_minutes(0);
            for i in 0..60 {
                let mut spot = sample_spot(i * spacing);
                spot.track_id = i as u32;
                assert_eq!(bus.publish(spot).history_truncated, 0);
            }
            assert_eq!(
                bus.recent(usize::MAX)
                    .iter()
                    .map(|e| e.spot.track_id)
                    .collect::<Vec<_>>(),
                (10..60).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn history_is_capped_at_the_ceiling_and_publish_reports_in_window_evictions() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0);
        let mut truncated = 0;
        for i in 0..MAX_HISTORY_SPOTS + 5 {
            let mut spot = sample_spot(1);
            spot.track_id = i as u32;
            truncated += bus.publish(spot).history_truncated;
        }
        let entries = bus.recent(usize::MAX);
        assert_eq!(entries.len(), MAX_HISTORY_SPOTS);
        assert_eq!(entries[0].spot.track_id, 5);
        assert_eq!(truncated, 5);
    }

    #[test]
    fn ageing_out_of_the_window_is_not_reported_as_truncation() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0);
        for i in 0..100 {
            assert_eq!(bus.publish(sample_spot(i * 600)).history_truncated, 0);
        }
        assert_eq!(bus.recent(usize::MAX).len(), MIN_HISTORY_SPOTS);
    }

    #[test]
    fn an_out_of_order_publish_never_evicts_an_entry_inside_the_window() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0).with_history_minutes(1);
        for ts in 100..200 {
            bus.publish(sample_spot(ts));
        }
        bus.publish(sample_spot(0));
        assert_eq!(
            retained_times(&bus),
            (139..200).chain([0]).collect::<Vec<_>>()
        );
        bus.publish(sample_spot(200));
        assert_eq!(
            retained_times(&bus),
            (140..200).chain([0, 200]).collect::<Vec<_>>()
        );
        // The high-water mark cannot move backwards on a late publish.
        assert_eq!(bus.recent.lock().unwrap().newest_sample_ts, 200);
    }

    #[test]
    fn select_recent_returns_the_newest_matching_entries_oldest_first() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0);
        for ts in 0..10 {
            bus.publish(sample_spot(ts));
        }
        let even = |entry: &BusSpot| entry.spot.sample_ts.is_multiple_of(2);
        let selected = bus.select_recent(even, 3);
        assert_eq!(
            selected
                .iter()
                .map(|e| e.spot.sample_ts)
                .collect::<Vec<_>>(),
            [4, 6, 8]
        );
        assert!(bus.select_recent(even, 0).is_empty());
        assert_eq!(
            bus.select_recent(even, 100)
                .iter()
                .map(|e| e.spot.sample_ts)
                .collect::<Vec<_>>(),
            [0, 2, 4, 6, 8]
        );
    }

    #[test]
    fn new_defaults_to_thirty_minutes_and_huge_values_do_not_panic() {
        let bus = SpotBus::new(1.0, SystemTime::UNIX_EPOCH, 0);
        assert_eq!(bus.history_minutes(), DEFAULT_HISTORY_MINUTES);
        assert_eq!(DEFAULT_HISTORY_MINUTES, 30);
        let bus = bus.with_history_minutes(u32::MAX);
        bus.publish(sample_spot(u64::MAX));
        assert_eq!(bus.recent(1).len(), 1);
    }

    fn sample_relay() -> crate::relay::RelaySpot {
        crate::relay::RelaySpot {
            spotter: Arc::from("W3XYZ-2"),
            callsign: "K5ARH".to_string(),
            freq_hz: 14_027_100.0,
            mode: crate::relay::RelayMode::Cw { wpm: 28 },
            snr_db: 30,
            spot_type: manta_spot::SpotType::Cq,
            unix_ts: 1_700_000_000,
        }
    }

    /// MAN-320 D4: a relayed spot reaches only `subscribe_relay()`.
    #[tokio::test]
    async fn a_relayed_spot_reaches_relay_subscribers_only() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let mut own = bus.subscribe();
        let mut json = bus.subscribe_json();
        let mut live = bus.subscribe_live();
        let mut relay = bus.subscribe_relay();
        assert!(bus.publish_relay(sample_relay()));
        assert_eq!(relay.try_recv().unwrap(), sample_relay());
        assert!(own.try_recv().is_err());
        assert!(json.try_recv().is_err());
        assert!(live.try_recv().is_err());
    }

    #[test]
    fn publish_relay_without_subscribers_is_not_an_error() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        assert!(!bus.publish_relay(sample_relay()));
    }

    /// A relayed spot leaves `recent()` and the occurrence counts alone: the
    /// next own spot of the same call still counts as its first.
    #[tokio::test]
    async fn a_relayed_spot_does_not_touch_occurrence_counts_or_history() {
        let bus = SpotBus::new(96_000.0, SystemTime::now(), 0);
        let _relay = bus.subscribe_relay();
        let mut own = bus.subscribe();
        bus.publish_relay(sample_relay());
        bus.publish_relay(sample_relay());
        assert!(bus.recent(10).is_empty());
        let mut spot = sample_spot(0);
        spot.callsign = "K5ARH".to_string();
        bus.publish(spot);
        assert_eq!(own.recv().await.unwrap().occurrence_count, 1);
    }
}
