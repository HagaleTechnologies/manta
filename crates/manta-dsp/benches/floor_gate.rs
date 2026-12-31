//! MAN-526: per-second cost of the detector's per-hop floor and gate at
//! 192 kS/s (2048 channels, 375 hops/s): `power_db` for every channel,
//! `FloorBank::update`, `Gate::update`. One iteration is one second of
//! input, so its time over 1 s is the fraction of one core. Not gated in
//! CI; the decision record quotes it.
//!
//! MAN-751: `floor_update` times `FloorBank::update` alone at 96 kS/s
//! (1,024 channels), the call the ticket's Pi 4 profile charges with the
//! decimated noise-floor update. Its dB input is computed outside the
//! timed loop.
//!
//! MAN-831: `floor_update_cold` times the same call with the bank evicted
//! from cache before each decimated hop (an untimed pass over 64 MiB), a
//! proxy for the Pi 4, whose 1 MB L2 cannot hold a 1,024-channel bank
//! between decimated hops. Only `FloorBank::update` is timed.

use criterion::{criterion_group, criterion_main, Criterion};
use manta_dsp::channelizer::power_db;
use manta_dsp::floor::{FloorBank, Gate};
use std::hint::black_box;
use std::time::{Duration, Instant};

const N: usize = 2048;
const HOPS_PER_S: usize = 375;

/// Deterministic chi-squared (2 DOF) noise at 1e-9 plus 21 keyed carriers
/// (every channel `k % 97 == 5`, 1e-6, keyed every 40 hops), `n` channels.
fn hops(n: usize, n_hops: usize) -> Vec<Vec<f32>> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    (0..n_hops)
        .map(|hop| {
            (0..n)
                .map(|k| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let u = ((state >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
                    let noise = -u.ln() * 1e-9;
                    let carrier = if k % 97 == 5 && (hop / 40) % 2 == 0 {
                        1e-6
                    } else {
                        0.0
                    };
                    (noise + carrier) as f32
                })
                .collect()
        })
        .collect()
}

/// One hop through the detector's floor and gate, as `TrackManager::step_hop`
/// runs it.
fn one_hop(p: &[f32], db: &mut [f64], floor: &mut FloorBank, gate: &mut Gate) {
    for (d, &x) in db.iter_mut().zip(p) {
        *d = power_db(x);
    }
    floor.update(db, p);
    black_box(gate.update(db, p, floor));
}

fn bench_floor_gate(c: &mut Criterion) {
    let input = hops(N, HOPS_PER_S * 4);
    // `TrackManager::new` defaults: on 11.5 dB, off 3 dB, [38, 38] hops,
    // EMA rise at max(on, 12) dB.
    let mut floor = FloorBank::new(N);
    let mut gate = Gate::new(N, 11.5, 3.0, &[38, 38]).with_ema_rise(12.0);
    let mut db = vec![0.0; N];
    // Warm up past the 10 s ring so the floor is in steady state.
    for p in input.iter().cycle().take(250 * 15) {
        one_hop(p, &mut db, &mut floor, &mut gate);
    }
    let mut group = c.benchmark_group("floor_gate");
    group.sample_size(10);
    group.bench_function("192khz_1s_2048ch", |b| {
        let mut it = input.iter().cycle();
        b.iter(|| {
            for p in it.by_ref().take(HOPS_PER_S) {
                one_hop(p, &mut db, &mut floor, &mut gate);
            }
        })
    });
    group.finish();
}

/// MAN-751: `FloorBank::update` alone, 1,024 channels (96 kS/s), one
/// second (375 hops) per iteration.
fn bench_floor_update(c: &mut Criterion) {
    const N96: usize = 1024;
    let input = hops(N96, HOPS_PER_S * 4);
    let input_db: Vec<Vec<f64>> = input
        .iter()
        .map(|p| p.iter().map(|&x| power_db(x)).collect())
        .collect();
    let mut floor = FloorBank::new(N96);
    // Warm up past the 10 s ring so the floor is in steady state.
    for (db, p) in input_db.iter().zip(&input).cycle().take(250 * 15) {
        floor.update(db, p);
    }
    let mut group = c.benchmark_group("floor_update");
    group.sample_size(20);
    group.bench_function("96khz_1s_1024ch", |b| {
        let mut it = input_db.iter().zip(&input).cycle();
        b.iter(|| {
            for (db, p) in it.by_ref().take(HOPS_PER_S) {
                floor.update(db, p);
            }
            black_box(floor.effective_floor_db(0));
        })
    });
    group.finish();
}

/// MAN-831: `FloorBank::update` alone, 1,024 channels (96 kS/s), one
/// second (375 hops) per iteration, with a 64 MiB pass evicting the bank
/// from cache before every decimated hop. The eviction is not timed.
fn bench_floor_update_cold(c: &mut Criterion) {
    const N96: usize = 1024;
    const EVICT_BYTES: usize = 64 << 20;
    let input = hops(N96, HOPS_PER_S * 4);
    let input_db: Vec<Vec<f64>> = input
        .iter()
        .map(|p| p.iter().map(|&x| power_db(x)).collect())
        .collect();
    let mut floor = FloorBank::new(N96);
    // Warm up past the 10 s ring so the floor is in steady state.
    for (db, p) in input_db.iter().zip(&input).cycle().take(250 * 15) {
        floor.update(db, p);
    }
    let evict: Vec<u8> = (0..EVICT_BYTES).map(|i| i as u8).collect();
    // The bank's own hop count: the warm-up ended on a decimated boundary.
    let mut hop = 250 * 15usize;
    let mut group = c.benchmark_group("floor_update_cold");
    group.sample_size(10);
    group.bench_function("96khz_1s_1024ch", |b| {
        let mut it = input_db.iter().zip(&input).cycle();
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                for (db, p) in it.by_ref().take(HOPS_PER_S) {
                    if hop.is_multiple_of(15) {
                        let sum = evict
                            .iter()
                            .step_by(64)
                            .fold(0u64, |acc, &x| acc.wrapping_add(u64::from(x)));
                        black_box(sum);
                    }
                    let t = Instant::now();
                    floor.update(db, p);
                    total += t.elapsed();
                    hop += 1;
                }
                black_box(floor.effective_floor_db(0));
            }
            total
        })
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_floor_gate,
    bench_floor_update,
    bench_floor_update_cold
);
criterion_main!(benches);
