//! The rtl_tcp wire format, written from the public rtl-sdr documentation
//! (MAN-732 decision record, sources S1 to S5); no rtl_tcp code is used.
//!
//! On accept the server sends a 12-byte header: the magic `RTL0`, then the
//! tuner type and the tuner's gain-step count, each a big-endian u32. The
//! client sends 5-byte commands, one opcode byte and a big-endian u32
//! parameter, which the server never acknowledges. Everything else the
//! server sends is unsigned 8-bit I/Q pairs.

use num_complex::Complex32;

/// The four bytes every rtl_tcp header starts with.
pub const MAGIC: [u8; 4] = *b"RTL0";
/// The header's length in bytes.
pub const HEADER_LEN: usize = 12;

/// The server's 12-byte header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// librtlsdr's tuner number: 1 to 6 name E4000 to R828D, 0 is unknown.
    pub tuner_type: u32,
    /// How many gain steps the tuner has.
    pub gain_count: u32,
}

/// A header that does not start with `RTL0`: the service is not rtl_tcp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotRtlTcp {
    /// The first four bytes the server sent.
    pub first: [u8; 4],
}

impl std::fmt::Display for NotRtlTcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text: String = self
            .first
            .iter()
            .flat_map(|&b| std::ascii::escape_default(b))
            .map(char::from)
            .collect();
        let hex: Vec<String> = self.first.iter().map(|b| format!("{b:02x}")).collect();
        write!(
            f,
            "it sent \"{text}\" ({}) where rtl_tcp sends \"RTL0\"",
            hex.join(" ")
        )
    }
}

impl std::error::Error for NotRtlTcp {}

/// Decodes a 12-byte header, refusing anything whose magic is not `RTL0`.
pub fn parse_header(bytes: &[u8; HEADER_LEN]) -> Result<Header, NotRtlTcp> {
    let first = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if first != MAGIC {
        return Err(NotRtlTcp { first });
    }
    Ok(Header {
        tuner_type: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        gain_count: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
    })
}

/// The tuner's name for librtlsdr's tuner number, `None` when unknown.
pub fn tuner_name(tuner_type: u32) -> Option<&'static str> {
    Some(match tuner_type {
        1 => "E4000",
        2 => "FC0012",
        3 => "FC0013",
        4 => "FC2580",
        5 => "R820T",
        6 => "R828D",
        _ => return None,
    })
}

/// Which ADC samples HF directly, bypassing the tuner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DirectSampling {
    /// The tuner is used (librtlsdr value 0).
    #[default]
    Off,
    /// The I ADC input (value 1).
    I,
    /// The Q ADC input (value 2), the HF input of an RTL-SDR Blog V3.
    Q,
}

impl DirectSampling {
    /// The config value: exactly `"off"`, `"i"` or `"q"`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "i" => Some(Self::I),
            "q" => Some(Self::Q),
            _ => None,
        }
    }
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::I => "i",
            Self::Q => "q",
        }
    }
    /// The operator-facing spelling: `off`, `I` or `Q`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::I => "I",
            Self::Q => "Q",
        }
    }
    fn value(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::I => 1,
            Self::Q => 2,
        }
    }
}

/// Every command manta sends: the source's writer takes nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// 0x09: direct sampling off, I or Q.
    DirectSampling(DirectSampling),
    /// 0x02: the sample rate in S/s.
    SampleRate(u32),
    /// 0x01: the tuner frequency in Hz.
    Frequency(u32),
    /// 0x03 with 1: manual gain, which the gain command needs.
    ManualGainMode,
    /// 0x04: the tuner gain in tenths of a dB.
    TunerGain(u32),
}

impl Command {
    /// The command's 5 bytes: opcode, then a big-endian u32.
    pub fn encode(self) -> [u8; 5] {
        let (op, value) = match self {
            Self::DirectSampling(d) => (0x09, d.value()),
            Self::SampleRate(r) => (0x02, r),
            Self::Frequency(f) => (0x01, f),
            Self::ManualGainMode => (0x03, 1),
            Self::TunerGain(g) => (0x04, g),
        };
        let v = value.to_be_bytes();
        [op, v[0], v[1], v[2], v[3]]
    }
}

/// Unsigned 8-bit I/Q to `Complex32`, carrying an odd byte across reads.
#[derive(Debug, Default)]
pub(crate) struct Cu8Decoder {
    carry: Option<u8>,
    skip_next: bool,
}

fn level(b: u8) -> f32 {
    (b as f32 - 127.5) / 127.5
}

impl Cu8Decoder {
    /// Decodes `bytes` into `out`; an unpaired last byte waits for the next
    /// call.
    pub(crate) fn decode(&mut self, mut bytes: &[u8], out: &mut Vec<Complex32>) {
        if self.skip_next {
            let Some((_, rest)) = bytes.split_first() else {
                return;
            };
            bytes = rest;
            self.skip_next = false;
        }
        if let Some(i) = self.carry {
            let Some((&q, rest)) = bytes.split_first() else {
                return;
            };
            out.push(Complex32::new(level(i), level(q)));
            bytes = rest;
            self.carry = None;
        }
        let (pairs, rest) = bytes.as_chunks::<2>();
        self.carry = rest.first().copied();
        out.extend(
            pairs
                .iter()
                .map(|&[i, q]| Complex32::new(level(i), level(q))),
        );
    }

    /// Accounts for `count` bytes thrown away unread, keeping I and Q
    /// paired: after an odd count the next byte (a Q) is dropped too.
    pub(crate) fn discard(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let mut odd = count % 2 == 1;
        if self.carry.take().is_some() {
            // The carried I's Q is the first discarded byte.
            odd = !odd;
        }
        if self.skip_next {
            // The first discarded byte was the Q owed to an earlier skip.
            self.skip_next = false;
            odd = !odd;
        }
        self.skip_next = odd;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_fields_decode_big_endian() {
        let bytes = *b"RTL0\x00\x00\x00\x05\x00\x00\x00\x1d";
        assert_eq!(
            parse_header(&bytes),
            Ok(Header {
                tuner_type: 5,
                gain_count: 29
            })
        );
        let bytes = *b"RTL0\x01\x02\x03\x04\x00\x00\x01\x00";
        let h = parse_header(&bytes).unwrap();
        assert_eq!(h.tuner_type, 0x0102_0304);
        assert_eq!(h.gain_count, 256);
    }

    #[test]
    fn a_header_without_rtl0_is_refused_with_escaped_bytes() {
        let bytes = *b"SSH-2.0-Open";
        let err = parse_header(&bytes).unwrap_err();
        assert_eq!(err.first, *b"SSH-");
        assert_eq!(
            err.to_string(),
            "it sent \"SSH-\" (53 53 48 2d) where rtl_tcp sends \"RTL0\""
        );
        assert!(parse_header(b"rtl0\0\0\0\x05\0\0\0\x1d").is_err());
    }

    #[test]
    fn control_bytes_in_a_foreign_banner_are_escaped() {
        let err = parse_header(b"\x1b[2J\0\0\0\0\0\0\0\0").unwrap_err();
        assert_eq!(
            err.to_string(),
            "it sent \"\\x1b[2J\" (1b 5b 32 4a) where rtl_tcp sends \"RTL0\""
        );
    }

    #[test]
    fn command_encodings_are_one_opcode_and_a_big_endian_u32() {
        assert_eq!(
            Command::Frequency(14_050_000).encode(),
            [0x01, 0x00, 0xd6, 0x62, 0xd0]
        );
        assert_eq!(
            Command::SampleRate(240_000).encode(),
            [0x02, 0x00, 0x03, 0xa9, 0x80]
        );
        assert_eq!(Command::ManualGainMode.encode(), [0x03, 0, 0, 0, 1]);
        assert_eq!(Command::TunerGain(300).encode(), [0x04, 0, 0, 0x01, 0x2c]);
        assert_eq!(
            Command::DirectSampling(DirectSampling::Off).encode(),
            [0x09, 0, 0, 0, 0]
        );
        assert_eq!(
            Command::DirectSampling(DirectSampling::I).encode(),
            [0x09, 0, 0, 0, 1]
        );
        assert_eq!(
            Command::DirectSampling(DirectSampling::Q).encode(),
            [0x09, 0, 0, 0, 2]
        );
        assert_eq!(
            Command::Frequency(u32::MAX).encode(),
            [0x01, 0xff, 0xff, 0xff, 0xff]
        );
    }

    #[test]
    fn the_scenario_commands_encode_to_the_expected_25_bytes() {
        let bytes: Vec<u8> = [
            Command::DirectSampling(DirectSampling::Off),
            Command::SampleRate(240_000),
            Command::Frequency(14_050_000),
            Command::ManualGainMode,
            Command::TunerGain(300),
        ]
        .iter()
        .flat_map(|c| c.encode())
        .collect();
        let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex.join(" "),
            "09 00 00 00 00 02 00 03 a9 80 01 00 d6 62 d0 03 00 00 00 01 04 00 00 01 2c"
        );
    }

    #[test]
    fn bytes_0_and_255_decode_to_full_scale() {
        let mut d = Cu8Decoder::default();
        let mut out = vec![];
        d.decode(&[0, 255, 255, 0, 127, 128], &mut out);
        assert_eq!(out[0], Complex32::new(-1.0, 1.0));
        assert_eq!(out[1], Complex32::new(1.0, -1.0));
        assert!((out[2].re + 0.5 / 127.5).abs() < 1e-7);
        assert!((out[2].im - 0.5 / 127.5).abs() < 1e-7);
    }

    #[test]
    fn a_read_that_ends_between_i_and_q_keeps_the_pair() {
        let mut d = Cu8Decoder::default();
        let mut out = vec![];
        d.decode(&[0, 255, 0], &mut out);
        assert_eq!(out.len(), 1);
        d.decode(&[], &mut out);
        assert_eq!(out.len(), 1);
        d.decode(&[255, 255, 0], &mut out);
        assert_eq!(
            out,
            vec![
                Complex32::new(-1.0, 1.0),
                Complex32::new(-1.0, 1.0),
                Complex32::new(1.0, -1.0)
            ]
        );
    }

    #[test]
    fn discarding_an_odd_count_keeps_the_next_pair_aligned() {
        // Stream: pairs (0,255) repeated. Discard 3 bytes: I Q I, so the
        // next byte is a Q to drop, then pairs resume.
        let mut d = Cu8Decoder::default();
        d.discard(3);
        let mut out = vec![];
        d.decode(&[255, 0, 255, 0, 255], &mut out);
        assert_eq!(out, vec![Complex32::new(-1.0, 1.0); 2]);
        // A carried I followed by a discard of 1 (its Q) keeps alignment.
        let mut d = Cu8Decoder::default();
        let mut out = vec![];
        d.decode(&[0], &mut out);
        d.discard(1);
        d.decode(&[0, 255], &mut out);
        assert_eq!(out, vec![Complex32::new(-1.0, 1.0)]);
        // An even discard needs no skip.
        let mut d = Cu8Decoder::default();
        d.discard(4);
        let mut out = vec![];
        d.decode(&[0, 255], &mut out);
        assert_eq!(out, vec![Complex32::new(-1.0, 1.0)]);
        // Two odd discards cancel.
        let mut d = Cu8Decoder::default();
        d.discard(1);
        d.discard(1);
        let mut out = vec![];
        d.decode(&[0, 255], &mut out);
        assert_eq!(out, vec![Complex32::new(-1.0, 1.0)]);
    }

    #[test]
    fn tuner_numbers_name_the_rtl_sdr_tuners() {
        let names: Vec<_> = (0..=7).map(tuner_name).collect();
        assert_eq!(
            names,
            vec![
                None,
                Some("E4000"),
                Some("FC0012"),
                Some("FC0013"),
                Some("FC2580"),
                Some("R820T"),
                Some("R828D"),
                None
            ]
        );
    }

    #[test]
    fn direct_sampling_parses_only_the_config_spellings() {
        assert_eq!(DirectSampling::parse("off"), Some(DirectSampling::Off));
        assert_eq!(DirectSampling::parse("i"), Some(DirectSampling::I));
        assert_eq!(DirectSampling::parse("q"), Some(DirectSampling::Q));
        assert_eq!(DirectSampling::parse("Q"), None);
        assert_eq!(DirectSampling::parse("on"), None);
        assert_eq!(DirectSampling::Q.label(), "Q");
        assert_eq!(DirectSampling::Q.as_str(), "q");
    }
    #[test]
    fn parse_header_never_panics_on_arbitrary_bytes() {
        let mut state: u64 = 0x7274_6c31_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        for i in 0..10_000 {
            let mut bytes = [0u8; HEADER_LEN];
            bytes.iter_mut().for_each(|b| *b = next() as u8);
            if i % 2 == 0 {
                bytes[..4].copy_from_slice(&MAGIC);
            }
            match parse_header(&bytes) {
                Ok(_) => {}
                // The refusal text escapes whatever four bytes came.
                Err(e) => assert!(!e.to_string().is_empty()),
            }
        }
    }

    #[test]
    fn cu8_decoder_never_panics_on_arbitrary_bytes() {
        let mut state: u64 = 0x7274_6c32_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let mut decoder = Cu8Decoder::default();
        let mut out = Vec::new();
        for _ in 0..10_000 {
            // Odd and empty chunks, and discards, in any order: the carried
            // byte and the skip flag must never index an empty slice.
            if next() % 4 == 0 {
                decoder.discard((next() % 9) as usize);
            } else {
                let chunk: Vec<u8> = (0..next() % 9).map(|_| next() as u8).collect();
                decoder.decode(&chunk, &mut out);
            }
            out.clear();
        }
    }
}
