//! TCI text commands and binary stream frames (TCI 1.6 and 2.1).
//!
//! I/O-free: [`parse_binary`] classifies one binary WebSocket message,
//! [`parse_text`] splits one text message into commands, and [`Command`] is
//! the closed set of commands manta can send (MAN-733 D3, D4).
use crate::raw::RawIqFormat;
use num_complex::Complex32;

/// The binary header: sixteen little-endian u32 fields.
pub const HEADER_BYTES: usize = 64;
/// The only receiver manta reads: one receiver per input.
pub const RECEIVER: u32 = 0;
const IQ_STREAM: u32 = 0;

/// Why a receiver-0 IQ frame cannot be read. `Display` is the operator text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MalformedReason {
    Short {
        bytes: usize,
    },
    Format(u32),
    Codec(u32),
    Channels(u32),
    OddLength(u32),
    SizeMismatch {
        length: u32,
        expected: u64,
        actual: usize,
    },
}

impl std::fmt::Display for MalformedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MalformedReason::Short { bytes } => write!(
                f,
                "frame of {bytes} bytes is shorter than the {HEADER_BYTES}-byte header"
            ),
            MalformedReason::Format(n) => write!(f, "IQ format {n} is not float32"),
            MalformedReason::Codec(n) => write!(f, "codec {n} is not uncompressed"),
            MalformedReason::Channels(n) => write!(f, "channel count {n} is not 2"),
            MalformedReason::OddLength(n) => write!(f, "odd float value count {n}"),
            MalformedReason::SizeMismatch {
                length,
                expected,
                actual,
            } => write!(
                f,
                "header declares {length} float values, {expected} bytes, but the frame has {actual} bytes"
            ),
        }
    }
}

/// One binary message, classified.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    /// A receiver-0 IQ frame: the header's sample rate (0 when not stated)
    /// and the float32 I/Q payload, exactly `4 × length` bytes.
    Iq {
        sample_rate: u32,
        values: &'a [u8],
    },
    /// Another stream type or receiver: not manta's, not an error.
    Ignored {
        receiver: u32,
        stream_type: u32,
    },
    Malformed(MalformedReason),
}

fn field(bytes: &[u8], index: usize) -> u32 {
    let at = index * 4;
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Classify one binary message (MAN-733 D3). `length` counts real float
/// values, so a frame carries `length / 2` complex samples, I then Q.
pub fn parse_binary(bytes: &[u8]) -> Frame<'_> {
    if bytes.len() < HEADER_BYTES {
        return Frame::Malformed(MalformedReason::Short { bytes: bytes.len() });
    }
    let receiver = field(bytes, 0);
    let sample_rate = field(bytes, 1);
    let format = field(bytes, 2);
    let codec = field(bytes, 3);
    let length = field(bytes, 5);
    let stream_type = field(bytes, 6);
    let channels = field(bytes, 7);
    if receiver != RECEIVER || stream_type != IQ_STREAM {
        return Frame::Ignored {
            receiver,
            stream_type,
        };
    }
    // Float32 is 3 in TCI 2.1 and the 1.6 reference client, 4 in the 1.6
    // PDF comment; the size rule below keeps the two unambiguous.
    if format != 3 && format != 4 {
        return Frame::Malformed(MalformedReason::Format(format));
    }
    if codec != 0 {
        return Frame::Malformed(MalformedReason::Codec(codec));
    }
    if channels != 0 && channels != 2 {
        return Frame::Malformed(MalformedReason::Channels(channels));
    }
    if !length.is_multiple_of(2) {
        return Frame::Malformed(MalformedReason::OddLength(length));
    }
    let payload = &bytes[HEADER_BYTES..];
    let expected = 4 * u64::from(length);
    if expected != payload.len() as u64 {
        return Frame::Malformed(MalformedReason::SizeMismatch {
            length,
            expected: expected + HEADER_BYTES as u64,
            actual: bytes.len(),
        });
    }
    Frame::Iq {
        sample_rate,
        values: payload,
    }
}

/// Decode a validated IQ payload: little-endian float32, I then Q.
pub fn decode_iq(values: &[u8], out: &mut Vec<Complex32>) {
    out.extend(
        values
            .as_chunks::<8>()
            .0
            .iter()
            .map(|pair| RawIqFormat::Cf32.decode(pair)),
    );
}

/// One recognised text command from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Ready,
    Dds { receiver: u32, hz: u64 },
    IqSampleRate(u32),
    Protocol(String),
    Device(String),
    Other,
}

/// Split one text message on `;` into case-insensitive `name:arg,arg`
/// commands. Unknown or unparsable commands are [`Notice::Other`].
pub fn parse_text(text: &str) -> Vec<Notice> {
    text.split(';')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|command| {
            let (name, args) = command.split_once(':').unwrap_or((command, ""));
            let args: Vec<&str> = args.split(',').map(str::trim).collect();
            match name.trim().to_ascii_lowercase().as_str() {
                "ready" => Notice::Ready,
                "dds" => match (
                    args.first().and_then(|r| r.parse().ok()),
                    args.get(1).and_then(|h| parse_hz(h)),
                ) {
                    (Some(receiver), Some(hz)) => Notice::Dds { receiver, hz },
                    _ => Notice::Other,
                },
                "iq_samplerate" => args
                    .first()
                    .and_then(|r| r.parse().ok())
                    .map_or(Notice::Other, Notice::IqSampleRate),
                "protocol" => Notice::Protocol(args.join(",")),
                "device" => Notice::Device(args.join(",")),
                _ => Notice::Other,
            }
        })
        .collect()
}

fn parse_hz(text: &str) -> Option<u64> {
    text.parse::<u64>().ok().or_else(|| {
        let f = text.parse::<f64>().ok()?;
        (f.is_finite() && f >= 0.0).then(|| f.round() as u64)
    })
}

/// The only commands manta can send (MAN-733 D4). No variant takes free
/// text, so no transmit, tune, mode or `dds` set can be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    IqSampleRate(u32),
    IqStart,
    IqStop,
}

impl Command {
    pub fn encode(&self) -> String {
        match self {
            Command::IqSampleRate(hz) => format!("iq_samplerate:{hz};"),
            Command::IqStart => format!("iq_start:{RECEIVER};"),
            Command::IqStop => format!("iq_stop:{RECEIVER};"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(
        receiver: u32,
        rate: u32,
        format: u32,
        codec: u32,
        length: u32,
        stream_type: u32,
        channels: u32,
    ) -> Vec<u8> {
        let mut fields = [0u32; 16];
        fields[0] = receiver;
        fields[1] = rate;
        fields[2] = format;
        fields[3] = codec;
        fields[5] = length;
        fields[6] = stream_type;
        fields[7] = channels;
        fields.iter().flat_map(|f| f.to_le_bytes()).collect()
    }
    fn frame(length: u32, values: &[f32]) -> Vec<u8> {
        let mut bytes = header(0, 96_000, 3, 0, length, 0, 2);
        for v in values {
            bytes.extend(v.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn header_fields_decode_little_endian() {
        let bytes = header(0, 0x0001_7700, 4, 0, 4, 0, 0);
        assert_eq!(bytes.len(), HEADER_BYTES);
        assert_eq!(&bytes[4..8], &[0x00, 0x77, 0x01, 0x00]);
        let mut bytes = bytes;
        bytes.extend([0u8; 16]);
        assert_eq!(
            parse_binary(&bytes),
            Frame::Iq {
                sample_rate: 96_000,
                values: &[0u8; 16]
            }
        );
    }

    #[test]
    fn an_iq_frame_of_exact_size_decodes_i_then_q() {
        let bytes = frame(4, &[0.5, -0.5, 0.25, -0.25]);
        let Frame::Iq {
            sample_rate,
            values,
        } = parse_binary(&bytes)
        else {
            panic!("not IQ")
        };
        assert_eq!(sample_rate, 96_000);
        let mut out = Vec::new();
        decode_iq(values, &mut out);
        assert_eq!(
            out,
            vec![Complex32::new(0.5, -0.5), Complex32::new(0.25, -0.25)]
        );
    }

    #[test]
    fn format_3_and_4_are_both_float32() {
        for format in [3, 4] {
            let mut bytes = header(0, 48_000, format, 0, 2, 0, 0);
            bytes.extend([0u8; 8]);
            assert!(matches!(parse_binary(&bytes), Frame::Iq { .. }), "{format}");
        }
    }

    #[test]
    fn a_length_larger_than_the_frame_is_malformed() {
        let values = vec![0.0f32; 4096];
        let bytes = frame(4098, &values);
        assert_eq!(bytes.len(), 16_448);
        let Frame::Malformed(reason) = parse_binary(&bytes) else {
            panic!("accepted")
        };
        assert_eq!(
            reason.to_string(),
            "header declares 4098 float values, 16456 bytes, but the frame has 16448 bytes"
        );
    }

    #[test]
    fn a_length_smaller_than_the_frame_is_malformed() {
        let bytes = frame(2, &[0.0; 4]);
        assert!(matches!(
            parse_binary(&bytes),
            Frame::Malformed(MalformedReason::SizeMismatch { length: 2, .. })
        ));
    }

    #[test]
    fn a_length_of_u32_max_does_not_overflow() {
        let bytes = header(0, 96_000, 3, 0, u32::MAX - 1, 0, 2);
        assert!(matches!(
            parse_binary(&bytes),
            Frame::Malformed(MalformedReason::SizeMismatch { .. })
        ));
        let bytes = header(0, 96_000, 3, 0, u32::MAX, 0, 2);
        assert!(matches!(parse_binary(&bytes), Frame::Malformed(_)));
    }

    #[test]
    fn an_odd_length_is_malformed() {
        let bytes = frame(3, &[0.0; 3]);
        let Frame::Malformed(reason) = parse_binary(&bytes) else {
            panic!("accepted")
        };
        assert_eq!(reason, MalformedReason::OddLength(3));
        assert_eq!(reason.to_string(), "odd float value count 3");
    }

    #[test]
    fn other_formats_codecs_and_channel_counts_are_malformed() {
        let mut f = header(0, 96_000, 2, 0, 2, 0, 2);
        f.extend([0u8; 8]);
        assert_eq!(
            parse_binary(&f),
            Frame::Malformed(MalformedReason::Format(2))
        );
        assert_eq!(
            MalformedReason::Format(2).to_string(),
            "IQ format 2 is not float32"
        );
        let mut c = header(0, 96_000, 3, 1, 2, 0, 2);
        c.extend([0u8; 8]);
        assert_eq!(
            parse_binary(&c),
            Frame::Malformed(MalformedReason::Codec(1))
        );
        assert_eq!(
            MalformedReason::Codec(1).to_string(),
            "codec 1 is not uncompressed"
        );
        let mut ch = header(0, 96_000, 3, 0, 2, 0, 1);
        ch.extend([0u8; 8]);
        assert_eq!(
            parse_binary(&ch),
            Frame::Malformed(MalformedReason::Channels(1))
        );
        assert_eq!(
            MalformedReason::Channels(1).to_string(),
            "channel count 1 is not 2"
        );
    }

    #[test]
    fn a_frame_shorter_than_its_header_is_malformed() {
        let Frame::Malformed(reason) = parse_binary(&[0u8; 40]) else {
            panic!("accepted")
        };
        assert_eq!(
            reason.to_string(),
            "frame of 40 bytes is shorter than the 64-byte header"
        );
    }

    #[test]
    fn audio_frames_and_other_receivers_are_ignored_not_malformed() {
        let audio = header(0, 48_000, 9, 9, 3, 1, 1);
        assert_eq!(
            parse_binary(&audio),
            Frame::Ignored {
                receiver: 0,
                stream_type: 1
            }
        );
        let other = header(1, 48_000, 3, 0, 7, 0, 2);
        assert_eq!(
            parse_binary(&other),
            Frame::Ignored {
                receiver: 1,
                stream_type: 0
            }
        );
    }

    #[test]
    fn text_messages_split_into_case_insensitive_commands() {
        let notices = parse_text(
            "PROTOCOL:ExpertSDR3,1.6;DDS:0,14050000;dds:1,7030000;\nIq_SampleRate:96000;ready;",
        );
        assert_eq!(
            notices,
            vec![
                Notice::Protocol("ExpertSDR3,1.6".into()),
                Notice::Dds {
                    receiver: 0,
                    hz: 14_050_000
                },
                Notice::Dds {
                    receiver: 1,
                    hz: 7_030_000
                },
                Notice::IqSampleRate(96_000),
                Notice::Ready,
            ]
        );
        assert_eq!(
            parse_text("device:SunSDR2PRO;rx_smeter:0,0,-73;"),
            vec![Notice::Device("SunSDR2PRO".into()), Notice::Other]
        );
    }

    #[test]
    fn dds_parses_receiver_and_hz() {
        assert_eq!(
            parse_text("dds:0,7030000;"),
            vec![Notice::Dds {
                receiver: 0,
                hz: 7_030_000
            }]
        );
        assert_eq!(
            parse_text("dds:0,7030000.4;"),
            vec![Notice::Dds {
                receiver: 0,
                hz: 7_030_000
            }]
        );
        assert_eq!(parse_text("dds:0;"), vec![Notice::Other]);
        assert_eq!(parse_text("dds:x,1;"), vec![Notice::Other]);
    }

    #[test]
    fn command_encodings_are_exactly_the_three_iq_commands() {
        assert_eq!(
            Command::IqSampleRate(96_000).encode(),
            "iq_samplerate:96000;"
        );
        assert_eq!(Command::IqStart.encode(), "iq_start:0;");
        assert_eq!(Command::IqStop.encode(), "iq_stop:0;");
        // Exhaustive: adding a variant fails to compile here.
        for c in [
            Command::IqSampleRate(48_000),
            Command::IqStart,
            Command::IqStop,
        ] {
            match c {
                Command::IqSampleRate(_) | Command::IqStart | Command::IqStop => {}
            }
        }
    }
    #[test]
    fn parse_binary_never_panics_on_arbitrary_bytes() {
        let mut state: u64 = 0x7463_6931_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        for i in 0..10_000 {
            let len = HEADER_BYTES + 8 * (next() % 8) as usize;
            let mut bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            // Three in four inputs are a receiver-0 IQ header, so the
            // format, codec, channel and size checks run. The odd-numbered
            // inputs are then resized to any length, so a quarter are cut
            // short with the header intact as far as it reaches.
            if i % 4 != 3 {
                let declared = if next() % 2 == 0 {
                    ((len - HEADER_BYTES) / 4) as u32
                } else {
                    next() % 64
                };
                for (field, value) in [
                    (0, 0),
                    (2, 3 + next() % 2),
                    (3, 0),
                    (5, declared),
                    (6, 0),
                    (7, 2 * (next() % 2)),
                ] {
                    bytes[field * 4..field * 4 + 4].copy_from_slice(&u32::to_le_bytes(value));
                }
            }
            if i % 2 == 1 {
                bytes.resize((next() % 160) as usize, next() as u8);
            }
            if let Frame::Iq { values, .. } = parse_binary(&bytes) {
                decode_iq(values, &mut Vec::new());
            }
        }
    }

    #[test]
    fn parse_text_never_panics_on_arbitrary_text() {
        let mut state: u64 = 0x7463_6932_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let pieces = [
            "ready",
            "dds",
            "iq_samplerate",
            "protocol",
            "device",
            "DDS",
            ":",
            ";",
            ",",
            "0",
            "7030000",
            "7030000.4",
            "1e999",
            "-1",
            "NaN",
            "99999999999999999999",
            " ",
            "\n",
            "\u{0}",
            "\u{e9}",
        ];
        for i in 0..10_000 {
            let text: String = if i % 2 == 0 {
                (0..next() % 16)
                    .map(|_| pieces[next() as usize % pieces.len()])
                    .collect()
            } else {
                (0..next() % 48)
                    .map(|_| char::from_u32(next() % 0x3000).unwrap_or('?'))
                    .collect()
            };
            let _ = parse_text(&text);
        }
    }
}
