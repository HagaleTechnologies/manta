//! MAN-645: the learned second reader's core -- the deterministic math,
//! the five features, the `.mlw` weights container, the CWN kernel, the
//! greedy CTC reading, and the [`Reader`] trait the engine's scheduler
//! pass calls. Everything here is safe, std-only and deterministic: no
//! libm call, no unsafe, no new dependency (D2, D3).
//!
//! The engine side (the scheduler pass, the report) is
//! `manta_engine::learned`; the corroboration guard is `manta_spot`'s.

pub mod ctc;
pub mod features;
pub mod kernel;
pub mod math;
pub mod weights;

pub use ctc::{greedy, select_word};
pub use kernel::{CwnShape, Model};
pub use weights::{fnv1a64, param_count, MlwHeader, MlwWeights, MLW_MAGIC, MLW_VERSION};

/// The CTC class count: blank, space, A-Z, 0-9, `/ ? = . ,`, the four
/// prosigns, and `<ERR>`.
pub const CLASSES: usize = 48;

/// The feature layout version these features define.
pub const FEATURE_VERSION: u32 = 1;

/// The 48 tokens in index order. Index 0 is CTC's blank, 1 the word
/// separator; word characters are `A-Z 0-9 /` (indices 2..=38).
pub const ALPHABET: [&str; CLASSES] = [
    "<blank>", "<space>", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N",
    "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z", "0", "1", "2", "3", "4", "5", "6",
    "7", "8", "9", "/", "?", "=", ".", ",", "<AR>", "<SK>", "<AS>", "<SN>", "<ERR>",
];

/// The single-character tokens' chars, `None` for blank, space, the
/// prosigns and `<ERR>`.
pub fn token_char(index: u32) -> Option<char> {
    match index {
        2..=27 => Some((b'A' + (index - 2) as u8) as char),
        28..=37 => Some((b'0' + (index - 28) as u8) as char),
        38 => Some('/'),
        39 => Some('?'),
        40 => Some('='),
        41 => Some('.'),
        42 => Some(','),
        _ => None,
    }
}

/// The index of a single-character token, `None` for the rest.
pub fn token_index(c: char) -> Option<u32> {
    match c {
        'A'..='Z' => Some(2 + (c as u8 - b'A') as u32),
        '0'..='9' => Some(28 + (c as u8 - b'0') as u32),
        '/' => Some(38),
        '?' => Some(39),
        '=' => Some(40),
        '.' => Some(41),
        ',' => Some(42),
        _ => None,
    }
}

/// Whether a token is a word character: `A-Z`, `0-9` or `/`.
pub fn is_word_token(index: u32) -> bool {
    (2..=38).contains(&index)
}

/// One decoder hop offered to the reader, the engine's replay entry
/// trimmed to what the features consume (D3).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hop {
    /// The channel amplitude.
    pub amp: f32,
    /// The channel power.
    pub power: f32,
    /// The channel's spectral reference power, when one was tracked.
    pub spectral_ref: Option<f32>,
    /// The hop's sample timestamp.
    pub sample_ts: u64,
    /// The hop's SNR, 2500 Hz-referenced dB.
    pub snr_db: f32,
}

/// One character the reader read: its token, its confidence, and the
/// sample timestamp of the hop it sits on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReadChar {
    pub token: u32,
    pub confidence: f32,
    pub sample_ts: u64,
}

/// A whole-window reading, characters in emission order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reading {
    pub chars: Vec<ReadChar>,
}

/// The reader the engine's scheduler pass calls: one window of hops in,
/// one reading out. `Send + Sync` because the engine moves decode
/// configurations between threads exactly as it moves the language
/// prior.
pub trait Reader: Send + Sync + std::fmt::Debug {
    fn read(&self, hops: &[Hop]) -> Reading;
}

/// The documented fixed-seed generator behind the test weights (AC6)
/// and the Phase 8 parity fixture: xorshift64*.
#[derive(Debug, Clone)]
pub struct Xorshift64Star {
    state: u64,
}

impl Xorshift64Star {
    /// A new stream; `seed` 0 is mapped to 1, the all-zero fixed point.
    pub fn new(seed: u64) -> Self {
        Xorshift64Star {
            state: if seed == 0 { 1 } else { seed },
        }
    }

    /// The next raw 64-bit value.
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// The next weight: uniform in `[-0.1, 0.1]`, derived from the top
    /// 53 bits so the value is a dyadic rational and identical on every
    /// platform.
    pub fn next_weight(&mut self) -> f32 {
        let v = self.next_u64() >> 11; // 53 bits
        let unit = (v as f64) / 9_007_199_254_740_992.0; // 2^53
        (unit * 0.2 - 0.1) as f32
    }
}

/// Weights for `shape` from the documented xorshift64* stream `seed`,
/// `[-0.1, 0.1]` per parameter, with the canonical header. Determinism
/// test helper: the AC6 hash, the CLI's report tests and the engine's
/// pass tests all build their models through it.
pub fn seeded_weights(shape: CwnShape, seed: u64) -> MlwWeights {
    let mut rng = Xorshift64Star::new(seed);
    let params: Vec<f32> = (0..shape.param_count())
        .map(|_| rng.next_weight())
        .collect();
    let mut provenance = std::collections::BTreeMap::new();
    provenance.insert("generator".to_string(), "xorshift64star".to_string());
    provenance.insert("seed".to_string(), format!("{seed}"));
    MlwWeights {
        header: MlwHeader {
            arch: "cwn-v1".into(),
            c1: shape.c1 as u32,
            c2: shape.c2 as u32,
            hidden: shape.hidden as u32,
            classes: CLASSES as u32,
            feature_version: FEATURE_VERSION,
            temperature: 1.0,
            alphabet: ALPHABET.join(" "),
            provenance,
        },
        params,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The alphabet table is 48 tokens, the token map is its inverse
    /// wherever it is defined, and word characters are exactly
    /// `A-Z 0-9 /`.
    #[test]
    fn alphabet_and_token_maps_agree() {
        assert_eq!(ALPHABET.len(), CLASSES);
        assert_eq!(ALPHABET[0], "<blank>");
        assert_eq!(ALPHABET[1], "<space>");
        assert_eq!(ALPHABET[2], "A");
        assert_eq!(ALPHABET[27], "Z");
        assert_eq!(ALPHABET[28], "0");
        assert_eq!(ALPHABET[37], "9");
        assert_eq!(ALPHABET[38], "/");
        assert_eq!(ALPHABET[47], "<ERR>");
        for (i, token) in ALPHABET.iter().enumerate() {
            let i = i as u32;
            match token_char(i) {
                Some(c) => assert_eq!(token_index(c), Some(i), "{token}"),
                None => {
                    assert!(!is_word_token(i), "{token} is not a word token");
                }
            }
        }
        for c in "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789/".chars() {
            assert!(is_word_token(token_index(c).expect("word char")));
        }
        for c in "?=.,".chars() {
            assert!(!is_word_token(token_index(c).expect("token")));
        }
    }

    /// The xorshift64* stream is the documented one, and reproducible.
    #[test]
    fn xorshift_stream_is_reproducible() {
        let mut a = Xorshift64Star::new(0x006d_616e_7461);
        let mut b = Xorshift64Star::new(0x006d_616e_7461);
        let first: Vec<u64> = (0..8).map(|_| a.next_u64()).collect();
        let second: Vec<u64> = (0..8).map(|_| b.next_u64()).collect();
        assert_eq!(first, second);
        // Distinct seeds diverge.
        let mut c = Xorshift64Star::new(2);
        assert_ne!(first[0], c.next_u64());
        // Weights stay in range.
        let mut w = Xorshift64Star::new(7);
        for _ in 0..1000 {
            let v = w.next_weight();
            assert!((-0.1..=0.1).contains(&v), "{v}");
        }
    }

    /// `seeded_weights` round-trips through the container.
    #[test]
    fn seeded_weights_round_trip() {
        let w = seeded_weights(CwnShape::S, 0x006d_616e_7461);
        assert_eq!(w.params.len(), CwnShape::S.param_count());
        let bytes = w.to_bytes();
        let back = MlwWeights::from_bytes(&bytes).unwrap();
        assert_eq!(back, w);
        let model = Model::from_weights(&w).unwrap();
        assert_eq!(model.shape(), CwnShape::S);
    }
}
