//! MAN-524: one moment's track centres, sorted by circular channel position,
//! so ownership, spawn-admission and merge checks read only the tracks a few
//! channels away instead of every track. Each query returns a superset of
//! the tracks that can change its check's answer; the check then runs its
//! original float comparison on each candidate. See
//! docs/DECISIONS/2026-11-08-man524-linear-track-neighbour-queries.md.

use std::collections::BTreeSet;

/// MAN-524: added to every window radius. 0.0 gave 1 mismatch in 3,888,308
/// randomized checks against the full scans (float rounding at the window
/// edge after `rem_euclid`); 1e-6 gave none.
pub(super) const NEAR_SLACK_CH: f64 = 1e-6;

/// MAN-524: the track centres of one pass, for checks that only care about
/// tracks a few channels away. MAN-752: the manager keeps one and
/// [`CenterIndex::refresh`]es it per pass, so a pass whose tracks barely moved
/// costs a linear walk instead of an allocation and a sort.
#[derive(Default)]
pub(super) struct CenterIndex {
    n: usize,
    /// Ascending id: the old `centers` slice, also the full-scan order.
    by_id: Vec<(u32, f64)>,
    /// (circular position in [0, n), id, raw centre), sorted by (position,
    /// id). Empty while any centre is non-finite.
    by_pos: Vec<(f64, u32, f64)>,
    /// False once any centre is NaN or infinite.
    all_finite: bool,
    /// The coordinate range in which the geometry and merge bounds apply.
    bounded: bool,
    /// MAN-752: `refresh` scratch, one flag per `by_id` entry.
    seen: Vec<bool>,
}

#[cfg(test)]
thread_local! {
    /// Entries `any_near` handed to its closure (window-walk test only).
    static WALKED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_walk() {
    WALKED.with(|w| w.set(w.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn note_walk() {}

#[cfg(test)]
thread_local! {
    /// MAN-752: position sorts `refresh` ran (steady-hop test only).
    static SORTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_sort() {
    SORTS.with(|s| s.set(s.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn note_sort() {}

/// MAN-752: position sorts `refresh` has run on this thread (tests only).
#[cfg(test)]
pub(super) fn sorts() -> u64 {
    SORTS.with(|s| s.get())
}

/// The `by_pos` order: circular position, then id.
fn pos_cmp(a: &(f64, u32, f64), b: &(f64, u32, f64)) -> std::cmp::Ordering {
    a.0.total_cmp(&b.0).then(a.1.cmp(&b.1))
}

/// Circular position of `c` in `[0, n)`. `rem_euclid` can return `n` for a
/// tiny negative `c`; that is position 0.
fn position(c: f64, n: usize) -> f64 {
    let span = n as f64;
    let p = c.rem_euclid(span);
    if p >= span {
        0.0
    } else {
        p
    }
}

impl CenterIndex {
    /// `centers` in ascending id (BTreeMap order). MAN-752: production
    /// refreshes a kept index; tests build fresh ones to compare against.
    #[cfg(test)]
    pub(super) fn new(centers: impl IntoIterator<Item = (u32, f64)>, n: usize) -> Self {
        let mut index = Self::default();
        index.refresh(centers, n);
        index
    }

    /// MAN-752: become `CenterIndex::new(centers, n)` in place. `centers` is
    /// in ascending id. Entries whose id was already here keep their
    /// previous position order and take their new centre; ids that left
    /// are dropped and new ids appended; one sort then restores
    /// `(position, id)` order, skipped when it already holds. A hop whose
    /// tracks moved without crossing each other therefore needs no sort.
    /// `(position, id)` is a total order over distinct ids, so the result is
    /// the one `new` builds whatever order the entries started in.
    pub(super) fn refresh(&mut self, centers: impl IntoIterator<Item = (u32, f64)>, n: usize) {
        let reuse = self.all_finite && self.n == n;
        self.n = n;
        self.by_id.clear();
        self.by_id.extend(centers);
        debug_assert!(self.by_id.windows(2).all(|w| w[0].0 < w[1].0));
        let mut bounded = (8..=(1 << 24)).contains(&n);
        self.all_finite = self.by_id.iter().all(|&(_, c)| {
            bounded &= c.abs() <= 4.0 * n as f64;
            c.is_finite()
        });
        self.bounded = bounded && self.all_finite;
        if !self.all_finite || !reuse {
            self.by_pos.clear();
        }
        if !self.all_finite {
            return;
        }
        let by_id = &self.by_id;
        let seen = &mut self.seen;
        seen.clear();
        seen.resize(by_id.len(), false);
        self.by_pos.retain_mut(
            |entry| match by_id.binary_search_by_key(&entry.1, |&(id, _)| id) {
                Ok(i) => {
                    seen[i] = true;
                    let c = by_id[i].1;
                    *entry = (position(c, n), entry.1, c);
                    true
                }
                Err(_) => false,
            },
        );
        if self.by_pos.len() < by_id.len() {
            self.by_pos.extend(
                by_id
                    .iter()
                    .zip(seen.iter())
                    .filter(|&(_, &found)| !found)
                    .map(|(&(id, c), _)| (position(c, n), id, c)),
            );
        }
        if !self.by_pos.is_sorted_by(|a, b| pos_cmp(a, b).is_le()) {
            note_sort();
            self.by_pos.sort_by(pos_cmp);
        }
    }

    /// Spawn pass: add a track at its final centre. Ids can wrap (MAN-13
    /// D3), so both orders take a sorted insert, and an id still present
    /// (a wrap onto a live id, which `spawn` overwrites) is replaced.
    pub(super) fn insert(&mut self, id: u32, center: f64) {
        let i = self.by_id.partition_point(|&(other, _)| other < id);
        if self.by_id.get(i).is_some_and(|&(other, _)| other == id) {
            self.by_id.remove(i);
            self.by_pos.retain(|&(_, other, _)| other != id);
        }
        self.by_id.insert(i, (id, center));
        self.bounded = self.supports_bounds(center);
        if !center.is_finite() {
            self.all_finite = false;
            self.by_pos.clear();
        }
        if self.all_finite {
            let p = position(center, self.n);
            let j = self
                .by_pos
                .partition_point(|&(q, other, _)| q < p || (q == p && other < id));
            self.by_pos.insert(j, (p, id, center));
        }
    }

    /// Calls `f(id, centre)` on every entry whose circular distance from
    /// `x` may be <= `r`, and stops at the first `true`. Falls back to every
    /// entry in id order when any centre, `x` or `r` is non-finite, or the
    /// window covers the whole circle.
    pub(super) fn any_near(&self, x: f64, r: f64, mut f: impl FnMut(u32, f64) -> bool) -> bool {
        let span = self.n as f64;
        let r = r + NEAR_SLACK_CH;
        if !self.all_finite || !x.is_finite() || !r.is_finite() || 2.0 * r >= span {
            return self.by_id.iter().any(|&(id, c)| {
                note_walk();
                f(id, c)
            });
        }
        let x = position(x, self.n);
        let (lo, hi) = (x - r, x + r);
        let mut walk = |a: f64, b: f64| {
            let s = self.by_pos.partition_point(|&(p, _, _)| p < a);
            let e = self.by_pos.partition_point(|&(p, _, _)| p <= b);
            self.by_pos[s..e.max(s)].iter().any(|&(_, id, c)| {
                note_walk();
                f(id, c)
            })
        };
        if lo < 0.0 {
            walk(0.0, hi) || walk(lo + span, span)
        } else if hi >= span {
            walk(lo, span) || walk(0.0, hi - span)
        } else {
            walk(lo, hi)
        }
    }

    /// A few unwrapped spans keep float error well within the window
    /// slack. Short spans use the exact per-query scans.
    pub(super) fn supports_bounds(&self, center: f64) -> bool {
        self.bounded && center.abs() <= 4.0 * self.n as f64
    }

    /// The id-ordered entries (merge sweep, tests).
    pub(super) fn by_id(&self) -> &[(u32, f64)] {
        &self.by_id
    }

    /// MAN-752 (test builds): panics unless this index is, bit for bit,
    /// the one `new` builds from `centers` (ascending id).
    #[cfg(test)]
    pub(super) fn assert_fresh(&self, centers: impl IntoIterator<Item = (u32, f64)>, what: &str) {
        let fresh = Self::new(centers, self.n);
        let pos_bits = |v: &[(f64, u32, f64)]| -> Vec<(u64, u32, u64)> {
            v.iter()
                .map(|&(p, id, c)| (p.to_bits(), id, c.to_bits()))
                .collect()
        };
        let id_bits = |v: &[(u32, f64)]| -> Vec<(u32, u64)> {
            v.iter().map(|&(id, c)| (id, c.to_bits())).collect()
        };
        assert_eq!(id_bits(&self.by_id), id_bits(&fresh.by_id), "{what}");
        assert_eq!(pos_bits(&self.by_pos), pos_bits(&fresh.by_pos), "{what}");
        assert_eq!(self.all_finite, fresh.all_finite, "{what}");
    }
}

/// Potential merge pairs at the last merge snapshot. Membership changes
/// repair only pairs incident to the changed id in its old and new bins.
#[derive(Default)]
pub(super) struct MergePairs {
    bins: Vec<Vec<u32>>,
    members: Vec<(u32, usize)>,
    next: Vec<(u32, usize)>,
    pairs: BTreeSet<(u32, u32)>,
    #[cfg(test)]
    pub(super) builds: u64,
    #[cfg(test)]
    pub(super) member_repairs: u64,
}

impl MergePairs {
    /// For finite, bounded centres less than one channel apart, their
    /// circular floor bins differ by at most two (allowing for rounding).
    /// The caller still checks exact distance on every visit.
    pub(super) fn refresh(&mut self, near: &CenterIndex) -> Option<&BTreeSet<(u32, u32)>> {
        if !near.bounded {
            return None;
        }
        let n = near.n;
        if self.bins.len() != n {
            self.bins.clear();
            self.bins.resize_with(n, Vec::new);
            self.members.clear();
            self.pairs.clear();
            #[cfg(test)]
            {
                self.builds += 1;
            }
        }
        self.next.clear();
        self.next.extend(near.by_id.iter().map(|&(id, c)| {
            // Only centres outside the canonical span need a remainder.
            let bin = if (0.0..n as f64).contains(&c) {
                c as usize
            } else {
                position(c, n) as usize
            };
            (id, bin)
        }));

        if self.members == self.next {
            return Some(&self.pairs);
        }

        let old = std::mem::take(&mut self.members);
        let new = std::mem::take(&mut self.next);
        let mut before = old.iter().copied().peekable();
        let mut after = new.iter().copied().peekable();
        while let Some(id) = before
            .peek()
            .map(|&(id, _)| id)
            .into_iter()
            .chain(after.peek().map(|&(id, _)| id))
            .min()
        {
            let old_bin = before
                .next_if(|&(other, _)| other == id)
                .map(|(_, bin)| bin);
            let new_bin = after.next_if(|&(other, _)| other == id).map(|(_, bin)| bin);
            if old_bin == new_bin {
                continue;
            }
            if let Some(bin) = old_bin {
                self.edit(id, bin, false);
            }
            if let Some(bin) = new_bin {
                self.edit(id, bin, true);
            }
            #[cfg(test)]
            {
                self.member_repairs += 1;
            }
        }
        self.members = new;
        self.next = old;
        Some(&self.pairs)
    }

    fn edit(&mut self, id: u32, bin: usize, insert: bool) {
        let n = self.bins.len();
        if !insert {
            let ids = &mut self.bins[bin];
            ids.swap_remove(ids.iter().position(|&other| other == id).unwrap());
        }
        // n >= 8 on the maintained path, so the wrapped bins are distinct.
        for b in bin + n - 2..=bin + n + 2 {
            for &other in &self.bins[b % n] {
                let pair = (id.min(other), id.max(other));
                if insert {
                    self.pairs.insert(pair);
                } else {
                    self.pairs.remove(&pair);
                }
            }
        }
        if insert {
            self.bins[bin].push(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{channel_distance, short_of, ISOLATION_CH, STRADDLE_NEIGHBOR_CH};
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn unit(&mut self) -> f64 {
            (self.next() >> 11) as f64 / (1u64 << 53) as f64
        }
        fn below(&mut self, m: u64) -> u64 {
            self.next() % m
        }
    }

    // Reference scans, verbatim from 915db0e.
    fn ref_exclusive(me: u32, my_center: f64, k: usize, centers: &[(u32, f64)], n: usize) -> bool {
        let own = channel_distance(k as f64, my_center, n);
        centers.iter().all(|&(id, center)| {
            id == me || {
                let other = channel_distance(k as f64, center, n);
                own < other || (own == other && me < id)
            }
        })
    }
    fn ref_neighbor(me: u32, my_center: f64, centers: &[(u32, f64)], n: usize) -> bool {
        centers
            .iter()
            .any(|&(id, c)| id != me && channel_distance(c, my_center, n) < 2.5)
    }
    fn ref_straddle(me: u32, my_center: f64, centers: &[(u32, f64)], n: usize) -> Option<u32> {
        let mut nearest = STRADDLE_NEIGHBOR_CH;
        let mut best = None;
        for &(id, center) in centers {
            let distance = channel_distance(center, my_center, n);
            if id == me || distance >= nearest {
                continue;
            }
            nearest = distance;
            best = Some(id);
        }
        best
    }
    fn ref_isolated(k: usize, centers: &[(u32, f64)], n: usize) -> bool {
        centers
            .iter()
            .all(|&(_, c)| channel_distance(c, k as f64, n) >= ISOLATION_CH)
    }
    /// `spawn_admits`' owner scan, reduced to "which tracks own `k`".
    fn ref_owners(k: usize, centers: &[(u32, f64)], n: usize) -> Vec<u32> {
        let owned = |c: f64| {
            let c = c.round() as i64;
            let n = n as i64;
            [
                (c - 1).rem_euclid(n),
                c.rem_euclid(n),
                (c + 1).rem_euclid(n),
            ]
        };
        centers
            .iter()
            .filter(|&&(_, c)| owned(c).contains(&(k as i64)))
            .map(|&(id, _)| id)
            .collect()
    }
    fn ref_merge_pairs(centers: &[(u32, f64)], n: usize) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for i in 0..centers.len() {
            for j in (i + 1)..centers.len() {
                if channel_distance(centers[i].1, centers[j].1, n) < 1.0 {
                    out.push((centers[i].0, centers[j].0));
                }
            }
        }
        out
    }

    // Index-backed forms, written with the exactness rules (production
    // code in `track.rs` uses the same expressions).
    fn idx_exclusive(me: u32, my_center: f64, k: usize, near: &CenterIndex, n: usize) -> bool {
        let own = channel_distance(k as f64, my_center, n);
        !near.any_near(k as f64, own, |id, center| {
            id != me && {
                let other = channel_distance(k as f64, center, n);
                !(own < other || (own == other && me < id))
            }
        })
    }
    fn idx_neighbor(me: u32, my_center: f64, near: &CenterIndex, n: usize) -> bool {
        near.any_near(my_center, 2.5, |id, c| {
            id != me && channel_distance(c, my_center, n) < 2.5
        })
    }
    fn idx_straddle(me: u32, my_center: f64, near: &CenterIndex, n: usize) -> Option<u32> {
        let mut nearest = STRADDLE_NEIGHBOR_CH;
        let mut best: Option<u32> = None;
        near.any_near(my_center, STRADDLE_NEIGHBOR_CH, |id, center| {
            let distance = channel_distance(center, my_center, n);
            let skip = distance > nearest || (distance == nearest && best.is_none_or(|b| id > b));
            if id != me && !skip {
                nearest = distance;
                best = Some(id);
            }
            false
        });
        best
    }
    fn idx_isolated(k: usize, near: &CenterIndex, n: usize) -> bool {
        !near.any_near(k as f64, ISOLATION_CH, |_, c| {
            short_of(channel_distance(c, k as f64, n), ISOLATION_CH)
        })
    }
    fn idx_owners(k: usize, near: &CenterIndex, n: usize) -> Vec<u32> {
        let mut out = Vec::new();
        near.any_near(k as f64, 2.0, |id, c| {
            let r = c.round() as i64;
            let m = n as i64;
            if [
                (r - 1).rem_euclid(m),
                r.rem_euclid(m),
                (r + 1).rem_euclid(m),
            ]
            .contains(&(k as i64))
            {
                out.push(id);
            }
            false
        });
        out.sort_unstable();
        out
    }
    fn idx_merge_pairs(near: &CenterIndex, n: usize) -> Vec<(u32, u32)> {
        let mut pairs = Vec::new();
        for &(a, ca) in near.by_id() {
            near.any_near(ca, 1.0, |b, cb| {
                if b > a && channel_distance(ca, cb, n) < 1.0 {
                    pairs.push((a, b));
                }
                false
            });
        }
        pairs.sort_unstable();
        pairs.dedup();
        pairs
    }

    fn draw_centers(rng: &mut Rng, n: usize) -> (Vec<(u32, f64)>, bool) {
        let span = n as f64;
        let mode = rng.below(6);
        let count = 1 + rng.below(80) as usize;
        let cluster = rng.unit() * span;
        let mut non_finite = false;
        let mut centers = Vec::with_capacity(count);
        let mut id = 1u32;
        for _ in 0..count {
            id += 1 + rng.below(3) as u32;
            let c = match mode {
                0 => rng.unit() * span,
                1 => (rng.unit() * span * 4.0).floor() / 4.0,
                2 => (rng.unit() * 6.0 - 3.0).rem_euclid(span),
                3 => {
                    let c = (rng.unit() * span * 4.0).floor() / 4.0;
                    if rng.below(2) == 0 {
                        c + span
                    } else {
                        c - span
                    }
                }
                4 => cluster + (rng.unit() * 16.0).floor() / 4.0 - 2.0,
                _ => {
                    if rng.below(40) == 0 {
                        non_finite = true;
                        [f64::NAN, f64::INFINITY, f64::NEG_INFINITY][rng.below(3) as usize]
                    } else {
                        (rng.unit() * 40.0 * 4.0).floor() / 4.0
                    }
                }
            };
            centers.push((id, c));
        }
        (centers, non_finite)
    }

    #[test]
    fn matches_the_full_scans() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut checks, mut mismatches, mut ties, mut fallbacks) = (0u64, 0u64, 0u64, 0u64);
        for _ in 0..1_500 {
            let n = [64, 512, 1024, 2048][rng.below(4) as usize];
            let (centers, non_finite) = draw_centers(&mut rng, n);
            let near = CenterIndex::new(centers.iter().copied(), n);
            for &(me, mc) in &centers {
                let home = (mc.round() as i64).rem_euclid(n as i64) as usize;
                let lo = (mc.floor() as i64).rem_euclid(n as i64) as usize;
                let hi = (mc.ceil() as i64).rem_euclid(n as i64) as usize;
                for k in [(home + n - 1) % n, home, (home + 1) % n, lo, hi] {
                    let own = channel_distance(k as f64, mc, n);
                    if centers
                        .iter()
                        .any(|&(id, c)| id != me && channel_distance(k as f64, c, n) == own)
                    {
                        ties += 1;
                    }
                    checks += 1;
                    if ref_exclusive(me, mc, k, &centers, n) != idx_exclusive(me, mc, k, &near, n) {
                        mismatches += 1;
                    }
                    checks += 1;
                    mismatches +=
                        u64::from(ref_isolated(k, &centers, n) != idx_isolated(k, &near, n));
                    // `Track::owned` casts to i64; an infinite centre would
                    // overflow there as well, so only finite scenes.
                    if !non_finite {
                        checks += 1;
                        mismatches +=
                            u64::from(ref_owners(k, &centers, n) != idx_owners(k, &near, n));
                    }
                }
                checks += 2;
                mismatches +=
                    u64::from(ref_neighbor(me, mc, &centers, n) != idx_neighbor(me, mc, &near, n));
                mismatches +=
                    u64::from(ref_straddle(me, mc, &centers, n) != idx_straddle(me, mc, &near, n));
                if non_finite || !mc.is_finite() {
                    fallbacks += 1;
                }
            }
            checks += 1;
            mismatches += u64::from(ref_merge_pairs(&centers, n) != idx_merge_pairs(&near, n));
        }
        eprintln!("MAN-524 differential: checks={checks} mismatches={mismatches} ties={ties} fallbacks={fallbacks}");
        assert_eq!(
            mismatches, 0,
            "checks={checks} ties={ties} fallbacks={fallbacks}"
        );
        assert!(checks >= 500_000, "checks={checks}");
        assert!(ties >= 50_000, "ties={ties}");
        assert!(fallbacks >= 1_000, "fallbacks={fallbacks}");
    }

    fn walked(f: impl FnOnce()) -> u64 {
        WALKED.with(|w| w.set(0));
        f();
        WALKED.with(|w| w.get())
    }

    #[test]
    fn window_walk_is_bounded() {
        let n = 2048;
        for shift in [0.0, -3.0] {
            let centers: Vec<(u32, f64)> = (0..300u32)
                .map(|i| (i + 1, (f64::from(i) * 6.8 + shift).rem_euclid(n as f64)))
                .collect();
            let near = CenterIndex::new(centers.iter().copied(), n);
            let ownership = walked(|| {
                for &(me, mc) in &centers {
                    let home = (mc.round() as i64).rem_euclid(n as i64) as usize;
                    for k in [(home + n - 1) % n, home, (home + 1) % n] {
                        idx_exclusive(me, mc, k, &near, n);
                    }
                    idx_neighbor(me, mc, &near, n);
                    idx_straddle(me, mc, &near, n);
                }
            });
            assert!(ownership <= 2_000, "ownership walk {ownership}");
            let merge = walked(|| {
                idx_merge_pairs(&near, n);
            });
            assert!(merge <= 600, "merge walk {merge}");
        }
    }

    #[test]
    fn insert_keeps_both_orders() {
        let n = 1024;
        let mut near = CenterIndex::new([(2, 100.0), (5, 300.0), (9, 500.0)], n);
        near.insert(1, 400.0);
        near.insert(7, 300.0);
        let ids: Vec<u32> = near.by_id().iter().map(|&(id, _)| id).collect();
        assert_eq!(ids, [1, 2, 5, 7, 9]);
        assert!(near
            .by_pos
            .windows(2)
            .all(|w| w[0].0 < w[1].0 || (w[0].0 == w[1].0 && w[0].1 < w[1].1)));
        let mut found = Vec::new();
        near.any_near(300.5, 1.0, |id, _| {
            found.push(id);
            false
        });
        assert_eq!(found, [5, 7]);
        assert!(near.any_near(399.0, 1.0, |id, _| id == 1));
        // A wrap onto a live id replaces its entry.
        near.insert(5, 700.0);
        assert_eq!(near.by_id().len(), 5);
        assert_eq!(near.by_pos.len(), 5);
        assert!(!near.any_near(300.0, 1.0, |id, _| id == 5));
        assert!(near.any_near(700.0, 1.0, |id, _| id == 5));
    }

    #[test]
    fn non_finite_falls_back_to_id_order() {
        let n = 1024;
        let order = |near: &CenterIndex, x: f64, r: f64| {
            let mut seen = Vec::new();
            near.any_near(x, r, |id, _| {
                seen.push(id);
                false
            });
            seen
        };
        let nan = CenterIndex::new([(1, 900.0), (2, f64::NAN), (3, 10.0)], n);
        assert_eq!(order(&nan, 10.0, 1.0), [1, 2, 3]);
        let finite = CenterIndex::new([(1, 900.0), (2, 500.0), (3, 10.0)], n);
        assert_eq!(order(&finite, f64::NAN, 1.0), [1, 2, 3]);
        assert_eq!(order(&finite, 10.0, f64::INFINITY), [1, 2, 3]);
        assert_eq!(order(&finite, 10.0, 1.0), [3]);
        let mut grown = CenterIndex::new([(1, 900.0)], n);
        grown.insert(2, f64::NAN);
        grown.insert(3, 10.0);
        assert_eq!(order(&grown, 10.0, 1.0), [1, 2, 3]);
    }

    /// MAN-752: every entry's bits and every visit list `any_near` makes.
    fn assert_same_index(kept: &CenterIndex, fresh: &CenterIndex, rng: &mut Rng, what: &str) {
        let bits = |v: &[(f64, u32, f64)]| -> Vec<(u64, u32, u64)> {
            v.iter()
                .map(|&(p, id, c)| (p.to_bits(), id, c.to_bits()))
                .collect()
        };
        let id_bits = |v: &[(u32, f64)]| -> Vec<(u32, u64)> {
            v.iter().map(|&(id, c)| (id, c.to_bits())).collect()
        };
        assert_eq!(kept.n, fresh.n, "{what}");
        assert_eq!(id_bits(&kept.by_id), id_bits(&fresh.by_id), "{what}");
        assert_eq!(bits(&kept.by_pos), bits(&fresh.by_pos), "{what}");
        assert_eq!(kept.all_finite, fresh.all_finite, "{what}");
        let span = kept.n as f64;
        let visits = |near: &CenterIndex, x: f64, r: f64| {
            let mut seen = Vec::new();
            near.any_near(x, r, |id, c| {
                seen.push((id, c.to_bits()));
                false
            });
            seen
        };
        let mut queries: Vec<(f64, f64)> = vec![
            (0.0, 1.0),
            (span - 0.5, 2.0),
            (-1e-17, 3.0),
            (span, 1.5),
            (f64::NAN, 1.0),
            (5.0, span),
        ];
        queries.extend(kept.by_id.iter().map(|&(_, c)| (c, 2.5)));
        for _ in 0..40 {
            queries.push((rng.unit() * span * 1.2 - 0.1 * span, rng.unit() * 4.0));
        }
        for (x, r) in queries {
            assert_eq!(
                visits(kept, x, r),
                visits(fresh, x, r),
                "{what}: x={x} r={r}"
            );
        }
    }

    /// MAN-752 AC2: an index refreshed pass after pass (drift inside a
    /// bin, bin and seam crossings, duplicate positions, births with
    /// wrapped ids, closes down to empty, tiny negative and non-finite
    /// centres) equals one built fresh from the same centres.
    #[test]
    fn incremental_index_matches_a_fresh_snapshot() {
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        let before = sorts();
        for _ in 0..300 {
            let n = [16, 64, 1024][rng.below(3) as usize];
            let span = n as f64;
            let (mut centers, _) = draw_centers(&mut rng, n);
            let mut kept = CenterIndex::default();
            for pass in 0..30 {
                match rng.below(9) {
                    // Same-bin drift.
                    0 | 1 => {
                        for e in centers.iter_mut() {
                            if e.1.is_finite() {
                                e.1 += (rng.unit() - 0.5) * 0.01;
                            }
                        }
                    }
                    // Bin and seam crossings.
                    2 => {
                        for e in centers.iter_mut() {
                            if rng.below(3) == 0 {
                                e.1 = (rng.unit() * span * 1.1) - 0.05 * span;
                            }
                        }
                    }
                    // Duplicates and exact seam positions.
                    3 => {
                        if let Some(&(_, c)) = centers.first() {
                            for e in centers.iter_mut().step_by(2) {
                                e.1 = c;
                            }
                        }
                        if let Some(e) = centers.last_mut() {
                            e.1 = [0.0, -0.0, span, -1e-17, span - 1e-12][rng.below(5) as usize];
                        }
                    }
                    // Closes, sometimes down to empty.
                    4 => {
                        centers.retain(|_| rng.below(3) != 0);
                        if rng.below(10) == 0 {
                            centers.clear();
                        }
                    }
                    // Births, including a wrapped id below the others and a
                    // replacement of a live id.
                    5 => {
                        let id = if rng.below(2) == 0 {
                            1 + rng.below(4) as u32
                        } else {
                            centers.last().map_or(1, |&(id, _)| id + 1)
                        };
                        let c = rng.unit() * span;
                        match centers.binary_search_by_key(&id, |&(i, _)| i) {
                            Ok(i) => centers[i].1 = c,
                            Err(i) => centers.insert(i, (id, c)),
                        }
                    }
                    // A non-finite centre comes and goes.
                    6 => {
                        if let Some(e) = centers.first_mut() {
                            e.1 = if e.1.is_finite() {
                                [f64::NAN, f64::INFINITY][rng.below(2) as usize]
                            } else {
                                rng.unit() * span
                            };
                        }
                    }
                    // Unchanged.
                    _ => {}
                }
                kept.refresh(centers.iter().copied(), n);
                let fresh = CenterIndex::new(centers.iter().copied(), n);
                assert_same_index(&kept, &fresh, &mut rng, &format!("pass {pass}, n {n}"));
                // A spawn pass's inserts carry over into the next refresh.
                if pass % 7 == 3 {
                    let id = centers.last().map_or(1, |&(id, _)| id + 1);
                    let c = rng.unit() * span;
                    kept.insert(id, c);
                    centers.push((id, c));
                }
            }
        }
        // Unchanged centres take no sort.
        let centers = [(1, 10.25), (2, 1000.5), (7, 3.0)];
        let mut kept = CenterIndex::new(centers, 1024);
        let sorted = sorts();
        assert!(sorted > before);
        kept.refresh(centers, 1024);
        kept.refresh(centers.map(|(id, c)| (id, c + 0.001)), 1024);
        assert_eq!(sorts(), sorted);
    }

    #[test]
    fn position_of_a_tiny_negative_centre_is_zero() {
        let n = 1024;
        assert_eq!(position(-1e-17, n), 0.0);
        let near = CenterIndex::new([(1, -1e-17)], n);
        assert!(near.any_near(1.0, 1.0, |id, _| id == 1));
        assert!(near.any_near(1023.5, 1.0, |id, _| id == 1));
    }
}
