//! Presentation-only measurements for human reports, never wire serialization.

/// RF or tone frequency, displayed in kHz.
pub fn khz(hz: f64) -> String {
    if hz.is_finite() {
        format!("{:.1} kHz", hz / 1000.0)
    } else {
        "unknown".into()
    }
}

fn integer(value: f32, unit: &str) -> String {
    if !value.is_finite() {
        return "unknown".into();
    }
    let rounded = value.round();
    let normalized = if rounded == 0.0 { 0.0 } else { rounded };
    format!("{normalized:.0} {unit}")
}

/// SNR at the caller's reference bandwidth, rounded half away from zero.
pub fn db(value: f32) -> String {
    integer(value, "dB")
}

/// Speed in words per minute, rounded half away from zero.
pub fn wpm(value: f32) -> String {
    integer(value, "WPM")
}

/// Confidence, without clamping or altering the underlying measurement.
pub fn confidence(value: f32) -> String {
    if value.is_finite() {
        format!("{value:.2}")
    } else {
        "unknown".into()
    }
}

/// Explicit string quoting for terminal diagnostics and value inspection.
/// JSON handles quotes/backslashes; the terminal policy also escapes DEL/C1.
pub fn quoted(value: &str) -> String {
    crate::status_doc::escape_for_terminal(
        &serde_json::to_string(value).expect("string serialization"),
    )
}

/// [`quoted`] for text a network peer chose (MAN-801): at most `max_chars`
/// Unicode scalar values go in the quotes, and a shortened value carries a
/// fixed ` [truncated]` marker outside them. Cutting before quoting bounds
/// the output at `6 * max_chars + 14` bytes (a control scalar escapes to
/// six), whatever the input's length, and never splits a scalar.
pub(crate) fn quoted_truncated(value: &str, max_chars: usize) -> String {
    match value.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{} [truncated]", quoted(&value[..cut])),
        None => quoted(value),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn quoted_strings_preserve_spaces_and_unicode_without_terminal_controls() {
        assert_eq!(quoted("  café  "), "\"  café  \"");
        let text = quoted("x\r\n\t\0\u{1b}\u{7f}\u{85}\"\\  ");
        assert!(!text.chars().any(char::is_control));
        assert!(text.starts_with(r#""x\r\n\t\u0000\u001b\u{7f}\u{85}\"\\"#));
        assert!(text.ends_with("  \""));
    }

    use super::*;

    #[test]
    fn quoted_truncated_preserves_utf8_and_bounds_output() {
        // At the limit nothing is cut; one scalar over it is.
        assert_eq!(quoted_truncated("K1ABC", 5), "\"K1ABC\"");
        assert_eq!(quoted_truncated("K1ABCD", 5), "\"K1ABC\" [truncated]");
        assert_eq!(quoted_truncated("", 5), "\"\"");
        // Scalars, not bytes: a multibyte scalar is kept whole or dropped whole.
        assert_eq!(quoted_truncated("caféé", 4), "\"café\" [truncated]");
        assert_eq!(quoted_truncated("日本語", 3), "\"日本語\"");
        assert_eq!(quoted_truncated("日本語", 2), "\"日本\" [truncated]");
        // Quotes, backslashes and controls are escaped inside the quotes.
        assert_eq!(
            quoted_truncated("a\"b\\c\nd\u{1b}e\u{7f}", 32),
            r#""a\"b\\c\nd\u001be\u{7f}""#
        );
        // The worst case: every kept scalar a control escaped to six bytes.
        let escapes = "\u{1b}".repeat(33);
        let text = quoted_truncated(&escapes, 32);
        assert_eq!(text, format!("\"{}\" [truncated]", r"\u001b".repeat(32)));
        assert_eq!(text.len(), 206);
        assert!(!text.chars().any(char::is_control));
        // A 60 KiB value yields the same bounded field.
        let long = "x".repeat(60 * 1024);
        assert_eq!(quoted_truncated(&long, 32).len(), 32 + 2 + 12);
    }

    #[test]
    fn measurements_have_shared_units_and_precision() {
        assert_eq!(khz(14_012_349.9), "14012.3 kHz");
        assert_eq!(db(20.4), "20 dB");
        assert_eq!(db(20.5), "21 dB");
        assert_eq!(db(-20.5), "-21 dB");
        assert_eq!(db(-0.1), "0 dB");
        assert_eq!(db(0.0), "0 dB");
        assert_eq!(wpm(19.929_108), "20 WPM");
        assert_eq!(wpm(20.5), "21 WPM");
        assert_eq!(confidence(0.805_258_6), "0.81");
        assert_eq!(confidence(0.0), "0.00");
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(db(bad), "unknown");
            assert_eq!(wpm(bad), "unknown");
            assert_eq!(confidence(bad), "unknown");
            assert_eq!(khz(f64::from(bad)), "unknown");
        }
    }
}
