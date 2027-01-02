//! MAN-320: relaying the operator's other local decoders through manta's
//! RBN uplink. A `[[skimmer_relay]]` ([`skimmer`]) logs in to another CW
//! skimmer's telnet server and forwards the spots that skimmer made under
//! its own call; a `[[wsjtx_relay]]` ([`wsjtx`]) listens for WSJT-X's UDP
//! decodes and forwards new FT8/FT4 `CQ` decodes as digital spots.
//!
//! A relayed spot is a [`RelaySpot`] on the bus's relay channel
//! ([`crate::bus::SpotBus::publish_relay`]), which only the uplink reads: it
//! never reaches manta's telnet, JSON/WebSocket, stdout or live-state
//! outputs (D4), and it skips manta's validator, being another decoder's
//! finished output (D5). The uplink renders it with the relay's own spotter
//! call ([`crate::rbn::format_relay_line`]) through the same `spot_types`,
//! `dry_run` and ceiling gates as manta's own spots (D6). See
//! `docs/DECISIONS/2026-10-27-man320-relay-local-skimmers-and-wsjtx.md`.

use std::sync::Arc;

pub mod skimmer;
pub mod skimmer_line;
pub mod wsjtx;
pub mod wsjtx_proto;

/// MAN-801: the most Unicode scalar values of a peer-chosen string (a
/// WSJT-X instance `Id` or mode, a skimmer's `DX de` spotter) a log line
/// shows, through [`crate::human::quoted_truncated`]. It covers the
/// 23-character station call with its SSID and typical WSJT-X rig names,
/// and bounds each field at 206 bytes. Matching and instance state always
/// use the full string.
pub(crate) const PEER_LOG_MAX_CHARS: usize = 32;

/// One spot another local program decoded, on its way to the RBN uplink
/// only (MAN-320 D4).
#[derive(Debug, Clone, PartialEq)]
pub struct RelaySpot {
    /// The `DX de` identity: the relay's configured `callsign` (D3).
    pub spotter: Arc<str>,
    /// The spotted call, uppercase; passed [`plausible_relayed_call`].
    pub callsign: String,
    /// Frequency in Hz, finite and positive.
    pub freq_hz: f64,
    pub mode: RelayMode,
    /// As the source quoted it: 500 Hz for a CW skimmer, WSJT-X's own
    /// 2500 Hz for FT8/FT4 (D8). Never corrected.
    pub snr_db: i32,
    pub spot_type: manta_spot::SpotType,
    /// Arrival time, Unix seconds (D9).
    pub unix_ts: i64,
}

/// The mode a relayed spot goes out in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RelayMode {
    /// CW, at the skimmer's quoted speed.
    Cw {
        wpm: u32,
    },
    Ft8,
    Ft4,
}

/// D5's structural call check for a relayed (not validator-checked) call:
/// 3-20 ASCII letters, digits and `/`, with at least one letter and one
/// digit. Nothing that passes can put a space, CR/LF or control byte into
/// the uplink's AK1A line.
pub fn plausible_relayed_call(call: &str) -> bool {
    (3..=20).contains(&call.len())
        && call.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'/')
        && call.bytes().any(|b| b.is_ascii_alphabetic())
        && call.bytes().any(|b| b.is_ascii_digit())
}

/// MAN-801: a scoped text log capture for the relay unit tests, built as
/// `manta-cli`'s default subscriber is (`tracing_subscriber::fmt()`) with
/// ANSI off (`tests/uplink_startup_log.rs`'s harness). The dispatcher
/// `with_default` installs is thread-local, so parallel tests do not see
/// each other's records.
#[cfg(test)]
pub(crate) mod test_log {
    use std::io;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Capture {
            self.clone()
        }
    }

    /// Runs `f` with INFO-level text logging captured; returns its result
    /// and everything it logged.
    pub(crate) fn capture<R>(f: impl FnOnce() -> R) -> (R, String) {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let out = tracing::subscriber::with_default(subscriber, f);
        let bytes = capture.0.lock().unwrap().clone();
        (out, String::from_utf8(bytes).unwrap())
    }

    /// The captured records that contain `needle`, one per line.
    pub(crate) fn lines_with<'a>(log: &'a str, needle: &str) -> Vec<&'a str> {
        log.lines().filter(|l| l.contains(needle)).collect()
    }

    /// Asserts `log` is exactly one record: one trailing newline, and no
    /// other control character anywhere.
    pub(crate) fn assert_one_clean_record(log: &str) {
        assert_eq!(log.matches('\n').count(), 1, "one record: {log:?}");
        assert!(log.ends_with('\n'), "{log:?}");
        assert!(
            !log.trim_end_matches('\n').chars().any(char::is_control),
            "raw control in {log:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plausible_relayed_call_accepts_real_calls_and_rejects_injection() {
        for ok in ["K1ABC", "JW/LB2PG", "GB3LER/B", "VK9/W3XYZ/QRP1A", "N8II"] {
            assert!(plausible_relayed_call(ok), "{ok}");
        }
        for bad in [
            "",
            "AB",
            "ABCDEF",
            "123",
            "K1 ABC",
            "K1ABC\r\nDX de EVIL-#:",
            "<...>",
            "K1ABCDEFGHIJKLMNOPQRS",
            "K1ÄBC",
        ] {
            assert!(!plausible_relayed_call(bad), "{bad:?}");
        }
    }
}
