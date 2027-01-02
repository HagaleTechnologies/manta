//! SDRconnect WebSocket envelopes and primary IQ frames.
use crate::raw::RawIqFormat;
use anyhow::Result;
use num_complex::Complex32;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub event_type: String,
    pub property: String,
    #[serde(deserialize_with = "string_value")]
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

fn string_value<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    match value {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::Bool(b) => Ok(b.to_string()),
        _ => Err(serde::de::Error::custom(
            "value must be a string, number, or boolean",
        )),
    }
}

fn command(event_type: &str, property: &str, value: &str) -> String {
    serde_json::json!({"event_type": event_type, "property": property, "value": value}).to_string()
}

pub fn set_property(name: &str, value: &str) -> String {
    command("set_property", name, value)
}
pub fn get_property(name: &str) -> String {
    command("get_property", name, "")
}
pub fn stream_enable(event: &str, on: bool) -> String {
    command(event, "", if on { "true" } else { "false" })
}
pub fn parse_text(text: &str) -> Result<Envelope> {
    Ok(serde_json::from_str(text)?)
}
pub fn is_primary(message: &Envelope) -> bool {
    message.device.as_deref().is_none_or(|d| d == "primary")
}

#[derive(Debug, PartialEq, Eq)]
pub enum Binary<'a> {
    PrimaryIq(&'a [u8]),
    Ignored(u16),
    Malformed,
}
pub fn parse_binary(bytes: &[u8]) -> Binary<'_> {
    let Some(tag) = bytes.get(..2) else {
        return Binary::Malformed;
    };
    let kind = u16::from_le_bytes([tag[0], tag[1]]);
    if kind != 2 {
        return Binary::Ignored(kind);
    }
    let payload = &bytes[2..];
    if !payload.len().is_multiple_of(4) {
        Binary::Malformed
    } else {
        Binary::PrimaryIq(payload)
    }
}
pub fn decode_iq(payload: &[u8], out: &mut Vec<Complex32>) {
    out.extend(
        payload
            .as_chunks::<4>()
            .0
            .iter()
            .map(|frame| RawIqFormat::Ci16.decode(frame)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn set_property_encodes_the_documented_envelope() {
        let value: serde_json::Value =
            serde_json::from_str(&set_property("device_center_frequency", "7030000")).unwrap();
        assert_eq!(value["event_type"], "set_property");
        assert_eq!(value["property"], "device_center_frequency");
        assert_eq!(value["value"], "7030000");
        assert!(value.get("device").is_none());
    }
    #[test]
    fn stream_enable_encodes_an_empty_property() {
        assert_eq!(
            parse_text(&stream_enable("iq_stream_enable", true))
                .unwrap()
                .property,
            ""
        );
    }
    #[test]
    fn parses_a_property_changed_push() {
        assert_eq!(
            parse_text(r#"{"event_type":"property_changed","property":"lna_state","value":"4"}"#)
                .unwrap()
                .value,
            "4"
        );
    }
    #[test]
    fn parses_values_sent_as_numbers_or_booleans() {
        assert_eq!(
            parse_text(
                r#"{"event_type":"get_property_response","property":"started","value":true}"#
            )
            .unwrap()
            .value,
            "true"
        );
        assert_eq!(
            parse_text(
                r#"{"event_type":"get_property_response","property":"lna_state","value":4}"#
            )
            .unwrap()
            .value,
            "4"
        );
    }
    #[test]
    fn a_message_for_the_secondary_device_is_marked_secondary() {
        assert!(!is_primary(&parse_text(r#"{"event_type":"property_changed","property":"started","value":"true","device":"secondary"}"#).unwrap()));
    }
    #[test]
    fn malformed_json_is_an_error_not_a_panic() {
        assert!(parse_text("{").is_err());
    }
    #[test]
    fn binary_type_2_decodes_little_endian_iq_scaled_by_32768() {
        let mut out = vec![];
        decode_iq(
            match parse_binary(&[2, 0, 0, 0x40, 0, 0xc0]) {
                Binary::PrimaryIq(p) => p,
                _ => panic!(),
            },
            &mut out,
        );
        assert_eq!(out[0], Complex32::new(0.5, -0.5));
    }
    #[test]
    fn binary_types_other_than_primary_iq_are_ignored() {
        for k in [1, 3, 4, 5, 6, 99] {
            assert_eq!(parse_binary(&[k, 0]), Binary::Ignored(k as u16));
        }
    }
    #[test]
    fn a_truncated_iq_payload_is_malformed() {
        assert_eq!(parse_binary(&[2, 0, 1]), Binary::Malformed);
    }
    #[test]
    fn a_message_shorter_than_its_type_is_malformed() {
        assert_eq!(parse_binary(&[2]), Binary::Malformed);
    }
    #[test]
    fn parse_binary_never_panics_on_arbitrary_bytes() {
        let mut state: u64 = 0x7364_7231_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        for i in 0..10_000 {
            let len = (next() % 64) as usize;
            let mut bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            // Half the inputs carry the primary-IQ type, so the payload
            // check and the sample decoder run.
            if i % 2 == 0 && bytes.len() >= 2 {
                bytes[..2].copy_from_slice(&2u16.to_le_bytes());
            }
            if let Binary::PrimaryIq(payload) = parse_binary(&bytes) {
                decode_iq(payload, &mut Vec::new());
            }
        }
    }

    #[test]
    fn parse_text_never_panics_on_arbitrary_text() {
        let mut state: u64 = 0x7364_7232_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let values = [
            "\"x\"",
            "7",
            "-1.5e300",
            "true",
            "null",
            "[]",
            "{}",
            "[[[[1]]]]",
            "\"\\ud800\"",
            "99999999999999999999999",
        ];
        let pieces = [
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"",
            "\\",
            "event_type",
            "property",
            "value",
            "device",
            "\"primary\"",
            "true",
            "null",
            "1e999",
            "-0",
            "\u{e9}",
            "\u{0}",
        ];
        for i in 0..10_000 {
            let text: String = if i % 2 == 0 {
                // Half the inputs are a well-formed envelope around an
                // arbitrary value, so the value coercion runs.
                format!(
                    r#"{{"event_type":"property_changed","property":"p","value":{}}}"#,
                    values[next() as usize % values.len()]
                )
            } else {
                (0..next() % 24)
                    .map(|_| pieces[next() as usize % pieces.len()])
                    .collect()
            };
            let _ = parse_text(&text);
        }
        // Nesting far past serde_json's recursion limit is an error, not a
        // stack overflow.
        let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(parse_text(&deep).is_err());
        assert!(parse_text(&format!(
            r#"{{"event_type":"e","property":"p","value":{deep}}}"#
        ))
        .is_err());
    }
}
