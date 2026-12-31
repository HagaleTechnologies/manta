//! Per-channel order-statistic noise floor + neighborhood floor. SPEC
//! §2.1-2.2. Pure, stateful-per-channel — no track lifecycle here (that's
//! `manta-engine::track`).

use crate::channelizer::power_linear;

/// SPEC §2.1: 250-entry ring = 10 s at 25 Hz decimation (push every 15th hop
/// at the channelizer's fixed 375 Hz hop rate).
const RING_LEN: usize = 250;
const DECIMATION_HOPS: u64 = 15;
/// SPEC §2.1: 280 bins, 0.5 dB wide, spanning -140..0 dBFS.
const HIST_BINS: usize = 280;
const BIN_WIDTH_DB: f64 = 0.5;
pub(crate) const HIST_MIN_DB: f64 = -140.0;
/// SPEC §2.1: floor = 25th percentile (median would be inflated by CW
/// key-down duty cycle up to 50-60% on a busy channel).
const FLOOR_QUANTILE: f64 = 0.25;
/// SPEC §2.2.
const BLOCK_CHANNELS: usize = 32;
const BLOCK_ALLOWANCE_DB: f64 = 3.0;
/// SPEC §2.2 "Startup", MAN-115: for a channel's first 25 ring pushes (1 s
/// at 25 Hz decimation) after its block's leading silence, its effective
/// floor is never below its block's seed. A 1-4 entry ring's lower
/// quartile is just its minimum, which sits far below the true floor on
/// chi-squared noise and would let noise pass `rise` almost everywhere;
/// the seed is what makes a sub-second warm-up safe
/// (docs/DECISIONS/2026-10-11-man115-startup-latency.md).
const SEED_PUSHES: usize = 25;
/// SPEC §2.2 "Startup", MAN-115: the seed is the running mean of the
/// block median of raw power minus 10*log10(ln 2 / ln(4/3)) ~ 3.8 dB, the
/// median-to-lower-quartile gap of a chi-squared 2-DOF power, so it
/// estimates the same quantity the ring converges to.
const SEED_OFFSET_DB: f64 = 3.8;

/// SPEC §2.3: tau=40ms at the channelizer's fixed 375 Hz hop rate ->
/// alpha = 1 - e^(-2.667/40).
pub(crate) const GATE_EMA_ALPHA: f64 = 0.0645;

/// MAN-751: the most entries the quartile cursor keeps sorted. Stationary
/// noise puts about 6 to 8 of a 250-entry ring in the quartile's 0.5 dB
/// bin; a fuller bin falls back to the scan.
const MEMBER_CAP: usize = 32;
/// MAN-831: a rebuilt cache takes neighbouring bins while it holds at most
/// this many entries, leaving room for pushes before it overflows.
const MEMBER_FILL: usize = 24;

fn bin_index(power_db: f64) -> usize {
    (((power_db - HIST_MIN_DB) / BIN_WIDTH_DB).floor() as isize).clamp(0, HIST_BINS as isize - 1)
        as usize
}

/// One channel's order-statistic floor estimator: a 250-entry ring backed
/// by a 280-bin histogram that locates the quantile's bin without sorting;
/// the quantile itself is the exact ring value of that rank. SPEC §2.1.
///
/// MAN-751: a read keeps the cursor (`lo_bin`, `below`) where it found the
/// rank. `push_at` keeps `below` current and maintains the sorted `members`
/// cache when it is valid. A valid cache lets the read index it without
/// scanning the ring.
///
/// MAN-831: the cache covers the bin range `lo_bin..=hi_bin`, so a read
/// whose rank stays inside the range neither walks the histogram nor
/// rescans the ring. The layout is `repr(C, align(64))` and its field
/// order is load-bearing on the Pi 4: every scalar a push or read touches
/// and the head of `members` share the record's first cache line, so a
/// push waits on one dependent miss instead of three
/// (docs/DECISIONS/2026-12-31-man831-floor-miss-chain.md).
#[repr(C, align(64))]
struct ChannelFloor {
    ring_pos: usize,
    filled: usize,
    /// MAN-751: the lowest bin of the cursor (bin 0 before the first read,
    /// where the old walk started). MAN-831: the low end of the cached
    /// range.
    lo_bin: u16,
    /// MAN-831: the high end of the cached range, `lo_bin <= hi_bin`.
    hi_bin: u16,
    /// MAN-751: ring entries in bins below `lo_bin`, kept current by
    /// `push_at`.
    below: u16,
    /// MAN-115: bottom-bin entries pushed before the block's first
    /// non-silent push (a source opening with digital silence) still in
    /// the ring. The ring is FIFO, so they are always its oldest entries.
    lead_silent: u16,
    /// MAN-831: while `members_valid`, `members[..members_len]` are exactly
    /// the ring entries of bins `lo_bin..=hi_bin`, sorted by
    /// `f64::total_cmp`, with `1 <= lo_bin`. For bins 1 and up that order
    /// is the order of (bin, value): NaN and -inf sit in bin 0, and both
    /// zeros and +inf share bin 279.
    members_valid: bool,
    members_len: u8,
    members: [f64; MEMBER_CAP],
    hist: [u8; HIST_BINS],
    ring: [u16; RING_LEN],
    /// MAN-633: the exact dB value of each ring entry, so the floor is a
    /// measured power rather than a bin centre. A bin centre sits on a
    /// fixed absolute grid, so scaling the input moved the floor by a
    /// different amount than the input and flipped threshold detections.
    vals: [f64; RING_LEN],
}

impl ChannelFloor {
    fn new() -> Self {
        ChannelFloor {
            ring_pos: 0,
            filled: 0,
            lo_bin: 0,
            hi_bin: 0,
            below: 0,
            lead_silent: 0,
            members_valid: false,
            members_len: 0,
            members: [0.0; MEMBER_CAP],
            hist: [0; HIST_BINS],
            ring: [0; RING_LEN],
            vals: [0.0; RING_LEN],
        }
    }

    /// One decimated push into ring slot `pos`, which must be `ring_pos`.
    /// MAN-831: `FloorBank` passes the slot it computed once for every
    /// channel, so `vals[pos]` and `ring[pos]` do not wait on this record's
    /// `ring_pos` arriving from memory.
    fn push_at(&mut self, pos: usize, power_db: f64) {
        debug_assert_eq!(pos, self.ring_pos, "MAN-831: bank slot != ring_pos");
        let bin = bin_index(power_db);
        if self.filled == RING_LEN {
            let evict_bin = self.ring[pos] as usize;
            let evict_val = self.vals[pos];
            self.hist[evict_bin] = self.hist[evict_bin].saturating_sub(1);
            // While any leading silence is left it is the oldest entry.
            if evict_bin == 0 {
                self.lead_silent = self.lead_silent.saturating_sub(1);
            }
            self.cursor_leave(evict_bin, evict_val);
        } else {
            self.filled += 1;
        }
        self.ring[pos] = bin as u16;
        self.vals[pos] = power_db;
        self.hist[bin] = self.hist[bin].saturating_add(1);
        self.cursor_enter(bin, power_db);
        self.ring_pos = (pos + 1) % RING_LEN;
    }

    /// A push into the record's own next slot.
    #[cfg(test)]
    fn push(&mut self, power_db: f64) {
        self.push_at(self.ring_pos, power_db)
    }

    /// MAN-751: an entry left the ring.
    #[inline]
    fn cursor_leave(&mut self, bin: usize, v: f64) {
        if bin < self.lo_bin as usize {
            self.below -= 1;
        } else if bin <= self.hi_bin as usize && self.members_valid {
            let m = self.members_len as usize;
            let i = self.members[..m].partition_point(|x| x.total_cmp(&v).is_lt());
            debug_assert_eq!(self.members[i].to_bits(), v.to_bits());
            self.members.copy_within(i + 1..m, i);
            self.members_len -= 1;
        }
    }

    /// MAN-751: an entry joined the ring.
    #[inline]
    fn cursor_enter(&mut self, bin: usize, v: f64) {
        if bin < self.lo_bin as usize {
            self.below += 1;
        } else if bin <= self.hi_bin as usize && self.members_valid {
            let m = self.members_len as usize;
            if m == MEMBER_CAP {
                self.members_valid = false;
            } else {
                let i = self.members[..m].partition_point(|x| x.total_cmp(&v).is_lt());
                self.members.copy_within(i..m, i + 1);
                self.members[i] = v;
                self.members_len += 1;
            }
        }
    }

    /// SPEC §2.1: 25th percentile. A cumulative histogram scan finds the
    /// bin holding the target rank; the result is the exact ring value of
    /// that rank (MAN-633). The bottom bin, which also holds digital
    /// silence and anything below its range, still reads as its centre.
    /// Startup (ring partially filled): quantile is taken over whatever's
    /// present, less `skip` bottom-bin entries.
    ///
    /// MAN-751: leaving out `skip` bottom-bin entries makes the target the
    /// `(target + skip)`-th smallest of the whole ring, so one cursor
    /// serves both reads. MAN-831: a rank inside the cached range
    /// `lo_bin..=hi_bin` indexes `members` directly; any other rank
    /// repositions the range from where the last read left it.
    fn quantile_db(&mut self, q: f64, skip: usize) -> f64 {
        let n = self.filled - skip;
        if n == 0 {
            return HIST_MIN_DB;
        }
        let target = ((q * n as f64).ceil() as usize).max(1);
        let r = target + skip;
        let below = self.below as usize;
        let out = if self.members_valid && r > below && r <= below + self.members_len as usize {
            self.members[r - below - 1]
        } else {
            self.reposition(r)
        };
        debug_assert_eq!(
            out.to_bits(),
            self.quantile_db_scan(q, skip).to_bits(),
            "MAN-751: cursor read diverged from the scan"
        );
        out
    }

    /// MAN-831: the whole-ring rank `r` (1-based) lies outside the cached
    /// range. Walk the histogram from `lo_bin` to the bin holding it. Bin 0
    /// reads as its centre. A bin over `MEMBER_CAP` selects among its
    /// entries with the cache left invalid. Otherwise the range grows
    /// alternately up and down from that bin while it holds at most
    /// `MEMBER_FILL` entries, and the rebuilt cache answers the read.
    #[cold]
    fn reposition(&mut self, r: usize) -> f64 {
        let (mut b, mut below) = (self.lo_bin as usize, self.below as usize);
        while r <= below {
            b -= 1;
            below -= self.hist[b] as usize;
        }
        while r > below + self.hist[b] as usize {
            below += self.hist[b] as usize;
            b += 1;
        }
        self.members_valid = false;
        let count = self.hist[b] as usize;
        if b == 0 || count > MEMBER_CAP {
            self.lo_bin = b as u16;
            self.hi_bin = b as u16;
            self.below = below as u16;
            return if b == 0 {
                HIST_MIN_DB + 0.5 * BIN_WIDTH_DB
            } else {
                self.nth_in_bin(b as u16, r - below)
            };
        }
        let (mut lo, mut hi, mut count) = (b, b, count);
        loop {
            let mut grew = false;
            if hi + 1 < HIST_BINS && count + self.hist[hi + 1] as usize <= MEMBER_FILL {
                hi += 1;
                count += self.hist[hi] as usize;
                grew = true;
            }
            if lo > 1 && count + self.hist[lo - 1] as usize <= MEMBER_FILL {
                lo -= 1;
                count += self.hist[lo] as usize;
                below -= self.hist[lo] as usize;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        self.lo_bin = lo as u16;
        self.hi_bin = hi as u16;
        self.below = below as u16;
        self.rebuild_members();
        self.members[r - below - 1]
    }

    /// MAN-751: the cached range's entries, sorted, from one pass over the
    /// ring. MAN-831: every bin of `lo_bin..=hi_bin`, not one.
    fn rebuild_members(&mut self) {
        let (lo, hi) = (self.lo_bin, self.hi_bin);
        let mut m = 0;
        for (&b, &v) in self.ring[..self.filled]
            .iter()
            .zip(&self.vals[..self.filled])
        {
            if lo <= b && b <= hi {
                self.members[m] = v;
                m += 1;
            }
        }
        self.members[..m].sort_unstable_by(f64::total_cmp);
        self.members_len = m as u8;
        self.members_valid = true;
    }

    /// The pre-MAN-751 read: walk the histogram from bin 0, then select
    /// among the bin's entries. Debug builds check every cursor read
    /// against it (MAN-751 D5: compiled in every profile, because
    /// `debug_assert_eq!` type-checks its arguments in release too).
    fn quantile_db_scan(&self, q: f64, skip: usize) -> f64 {
        let n = self.filled - skip;
        if n == 0 {
            return HIST_MIN_DB;
        }
        let target = ((q * n as f64).ceil() as usize).max(1);
        let mut cum = 0usize;
        for (b, &c) in self.hist.iter().enumerate() {
            cum += if b == 0 {
                c as usize - skip
            } else {
                c as usize
            };
            if cum >= target {
                if b == 0 {
                    return HIST_MIN_DB + 0.5 * BIN_WIDTH_DB;
                }
                // The target is the (target - before)-th smallest entry
                // of bin b, where `before` entries sit in lower bins.
                let rank = target - (cum - c as usize);
                return self.nth_in_bin(b as u16, rank);
            }
        }
        HIST_MIN_DB + (HIST_BINS as f64 - 0.5) * BIN_WIDTH_DB
    }

    /// The `rank`-th smallest (1-based) exact value among the ring's
    /// entries in `bin`. The histogram guarantees at least `rank` exist.
    fn nth_in_bin(&self, bin: u16, rank: usize) -> f64 {
        let mut buf = [0.0f64; RING_LEN];
        let mut m = 0;
        for (&b, &v) in self.ring[..self.filled]
            .iter()
            .zip(&self.vals[..self.filled])
        {
            if b == bin {
                buf[m] = v;
                m += 1;
            }
        }
        let in_bin = &mut buf[..m];
        let (_, nth, _) = in_bin.select_nth_unstable_by(rank - 1, f64::total_cmp);
        *nth
    }

    fn floor_db(&mut self) -> f64 {
        self.quantile_db(FLOOR_QUANTILE, 0)
    }

    /// MAN-115: the lower quartile without the leading silence, or the raw
    /// one when the ring holds nothing else. Never below `floor_db`.
    fn usable_floor_db(&mut self) -> f64 {
        let skip = self.lead_silent as usize;
        if skip == self.filled {
            self.floor_db()
        } else {
            self.quantile_db(FLOOR_QUANTILE, skip)
        }
    }

    /// Ring entries pushed since the block's leading silence ended.
    fn usable_len(&self) -> usize {
        self.filled - self.lead_silent as usize
    }
}

fn median(vals: &[f64]) -> f64 {
    // MAN-831: the same order statistics the stable sort puts at n/2 - 1
    // and n/2, found by selection with the same comparator. Values equal
    // under `partial_cmp` have equal bits except -0.0 and +0.0, whose order
    // only the stable sort fixes, so a zero result takes that path.
    let n = vals.len();
    if n == 0 {
        return HIST_MIN_DB;
    }
    let cmp = |a: &f64, b: &f64| a.partial_cmp(b).unwrap();
    let mut buf = [0.0f64; BLOCK_CHANNELS];
    let v = &mut buf[..n];
    v.copy_from_slice(vals);
    let (lower, upper, _) = v.select_nth_unstable_by(n / 2, cmp);
    let upper = *upper;
    let out = if n % 2 == 1 {
        upper
    } else {
        let low = lower
            .iter()
            .copied()
            .max_by(cmp)
            .expect("an even block has a lower half");
        0.5 * (low + upper)
    };
    if out == 0.0 {
        median_by_sort(vals)
    } else {
        out
    }
}

/// The pre-MAN-831 block median: a stable sort of a stack copy.
fn median_by_sort(vals: &[f64]) -> f64 {
    // MAN-751: a stack copy, sorted by the same stable sort and comparator
    // as before, so the same bits come out without a heap allocation.
    // Both callers pass one block, at most `BLOCK_CHANNELS` long.
    let mut buf = [0.0f64; BLOCK_CHANNELS];
    let v = &mut buf[..vals.len()];
    v.copy_from_slice(vals);
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n == 0 {
        return HIST_MIN_DB;
    }
    if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    }
}

/// Per-channel noise floor across the whole channelizer output. SPEC
/// §2.1-2.2. Call `update` once per hop with that hop's per-channel power
/// in both units, the same hop each time: dB (`manta_dsp::channelizer::power_db`
/// applied to each `HopOutput.power[k]`) and the linear `HopOutput.power`
/// itself (MAN-526: the linear EMA reads it directly instead of undoing the
/// `log10`); query `effective_floor_db` any time.
pub struct FloorBank {
    channels: Vec<ChannelFloor>,
    floor_db: Vec<f64>,
    /// MAN-115: `floor_db` without each ring's leading silence; equal to
    /// it once that silence has left the ring. `block_floor_db` is the
    /// block median of these.
    usable_floor_db: Vec<f64>,
    block_floor_db: Vec<f64>,
    hop_counter: u64,
    /// Per-hop EMA (tau = 40 ms, same alpha as Gate) of each channel's
    /// LINEAR power, kept here so the decoder's spectral noise reference
    /// (SPEC v2 §2.2) needs no extra per-channel state.
    ///
    /// Codex review, PR #161 round 12: SPEC v2 §2.1-2.2 defines `P_s` as
    /// an EMA of LINEAR channel power, not dB. Averaging dB values
    /// directly understates exactly the transient this reference exists
    /// to catch: a one-hop rise from -90 to -30 dB averages to about
    /// -86 dB in dB-space (`GATE_EMA_ALPHA` is small, so the dB-space
    /// mean barely moves) but about -42 dB in linear-power space -- the
    /// correct answer, since a linear-power EMA is dominated by the
    /// large new value the way real leakage power actually behaves.
    /// Stored in linear units; `spectral_reference_db` converts the
    /// selected minimum back to dB when read.
    smoothed_lin: Vec<f64>,
    smoothed_init: bool,
    /// MAN-115: per-block sum of the block median of raw power over the
    /// first `SEED_PUSHES` decimated hops, and how many were summed.
    seed_sum_db: Vec<f64>,
    seed_pushes: Vec<u32>,
    /// MAN-526: each channel's rise floor `F_rise` (SPEC §2.3), recomputed
    /// after every decimated push, the only place its inputs change.
    /// `Gate` keys its cached linear rise threshold on this value.
    rise_floor_db: Vec<f64>,
    /// MAN-748: each channel's effective floor `F[k]` (SPEC §2.2), recomputed
    /// after every decimated push, the only place its inputs change. Refreshed
    /// before `rise_floor_db`, which reads it.
    effective_floor_db: Vec<f64>,
}

/// `10^(db/10)`. MAN-526: used only for `FloorBank::new`'s initial
/// `smoothed_lin`; per-hop updates read the linear power directly
/// (`channelizer::power_linear`) instead of undoing `power_db`.
fn db_to_linear(db: f64) -> f64 {
    10f64.powf(db / 10.0)
}

impl FloorBank {
    /// A fresh floor bank for `n_channels` channels, all floors starting at
    /// the histogram's minimum (-140 dBFS) until the first `update`. For
    /// the first second after each block's leading silence,
    /// `effective_floor_db` is held at or above the block-median seed
    /// while the rings fill. SPEC §2.1-2.2.
    pub fn new(n_channels: usize) -> Self {
        let n_blocks = n_channels.div_ceil(BLOCK_CHANNELS);
        FloorBank {
            channels: (0..n_channels).map(|_| ChannelFloor::new()).collect(),
            floor_db: vec![HIST_MIN_DB; n_channels],
            usable_floor_db: vec![HIST_MIN_DB; n_channels],
            block_floor_db: vec![HIST_MIN_DB; n_blocks],
            hop_counter: 0,
            smoothed_lin: vec![db_to_linear(HIST_MIN_DB); n_channels],
            smoothed_init: false,
            seed_sum_db: vec![0.0; n_blocks],
            seed_pushes: vec![0; n_blocks],
            rise_floor_db: vec![HIST_MIN_DB; n_channels],
            effective_floor_db: vec![HIST_MIN_DB; n_channels],
        }
    }

    /// Number of channels this bank was constructed for.
    pub fn n_channels(&self) -> usize {
        self.channels.len()
    }

    /// One hop's per-channel power, in dB (`power_db`) and linear
    /// (`power`, the hop's `HopOutput.power`), both for the same hop.
    /// Internally decimates to 25 Hz (every 15th hop) per SPEC §2.1; cheap
    /// to call every hop.
    pub fn update(&mut self, power_db: &[f64], power: &[f32]) {
        self.update_holding_reference(power_db, power, false);
    }

    /// `update`, except that with `hold_reference` set the spectral
    /// reference's EMA (`smoothed_lin`, SPEC v2 §2.2) does not step this
    /// hop. MAN-312 (SPEC §2.7): a static crash lifts every channel at
    /// once, so it would lift a running track's neighbour reference along
    /// with the track; the decoder hold keeps the reference from before
    /// the crash. The floor rings still take their decimated push, so the
    /// order-statistic floor and its timing are unchanged. The first call
    /// always seeds the reference: there is nothing to hold yet.
    pub fn update_holding_reference(
        &mut self,
        power_db: &[f64],
        power: &[f32],
        hold_reference: bool,
    ) {
        assert_eq!(
            power_db.len(),
            self.channels.len(),
            "FloorBank::update: power_db length {} does not match n_channels {}",
            power_db.len(),
            self.channels.len()
        );
        assert_eq!(
            power.len(),
            power_db.len(),
            "FloorBank::update: power length {} does not match power_db length {}",
            power.len(),
            power_db.len()
        );
        if !self.smoothed_init {
            for (s, &p) in self.smoothed_lin.iter_mut().zip(power) {
                *s = power_linear(p);
            }
            self.smoothed_init = true;
        } else if !hold_reference {
            for (s, &p) in self.smoothed_lin.iter_mut().zip(power) {
                let p_lin = power_linear(p);
                *s += GATE_EMA_ALPHA * (p_lin - *s);
            }
        }
        if self.hop_counter.is_multiple_of(DECIMATION_HOPS) {
            for b in 0..self.block_floor_db.len() {
                let start = b * BLOCK_CHANNELS;
                let end = (start + BLOCK_CHANNELS).min(self.channels.len());
                // A block median below the histogram's range is digital
                // silence (a source still opening), not noise: averaged in
                // dB, one -200 dB push would drag the seed ~50 dB low.
                let block_median = median(&power_db[start..end]);
                if (self.seed_pushes[b] as usize) < SEED_PUSHES && block_median >= HIST_MIN_DB {
                    self.seed_sum_db[b] += block_median;
                    self.seed_pushes[b] += 1;
                }
            }
            // MAN-831: every channel has pushed on every earlier decimated
            // hop since `FloorBank::new`, so all rings share this slot.
            let pos = ((self.hop_counter / DECIMATION_HOPS) % RING_LEN as u64) as usize;
            // MAN-751: one pass per channel: push, then read. Each channel's
            // reads depend only on its own ring and its block's seed count,
            // which the loop above has already settled.
            for (k, (ch, &p)) in self.channels.iter_mut().zip(power_db).enumerate() {
                ch.push_at(pos, p);
                // A block with no seed push yet is still in leading silence.
                if bin_index(p) == 0 && self.seed_pushes[k / BLOCK_CHANNELS] == 0 {
                    ch.lead_silent += 1;
                }
                self.floor_db[k] = ch.floor_db();
                self.usable_floor_db[k] = if ch.lead_silent == 0 {
                    self.floor_db[k]
                } else {
                    ch.usable_floor_db()
                };
            }
            for (b, block_floor) in self.block_floor_db.iter_mut().enumerate() {
                let start = b * BLOCK_CHANNELS;
                let end = (start + BLOCK_CHANNELS).min(self.channels.len());
                *block_floor = median(&self.usable_floor_db[start..end]);
            }
            for k in 0..self.channels.len() {
                self.effective_floor_db[k] = self.compute_effective_floor_db(k);
            }
            for k in 0..self.channels.len() {
                self.rise_floor_db[k] = self.compute_rise_floor_db(k);
            }
        }
        self.hop_counter += 1;
    }

    /// SPEC §2.3's rise floor `F_rise[k]`, from the decimated state. Only
    /// the decimated branch of `update_holding_reference` changes its
    /// inputs, so it is computed there and cached in `rise_floor_db`.
    /// MAN-748: it reads the effective-floor cache, so that cache is
    /// refreshed first.
    fn compute_rise_floor_db(&self, k: usize) -> f64 {
        let f = self.effective_floor_db(k);
        // A channel quartile can underestimate noise relative to integrated
        // means. Clamp rise to the block quartile and retain the same
        // block seed for rise until the full ten-second ring is available.
        // Drop and SNR continue to use the unmodified effective floor.
        let block = k / BLOCK_CHANNELS;
        let pushes = self.seed_pushes[block];
        let block_floor = f.max(self.block_floor_db[block]);
        if self.channels[k].usable_len() < RING_LEN && pushes > 0 {
            block_floor.max(self.seed_sum_db[block] / pushes as f64 - SEED_OFFSET_DB)
        } else {
            block_floor
        }
    }

    /// Raw per-channel lower quartile, before the neighborhood clamp. SPEC §2.1.
    /// Until the first update this is initialized state, not a measurement.
    pub fn channel_floor_db(&self, k: usize) -> f64 {
        self.floor_db[k]
    }

    /// Effective floor `F[k] = min(F_ch[k], F_blk[k/32] + 3dB)`. SPEC §2.2.
    /// MAN-115: while channel `k`'s ring holds fewer than `SEED_PUSHES`
    /// entries taken since its block's leading silence ended, raised to at
    /// least its block's seed (the mean block median of raw power so far,
    /// minus `SEED_OFFSET_DB`). The seed only ever raises the floor, so a
    /// wrong seed costs sensitivity for at most the first second after the
    /// leading silence and never adds tracks. `channel_floor_db` stays raw.
    ///
    /// Bottom-bin entries a ring took during that leading silence (a
    /// stream that opens with exact zeros) are left out of `F_ch` and
    /// `F_blk` here until they leave the ring; counted, they would pin the
    /// lower quartile at -140 dB. Later bottom-bin entries count as usual.
    ///
    /// MAN-748: a cached read. The value is refreshed at each decimated
    /// push, the only place its inputs change.
    #[inline]
    pub fn effective_floor_db(&self, k: usize) -> f64 {
        self.effective_floor_db[k]
    }

    /// The uncached `F[k]`; `effective_floor_db` reads its value cached at the
    /// last decimated push.
    fn compute_effective_floor_db(&self, k: usize) -> f64 {
        let block = k / BLOCK_CHANNELS;
        let f = self.usable_floor_db[k].min(self.block_floor_db[block] + BLOCK_ALLOWANCE_DB);
        let pushes = self.seed_pushes[block];
        if self.channels[k].usable_len() < SEED_PUSHES && pushes > 0 {
            f.max(self.seed_sum_db[block] / pushes as f64 - SEED_OFFSET_DB)
        } else {
            f
        }
    }

    /// SPEC v2 §2.2: minimum of the 40 ms-smoothed power over the six
    /// guard-banded neighbor channels c±2..c±4 (wrapping), in dB,
    /// uncorrected for the min-of-six bias (the decoder applies it).
    pub fn spectral_reference_db(&self, c: usize) -> f64 {
        let n = self.smoothed_lin.len() as isize;
        let mut m = f64::INFINITY;
        for d in [-4isize, -3, -2, 2, 3, 4] {
            let k = (c as isize + d).rem_euclid(n) as usize;
            m = m.min(self.smoothed_lin[k]);
        }
        10.0 * m.log10()
    }
}

/// Per-channel two-look linear-power rise gate (optionally ORed with the
/// EMA rise) and EMA-based drop/SNR. Lifecycle confirmation and hang
/// counters live in manta-engine.
pub struct Gate {
    smoothed_db: Vec<f64>,
    initialized: Vec<bool>,
    on_snr_db: f32,
    off_snr_db: f32,
    looks: Vec<PowerLooks>,
    /// Optional EMA rise threshold, ORed with the two-look rise.
    ema_on_snr_db: Option<f32>,
    /// MAN-526: the `F_rise` (`FloorBank::rise_floor_db`) each channel's
    /// cached `thr_lin` was computed from, NaN until the first judge.
    /// Keyed by value, not by an update counter, so a gate judged against
    /// a different or changed `FloorBank` recomputes on its own.
    thr_src_db: Vec<f64>,
    /// MAN-526: `10^((F_rise + on_snr_db)/10)`, the linear window
    /// threshold, recomputed only when `thr_src_db` no longer matches.
    thr_lin: Vec<f64>,
    /// How many times `refresh_threshold` recomputed a threshold.
    #[cfg(test)]
    thr_recomputes: u64,
}

/// MAN-109: the two-look rise applies only on a channel whose recent
/// window is the largest within this many channels (wrapping); elsewhere
/// only the EMA rise applies.
const SKIRT_CHANNELS: usize = 2;

// One ring per length, shared cursor across channels. The recent and previous
// sums always describe adjacent, disjoint M-hop windows. Storage is allocated
// once; update does no per-look allocation.
//
// MAN-749: the ring is hop-major -- slot `s` of channel `k` is
// `ring[s * n + k]` -- so one hop's writes are consecutive instead of landing
// `n * 16` bytes apart. The once-per-revolution rebase adds each channel's
// slots in ascending slot order starting from `-0.0`, the value
// `Iterator::sum` folds from, so every sum keeps the exact bits of the old
// channel-major layout.
struct PowerLooks {
    m: usize,
    n: usize,
    cursor: usize,
    filled: usize,
    /// Hop-major: slot `s` of channel `k` is `ring[s * n + k]`.
    ring: Vec<f64>,
    recent: Vec<f64>,
    previous: Vec<f64>,
}

impl PowerLooks {
    fn new(n: usize, m: usize) -> Self {
        assert!(
            m > 0 && m <= 375,
            "integrator length must be in 1..=375 hops"
        );
        Self {
            m,
            n,
            cursor: 0,
            filled: 0,
            ring: vec![0.0; n * 2 * m],
            recent: vec![0.0; n],
            previous: vec![0.0; n],
        }
    }
    fn push(&mut self, k: usize, power: f64) {
        let old = self.cursor * self.n + k;
        let middle = ((self.cursor + self.m) % (2 * self.m)) * self.n + k;
        self.previous[k] += self.ring[middle] - self.ring[old];
        self.recent[k] += power - self.ring[middle];
        self.ring[old] = power;
    }
    fn advance(&mut self) {
        self.cursor = (self.cursor + 1) % (2 * self.m);
        self.filled = (self.filled + 1).min(2 * self.m);
        // Subtraction can erase weak samples after a large level drop.
        // Rebase once per ring revolution, bounding that error to 2*M hops.
        // At cursor zero the oldest window occupies the first half. Each
        // channel's slots are added in ascending order from `-0.0`, exactly
        // what the channel-major `.iter().sum()` folded from.
        if self.cursor == 0 {
            self.previous.fill(-0.0);
            self.recent.fill(-0.0);
            for (s, row) in self.ring.chunks_exact(self.n).enumerate() {
                let sums = if s < self.m {
                    &mut self.previous
                } else {
                    &mut self.recent
                };
                for (sum, &v) in sums.iter_mut().zip(row) {
                    *sum += v;
                }
            }
        }
    }
    // A window beside a stronger channel integrates that signal's skirt
    // and key clicks, which fall off away from it and which the EMA sees
    // only as short bursts. Neighbours wrap: channels 0 and n-1 are
    // adjacent in FFT bin order.
    fn beside_stronger(&self, k: usize) -> bool {
        let n = self.recent.len() as isize;
        let s = SKIRT_CHANNELS as isize;
        (-s..=s)
            .map(|d| (k as isize + d).rem_euclid(n) as usize)
            .any(|j| j != k && self.recent[j] > self.recent[k])
    }
    fn rises(&self, k: usize, threshold: f64) -> bool {
        self.filled == 2 * self.m
            && self.recent[k] >= threshold * self.m as f64
            && self.previous[k] >= threshold * self.m as f64
    }
}

impl Gate {
    /// A fresh gate for `n_channels` channels, configured with the SPEC §9
    /// `detector.on_snr_db`/`detector.off_snr_db` thresholds. All channels
    /// start uninitialized (the first `update` call seeds each channel's
    /// smoothed power directly from that hop's raw power, per SPEC §2.3).
    pub fn new(n_channels: usize, on_snr_db: f32, off_snr_db: f32, lengths: &[u16]) -> Self {
        assert!(
            !lengths.is_empty(),
            "at least one integration length is required"
        );
        let mut looks = Vec::new();
        for &m in lengths {
            if !looks
                .iter()
                .any(|look: &PowerLooks| look.m == usize::from(m))
            {
                looks.push(PowerLooks::new(n_channels, usize::from(m)));
            }
        }
        Gate {
            smoothed_db: vec![0.0; n_channels],
            initialized: vec![false; n_channels],
            on_snr_db,
            off_snr_db,
            looks,
            ema_on_snr_db: None,
            thr_src_db: vec![f64::NAN; n_channels],
            thr_lin: vec![0.0; n_channels],
            #[cfg(test)]
            thr_recomputes: 0,
        }
    }

    /// Also rise when the 40 ms EMA is at least `on_snr_db` over the
    /// effective floor (SPEC §2.3's EMA rule), so a strong onset rises
    /// before the integration windows fill.
    pub fn with_ema_rise(mut self, on_snr_db: f32) -> Self {
        self.ema_on_snr_db = Some(on_snr_db);
        self
    }

    /// One hop's rise/drop booleans per channel, against `floor`'s current
    /// effective floor. Rise is the EMA rule when `with_ema_rise` is set, or
    /// two full disjoint windows clearing the on threshold. The window path
    /// is withheld when the channel's wrapping ±2 neighbourhood holds a
    /// stronger recent window (`beside_stronger`). Drop uses the EMA.
    ///
    /// `power_db` and `power` are the same hop in dB and linear units: the
    /// EMA runs in dB (SPEC §2.3), the windows integrate linear power.
    pub fn update(
        &mut self,
        power_db: &[f64],
        power: &[f32],
        floor: &FloorBank,
    ) -> (Vec<bool>, Vec<bool>) {
        assert_eq!(
            power_db.len(),
            self.smoothed_db.len(),
            "Gate::update: power_db length {} does not match n_channels {}",
            power_db.len(),
            self.smoothed_db.len()
        );
        assert_eq!(
            power.len(),
            power_db.len(),
            "Gate::update: power length {} does not match power_db length {}",
            power.len(),
            power_db.len()
        );
        let mut rise = vec![false; power_db.len()];
        let mut drop = vec![false; power_db.len()];
        for (k, (&p_db, &p)) in power_db.iter().zip(power).enumerate() {
            self.smoothed_db[k] = if self.initialized[k] {
                self.smoothed_db[k] + GATE_EMA_ALPHA * (p_db - self.smoothed_db[k])
            } else {
                self.initialized[k] = true;
                p_db
            };
            let linear = power_linear(p);
            for look in &mut self.looks {
                look.push(k, linear);
            }
        }
        for look in &mut self.looks {
            look.advance();
        }
        for k in 0..power_db.len() {
            let threshold = self.refresh_threshold(k, floor);
            (rise[k], drop[k]) = self.judge(k, floor, threshold);
        }
        (rise, drop)
    }

    /// MAN-312 (SPEC §2.7): this hop's rise/drop booleans from the current
    /// smoothed power, without stepping the EMA, against `floor`'s current
    /// effective floor. During a static crash the band-wide energy would
    /// otherwise carry every channel's `S[k]` over the rise threshold and
    /// keep it there for tens of hops after the crash ends. A channel no
    /// `update` has seeded yet reports `(false, false)`.
    ///
    /// MAN-526: `&mut` only to refresh the cached linear rise threshold
    /// when `floor`'s `F_rise` moved (a crash can hold for many decimated
    /// pushes); the EMA and the power windows never step here.
    pub fn hold(&mut self, floor: &FloorBank) -> (Vec<bool>, Vec<bool>) {
        assert_eq!(
            floor.n_channels(),
            self.smoothed_db.len(),
            "Gate::hold: floor has {} channels, gate has {}",
            floor.n_channels(),
            self.smoothed_db.len()
        );
        let n = self.smoothed_db.len();
        let mut rise = vec![false; n];
        let mut drop = vec![false; n];
        for k in 0..n {
            if self.initialized[k] {
                let threshold = self.refresh_threshold(k, floor);
                (rise[k], drop[k]) = self.judge(k, floor, threshold);
            }
        }
        (rise, drop)
    }

    /// Channel `k`'s EMA rise alone, against the `with_ema_rise`
    /// threshold. False when that path is off or `k` has not seeded.
    pub fn ema_rise(&self, k: usize, floor: &FloorBank) -> bool {
        self.initialized[k]
            && self
                .ema_on_snr_db
                .is_some_and(|on| self.smoothed_db[k] >= floor.effective_floor_db(k) + on as f64)
    }

    /// MAN-526: channel `k`'s linear window threshold
    /// `10^((F_rise + on_snr_db)/10)`, recomputed only when `floor`'s
    /// `F_rise[k]` differs from the value the cache holds. `F_rise` moves
    /// only on a decimated push (every `DECIMATION_HOPS` hops), so the
    /// `powf` runs at most once per channel per decimated push instead of
    /// once per channel per hop. Same expression and inputs as before, so
    /// the threshold is bit-identical.
    fn refresh_threshold(&mut self, k: usize, floor: &FloorBank) -> f64 {
        let rise_floor = floor.rise_floor_db[k];
        if rise_floor != self.thr_src_db[k] {
            self.thr_src_db[k] = rise_floor;
            self.thr_lin[k] = 10.0_f64.powf((rise_floor + self.on_snr_db as f64) / 10.0);
            #[cfg(test)]
            {
                self.thr_recomputes += 1;
            }
        }
        self.thr_lin[k]
    }

    /// Judge frozen power windows (and the EMA, if enabled) for rise and
    /// the EMA for drop. `threshold` is `refresh_threshold(k, floor)`.
    fn judge(&self, k: usize, floor: &FloorBank, threshold: f64) -> (bool, bool) {
        let f = floor.effective_floor_db(k);
        let ema_rise = self
            .ema_on_snr_db
            .is_some_and(|on| self.smoothed_db[k] >= f + on as f64);
        (
            ema_rise
                || self
                    .looks
                    .iter()
                    .any(|look| look.rises(k, threshold) && !look.beside_stronger(k)),
            self.smoothed_db[k] < f + self.off_snr_db as f64,
        )
    }

    /// The current EMA-smoothed power `S[k,m]` for channel `k`. SPEC §2.3.
    pub fn smoothed_db(&self, k: usize) -> f64 {
        self.smoothed_db[k]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The f32 linear power `power_db` would read as `db` (inverts its
    /// 1e-20 guard, so -200 dB is digital silence, 0.0).
    fn lin(db: &[f64]) -> Vec<f32> {
        db.iter()
            .map(|&d| (10f64.powf(d / 10.0) - 1e-20).max(0.0) as f32)
            .collect()
    }

    /// MAN-526: the tests below speak dB; production passes the hop's
    /// dB and linear power side by side.
    impl FloorBank {
        fn update_db(&mut self, db: &[f64]) {
            self.update(db, &lin(db));
        }
        fn update_holding_reference_db(&mut self, db: &[f64], hold: bool) {
            self.update_holding_reference(db, &lin(db), hold);
        }
    }

    impl Gate {
        fn update_db(&mut self, db: &[f64], floor: &FloorBank) -> (Vec<bool>, Vec<bool>) {
            self.update(db, &lin(db), floor)
        }
    }

    #[test]
    fn integrated_rise_does_not_follow_a_low_channel_quartile_below_its_block() {
        let mut floor = warmed_up_bank(32, -90.0);
        let mut powers = [-90.0; 32];
        powers[0] = -110.0;
        for _ in 0..4000 {
            floor.update_db(&powers);
        }
        assert!(floor.effective_floor_db(0) < -100.0);
        let mut gate = Gate::new(32, 10.0, 3.0, &[23, 38]);
        for _ in 0..500 {
            let (rise, drop) = gate.update_db(&[-90.0; 32], &floor);
            assert!(!rise[0], "the integrated mean must clear the block floor");
            assert!(!drop[0], "drop must still use the channel's original floor");
        }
    }

    #[test]
    fn two_look_rise_ignores_the_skirt_of_a_stronger_neighbor() {
        // VR3 (+45 dB): the windows beside a strong carrier integrate its
        // skirt above threshold; the EMA rise there stays off.
        let bank = warmed_up_bank(8, -90.0);
        let mut gate = Gate::new(8, 10.0, 3.0, &[38]);
        let mut rise = Vec::new();
        for _ in 0..100 {
            (rise, _) = gate.update_db(
                &[-90.0, -90.0, -45.0, -78.0, -78.0, -90.0, -90.0, -78.0],
                &bank,
            );
        }
        assert!(rise[2], "the strong channel rises");
        assert!(!rise[3] && !rise[4], "within two channels: skirt");
        assert!(rise[7], "a local window maximum rises on its windows");
        let mut ema = Gate::new(8, 10.0, 3.0, &[38]).with_ema_rise(10.0);
        for _ in 0..100 {
            (rise, _) = ema.update_db(
                &[-90.0, -90.0, -45.0, -78.0, -78.0, -90.0, -90.0, -78.0],
                &bank,
            );
        }
        assert!(rise[3] && rise[4], "the EMA rise still applies beside it");
    }

    #[test]
    fn two_look_skirt_check_wraps_across_dc() {
        // Channels 0 and n-1 are adjacent in FFT bin order (SPEC §1.1), so
        // a carrier at 1 (or n-2) puts n-1 (or 0) two channels from it.
        let bank = warmed_up_bank(16, -90.0);
        for (strong, skirt) in [(1, 15), (14, 0)] {
            let mut powers = [-90.0; 16];
            powers[strong] = -45.0;
            powers[skirt] = -78.0;
            let mut gate = Gate::new(16, 10.0, 3.0, &[38]);
            let mut rise = Vec::new();
            for _ in 0..100 {
                (rise, _) = gate.update_db(&powers, &bank);
            }
            assert!(rise[strong], "the strong channel {strong} rises");
            assert!(!rise[skirt], "channel {skirt} is {strong}'s skirt");
        }
    }

    #[test]
    fn weak_signal_recovers_after_large_power_drop() {
        let floor = warmed_up_bank(1, -140.0);
        for m in [23, 38] {
            let mut gate = Gate::new(1, 11.0, 3.0, &[m]);
            for _ in 0..2 * m {
                gate.update_db(&[80.0], &floor);
            }
            // Finite, supported powers separated by 180 dB. A bare rolling
            // subtraction loses every weak sample and never rises again.
            let mut rise = false;
            for _ in 0..2 * m {
                rise = gate.update_db(&[-100.0], &floor).0[0];
            }
            assert!(
                rise,
                "M={m}: weak signal lost after old power leaves the ring"
            );
            for _ in 0..1000 {
                assert!(gate.update_db(&[-100.0], &floor).0[0]);
            }
        }
    }

    #[test]
    fn rolling_pairs_match_direct_disjoint_window_means() {
        let bank = warmed_up_bank(1, -90.0);
        let mut gate = Gate::new(1, 10.0, 3.0, &[23, 38]);
        let threshold = 10.0_f64.powf((bank.effective_floor_db(0) + 10.0) / 10.0);
        let mut history = Vec::new();
        for hop in 0..1000 {
            // An isolated short impulse, then repeated marks with gaps and
            // several wraps exercise both OR branches and delayed subtraction.
            let db = if hop == 40 || (hop > 100 && hop % 125 < 80) {
                -77.0
            } else {
                -90.0
            };
            history.push(10.0_f64.powf(db / 10.0));
            let n = history.len();
            let expected = [23, 38].into_iter().any(|m| {
                n >= 2 * m
                    && history[n - m..].iter().sum::<f64>() >= threshold * m as f64
                    && history[n - 2 * m..n - m].iter().sum::<f64>() >= threshold * m as f64
            });
            assert_eq!(gate.update_db(&[db], &bank).0[0], expected, "hop={hop}");
        }
    }

    #[test]
    fn seeded_exponential_noise_never_rises() {
        let bank = warmed_up_bank(1, 10.0 * 0.288_f64.log10());
        let mut gate = Gate::new(1, 10.0, 3.0, &[23, 38]);
        let mut seed = 123u64;
        for _ in 0..10_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let u = ((seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
            assert!(!gate.update_db(&[10.0 * (-u.ln()).log10()], &bank).0[0]);
        }
    }

    #[test]
    fn channelized_noise_calibrates_linear_mean_against_quantile_floor() {
        use crate::channelizer::{power_db, Channelizer};
        use num_complex::Complex32;
        for seed in 1..=3u64 {
            let mut state = seed;
            let mut uniform = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                ((state >> 11) as f64 + 0.5) / (1u64 << 53) as f64
            };
            let mut channelizer = Channelizer::new(96_000.0, 14_000_000.0).unwrap();
            let mut floor = FloorBank::new(1024);
            let mut windows = [PowerLooks::new(1024, 23), PowerLooks::new(1024, 38)];
            let mut offsets = [Vec::new(), Vec::new()];
            for t in 0..11250 {
                let iq: Vec<_> = (0..256)
                    .map(|_| {
                        let radius = (-uniform().ln()).sqrt();
                        let angle = std::f64::consts::TAU * uniform();
                        Complex32::new((radius * angle.cos()) as f32, (radius * angle.sin()) as f32)
                    })
                    .collect();
                for hop in channelizer.process(&iq) {
                    if t < 32 {
                        continue;
                    }
                    let db: Vec<_> = hop.power.iter().map(|&p| power_db(p)).collect();
                    floor.update(&db, &hop.power);
                    for (j, w) in windows.iter_mut().enumerate() {
                        for (k, &p) in hop.power.iter().enumerate() {
                            w.push(k, f64::from(p));
                        }
                        w.advance();
                        if t > 7500 && t % 38 == 0 {
                            for k in (32..992).step_by(31) {
                                offsets[j].push(
                                    floor.effective_floor_db(k)
                                        - 10.0 * (w.recent[k] / w.m as f64).log10(),
                                );
                            }
                        }
                    }
                }
            }
            for (m, values) in [23, 38].into_iter().zip(&mut offsets) {
                values.sort_by(f64::total_cmp);
                let offset = values[values.len() / 2];
                eprintln!("seed={seed} M={m} floor-minus-linear-mean={offset:.3} dB");
                assert!((offset + 5.41).abs() <= 1.0, "M={m}: offset {offset}");
            }
        }
    }

    #[test]
    fn two_looks_require_full_disjoint_windows_and_hold_freezes() {
        let bank = warmed_up_bank(1, -90.0);
        for m in [23, 38] {
            let mut gate = Gate::new(1, 10.0, 3.0, &[m]);
            for hop in 1..=2 * m {
                let (rise, drop) = gate.update_db(&[-78.0], &bank);
                assert_eq!(rise[0], hop == 2 * m, "m={m} hop={hop}");
                assert!(!drop[0]);
                for _ in 0..3 {
                    assert_eq!(gate.hold(&bank), (rise.clone(), drop.clone()));
                }
            }
        }
    }

    #[test]
    fn integrator_preserves_ema_and_drop() {
        let bank = warmed_up_bank(1, -90.0);
        let mut gate = Gate::new(1, 10.0, 3.0, &[23, 38]);
        let mut expected = -90.0;
        for i in 0..500 {
            let x = if (40..150).contains(&i) { -70.0 } else { -90.0 };
            if i > 0 {
                expected += GATE_EMA_ALPHA * (x - expected);
            }
            let (_, drop) = gate.update_db(&[x], &bank);
            assert!((gate.smoothed_db(0) - expected).abs() < 1e-10);
            assert_eq!(drop[0], expected < bank.effective_floor_db(0) + 3.0);
        }
    }

    #[test]
    fn raw_channel_floor_preserves_quartile_when_neighbors_lower_effective_floor() {
        let mut bank = FloorBank::new(64);
        let mut powers = vec![-100.0; 64];
        powers[31] = -40.0;
        bank.update_db(&powers);
        assert_eq!(bank.channel_floor_db(31), -40.0);
        assert_eq!(bank.effective_floor_db(31), -97.0);
    }

    #[test]
    fn quantile_of_uniform_noise_lands_near_25th_percentile() {
        // 250 values 0..249 (dB, offset from HIST_MIN_DB); 25th percentile
        // of a uniform 0..249 population is index ceil(0.25*250)-1 = 62,
        // i.e. value 62 dB above HIST_MIN_DB, landing in the 62.0-62.5 bin.
        let mut ch = ChannelFloor::new();
        for i in 0..250 {
            ch.push(HIST_MIN_DB + i as f64);
        }
        let f = ch.floor_db();
        assert!(
            (f - (HIST_MIN_DB + 62.25)).abs() < 0.5,
            "floor {f}, expected near {}",
            HIST_MIN_DB + 62.25
        );
    }

    #[test]
    fn duty_cycle_does_not_inflate_25th_percentile_floor() {
        // 55% "key down" at -20 dB, 45% "key up" (noise) at -100 dB -- a
        // median estimator would land near -20 dB (inflated by keying); the
        // 25th percentile must stay on the noise rail.
        let mut ch = ChannelFloor::new();
        for i in 0..250 {
            ch.push(if i % 20 < 11 { -20.0 } else { -100.0 });
        }
        assert!(
            ch.floor_db() < -50.0,
            "25th percentile floor {} should stay near the noise rail, not the keyed level",
            ch.floor_db()
        );
    }

    #[test]
    fn ring_evicts_oldest_after_full() {
        let mut ch = ChannelFloor::new();
        for _ in 0..250 {
            ch.push(-50.0);
        }
        assert_eq!(ch.floor_db(), -50.0); // every entry is -50.0
        for _ in 0..250 {
            ch.push(-10.0);
        }
        // fully evicted the -50 dB population; floor should now reflect only -10 dB
        assert_eq!(ch.floor_db(), -10.0);
    }

    #[test]
    fn startup_partial_window_uses_whatever_is_present() {
        let mut ch = ChannelFloor::new();
        ch.push(-30.0);
        ch.push(-30.0);
        ch.push(-30.0);
        ch.push(-30.0);
        // 4 entries, all -30 dB: 25th percentile of 4 identical values is -30 dB.
        assert_eq!(ch.floor_db(), -30.0);
    }

    #[test]
    fn neighborhood_floor_clamps_a_parked_carrier() {
        // Channel 5 (in block 0) has been key-down long enough that its own
        // 25th percentile inflates to -10 dB; its 31 neighbors in the same
        // block sit at a true -90 dB noise floor. Effective floor must not
        // exceed neighborhood + 3 dB.
        let mut bank = FloorBank::new(64); // 2 blocks of 32
        let hops_needed = RING_LEN as u64 * DECIMATION_HOPS;
        for _ in 0..hops_needed {
            let mut power_db = vec![-90.0; 64];
            power_db[5] = -10.0;
            bank.update_db(&power_db);
        }
        let f5 = bank.effective_floor_db(5);
        assert!(
            f5 <= -90.0 + BLOCK_ALLOWANCE_DB + 0.5, // +0.5 for bin quantization
            "effective floor for the parked carrier channel is {f5}, expected clamped near -87 dB"
        );
    }

    #[test]
    fn effective_floor_uses_own_quantile_when_below_neighborhood_cap() {
        let mut bank = FloorBank::new(64);
        let hops_needed = RING_LEN as u64 * DECIMATION_HOPS;
        for _ in 0..hops_needed {
            bank.update_db(&vec![-90.0; 64]); // uniform quiet band
        }
        let f = bank.effective_floor_db(10);
        assert!(
            (f - (-90.0)).abs() < 1.0,
            "uniform-noise floor should read near -90 dB, got {f}"
        );
    }

    /// MAN-115: one decimated push of a block where every channel but one
    /// sits at -90 dB and channel 3 reads a chi-squared-style low draw at
    /// -110 dB. A 1-entry ring's lower quartile is that draw itself, so
    /// without the seed channel 3's effective floor would be -110 dB.
    fn young_bank() -> FloorBank {
        let mut bank = FloorBank::new(64);
        let mut p = vec![-90.0; 64];
        p[3] = -110.0;
        bank.update_db(&p);
        bank
    }

    #[test]
    fn young_ring_effective_floor_is_at_least_the_block_seed() {
        let bank = young_bank();
        let seed = -90.0 - SEED_OFFSET_DB;
        let f = bank.effective_floor_db(3);
        assert!(
            f >= seed - 1e-9,
            "young-ring effective floor {f} must not sit below the block seed {seed}"
        );
        assert!(
            (f - seed).abs() < 1e-9,
            "the seed should be the binding term here, got {f} vs seed {seed}"
        );
    }

    #[test]
    fn seed_does_not_change_the_raw_channel_floor() {
        let bank = young_bank();
        // The quartile is the exact ring value, -110.0 (MAN-633).
        assert_eq!(bank.channel_floor_db(3), -110.0);
    }

    #[test]
    fn seed_stops_applying_after_seed_pushes() {
        // The block median of raw power is -90 dB on every push, so the
        // seed is -93.8 dB; channel 3 always reads -110 dB, so once the
        // seed lapses its effective floor is its own -110.0 dB quartile.
        let mut bank = FloorBank::new(64);
        let mut p = vec![-90.0; 64];
        p[3] = -110.0;
        let seed = -90.0 - SEED_OFFSET_DB;
        for push in 1..=SEED_PUSHES + 1 {
            for _ in 0..DECIMATION_HOPS {
                bank.update_db(&p);
            }
            let f = bank.effective_floor_db(3);
            if push < SEED_PUSHES {
                assert!(
                    (f - seed).abs() < 1e-9,
                    "push {push}: expected the seed {seed}, got {f}"
                );
            } else {
                assert_eq!(f, -110.0, "push {push}: the seed must have lapsed");
            }
        }
    }

    /// MAN-115 review: a stream that opens with digital silence (exact
    /// zeros read as -200 dB) must neither drag the seed down nor end it
    /// before the channel has a second of non-silent input. Channel 3's
    /// low -110 dB draws make the seed the binding term.
    #[test]
    fn leading_digital_silence_neither_lowers_nor_ends_the_seed() {
        let mut bank = FloorBank::new(64);
        let seed = -90.0 - SEED_OFFSET_DB;
        let mut p = vec![-90.0; 64];
        p[3] = -110.0;
        // Eight silent decimated pushes (320 ms), then noise at -90 dB.
        for _ in 0..8 * DECIMATION_HOPS {
            bank.update_db(&[-200.0; 64]);
        }
        bank.update_db(&p);
        let f = bank.effective_floor_db(3);
        assert!(
            (f - seed).abs() < 1e-9,
            "the first real push sets the seed to {seed}, got {f}"
        );
        // 29 ring entries, past SEED_PUSHES but only 21 after the silence;
        // the raw quartile rank ceil(29/4) = 8 is still a silent entry.
        for _ in 0..20 * DECIMATION_HOPS {
            bank.update_db(&p);
        }
        assert_eq!(bank.channel_floor_db(3), -139.75);
        let f = bank.effective_floor_db(3);
        assert!(
            (f - seed).abs() < 1e-9,
            "silent ring entries keep the seed in force at {seed}, got {f}"
        );
    }

    /// MAN-115 validate R1: a bottom-bin entry in a mature ring, whether a
    /// nonzero -139.6 dB draw or exact digital silence, must not bring the
    /// startup seed (here -93.8 dB, from the first -90 dB second) back.
    #[test]
    fn later_bottom_bin_entry_does_not_revive_the_seed() {
        for low in [-139.6, -200.0] {
            let mut bank = FloorBank::new(64);
            for _ in 0..RING_LEN as u64 * DECIMATION_HOPS {
                bank.update_db(&[-90.0; 64]);
            }
            for _ in 0..RING_LEN as u64 * DECIMATION_HOPS {
                bank.update_db(&[-110.0; 64]);
            }
            let mut p = vec![-110.0; 64];
            p[3] = low;
            for _ in 0..DECIMATION_HOPS {
                bank.update_db(&p);
            }
            assert_eq!(
                bank.effective_floor_db(3),
                -110.0,
                "a {low} dB entry revived the startup seed"
            );
        }
    }

    /// MAN-115 validate R1: a channel that reads digital silence while the
    /// rest of its block carries noise is not in leading silence, so its
    /// seed lapses after `SEED_PUSHES` like any other channel's.
    #[test]
    fn quiet_channel_in_a_live_block_loses_the_seed_after_seed_pushes() {
        let mut bank = FloorBank::new(64);
        let mut p = vec![-90.0; 64];
        p[3] = -200.0;
        for _ in 0..SEED_PUSHES as u64 * DECIMATION_HOPS {
            bank.update_db(&p);
        }
        assert_eq!(bank.effective_floor_db(3), -139.75);
    }

    /// MAN-115 validate R1: leading silence long enough to pin the raw
    /// quartile at -140 dB leaves the effective floor on the real input
    /// once the seed lapses, and it follows that input down at once rather
    /// than holding the seed until the silence leaves the ring (10 s).
    #[test]
    fn effective_floor_follows_real_input_past_leading_silence() {
        let mut bank = FloorBank::new(64);
        for _ in 0..20 * DECIMATION_HOPS {
            bank.update_db(&[-200.0; 64]);
        }
        for _ in 0..SEED_PUSHES as u64 * DECIMATION_HOPS {
            bank.update_db(&[-90.0; 64]);
        }
        // 45 entries, quartile rank 12: the raw floor is a silent entry.
        assert_eq!(bank.channel_floor_db(3), -139.75);
        assert_eq!(bank.effective_floor_db(3), -90.0);
        for _ in 0..SEED_PUSHES as u64 * DECIMATION_HOPS {
            bank.update_db(&[-110.0; 64]);
        }
        assert_eq!(bank.channel_floor_db(3), -139.75);
        assert_eq!(bank.effective_floor_db(3), -110.0);
    }

    fn warmed_up_bank(n: usize, floor_db: f64) -> FloorBank {
        let mut bank = FloorBank::new(n);
        let hops_needed = RING_LEN as u64 * DECIMATION_HOPS;
        for _ in 0..hops_needed {
            bank.update_db(&vec![floor_db; n]);
        }
        bank
    }

    #[test]
    fn rise_met_once_ema_settles_above_threshold() {
        let bank = warmed_up_bank(4, -90.0);
        let mut gate = Gate::new(4, 6.0, 3.0, &[23, 38]);
        let mut rise = vec![false; 4];
        // Feed a steady +10 dB-above-floor signal on channel 0 until the EMA settles.
        for _ in 0..200 {
            let (r, _) = gate.update_db(&[-80.0, -90.0, -90.0, -90.0], &bank);
            rise = r;
        }
        assert!(
            rise[0],
            "channel 0 should meet rise (10 dB above -90 floor, on_snr=6)"
        );
        assert!(!rise[1], "channel 1 stays at the floor, should not rise");
    }

    #[test]
    fn drop_met_when_below_off_threshold() {
        let bank = warmed_up_bank(1, -90.0);
        let mut gate = Gate::new(1, 6.0, 3.0, &[23, 38]);
        let mut drop = vec![false];
        for _ in 0..200 {
            let (_, d) = gate.update_db(&[-89.0], &bank); // 1 dB above floor, below off_snr=3
            drop = d;
        }
        assert!(drop[0], "1 dB above floor is below the 3 dB off threshold");
    }

    #[test]
    fn hysteresis_gap_between_on_and_off() {
        // At 4.5 dB above floor (between off=3 and on=6): neither rise nor
        // drop should be true once settled -- this is the hysteresis dead
        // band SPEC §2.3 depends on for QSB survival.
        let bank = warmed_up_bank(1, -90.0);
        let mut gate = Gate::new(1, 6.0, 3.0, &[23, 38]);
        let mut last = (false, false);
        for _ in 0..200 {
            let (r, d) = gate.update_db(&[-85.5], &bank);
            last = (r[0], d[0]);
        }
        assert_eq!(
            last,
            (false, false),
            "4.5 dB above floor sits in the hysteresis dead band"
        );
    }

    #[test]
    fn gate_ema_follows_the_configured_time_constant() {
        // Verifies S[k,m] genuinely follows the closed-form EMA recurrence
        // S_n = x - (x - S_0)*(1-alpha)^n, not an instant jump to the input.
        let bank = warmed_up_bank(1, -90.0);
        let mut gate = Gate::new(1, 6.0, 3.0, &[23, 38]);
        gate.update_db(&[-90.0], &bank); // hop 1: initializes S_0 = -90.0 exactly
        assert_eq!(gate.smoothed_db(0), -90.0);

        gate.update_db(&[-70.0], &bank); // hop 2: one EMA step toward -70.0
        let expected_s1 = -90.0 + GATE_EMA_ALPHA * (-70.0 - -90.0); // = -90 + alpha*20
        assert!(
            (gate.smoothed_db(0) - expected_s1).abs() < 1e-9,
            "after one EMA step, S={} expected {expected_s1} (must NOT have jumped straight to -70.0)",
            gate.smoothed_db(0)
        );
        assert!(
            gate.smoothed_db(0) < -85.0,
            "one EMA step at alpha={GATE_EMA_ALPHA} must still be far from the -70.0 target, got {}",
            gate.smoothed_db(0)
        );

        // Many more hops at the same target: should now have converged close to it.
        for _ in 0..500 {
            gate.update_db(&[-70.0], &bank);
        }
        assert!(
            (gate.smoothed_db(0) - -70.0).abs() < 0.01,
            "after 500 more hops the EMA should have converged near -70.0, got {}",
            gate.smoothed_db(0)
        );
    }

    #[test]
    fn spectral_reference_is_min_over_guard_banded_neighbors() {
        let mut bank = FloorBank::new(64);
        let mut p = vec![-90.0; 64];
        p[10] = -30.0; // the track itself
        p[11] = -40.0; // guard cell, must be ignored
        p[12] = -70.0;
        p[13] = -85.0;
        p[14] = -80.0; // c+2..c+4
        p[8] = -60.0;
        p[7] = -95.0;
        p[6] = -75.0; // c-2..c-4
        for _ in 0..400 {
            bank.update_db(&p);
        } // let the EMA settle
        let r = bank.spectral_reference_db(10);
        assert!(
            (r - -95.0).abs() < 0.2,
            "expected min over {{6,7,8,12,13,14}} = -95 dB, got {r}"
        );
    }

    #[test]
    fn spectral_reference_wraps_at_band_edges() {
        let mut bank = FloorBank::new(64);
        let mut p = vec![-90.0; 64];
        p[62] = -99.0; // c = 0 -> c-2 wraps to 62
        for _ in 0..400 {
            bank.update_db(&p);
        }
        assert!((bank.spectral_reference_db(0) - -99.0).abs() < 0.2);
    }

    #[test]
    fn spectral_reference_ema_averages_linear_power_not_db() {
        // Codex review, PR #161 round 12: SPEC v2 §2.1-2.2 defines P_s as
        // an EMA of LINEAR channel power. A dB-space EMA badly understates
        // a transient rise: after settling at -90 dB, one hop at -30 dB
        // averages to about -86 dB in dB-space but about -42 dB in
        // linear-power space -- the correct answer, since real leakage
        // power should actually raise the reference. Bump every guard-band
        // neighbor of channel 10 identically so the min-of-six selection
        // reflects the transient directly.
        let mut bank = FloorBank::new(64);
        let steady = vec![-90.0; 64];
        for _ in 0..400 {
            bank.update_db(&steady);
        }
        let mut bumped = steady.clone();
        for &k in &[6usize, 7, 8, 12, 13, 14] {
            bumped[k] = -30.0;
        }
        bank.update_db(&bumped);
        let r = bank.spectral_reference_db(10);
        assert!(
            (r - -42.0).abs() < 1.0,
            "expected the linear-power EMA answer (~-42 dB) after a one-hop transient across \
             every guard-band neighbor, got {r}"
        );
    }

    /// MAN-312: `Gate::hold` re-judges the held `S[k]` against whatever
    /// floor it is given and never moves `S[k]`; a channel `update` has
    /// not seeded reports neither rise nor drop.
    #[test]
    fn gate_hold_does_not_advance_the_ema() {
        let mut fresh = Gate::new(2, 6.0, 3.0, &[23, 38]);
        assert_eq!(
            fresh.hold(&warmed_up_bank(2, -90.0)),
            (vec![false, false], vec![false, false]),
            "an uninitialised channel must report (false, false)"
        );

        let quiet = warmed_up_bank(2, -90.0);
        let mut gate = Gate::new(2, 6.0, 3.0, &[23, 38]);
        let mut last = (Vec::new(), Vec::new());
        for _ in 0..200 {
            last = gate.update_db(&[-80.0, -90.0], &quiet);
        }
        let before = [gate.smoothed_db(0), gate.smoothed_db(1)];
        for _ in 0..50 {
            assert_eq!(gate.hold(&quiet), last, "hold must match the last update");
        }
        assert_eq!([gate.smoothed_db(0), gate.smoothed_db(1)], before);
        assert_eq!(last, (vec![true, false], vec![false, true]));

        // Against a floor 20 dB higher the same held S[0] = -80 dB drops.
        let loud = warmed_up_bank(2, -70.0);
        assert_eq!(gate.hold(&loud), (vec![false, false], vec![true, true]));
        assert_eq!([gate.smoothed_db(0), gate.smoothed_db(1)], before);
    }

    /// MAN-312: holding the reference skips only the `smoothed_lin` EMA
    /// step. The decimated ring push lands on the same hop either way.
    #[test]
    fn update_holding_reference_freezes_only_the_spectral_reference() {
        let mut plain = FloorBank::new(64);
        let mut held = FloorBank::new(64);
        // The first hop seeds the reference even when asked to hold it.
        plain.update_db(&[-90.0; 64]);
        held.update_holding_reference_db(&[-90.0; 64], true);
        assert_eq!(held.smoothed_lin, plain.smoothed_lin);
        for _ in 1..DECIMATION_HOPS {
            plain.update_db(&[-90.0; 64]);
            held.update_db(&[-90.0; 64]);
        }
        let ref_before = held.spectral_reference_db(10);
        assert_eq!(plain.channel_floor_db(10), -90.0);

        // Hop 15 is a decimated push: the -120 dB entry becomes the
        // lower quartile of a two-entry ring in both banks.
        plain.update_holding_reference_db(&[-120.0; 64], false);
        held.update_holding_reference_db(&[-120.0; 64], true);
        assert_eq!(held.spectral_reference_db(10), ref_before);
        let stepped = plain.spectral_reference_db(10);
        assert!(
            (stepped - ref_before).abs() > 0.2,
            "the unheld reference must step, {stepped} vs {ref_before}"
        );
        for k in 0..64 {
            assert_eq!(held.channel_floor_db(k), -120.0);
            assert_eq!(held.channel_floor_db(k), plain.channel_floor_db(k));
            assert_eq!(held.effective_floor_db(k), plain.effective_floor_db(k));
        }
        assert_eq!(held.hop_counter, plain.hop_counter);

        // Released, the reference steps again from its held value.
        held.update_holding_reference_db(&[-120.0; 64], false);
        // What the bank received: the f32 linear power that reads as
        // -90 dB and -120 dB, each plus `power_db`'s 1e-20 guard.
        let l90 = power_linear(lin(&[-90.0])[0]);
        let l120 = power_linear(lin(&[-120.0])[0]);
        let want = 10.0 * (l90 + GATE_EMA_ALPHA * (l120 - l90)).log10();
        assert!((held.spectral_reference_db(10) - want).abs() < 1e-9);
    }

    /// MAN-526: the window threshold is recomputed only on a hop whose
    /// floor update was a decimated push (the only place `F_rise` changes),
    /// at most once per channel, and always equals the per-hop formula it
    /// replaced, bit for bit, in `update` and in `hold`.
    #[test]
    fn rise_threshold_is_recomputed_only_when_the_floor_changes() {
        const N: usize = 64;
        const ON: f32 = 11.5;
        let mut floor = FloorBank::new(N);
        let mut gate = Gate::new(N, ON, 3.0, &[38]).with_ema_rise(12.0);
        let mut seed = 0x5EED_u64;
        let mut changed_hops = 0;
        for hop in 0..300 * DECIMATION_HOPS {
            let db: Vec<f64> = (0..N)
                .map(|k| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let u = ((seed >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
                    let level = if k == 9 && (hop / 200) % 2 == 0 {
                        -70.0
                    } else {
                        -90.0
                    };
                    level + 10.0 * (-u.ln()).log10()
                })
                .collect();
            floor.update_db(&db);
            let before = gate.thr_recomputes;
            if hop % 7 == 3 {
                gate.hold(&floor);
            } else {
                gate.update_db(&db, &floor);
            }
            let n = gate.thr_recomputes - before;
            if hop % DECIMATION_HOPS == 0 {
                assert!(n <= N as u64, "hop {hop}: {n} recomputes");
                changed_hops += usize::from(n > 0);
            } else {
                assert_eq!(n, 0, "hop {hop}: recomputed without a floor change");
            }
            for k in 0..N {
                let rf = floor.compute_rise_floor_db(k);
                assert_eq!(
                    floor.rise_floor_db[k].to_bits(),
                    rf.to_bits(),
                    "hop {hop} k {k}"
                );
                let want = 10.0_f64.powf((rf + ON as f64) / 10.0);
                assert_eq!(gate.thr_lin[k].to_bits(), want.to_bits(), "hop {hop} k {k}");
            }
        }
        assert!(
            changed_hops > 10,
            "the floor must actually move: {changed_hops}"
        );
    }

    /// MAN-749 channel-major reference: the `PowerLooks` layout before the
    /// hop-major ring, kept bit-exact so the differential test can prove the
    /// re-laid ring sums the same bits.
    struct ChannelMajorLooks {
        m: usize,
        cursor: usize,
        filled: usize,
        ring: Vec<f64>,
        recent: Vec<f64>,
        previous: Vec<f64>,
    }

    impl ChannelMajorLooks {
        fn new(n: usize, m: usize) -> Self {
            Self {
                m,
                cursor: 0,
                filled: 0,
                ring: vec![0.0; n * 2 * m],
                recent: vec![0.0; n],
                previous: vec![0.0; n],
            }
        }
        fn push(&mut self, k: usize, power: f64) {
            let base = k * 2 * self.m;
            let old = base + self.cursor;
            let middle = base + (self.cursor + self.m) % (2 * self.m);
            self.previous[k] += self.ring[middle] - self.ring[old];
            self.recent[k] += power - self.ring[middle];
            self.ring[old] = power;
        }
        fn advance(&mut self) {
            self.cursor = (self.cursor + 1) % (2 * self.m);
            self.filled = (self.filled + 1).min(2 * self.m);
            if self.cursor == 0 {
                for (k, samples) in self.ring.chunks_exact(2 * self.m).enumerate() {
                    self.previous[k] = samples[..self.m].iter().sum();
                    self.recent[k] = samples[self.m..].iter().sum();
                }
            }
        }
    }

    fn xorshift64(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// One Exp(1) sample from the xorshift stream.
    fn exp1(state: &mut u64) -> f64 {
        let u = ((xorshift64(state) >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
        -((1.0 - u).ln())
    }

    /// MAN-749 (AC1): the hop-major ring must give the same `recent` and
    /// `previous` sums, bit for bit, as the channel-major layout after every
    /// hop, for every integrator length. 60 dB level steps give the
    /// once-per-revolution rebase drift to remove, so the test fails if the
    /// rebase adds a channel's slots in any other order (verified by the
    /// reversed-iteration mutation).
    #[test]
    fn hop_major_looks_match_the_channel_major_reference_bit_for_bit() {
        const N: usize = 37;
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for m in [1usize, 2, 23, 38, 375] {
            let mut new = PowerLooks::new(N, m);
            let mut reference = ChannelMajorLooks::new(N, m);
            for hop in 0..9 * m + 1 {
                let level = if (hop / (m + 3)) % 2 == 0 { 1.0 } else { 1e6 };
                for k in 0..N {
                    let p = level * exp1(&mut state) + 1e-20;
                    new.push(k, p);
                    reference.push(k, p);
                }
                new.advance();
                reference.advance();
                for k in 0..N {
                    assert_eq!(
                        new.recent[k].to_bits(),
                        reference.recent[k].to_bits(),
                        "m={m} hop={hop} k={k} recent"
                    );
                    assert_eq!(
                        new.previous[k].to_bits(),
                        reference.previous[k].to_bits(),
                        "m={m} hop={hop} k={k} previous"
                    );
                }
            }
        }
    }

    /// Deterministic chi-squared 2-DOF noise powers in dB around `mean_db`
    /// (exponential linear power), one row of `n` channels per hop.
    fn noise_rows(n: usize, hops: usize, mean_db: f64) -> Vec<Vec<f64>> {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        (0..hops)
            .map(|_| {
                (0..n)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        let u = ((x >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
                        mean_db + 10.0 * (-u.ln()).log10()
                    })
                    .collect()
            })
            .collect()
    }

    /// MAN-633: scaling the input by k moves every floor by exactly
    /// 20*log10(k) dB, whatever k is, so detections near the threshold do
    /// not depend on where the input level falls on the histogram's bins.
    #[test]
    fn floor_tracks_any_input_scale_exactly() {
        let n = 64;
        let rows = noise_rows(n, RING_LEN * DECIMATION_HOPS as usize + 37, -97.3);
        let run = |offset_db: f64| {
            let mut bank = FloorBank::new(n);
            for row in &rows {
                let shifted: Vec<f64> = row.iter().map(|p| p + offset_db).collect();
                bank.update_db(&shifted);
            }
            bank
        };
        let base = run(0.0);
        // 0.04 dB (a 1.0046 amplitude scale), x3, and x4 (a power of two).
        for k in [1.0046f64, 3.0, 4.0] {
            let d = 20.0 * k.log10();
            let scaled = run(d);
            for c in 0..n {
                for (what, a, b) in [
                    (
                        "channel",
                        base.channel_floor_db(c),
                        scaled.channel_floor_db(c),
                    ),
                    (
                        "effective",
                        base.effective_floor_db(c),
                        scaled.effective_floor_db(c),
                    ),
                    ("rise", base.rise_floor_db[c], scaled.rise_floor_db[c]),
                ] {
                    assert!(
                        (b - a - d).abs() < 1e-9,
                        "x{k}: channel {c} {what} floor moved {} dB, not {d}",
                        b - a
                    );
                }
            }
        }
    }

    /// MAN-748: the cached `F[k]` equals the uncached formula, bit for bit,
    /// on a fresh bank and after every hop, through leading silence, partial
    /// silence, a band-wide step, a keyed carrier and a crash hold.
    #[test]
    fn cached_effective_floor_matches_the_recompute_every_hop() {
        const N: usize = 70; // two full blocks and a partial third
        let mut floor = FloorBank::new(N);
        for k in 0..N {
            assert_eq!(
                floor.effective_floor_db(k).to_bits(),
                floor.compute_effective_floor_db(k).to_bits(),
                "fresh bank k {k}"
            );
        }
        let rows = noise_rows(N, 300 * DECIMATION_HOPS as usize + 11, -95.0);
        for (hop, row) in rows.iter().enumerate() {
            let mut db = row.clone();
            if hop < 40 {
                db.iter_mut().for_each(|d| *d = -200.0); // leading silence
            } else if hop < 90 {
                db[3..9].iter_mut().for_each(|d| *d = -200.0); // partial silence
            }
            if (1500..2500).contains(&hop) {
                db.iter_mut().for_each(|d| *d += 6.0); // band-wide step
            }
            if hop % 400 < 200 {
                db[17] += 25.0; // keyed carrier
            }
            floor.update_holding_reference_db(&db, hop % 5 == 0); // crash hold
            for k in 0..N {
                assert_eq!(
                    floor.effective_floor_db(k).to_bits(),
                    floor.compute_effective_floor_db(k).to_bits(),
                    "hop {hop} k {k}"
                );
            }
        }
    }

    /// MAN-633: the floor is a value the ring actually holds, not a bin
    /// centre.
    #[test]
    fn floor_is_an_exact_ring_value() {
        let mut ch = ChannelFloor::new();
        for i in 0..RING_LEN {
            ch.push(-90.0 + 0.013 * i as f64);
        }
        // ceil(0.25*250) = 63rd smallest = index 62.
        assert!((ch.floor_db() - (-90.0 + 0.013 * 62.0)).abs() < 1e-12);
    }

    /// MAN-751: the pre-MAN-751 `ChannelFloor`, kept verbatim (less
    /// `usable_len`, which the differential test does not call) as the
    /// reference the quartile cursor must match bit for bit. It is
    /// independent of production code, so it also catches a bookkeeping
    /// bug in `push` that the in-place debug oracle would share.
    ///
    /// One channel's order-statistic floor estimator: a 250-entry ring backed
    /// by a 280-bin histogram that locates the quantile's bin without sorting;
    /// the quantile itself is the exact ring value of that rank. SPEC §2.1.
    struct ScanFloor {
        ring: [u16; RING_LEN],
        /// MAN-633: the exact dB value of each ring entry, so the floor is a
        /// measured power rather than a bin centre. A bin centre sits on a
        /// fixed absolute grid, so scaling the input moved the floor by a
        /// different amount than the input and flipped threshold detections.
        vals: [f64; RING_LEN],
        hist: [u8; HIST_BINS],
        ring_pos: usize,
        filled: usize,
        /// MAN-115: bottom-bin entries pushed before the block's first
        /// non-silent push (a source opening with digital silence) still in
        /// the ring. The ring is FIFO, so they are always its oldest entries.
        lead_silent: u16,
    }

    impl ScanFloor {
        fn new() -> Self {
            ScanFloor {
                ring: [0; RING_LEN],
                vals: [0.0; RING_LEN],
                hist: [0; HIST_BINS],
                ring_pos: 0,
                filled: 0,
                lead_silent: 0,
            }
        }

        fn push(&mut self, power_db: f64) {
            let bin = bin_index(power_db);
            if self.filled == RING_LEN {
                let evict_bin = self.ring[self.ring_pos] as usize;
                self.hist[evict_bin] = self.hist[evict_bin].saturating_sub(1);
                // While any leading silence is left it is the oldest entry.
                if evict_bin == 0 {
                    self.lead_silent = self.lead_silent.saturating_sub(1);
                }
            } else {
                self.filled += 1;
            }
            self.ring[self.ring_pos] = bin as u16;
            self.vals[self.ring_pos] = power_db;
            self.hist[bin] = self.hist[bin].saturating_add(1);
            self.ring_pos = (self.ring_pos + 1) % RING_LEN;
        }

        /// SPEC §2.1: 25th percentile. A cumulative histogram scan finds the
        /// bin holding the target rank; the result is the exact ring value of
        /// that rank (MAN-633). The bottom bin, which also holds digital
        /// silence and anything below its range, still reads as its centre.
        /// Startup (ring partially filled): quantile is taken over whatever's
        /// present, less `skip` bottom-bin entries.
        fn quantile_db(&self, q: f64, skip: usize) -> f64 {
            let n = self.filled - skip;
            if n == 0 {
                return HIST_MIN_DB;
            }
            let target = ((q * n as f64).ceil() as usize).max(1);
            let mut cum = 0usize;
            for (b, &c) in self.hist.iter().enumerate() {
                cum += if b == 0 {
                    c as usize - skip
                } else {
                    c as usize
                };
                if cum >= target {
                    if b == 0 {
                        return HIST_MIN_DB + 0.5 * BIN_WIDTH_DB;
                    }
                    // The target is the (target - before)-th smallest entry
                    // of bin b, where `before` entries sit in lower bins.
                    let rank = target - (cum - c as usize);
                    return self.nth_in_bin(b as u16, rank);
                }
            }
            HIST_MIN_DB + (HIST_BINS as f64 - 0.5) * BIN_WIDTH_DB
        }

        /// The `rank`-th smallest (1-based) exact value among the ring's
        /// entries in `bin`. The histogram guarantees at least `rank` exist.
        fn nth_in_bin(&self, bin: u16, rank: usize) -> f64 {
            let mut buf = [0.0f64; RING_LEN];
            let mut m = 0;
            for (&b, &v) in self.ring[..self.filled]
                .iter()
                .zip(&self.vals[..self.filled])
            {
                if b == bin {
                    buf[m] = v;
                    m += 1;
                }
            }
            let in_bin = &mut buf[..m];
            let (_, nth, _) = in_bin.select_nth_unstable_by(rank - 1, f64::total_cmp);
            *nth
        }

        fn floor_db(&self) -> f64 {
            self.quantile_db(FLOOR_QUANTILE, 0)
        }

        /// MAN-115: the lower quartile without the leading silence, or the raw
        /// one when the ring holds nothing else. Never below `floor_db`.
        fn usable_floor_db(&self) -> f64 {
            let skip = self.lead_silent as usize;
            if skip == self.filled {
                self.floor_db()
            } else {
                self.quantile_db(FLOOR_QUANTILE, skip)
            }
        }
    }

    /// MAN-751: ten input streams of `len` pushes for the quartile cursor's
    /// differential test, each from a xorshift state seeded with `seed | 1`.
    fn cursor_scenarios(seed: u64, len: usize) -> Vec<(&'static str, Vec<f64>)> {
        /// Chi-squared (2 DOF) power in dB around `mean_db`.
        fn noise(st: &mut u64, mean_db: f64) -> f64 {
            mean_db + 10.0 * exp1(st).log10()
        }
        let mut st = seed | 1;
        let mut stream = |f: &dyn Fn(&mut u64, usize) -> f64| -> Vec<f64> {
            (0..len).map(|i| f(&mut st, i)).collect()
        };
        let extremes = [f64::INFINITY, f64::NEG_INFINITY, -0.0, 0.0, 12.0, -139.6];
        vec![
            ("stationary", stream(&|s, _| noise(s, -97.3))),
            (
                "keyed",
                stream(&|s, i| {
                    let key = if (i / 7).is_multiple_of(3) { 40.0 } else { 0.0 };
                    noise(s, -97.3) + key
                }),
            ),
            (
                "steps",
                stream(&|s, i| noise(s, -97.3 + 6.0 * ((i / 300) % 3) as f64)),
            ),
            // 50 distinct values in ten 0.5 dB bins, about 25 ring entries
            // per bin, so repeated values pass through the cache.
            (
                "ties",
                stream(&|s, _| {
                    let x = xorshift64(s);
                    -90.0 + 0.1 * (x % 5) as f64 + 0.5 * ((x / 5) % 10) as f64
                }),
            ),
            // One bin holds the whole ring, beyond `MEMBER_CAP`.
            ("constant", stream(&|_, _| -80.25)),
            (
                "silence_mixed",
                stream(&|s, _| {
                    if xorshift64(s).is_multiple_of(3) {
                        -200.0
                    } else {
                        noise(s, -130.0)
                    }
                }),
            ),
            (
                "bin_edges",
                stream(&|s, _| -100.0 + 0.5 * (xorshift64(s) % 9) as f64),
            ),
            (
                "extremes",
                stream(&|s, _| match (xorshift64(s) % 7) as usize {
                    j if j < extremes.len() => extremes[j],
                    _ => noise(s, -60.0),
                }),
            ),
            ("drift", stream(&|s, i| noise(s, -110.0 + 0.02 * i as f64))),
            // Every unraised value shares bin 90, so the cache fills to its
            // cap during the fill, is invalidated by the next insert, and
            // reads then take the fallback scan.
            (
                "crowded_bin",
                stream(&|s, _| {
                    let x = xorshift64(s);
                    let raise = if (x >> 32).is_multiple_of(4) {
                        20.0
                    } else {
                        0.0
                    };
                    -95.0 + 0.49 * (x % 1000) as f64 / 1000.0 + raise
                }),
            ),
        ]
    }

    /// MAN-751 (AC1): compare raw and usable floors against the pre-MAN-751
    /// scan both after every push and with gaps between reads.
    #[test]
    fn quartile_cursor_matches_the_scan_bit_for_bit() {
        for every_push in [true, false] {
            let mut reads = 0usize;
            for seed in 1..=40u64 {
                for (name, vals) in cursor_scenarios(seed * 0x9e37_79b9, 1200) {
                    let lead = (seed % 4) as usize * 40; // 0, 40, 80 or 120 leading silent pushes
                    let mut new = ChannelFloor::new();
                    let mut old = ScanFloor::new();
                    let mut st = seed;
                    for (i, v) in std::iter::repeat_n(-200.0, lead).chain(vals).enumerate() {
                        new.push(v);
                        old.push(v);
                        if i < lead {
                            new.lead_silent += 1;
                            old.lead_silent += 1;
                        }
                        // The sparse pass reads on about two pushes in three.
                        if every_push || !xorshift64(&mut st).is_multiple_of(3) {
                            let (a, b) = (new.floor_db(), old.floor_db());
                            assert_eq!(
                                a.to_bits(),
                                b.to_bits(),
                                "{name} seed {seed} push {i} floor (every_push={every_push})"
                            );
                            if old.lead_silent != 0 {
                                let (a, b) = (new.usable_floor_db(), old.usable_floor_db());
                                assert_eq!(
                                    a.to_bits(),
                                    b.to_bits(),
                                    "{name} seed {seed} push {i} usable (every_push={every_push})"
                                );
                            }
                            reads += 1;
                        }
                    }
                }
            }
            if every_push {
                assert_eq!(reads, 504_000, "AC1 requires a comparison after every push");
            } else {
                assert!(reads > 300_000, "{reads} sparse reads");
            }
        }
    }

    /// MAN-831: the selection median returns the stable sort's bits for
    /// every block length, with repeated values, both signed zeros and
    /// infinities in the blocks.
    #[test]
    fn selection_median_matches_the_sort_bit_for_bit() {
        let pool = [
            -0.0,
            0.0,
            -0.0,
            0.0,
            1.5,
            -1.5,
            -97.25,
            -97.25,
            -96.75,
            -140.0,
            -200.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            3.0,
            -3.0,
            -0.5,
            0.5,
        ];
        let mut st = 0x5eed_u64;
        let (mut zero_results, mut blocks) = (0usize, 0usize);
        for n in 1..=BLOCK_CHANNELS {
            for _ in 0..4000 {
                let v: Vec<f64> = (0..n)
                    .map(|_| {
                        let x = xorshift64(&mut st);
                        if x.is_multiple_of(3) {
                            -100.0 + 10.0 * exp1(&mut st).log10()
                        } else {
                            pool[(x >> 8) as usize % pool.len()]
                        }
                    })
                    .collect();
                let (a, b) = (median(&v), median_by_sort(&v));
                assert_eq!(a.to_bits(), b.to_bits(), "n {n} block {v:?}");
                zero_results += usize::from(b == 0.0);
                blocks += 1;
            }
        }
        assert!(
            zero_results > 1000,
            "{zero_results} zero medians of {blocks}"
        );
    }
}
