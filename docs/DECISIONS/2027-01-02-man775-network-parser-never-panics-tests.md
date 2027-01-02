# MAN-775: every parser of network bytes has a deterministic never-panics test

Date: 2027-01-02. Ticket: MAN-775. Baseline: main `91757af230569a9fd261c39b67ffd86704efee4a`. Status: accepted.

## Problem

manta parses bytes from peers it does not control in about a dozen places. Only the WSJT-X datagram parser had a test that feeds it thousands of seeded pseudo-random inputs and requires that it never panics (`never_panics_on_arbitrary_bytes` in `crates/manta-server/src/relay/wsjtx_proto.rs`). The others had example tests. The two recorded threat models in SECURITY.md cover HPSDR protocol 1 with the servers and uplink (MAN-23) and KiwiSDR (MAN-275). ka9q-radio, HPSDR protocol 2 and discovery, SDRconnect, TCI and the two forwarding clients came later. The release profile keeps `panic = "unwind"` so that a panic ends only its own input (MAN-13 D7), so a parser panic silently removes one receiver from a running daemon until someone restarts it. SECURITY.md lists panics reachable from untrusted input as in scope.

## Decision

1. D1. Each parser of peer bytes has one `#[test]` at the end of the `mod tests` of the file that holds it, named `<parser>_never_panics_on_arbitrary_<input>`. A failure names the parser and its module. The list is in Tests below.
2. D2. Each test declares the WSJT-X test's linear congruential generator inside its own function, with its own fixed seed. There is no shared helper and no new dependency. `scripts/socket-test-repeat.py` reruns every test of a module when a line outside a test function changes inside `#[cfg(test)]` code. A shared helper would have made CI rerun whole modules, and a shared module every `manta-input` library test, ten times on each system. Written inline, the change reruns only its own 30 tests. Keep new tests of this kind inline for the same reason.
3. D3. The generators follow four rules. Each comes from an injected bug that an earlier generator missed. (a) A parser gated on an exact length or a header gets half its inputs at that length with the header set. (b) A header-gated binary parser also gets a quarter of its inputs with the header written and then cut to any length, so a short input meets every check before the length check. (c) Text parsers draw from a vocabulary with multi-byte characters, so a byte-index slice can land inside a character. (d) Durations given to sequence trackers stay between 0 and 20 s. The test profile checks overflow, and `MetisSeqTracker::observe` overflows on `Duration::MAX`, which comes from `Instant` arithmetic and never from a packet.
4. D4. Where a parser documents a closed rule, its test asserts it: `adc_overload_bits` returns a value only for 60 bytes, `parse_snd_frame` returns `None` only below 17 bytes, `parse_iq_datagram` appends 238 samples or none, ka9q `decode_iq` appends what it counts or nothing, a ka9q gap is at least 1 and below the clamped window, 0xFF never reaches a telnet line, and negotiation replies stay within their bound. The other tests assert only that the parser returns.
5. D5. No test found a panic, so no production code changed.
6. D6. No proptest, no cargo-fuzz and no scheduled job. The hand-written generators caught every injected bug below once D3 applied. Each crate's set runs in under 0.1 s.

## Residual

These tests exercise parsers. A consumer that panics on a legal-looking parsed value is not covered. MAN-805 (hop 0 from a low declared rate) and MAN-791 (an out-of-range spot time) were that class. ka9q, TCI, SDRconnect and rtl_tcp have these tests but no written threat model. `parse_mac` reads the operator's `--hpsdr-mac` text, not peer bytes, and has no such test. The mutation run below was on Linux. CI runs the same tests on macOS and Windows. The generator is integer-only and the tests use no operating-system API, so every system feeds each parser the same inputs.

## Tests

| Parser | File | Test |
|---|---|---|
| `demux_metis_packet` | `crates/manta-input/src/hpsdr.rs` | `hpsdr::tests::demux_metis_packet_never_panics_on_arbitrary_bytes` |
| `parse_receiver_capacity` | `crates/manta-input/src/hpsdr.rs` | `hpsdr::tests::parse_receiver_capacity_never_panics_on_arbitrary_bytes` |
| `metis_seq_tracker` | `crates/manta-input/src/hpsdr.rs` | `hpsdr::tests::metis_seq_tracker_never_panics_on_arbitrary_sequence_numbers` |
| `parse_reply` | `crates/manta-input/src/hpsdr/discovery.rs` | `hpsdr::discovery::tests::parse_reply_never_panics_on_arbitrary_bytes` |
| `classify_reply` | `crates/manta-input/src/hpsdr/discovery.rs` | `hpsdr::discovery::tests::classify_reply_never_panics_on_arbitrary_bytes` |
| `parse_iq_datagram` | `crates/manta-input/src/hpsdr/proto2/wire.rs` | `hpsdr::proto2::wire::tests::parse_iq_datagram_never_panics_on_arbitrary_bytes` |
| `adc_overload_bits` | `crates/manta-input/src/hpsdr/proto2/wire.rs` | `hpsdr::proto2::wire::tests::adc_overload_bits_never_panics_on_arbitrary_bytes` |
| `seq_tracker` | `crates/manta-input/src/hpsdr/proto2/wire.rs` | `hpsdr::proto2::wire::tests::seq_tracker_never_panics_on_arbitrary_sequence_numbers` |
| `parse_status_packet` | `crates/manta-input/src/ka9q/wire.rs` | `ka9q::wire::tests::parse_status_packet_never_panics_on_arbitrary_bytes` |
| `parse_rtp` | `crates/manta-input/src/ka9q/wire.rs` | `ka9q::wire::tests::parse_rtp_never_panics_on_arbitrary_bytes` |
| `decode_iq` | `crates/manta-input/src/ka9q/wire.rs` | `ka9q::wire::tests::decode_iq_never_panics_on_arbitrary_bytes` |
| `seq_tracker` | `crates/manta-input/src/ka9q/wire.rs` | `ka9q::wire::tests::seq_tracker_never_panics_on_arbitrary_sequence_numbers` |
| `parse_snd_frame` | `crates/manta-input/src/kiwi.rs` | `kiwi::tests::parse_snd_frame_never_panics_on_arbitrary_bytes` |
| `parse_kv_f64` | `crates/manta-input/src/kiwi.rs` | `kiwi::tests::parse_kv_f64_never_panics_on_arbitrary_text` |
| `parse_header` | `crates/manta-input/src/rtl_tcp/wire.rs` | `rtl_tcp::wire::tests::parse_header_never_panics_on_arbitrary_bytes` |
| `cu8_decoder` | `crates/manta-input/src/rtl_tcp/wire.rs` | `rtl_tcp::wire::tests::cu8_decoder_never_panics_on_arbitrary_bytes` |
| `parse_binary` | `crates/manta-input/src/sdrconnect/wire.rs` | `sdrconnect::wire::tests::parse_binary_never_panics_on_arbitrary_bytes` |
| `parse_text` | `crates/manta-input/src/sdrconnect/wire.rs` | `sdrconnect::wire::tests::parse_text_never_panics_on_arbitrary_text` |
| `parse_binary` | `crates/manta-input/src/tci/wire.rs` | `tci::wire::tests::parse_binary_never_panics_on_arbitrary_bytes` |
| `parse_text` | `crates/manta-input/src/tci/wire.rs` | `tci::wire::tests::parse_text_never_panics_on_arbitrary_text` |
| `push_utf8` | `crates/manta-server/src/bounded_io.rs` | `bounded_io::tests::push_utf8_never_panics_on_arbitrary_chunks` |
| `line_readers` | `crates/manta-server/src/bounded_io.rs` | `bounded_io::tests::line_readers_never_panic_on_arbitrary_bytes` |
| `parse` | `crates/manta-server/src/command.rs` | `command::tests::parse_never_panics_on_arbitrary_lines` |
| `iac_filter` | `crates/manta-server/src/iac.rs` | `iac::tests::iac_filter_never_panics_on_arbitrary_bytes` |
| `parse_resume_query` | `crates/manta-server/src/json_stream.rs` | `json_stream::tests::parse_resume_query_never_panics_on_arbitrary_queries` |
| `route` | `crates/manta-server/src/metrics_http.rs` | `metrics_http::tests::route_never_panics_on_arbitrary_request_lines` |
| `read_headers` | `crates/manta-server/src/metrics_http.rs` | `metrics_http::tests::read_headers_never_panics_on_arbitrary_bytes` |
| `classify` | `crates/manta-server/src/rbn_compare/ak1a.rs` | `rbn_compare::ak1a::tests::classify_never_panics_on_arbitrary_lines` |
| `parse` | `crates/manta-server/src/relay/skimmer_line.rs` | `relay::skimmer_line::tests::parse_never_panics_on_arbitrary_lines` |
| `sanitize_login` | `crates/manta-server/src/telnet.rs` | `telnet::tests::sanitize_login_never_panics_on_arbitrary_text` |

Injected bugs, each applied alone and reverted during plan verification: Apply each one alone on top of the finished tests, run `cargo test -p <crate> --lib --locked <filter>` with the test's full path as the filter, expect exit 101 and `FAILED` on that test, then restore the file. "Observed" is what I saw here at `91757af`. Line numbers in it include the added tests.

| Id | File | Replace | With | Test that must fail | Observed |
|---|---|---|---|---|---|
| M1 | `manta-input/src/ka9q/wire.rs` | the 3-line `let Some(v) = i.checked_add(len).and_then(\|end\| p.get(i..end)) else { bail!(...) };` | `let v = &p[i..i + len];` | `ka9q::wire::tests::parse_status_packet_never_panics_on_arbitrary_bytes` | `wire.rs:247:19` range end index 316 out of range for slice of length 122 |
| M2 | `ka9q/wire.rs` | the 3-line `let Some(ext) = p.get(start..start + 4) else { bail!(...) };` | `let ext = &p[start..start + 4];` | `ka9q::wire::tests::parse_rtp_never_panics_on_arbitrary_bytes` | `wire.rs:403:21` range start index 40 out of range for slice of length 27 |
| C11 | `ka9q/wire.rs` | `    if p.len() < 12 {` | `    if p.len() < 2 {` | `ka9q::wire::tests::parse_rtp_never_panics_on_arbitrary_bytes` | `wire.rs:398:52` index out of bounds: the len is 6 but the index is 6 |
| K1 | `ka9q/wire.rs` | `d >= 2 && d <= i32::from(self.max_jump)` and `missing: (d - 1) as u16,` | `d >= 0 && d <= i32::from(self.max_jump)` and `missing: u16::try_from(d - 1).expect("gap"),` | `ka9q::wire::tests::seq_tracker_never_panics_on_arbitrary_sequence_numbers` | `wire.rs:574:47` panic from `expect` |
| M4 | `manta-input/src/tci/wire.rs` | `let payload = &bytes[HEADER_BYTES..];` | `let payload = &bytes[HEADER_BYTES + 4..];` | `tci::wire::tests::parse_binary_never_panics_on_arbitrary_bytes` | `tci/wire.rs:110:25` range start index 68 out of range for slice of length 64 |
| C10 | `tci/wire.rs` | `    if bytes.len() < HEADER_BYTES {` | `    if bytes.len() < 32 {` | `tci::wire::tests::parse_binary_never_panics_on_arbitrary_bytes` | `tci/wire.rs:110:25` range start index 64 out of range for slice of length 51 |
| T1 | `tci/wire.rs` | `args.get(1).and_then(\|h\| parse_hz(h)),` | `Some(args[1]).and_then(\|h\| parse_hz(h)),` | `tci::wire::tests::parse_text_never_panics_on_arbitrary_text` | `tci/wire.rs:160:30` index out of bounds |
| M5 | `manta-input/src/sdrconnect/wire.rs` | `let Some(tag) = bytes.get(..2) else {` | `let Some(tag) = bytes.get(..1) else {` | `sdrconnect::wire::tests::parse_binary_never_panics_on_arbitrary_bytes` | `sdrconnect/wire.rs:59:44` index out of bounds: the len is 1 but the index is 1 |
| M6 | `manta-input/src/kiwi.rs` | `    if body.len() < HEADER_LEN {` | `    if body.len() < HEADER_LEN - 1 {` | `kiwi::tests::parse_snd_frame_never_panics_on_arbitrary_bytes` | `kiwi.rs:926:24` range start index 17 out of range for slice of length 16 |
| T2 | `kiwi.rs` | `.find_map(\|kv\| kv.strip_prefix(prefix.as_str()))` | `.find_map(\|kv\| kv.starts_with(key).then(\|\| &kv[key.len() + 1..]))` | `kiwi::tests::parse_kv_f64_never_panics_on_arbitrary_text` | `kiwi.rs:901:55` slice past the end |
| M7 | `manta-input/src/hpsdr/proto2/wire.rs` | `[b[0], b[1], b[2], 0]` | `[b[0], b[1], b[2], b[3]]` | `hpsdr::proto2::wire::tests::parse_iq_datagram_never_panics_on_arbitrary_bytes` | `proto2/wire.rs:388:44` index out of bounds: the len is 3 but the index is 3 |
| C9 | `proto2/wire.rs` | `    if buf.len() != IQ_DATAGRAM_LEN {` | `    if buf.len() < IQ_PAYLOAD {` | `hpsdr::proto2::wire::tests::parse_iq_datagram_never_panics_on_arbitrary_bytes` | the 238-sample `assert_eq!` failed |
| C4 | `proto2/wire.rs` | `(buf.len() == STATUS_LEN).then(\|\| buf[STATUS_ADC_OVERLOAD])` | `(buf.len() > 2).then(\|\| buf[STATUS_ADC_OVERLOAD])` | `hpsdr::proto2::wire::tests::adc_overload_bits_never_panics_on_arbitrary_bytes` | the `is_some() == (len == 60)` `assert_eq!` failed |
| C7 | `proto2/wire.rs` | `let delta = seq.wrapping_sub(expected) as i32;` | `let delta = (seq - expected) as i32;` | `hpsdr::proto2::wire::tests::seq_tracker_never_panics_on_arbitrary_sequence_numbers` | `proto2/wire.rs:459:21` attempt to subtract with overflow |
| M8 | `manta-input/src/hpsdr/discovery.rs` | `} else if buf.len() >= 21 && buf[..4] == [0; 4] {` | `} else if buf.len() >= 20 && buf[..4] == [0; 4] {` | `hpsdr::discovery::tests::parse_reply_never_panics_on_arbitrary_bytes` | `discovery.rs:96:22` index out of bounds: the len is 20 but the index is 20 |
| M9 | `discovery.rs` | `if buf.len() >= P2_MIN_REPLY_LEN && is_status(buf[P2_STATUS]) {` | `if buf.len() >= P2_MIN_REPLY_LEN - 1 && is_status(buf[P2_STATUS]) {` | `hpsdr::discovery::tests::classify_reply_never_panics_on_arbitrary_bytes` | `discovery.rs:543:24` index out of bounds: the len is 20 but the index is 20 |
| M10 | `manta-input/src/hpsdr.rs` | `let q = decode_i24_be(&payload[off + 3..off + 6]);` | `let q = decode_i24_be(&payload[off + 3..off + 9]);` | `hpsdr::tests::demux_metis_packet_never_panics_on_arbitrary_bytes` | `hpsdr.rs:279:43` range end index 505 out of range for slice of length 504 |
| C8 | `hpsdr.rs` | `    if packet.len() != METIS_PACKET_LEN {` | `    if packet.len() < METIS_HEADER_LEN {` | `hpsdr::tests::demux_metis_packet_never_panics_on_arbitrary_bytes` | `hpsdr.rs:338:30` range end index 520 out of range for slice of length 147 |
| C1 | `hpsdr.rs` | `    (reply.len() == 60` | `    (reply.len() >= 11` | `hpsdr::tests::parse_receiver_capacity_never_panics_on_arbitrary_bytes` | `hpsdr.rs:851:12` index out of bounds: the len is 18 but the index is 19 |
| C6 | `hpsdr.rs` | `let delta = seq.wrapping_sub(expected) as i32;` | `let delta = (seq - expected) as i32;` | `hpsdr::tests::metis_seq_tracker_never_panics_on_arbitrary_sequence_numbers` | `hpsdr.rs:477:29` attempt to subtract with overflow |
| M11 | `manta-input/src/rtl_tcp/wire.rs` | the 3-line `let Some((_, rest)) = bytes.split_first() else { return; };` in the `skip_next` branch | `let (_, rest) = bytes.split_first().unwrap();` | `rtl_tcp::wire::tests::cu8_decoder_never_panics_on_arbitrary_bytes` | `rtl_tcp/wire.rs:170:49` called `Option::unwrap()` on a `None` value |
| S1 | `manta-server/src/relay/skimmer_line.rs` | `tokens[1].split_at_checked(CALL_COLUMN_WIDTH)` | `Some(tokens[1].split_at(CALL_COLUMN_WIDTH))` | `relay::skimmer_line::tests::parse_never_panics_on_arbitrary_lines` | end byte index 15 is not a char boundary; it is inside 'é' |
| S2 | `manta-server/src/rbn_compare/ak1a.rs` | `tokens[1].split_at_checked(CALL_COLUMN_WIDTH)` | `Some(tokens[1].split_at(CALL_COLUMN_WIDTH))` | `rbn_compare::ak1a::tests::classify_never_panics_on_arbitrary_lines` | end byte index 15 is not a char boundary; it is inside 'é' |
| S3 | `manta-server/src/command.rs` | `minutes.checked_mul(60)?` | `(minutes * 60)` | `command::tests::parse_never_panics_on_arbitrary_lines` | `command.rs:156:38` attempt to multiply with overflow |
| S4 | `manta-server/src/iac.rs` | the 3-line `if self.replies.len() + 3 > MAX_NEGOTIATION_REPLY_BYTES { return; }` in `refuse` | nothing (delete it) | `iac::tests::iac_filter_never_panics_on_arbitrary_bytes` | the reply-bound assertion failed |
| S5 | `manta-server/src/metrics_http.rs` | `    let rest = request_line.strip_prefix("GET ")?;` | `    if !request_line.starts_with("GET") { return None; } let rest = &request_line[4..];` | `metrics_http::tests::route_never_panics_on_arbitrary_request_lines` | `metrics_http.rs:242:29` start byte index 4 is out of bounds for string of length 3 |
| T3 | `manta-server/src/telnet.rs` | after the `if !(3..=16).contains(&call.chars().count()) { return None; }` block in `sanitize_login` | add `let _head = &call[..1];` | `telnet::tests::sanitize_login_never_panics_on_arbitrary_text` | `telnet.rs:286:22` byte index inside a multi-byte character |
| B1 | `manta-server/src/bounded_io.rs` | `tail.bytes[..rest.len()].copy_from_slice(rest);` | `tail.bytes[..=rest.len()][..rest.len()].copy_from_slice(rest);` | `bounded_io::tests::push_utf8_never_panics_on_arbitrary_chunks` | `bounded_io.rs:102:23` range end index out of range for slice of length 3 |
| B2 | same edit as B1 | | | `bounded_io::tests::line_readers_never_panic_on_arbitrary_bytes` and `metrics_http::tests::read_headers_never_panics_on_arbitrary_bytes` | both failed at `bounded_io.rs:102:23` |
| J1 | `manta-server/src/json_stream.rs` | `let (key, value) = part.split_once('=').unwrap_or((part, ""));` | `let (key, value) = part.split_at(part.find('=').unwrap_or(part.len()) + 1);` | `json_stream::tests::parse_resume_query_never_panics_on_arbitrary_queries` | end byte index 1 is out of bounds for string of length 0 |

Every one failed the test named for its parser. Four length-guard bugs (C1, C8, C9, C10) passed an earlier version of the tests that wrote headers only on exact-length inputs, which is where rule D3(b) comes from.
