//! MAN-645 (AC6): the CWN kernel's shape arithmetic and its
//! cross-platform bit identity. The pinned FNV-1a-64 hash runs inside
//! `cargo test --workspace`, so the ubuntu, macOS (arm64) and Windows CI
//! legs all enforce the same logits bits: the deterministic math
//! (`manta-decode::learned::math`) and the fixed reduction orders are
//! what make that possible.

use manta_decode::learned::{fnv1a64, seeded_weights, CwnShape, Hop, Model, Reader};

/// The fixed 3000-hop input: a keyed-looking pattern from the same
/// documented xorshift64* stream as the weights, so the whole fixture is
/// reproducible from one seed and no file.
fn fixed_hops() -> Vec<Hop> {
    let mut rng = manta_decode::learned::Xorshift64Star::new(0x006d_616e_7461);
    (0..3000)
        .map(|i| {
            // A slow on/off keying over a noise floor, so the features
            // see realistic dynamic range.
            let keyed = (i / 37) % 2 == 0;
            let amp = if keyed {
                0.4 + 0.3 * rng.next_weight().abs()
            } else {
                0.01
            };
            let power = if keyed {
                1.0e-2 + 1.0e-3 * (i % 7) as f32
            } else {
                1.0e-6
            };
            let snr_db = if keyed { 6.0 + (i % 5) as f32 } else { -12.0 };
            Hop {
                amp,
                power,
                spectral_ref: Some(1.0e-6),
                sample_ts: (i as u64) * 2666,
                snr_db,
            }
        })
        .collect()
}

/// AC6: the S, M and L shapes carry 31,280, 101,920 and 376,944
/// parameters, the counts PyTorch printed for the same layers.
#[test]
fn parameter_counts_match_the_three_shapes() {
    for (shape, want) in [
        (CwnShape::S, 31_280),
        (CwnShape::M, 101_920),
        (CwnShape::L, 376_944),
    ] {
        assert_eq!(shape.param_count(), want, "{shape:?}");
        let w = seeded_weights(shape, 0x006d_616e_7461);
        assert_eq!(w.params.len(), want);
        assert!(Model::from_weights(&w).is_ok(), "{shape:?} loads");
    }
}

/// AC6: a CWN-M kernel with xorshift64* weights (seed `0x6d616e7461`)
/// over the fixed 3000-hop input produces logits whose FNV-1a-64 hash
/// is the pinned constant. Recorded once on Linux; the other legs
/// enforce it.
#[test]
fn cwn_m_logits_hash_is_pinned() {
    let weights = seeded_weights(CwnShape::M, 0x006d_616e_7461);
    let model = Model::from_weights(&weights).expect("seeded M weights load");
    let hops = fixed_hops();
    let logits = model.logits(&hops);
    assert_eq!(
        logits.len(),
        750 * 48,
        "two stride-2 convolutions quarter 3000 hops"
    );
    let mut bytes = Vec::with_capacity(logits.len() * 4);
    for l in &logits {
        bytes.extend_from_slice(&l.to_bits().to_le_bytes());
    }
    let hash = fnv1a64(&bytes);
    assert_eq!(
        hash, 0xe043_7f51_2154_c594,
        "the pinned CWN-M logits hash changed: the kernel's arithmetic is no longer \
         bit-portable (or the fixture changed without re-recording)"
    );
}

/// AC6: the same input produces bit-identical logits on every call.
#[test]
fn kernel_output_is_identical_across_calls() {
    let weights = seeded_weights(CwnShape::S, 0x006d_616e_7461);
    let model = Model::from_weights(&weights).expect("seeded S weights load");
    let hops = fixed_hops();
    let a = model.logits(&hops);
    let b = model.logits(&hops);
    assert_eq!(a, b);
    // And a reader pass over the same window is stable too.
    let ra = model.read(&hops);
    let rb = model.read(&hops);
    assert_eq!(ra, rb);
}

/// A tiny shape still runs, and its frame count follows
/// `conv_out_len(conv_out_len(t))`.
#[test]
fn tiny_shapes_run_and_frame_counts_quarter() {
    let shape = CwnShape {
        c1: 4,
        c2: 6,
        hidden: 5,
    };
    let weights = seeded_weights(shape, 99);
    let model = Model::from_weights(&weights).expect("tiny weights load");
    for t in [1usize, 2, 5, 40, 400, 3000] {
        let hops = &fixed_hops()[..t.min(3000)];
        let got = model.logits(hops).len() / 48;
        let t1 = if t == 0 { 0 } else { (t - 1) / 2 + 1 };
        let t2 = if t1 == 0 { 0 } else { (t1 - 1) / 2 + 1 };
        assert_eq!(got, t2, "{t} hops");
    }
}
