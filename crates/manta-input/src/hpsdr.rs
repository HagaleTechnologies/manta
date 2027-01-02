//! OpenHPSDR/Hermes (Protocol 1/"Metis") network IQ source: Hermes-Lite 2,
//! Pavel Demin's `sdr_receiver_hpsdr`/`sdr_transceiver_hpsdr` Red Pitaya
//! images, and his QMTech+`qmtech-adc` board. ARCHITECTURE §3.
//!
//! Included in every build. This module uses UDP/std and needs no native
//! radio library. A receiver is opened only by an explicit call to
//! [`HpsdrDevice::open`].
//!
//! Wire facts below are pinned by
//! `docs/DECISIONS/2026-09-02-hpsdr-hermes-protocol-spike.md` (MAN-10),
//! itself doc/source-verified against piHPSDR's `old_protocol.c` — **not**
//! against live hardware (none was reachable in that session or this one).
//! Per that doc's own "Needs real hardware" section, MAN-11's acceptance
//! criteria require confirming these against a volunteer operator's actual
//! units before merge:
//!
//! - Metis packet framing, IQ demux stride, and 24-bit sample decoding
//!   (below) — **spike-pinned**, high confidence.
//! - The exact C&C "start streaming" command byte layout sent by
//!   [`HpsdrDevice::open`] — this module's best-effort encoding of the
//!   publicly documented OpenHPSDR "General"/Start-Stop packet, **not
//!   independently re-verified against real hardware in this session**.
//!   If a real device doesn't start streaming, this is the first place to
//!   check.
//! - The keepalive strategy (MAN-682: C&C frames every second, the start
//!   command only at open and to recover a stream that stopped) — an
//!   implementation choice addressing the HL2 skimmer-gateware watchdog
//!   issue the spike documents, not itself a pinned protocol fact.
//! - The C&C tuning packet fields (sample rate, receiver count, per-RX
//!   frequency) — the C0 ADDR/MOX bit layout and C1-C4 field encodings
//!   below are cross-confirmed against three independent sources (see
//!   `docs/DECISIONS/2026-09-03-man55-hpsdr-cc-tuning-protocol.md`,
//!   MAN-55). The outbound Metis packet's own header framing (reusing the
//!   inbound direction's already-pinned shape) is **not** independently
//!   re-verified, same caveat as the start command above.
//!
//! ## Per-DDC demux (Metis packet layout)
//!
//! One UDP flow carries every configured receiver's IQ, time-multiplexed:
//! 1032-byte Metis packet = 8-byte Metis header + two 512-byte USB frames.
//! Each USB frame = 8-byte sub-header (3 sync bytes `0x7F 0x7F 0x7F` + C0-C4
//! control bytes) + 504 bytes of payload. Within the payload, samples are
//! strided `num_receivers * 6 + 2` bytes apart (24-bit I + 24-bit Q per
//! receiver, plus a fixed 2-byte mic/aux slot regardless of receiver
//! count) — the demux stride depends on the configured receiver count, not
//! on anything derivable per-packet in isolation.
//!
//! ## Loss/reorder handling
//!
//! The Metis header's bytes 4-7 are a per-packet counter the upstream Red
//! Pitaya `sdr_receiver_hpsdr` server increments per IQ datagram
//! (`htonl(counter)`), and a 178.8 s capture from the operator's radio
//! class arrived with contiguous counters and no gaps
//! (`docs/DECISIONS/2026-11-24-red-pitaya-shipped-hpsdr-binary.md`).
//! MAN-634: `MetisSeqTracker` reads it and reports every stretch of
//! lost samples exactly, at the hole's position, through
//! `LossMarks` per DDC: a loss under `sample_rate/2`
//! samples (0.5 s) through `IqSource::take_missing_samples`, a larger one
//! through `take_discontinuity` (the MAN-305 rule). A radio whose counter
//! never advances (an unnumbered gateware) stays inert, a small backward
//! jump is treated as a reordered datagram and delivered, and a jump no
//! wall clock can explain (or a large backward jump) resyncs as a restart:
//! one gap event, no sample count, because the true count is unknown. The
//! wall clock a jump is judged against survives draining a paused backlog
//! (PR #700 review): a radio or network pause parks the stream, and the hole
//! a buffered burst leaves is judged against elapsed wall time, not the
//! microsecond interval between packets drained back-to-back. The
//! arrival-cadence estimator this used to rely on (`GapDetector`, retired
//! by MAN-634) measured reader scheduling, not loss: a 40 ms reader stall
//! with zero true loss reported 44,460 phantom samples. Because a dropped
//! Metis packet carries every configured receiver's samples for that
//! instant, a detected gap applies to all DDCs demuxed from this device's
//! stream at once — there is no way to attribute a gap to one specific
//! receiver channel in Protocol 1.
//!
//! ## DDC-count/rate cap
//!
//! One 100 Mbps Ethernet link supports roughly 8 simultaneous 192 kHz DDCs
//! before saturating (spike doc, "Bandwidth math"). [`validate_ddc_config`]
//! enforces this so a device whose gateware exceeds the per-link budget
//! (e.g. HL2's 9-10 DDC skimmer gateware at 192 kHz) is rejected at connect
//! time with an actionable error, rather than silently overrunning the
//! link.

pub mod discovery;

use crate::stall::{
    NoUsableSamples, StallEpisode, UsableSampleBudget, NO_USABLE_SAMPLES_AFTER, SOFT_STALL_AFTER,
};
use crate::{InputHealthCounters, IqSource};
use anyhow::{bail, Context, Result};
use num_complex::Complex32;
use std::collections::VecDeque;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// Metis/Hermes discovery and control port. [`discovery`] broadcasts on
/// this port when no host is configured. Explicit hosts bypass discovery.
/// The separate avahi/mDNS path for Red Pitaya is not implemented.
pub const CONTROL_PORT: u16 = 1024;

const METIS_HEADER_LEN: usize = 8;
const USB_FRAME_LEN: usize = 512;
const USB_SUBHEADER_LEN: usize = 8;
const USB_PAYLOAD_LEN: usize = USB_FRAME_LEN - USB_SUBHEADER_LEN;
const USB_FRAMES_PER_PACKET: usize = 2;
const METIS_PACKET_LEN: usize = METIS_HEADER_LEN + USB_FRAMES_PER_PACKET * USB_FRAME_LEN;
const USB_SYNC: [u8; 3] = [0x7F, 0x7F, 0x7F];
const IQ_BYTES_PER_SAMPLE: usize = 6;
const MIC_AUX_BYTES: usize = 2;
/// 2^23 - 1: the 24-bit signed full-scale divisor reference clients use to
/// normalize HPSDR IQ samples (spike doc).
const IQ_FULL_SCALE: f32 = 8_388_607.0;
/// Requested `SO_RCVBUF` for the protocol 1 IQ socket (MAN-572): protocol 2
/// (D5) and ka9q already request the same 4 MiB. A smaller grant is not an
/// error.
const RCVBUF_BYTES: usize = 4 << 20;

/// UDP read timeout: bounds how long a single socket read blocks, so
/// `read()` stays responsive to repeated calls rather than hanging forever
/// on a stalled link. Matches `KiwiIqSource`'s `READ_TIMEOUT` convention.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_millis(250);
/// Match the engine's live input block.
pub const LIVE_READ_FILL_SAMPLES: usize = 2048;
const FILL_SLACK: Duration = Duration::from_millis(5);

/// Bound on consecutive read timeouts before `read()` gives up with a real
/// `Err` instead of hanging indefinitely. Matches `KiwiIqSource`'s
/// `MAX_CONSECUTIVE_TIMEOUTS` convention (~10 s at 250 ms/timeout).
pub(crate) const MAX_CONSECUTIVE_TIMEOUTS: u32 = 40;

/// Bound on consecutive malformed datagrams before the receive worker
/// reports a real error. A count bound also stops a continuously arriving
/// corrupt stream that never reaches the socket's silence timeout.
pub(crate) const MAX_CONSECUTIVE_MALFORMED: u32 = 10_000;

/// MAN-489: the hard stall bound the new soft report must precede -- the
/// same 40 x 250 ms budget `MAX_CONSECUTIVE_TIMEOUTS` bounds, measured as
/// elapsed time since the last received datagram of any kind, malformed
/// ones included (the counter it replaces only advanced on a read timeout,
/// so arriving datagrams did not consume that budget). Also the soft report's
/// guard: when a test shortens this below the soft deadline, the hard
/// failure owns the outage.
pub(crate) const HARD_STALL_AFTER: Duration =
    Duration::from_millis(READ_TIMEOUT.as_millis() as u64 * MAX_CONSECUTIVE_TIMEOUTS as u64);

/// Socket receive buffer size (PR #75 review, round 1): deliberately larger
/// than [`METIS_PACKET_LEN`], not equal to it. A buffer sized exactly to
/// the expected packet length can't tell a merely-oversized datagram apart
/// from a same-or-larger one that overflowed it: on POSIX, `recv()`
/// silently truncates an oversized datagram to fit and returns
/// `Ok(buf.len())` -- indistinguishable from a genuine `METIS_PACKET_LEN`
/// packet, so a garbage flood at exactly that length boundary could slip
/// past the wrong-length check entirely. On Windows, Winsock instead
/// returns a fatal `WSAEMSGSIZE` `Err` for the identical oversized
/// datagram, which used to propagate out of `pump_one_packet` as a real
/// I/O error and tear down the whole source -- undoing this file's own
/// oversized-datagram hardening on a platform this driver claims to
/// support (`AGENTS.md`). Sized to the maximum possible UDP payload
/// (65507 bytes, rounded up) so `recv()` can never truncate or hit
/// `WSAEMSGSIZE` for any datagram a peer could actually send, regardless
/// of platform -- an oversized datagram is now always visible as
/// `Ok(n)` with `n != METIS_PACKET_LEN`, handled by the same malformed
/// path as every other length mismatch.
pub(crate) const RECV_BUF_LEN: usize = 65536;

/// How often the keepalive sends the next pair of C&C frames. The spike
/// doc flags the HL2 skimmer gateware's FPGA watchdog as timing out
/// without periodic host traffic; EP2 C&C frames are that traffic, the
/// way piHPSDR and Thetis feed it.
///
/// MAN-682: the keepalive used to re-send the start command here as well
/// (MAN-11's unverified answer to the watchdog, chosen because it needed
/// no extra command type). The Red Pitaya HPSDR server treats every start
/// as a fresh start -- it stops its EP6 thread, pulses the FPGA
/// receive-buffer reset and restarts the packet counter at 0 -- so that
/// cost the station ~3 ms of samples every second (11.7 s/hour, measured
/// 12-19). A healthy stream now gets exactly one start, at open.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// MAN-682: active receive time with no valid Metis packet after which the
/// pump re-sends the start command, and the spacing of further re-sends
/// while the outage lasts. This is the recovery for a radio that really
/// stopped streaming (power blip, server restart, a lost start at open).
/// 2 s is 8 x the 250 ms receive poll and well past any healthy gap
/// (the Red Pitaya's burst pause is ~5 ms), yet early enough for a re-sent
/// start to bring the stream back before MAN-489's 4.5 s soft report and
/// the 10 s hard stall. Only actively waited pump time counts (the
/// MAN-533 usable-sample budget's clock), so a consumer that parked away
/// from `read()` while the radio kept streaming never triggers it.
const START_RESEND_AFTER: Duration = Duration::from_secs(2);

/// MAN-474 / MAN-497: space stop retries beyond a single UDP loss burst.
const STOP_RESEND_INTERVAL: Duration = Duration::from_millis(50);
/// MAN-474 / MAN-497: bound the stop retry window during session retirement.
const STOP_RESEND_WINDOW: Duration = Duration::from_millis(250);

/// How many times `HpsdrDevice::open` repeats the full initial C&C
/// rotation before sending the start command (PR #79 review, round 4,
/// P2): UDP is lossy, and a single dropped datagram in a one-shot initial
/// burst would leave that one setting unconfigured until the ongoing
/// keepalive rotation eventually resent it, up to several seconds later
/// with many DDCs -- long enough for `manta_engine::listen`'s startup
/// calibration buffer to consume real IQ under a stale setting. 2 is the
/// minimum redundancy that tolerates a single lost packet per setting;
/// resending an already-applied setting is harmless and idempotent.
pub(crate) const INITIAL_BURST_REPEATS: usize = 2;

/// One 100 Mbps Ethernet link's practical DDC budget at 192 kHz: 8 DDCs x
/// ~9.8 Mbps/DDC on-wire (spike doc "Bandwidth math" — 9.216 Mbps raw + ~6%
/// framing overhead), leaving headroom rather than running the link at
/// 95-100% utilization.
pub const LINK_BUDGET_MBPS: f64 = 78.4;

/// On-wire bandwidth (Mbps) for `ddc_count` receivers at `sample_rate_hz`,
/// including the spike doc's ~6% Metis/UDP/IP/Ethernet framing overhead
/// estimate. Protocol 2 would reframe this, not compress it — the raw IQ
/// bit rate is a link-layer constant independent of protocol dialect.
pub fn on_wire_mbps(sample_rate_hz: f64, ddc_count: usize) -> f64 {
    const WIRE_OVERHEAD: f64 = 1.06;
    sample_rate_hz * IQ_BYTES_PER_SAMPLE as f64 * 8.0 * ddc_count as f64 / 1e6 * WIRE_OVERHEAD
}

/// Reject a receiver-count/sample-rate combination that would exceed one
/// 100 Mbps link's practical budget ([`LINK_BUDGET_MBPS`]) — e.g. HL2's
/// 9-10 DDC skimmer gateware at 192 kHz. Callers exceeding this need to cap
/// DDC count, drop the per-DDC rate, or split across a second physical
/// link (spike doc).
pub fn validate_ddc_config(sample_rate_hz: f64, ddc_count: usize) -> Result<()> {
    if ddc_count == 0 {
        bail!("HPSDR device needs at least one configured receiver (DDC)");
    }
    let mbps = on_wire_mbps(sample_rate_hz, ddc_count);
    if mbps > LINK_BUDGET_MBPS {
        bail!(
            "{ddc_count} DDC(s) at {sample_rate_hz:.0} Hz needs ~{mbps:.1} Mbps, exceeding the \
             ~{LINK_BUDGET_MBPS:.1} Mbps practical ceiling for one 100 Mbps link \
             (docs/DECISIONS/2026-09-02-hpsdr-hermes-protocol-spike.md); reduce DDC count or \
             sample rate, or split across a second physical link"
        );
    }
    Ok(())
}

/// Complex samples per receiver per USB frame: `floor(504 / (num_receivers *
/// 6 + 2))` (spike doc — the fixed `+2` mic/aux slot applies regardless of
/// receiver count).
pub fn samples_per_usb_frame(num_receivers: usize) -> usize {
    if num_receivers == 0 {
        return 0;
    }
    USB_PAYLOAD_LEN / (num_receivers * IQ_BYTES_PER_SAMPLE + MIC_AUX_BYTES)
}

/// Decode a big-endian 24-bit two's-complement sample, normalized to
/// roughly [-1, 1] by `IQ_FULL_SCALE` (spike doc's `/8388607.0` convention).
fn decode_i24_be(b: &[u8]) -> f32 {
    let raw = ((b[0] as i32) << 16) | ((b[1] as i32) << 8) | (b[2] as i32);
    let signed = if raw & 0x0080_0000 != 0 {
        raw - 0x0100_0000
    } else {
        raw
    };
    signed as f32 / IQ_FULL_SCALE
}

/// Demux one 504-byte USB-frame payload into `num_receivers` independent
/// per-DDC complex-sample streams, appending to `out[receiver_index]`.
fn demux_usb_payload(payload: &[u8], num_receivers: usize, out: &mut [Vec<Complex32>]) {
    let stride = num_receivers * IQ_BYTES_PER_SAMPLE + MIC_AUX_BYTES;
    let n_frames = samples_per_usb_frame(num_receivers);
    for frame_idx in 0..n_frames {
        let base = frame_idx * stride;
        for (rx, samples) in out.iter_mut().enumerate().take(num_receivers) {
            let off = base + rx * IQ_BYTES_PER_SAMPLE;
            let i = decode_i24_be(&payload[off..off + 3]);
            let q = decode_i24_be(&payload[off + 3..off + 6]);
            samples.push(Complex32::new(i, q));
        }
    }
}

/// Outer Metis header for an inbound IQ-endpoint-6 read packet: `0xEF
/// 0xFE` sync, byte 2 = `0x01` (the USB-data-packet type identifier,
/// matching the outbound EP2 C&C packet's own type byte -- PR #79 review,
/// round 2), byte 3 = `0x06` (endpoint 6, the IQ-data-in endpoint). Bytes
/// 4-7 are the per-packet counter `MetisSeqTracker` tracks (MAN-634):
/// the upstream Red Pitaya server increments it per IQ datagram, and
/// hardware evidence shows it populated and contiguous.
const METIS_IQ_ENDPOINT_HEADER: [u8; 4] = [0xEF, 0xFE, 0x01, 0x06];

/// Demux one full 1032-byte Metis packet into `num_receivers` per-DDC
/// complex-sample streams, appending to `out[receiver_index]`.
/// `out.len()` must be >= `num_receivers`. Validates the OUTER Metis
/// header (`METIS_IQ_ENDPOINT_HEADER`), not just the inner USB frames'
/// sync bytes (PR #79 review, round 2, P2): a non-IQ 1032-byte datagram
/// with sync markers at the right offsets by coincidence or design (an
/// endpoint echo, the wrong Protocol 1 packet type) used to demux
/// successfully and flip `HpsdrIqSource::confirmed_live_handle()` true
/// despite never having received real IQ data at all.
pub fn demux_metis_packet(
    packet: &[u8],
    num_receivers: usize,
    out: &mut [Vec<Complex32>],
) -> Result<()> {
    if packet.len() != METIS_PACKET_LEN {
        bail!(
            "Metis packet must be {METIS_PACKET_LEN} bytes, got {}",
            packet.len()
        );
    }
    if packet[0..4] != METIS_IQ_ENDPOINT_HEADER {
        bail!(
            "Metis packet header {} does not match the IQ endpoint 6 header {}",
            hex_bytes(&packet[0..4]),
            hex_bytes(&METIS_IQ_ENDPOINT_HEADER)
        );
    }
    if out.len() < num_receivers {
        bail!(
            "demux output has {} DDC slot(s), need {num_receivers}",
            out.len()
        );
    }
    for frame in 0..USB_FRAMES_PER_PACKET {
        let frame_start = METIS_HEADER_LEN + frame * USB_FRAME_LEN;
        let sync = &packet[frame_start..frame_start + 3];
        if sync != USB_SYNC {
            bail!(
                "USB frame {frame} has bad sync bytes {}, expected {}",
                hex_bytes(sync),
                hex_bytes(&USB_SYNC)
            );
        }
        let payload_start = frame_start + USB_SUBHEADER_LEN;
        let payload = &packet[payload_start..payload_start + USB_PAYLOAD_LEN];
        demux_usb_payload(payload, num_receivers, out);
    }
    Ok(())
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What one Metis header counter value means relative to the stream so far
/// (MAN-634). Deliberately unlike protocol 2's `SeqTracker` in two places:
/// a small backward jump stays inert (an unnumbered radio's constant field
/// would otherwise deliver one packet and nothing more), and a restart
/// reports no sample count (protocol 2's wall-clock estimate would be
/// inflated here by pump-side scheduling under exactly the load MAN-634
/// describes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetisSeqEvent {
    /// The first packet, the next one in order (wrap included), or a small
    /// backward jump: inert, delivered, `expected` unchanged.
    InOrder,
    /// `n` datagrams were lost immediately before this one.
    Gap(u32),
    /// The stream restarted: this packet is the new baseline, and no
    /// sample count can be attributed.
    Restart,
}

/// A small backward jump is a reordered or repeated datagram: deliver it
/// and keep `expected` (protocol 2 discards; MAN-634 keeps the samples,
/// because discarding real ones is the failure this tracker exists to
/// end). Matches proto 2's `MAX_STALE_BEHIND` bound.
const MAX_STALE_BEHIND: i32 = 64;

/// One full `RCVBUF_BYTES` socket buffer of Metis datagrams: the base of
/// the plausibility bound, the protocol-1 twin of proto 2's
/// `MAX_BUFFERED_DATAGRAMS`.
const BUFFERED_DATAGRAMS: u64 = (RCVBUF_BYTES / METIS_PACKET_LEN) as u64;

/// MAN-634 (PR #700 review): a radio or network pause at least this long
/// makes the next sequence jump use the elapsed pause as its plausibility
/// budget. Packets drained from a kernel backlog can arrive back-to-back,
/// so their receive interval alone cannot explain a real hole.
const PARKED_AFTER: Duration = Duration::from_millis(100);

/// MAN-634 (PR #700 review): accepted datagrams a park window lasts --
/// twice one full receive buffer (the kernel may double the `SO_RCVBUF`
/// request, as proto 2's `MAX_BUFFERED_DATAGRAMS` documents) plus the
/// first fresh packet after it, which is where the hole a pause leaves
/// sits. Past the window the backlog is surely drained and only the
/// per-packet wall clock is plausible again.
const PARK_WINDOW: u64 = 2 * BUFFERED_DATAGRAMS + 1;

/// Protocol-1 loss tracker on the Metis header counter (bytes 4-7),
/// MAN-634. Classifies each valid packet's counter value against the
/// expected next one; see [`MetisSeqEvent`] for the rules. A reader pause
/// of [`PARKED_AFTER`] or more opens a park window whose elapsed budget
/// carries the plausibility bound across the backlog drain (PR #700
/// review), so a legitimate hole larger than one socket buffer is still
/// reported with its exact count.
#[derive(Debug, Clone)]
pub(crate) struct MetisSeqTracker {
    /// The counter value the next in-order packet should carry.
    expected: Option<u32>,
    /// Datagrams per second at this device's rate and receiver count.
    datagrams_per_second: f64,
    /// Datagrams of radio time the open park window has left unaccounted
    /// (PR #700 review): the pause's traffic, minus every datagram and
    /// proven loss accounted since. Zero with no window open.
    park_budget: u64,
    /// Accepted datagrams until the park window ends ([`PARK_WINDOW`]).
    park_left: u64,
}

impl MetisSeqTracker {
    pub(crate) fn new(sample_rate_hz: f64, num_receivers: usize) -> Self {
        let samples_per_packet =
            (USB_FRAMES_PER_PACKET * samples_per_usb_frame(num_receivers)) as f64;
        let datagrams_per_second = if samples_per_packet > 0.0 && sample_rate_hz > 0.0 {
            sample_rate_hz / samples_per_packet
        } else {
            1.0
        };
        MetisSeqTracker {
            expected: None,
            datagrams_per_second,
            park_budget: 0,
            park_left: 0,
        }
    }

    /// Forget everything seen so far: the next packet is the new baseline.
    pub(crate) fn reset(&mut self) {
        self.expected = None;
        self.park_budget = 0;
        self.park_left = 0;
    }

    /// Datagrams the radio plausibly sent in `elapsed` (1% for clock
    /// skew): the wall-clock part of the plausibility budget.
    fn sent_during(&self, elapsed: Duration) -> u64 {
        (elapsed.as_secs_f64() * self.datagrams_per_second * 1.01).ceil() as u64
    }

    /// Classify `seq`, arriving `since_last` after the last valid packet,
    /// and advance the tracker.
    pub(crate) fn observe(&mut self, seq: u32, since_last: Duration) -> MetisSeqEvent {
        // PR #700 review: a pause this long parks the stream. Open (or
        // extend) the window before classifying, so the hole draining the
        // pause's backlog leaves is judged against the pause's radio
        // time, not the microsecond interval between back-to-back
        // backlog packets. A pause while a window is still open extends
        // it: the new pause's radio time is as unaccounted as the
        // residue (protocol 2 keeps its park's anchor; this adds to the
        // equivalent budget), and the window refills.
        if since_last >= PARKED_AFTER {
            self.park_budget = self
                .park_budget
                .saturating_add(self.sent_during(since_last));
            self.park_left = PARK_WINDOW;
        }
        // The plausibility budget: what the radio sent since the last
        // valid packet, or -- while a parked pause's backlog drains --
        // the pause's unaccounted radio time, whichever is larger. A
        // datagram drained from the backlog may have waited the whole
        // pause, so the interval since it says nothing about how far the
        // radio has moved on.
        let budget = self.sent_during(since_last).max(self.park_budget);
        let event = match self.expected {
            None => {
                self.rebaseline(seq);
                MetisSeqEvent::InOrder
            }
            Some(expected) => {
                let delta = seq.wrapping_sub(expected) as i32;
                if delta == 0 {
                    // Includes the 0xFFFF_FFFF -> 0 wrap.
                    self.rebaseline(seq);
                    MetisSeqEvent::InOrder
                } else if delta > 0 {
                    // A jump beyond the budget plus one full socket
                    // buffer (the allowance because the last valid packet
                    // may itself have waited in the buffer while its
                    // successors were dropped) is a restart, not a loss:
                    // a corrupt or spoofed counter must not move the spot
                    // clock by hours (the next real packet then resyncs).
                    if u64::from(delta as u32) > budget + BUFFERED_DATAGRAMS {
                        self.rebaseline(seq);
                        MetisSeqEvent::Restart
                    } else {
                        self.rebaseline(seq);
                        MetisSeqEvent::Gap(delta as u32)
                    }
                } else if delta < -MAX_STALE_BEHIND {
                    // A large backward jump: the counter restarted.
                    self.rebaseline(seq);
                    MetisSeqEvent::Restart
                } else {
                    // A reordered or repeated datagram (or an unnumbered
                    // radio's constant field): deliver it; `expected` does
                    // not move.
                    MetisSeqEvent::InOrder
                }
            }
        };
        // PR #700 review: this datagram, and any loss it proved, is radio
        // time now accounted. Consume it from the park budget, and end
        // the window once its buffer-plus-one datagrams are accepted: the
        // pause's hole sits inside that window, and past it the budget is
        // the per-packet wall clock again.
        if self.park_left > 0 {
            self.park_left -= 1;
            let consumed = match event {
                MetisSeqEvent::Gap(k) => 1 + u64::from(k),
                _ => 1,
            };
            self.park_budget = self.park_budget.saturating_sub(consumed);
            if self.park_left == 0 {
                self.park_budget = 0;
            }
        }
        event
    }

    fn rebaseline(&mut self, seq: u32) {
        self.expected = Some(seq.wrapping_add(1));
    }
}

/// Loss/reorder/malformed-packet counters for a device stream -- the
/// HPSDR-facing snapshot of the shared `InputHealthCounters` handle
/// (`HpsdrDevice::open`'s device-level one, MAN-634), which `manta-cli`
/// polls into `manta_server::metrics::Metrics::set_input_health` (MAN-56).
/// Audio capture-ring overruns are counted separately, through the same
/// shared handle's queue-dropped and gap counters (MAN-530).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GapStats {
    pub dropped_packets: u64,
    pub gaps_detected: u64,
    /// Datagrams discarded because they weren't a valid Metis/Hermes IQ
    /// packet: wrong length, or correct length but failed sync/framing
    /// validation (MAN-22).
    pub malformed_packets: u64,
}

/// Configuration for one HPSDR/Hermes device connection.
#[derive(Debug, Clone)]
pub struct HpsdrConfig {
    pub host: String,
    pub port: u16,
    /// Number of receiver channels (DDCs) to configure. Validated against
    /// [`LINK_BUDGET_MBPS`] by [`validate_ddc_config`].
    pub ddc_count: usize,
    pub sample_rate_hz: f64,
    /// Per-DDC center frequency, reported by the corresponding
    /// `HpsdrIqSource::center_freq_hz()` and sent in the receiver's tuning word.
    pub center_freq_hz: Vec<f64>,
    /// MAN-308: automatic step attenuation, shared across reopens; only a
    /// protocol-2 open uses it. `None` leaves the attenuator at 0 dB.
    pub auto_attenuation: Option<Arc<AutoAttenuation>>,
}

impl HpsdrConfig {
    pub fn validate(&self) -> Result<()> {
        validate_ddc_config(self.sample_rate_hz, self.ddc_count)?;
        if self.center_freq_hz.len() != self.ddc_count {
            bail!(
                "center_freq_hz has {} entries, need one per DDC ({})",
                self.center_freq_hz.len(),
                self.ddc_count
            );
        }
        // Capped at 8, not the C&C address space's full 12 RX-frequency
        // slots (0x02-0x08, 0x12-0x16 -- see cc_rx_freq_addr):
        // validate_ddc_config's bandwidth check alone permits more DDCs at
        // low sample rates (e.g. 32 @ 48 kHz), which the address space
        // could never fully cover regardless. More specifically (PR #79
        // review, round 2, P2): the ADDR=0x00 general packet's receiver-
        // count field is disputed between this driver's own prior research
        // (C4 bits[6:3], a 4-bit field supporting 1-12 -- cross-confirmed
        // by 3 independent sources, `docs/DECISIONS/2026-09-03-man55-
        // hpsdr-cc-tuning-protocol.md`) and PR #79's reviewer (C4
        // bits[5:3], a 3-bit field with bit 6 as a SEPARATE duplex flag,
        // supporting only 1-8) -- unresolved without real hardware. For
        // 1-8 receivers `(n-1)` fits in 3 bits either way, so bit 6 is 0
        // and the two models produce an IDENTICAL byte; only 9-12 is
        // genuinely at risk (silently enabling duplex under the
        // reviewer's model). Capping at 8 sidesteps the dispute entirely
        // rather than taking either unverified side, and stays generous
        // headroom over any hardware this driver currently targets (HL2
        // firmware tops out around 2 receivers per the decision doc).
        if self.ddc_count > 8 {
            bail!(
                "HPSDR general C&C receiver-count field is capped at 8 pending hardware \
                 confirmation of its exact bit width (see HpsdrConfig::validate doc comment), \
                 got {}",
                self.ddc_count
            );
        }
        // Fail fast at config-validate time rather than deep inside
        // HpsdrDevice::open's C&C-frame construction (MAN-55).
        cc_sample_rate_code(self.sample_rate_hz)?;
        // Every configured center frequency must be exactly representable
        // as the wire's unsigned 32-bit Hz value (PR #79 review, round 1
        // P2, tightened round 3 P2) -- manta-cli's `--hpsdr-freq` parser
        // only rejects non-finite/non-positive values, so an out-of-range
        // or fractional value would otherwise reach `build_rx_freq_cc`
        // deep inside `HpsdrDevice::open`, which used to silently clamp
        // (round 1) or round (round 3) it instead of erroring. A
        // fractional Hz value (e.g. 14025000.5) is caught here too, not
        // just an out-of-range one: `build_rx_freq_cc` rounds it to the
        // nearest whole Hz for the wire, but `HpsdrIqSource::
        // center_freq_hz()` reports the original unrounded value, so a
        // caller's frequency claim would silently disagree with the
        // actual tuning. Checked here for every caller, not just the CLI,
        // and before any device is opened.
        for (i, &freq_hz) in self.center_freq_hz.iter().enumerate() {
            if !freq_hz.is_finite()
                || !(0.0..=u32::MAX as f64).contains(&freq_hz)
                || freq_hz.fract() != 0.0
            {
                bail!(
                    "center_freq_hz[{i}] ({freq_hz}) must be a whole number of Hz in HPSDR \
                     Protocol 1's representable range (0..={} Hz)",
                    u32::MAX
                );
            }
        }
        Ok(())
    }
}

/// Sample-rate code for the ADDR=0x00 "General" C&C packet's `C1` bits
/// [1:0] (MAN-55, `docs/DECISIONS/2026-09-03-man55-hpsdr-cc-tuning-protocol.md`
/// — cross-confirmed against the Hermes-Lite2 protocol wiki and piHPSDR's
/// `old_protocol.c` `SPEED_*` macros). Requires an EXACT match against the
/// only four rates Protocol 1 can encode (PR #79 review, round 1, P2): a
/// tolerance-based near-match (e.g. 191999.75 Hz) used to silently
/// configure the device for 192 kHz while `HpsdrIqSource::sample_rate()`
/// kept reporting the original, subtly-wrong value -- `manta_engine`'s
/// `Channelizer::new` then rejects that value's `fs / 93.75` power-of-two
/// check only AFTER the device was already opened and calibration data
/// consumed. An unsupported or near-miss rate must fail loudly at
/// `HpsdrConfig::validate()` time instead.
fn cc_sample_rate_code(sample_rate_hz: f64) -> Result<u8> {
    if sample_rate_hz == 48_000.0 {
        Ok(0b00)
    } else if sample_rate_hz == 96_000.0 {
        Ok(0b01)
    } else if sample_rate_hz == 192_000.0 {
        Ok(0b10)
    } else if sample_rate_hz == 384_000.0 {
        Ok(0b11)
    } else {
        bail!(
            "HPSDR Protocol 1 only encodes exactly 48000/96000/192000/384000 Hz sample rates, \
             got {sample_rate_hz}"
        );
    }
}

/// C&C `ADDR` value for receiver `rx_index`'s (0-based) NCO frequency
/// field. Addresses 0x02-0x08 cover RX1-RX7; 0x09-0x11 is reserved for TX
/// drive/Alex/CW settings this RX-only driver never sends, so RX8-RX12
/// resume at 0x12-0x16, not 0x09 (MAN-55 decision doc, cross-confirmed
/// against the Hermes-Lite2 protocol wiki's address table).
fn cc_rx_freq_addr(rx_index: usize) -> Result<u8> {
    match rx_index {
        0..=6 => Ok(0x02 + rx_index as u8),
        7..=11 => Ok(0x12 + (rx_index - 7) as u8),
        _ => bail!("HPSDR Protocol 1 supports at most 12 receivers, got rx_index={rx_index}"),
    }
}

/// C0 byte: 6-bit `ADDR` in bits[6:1], `MOX` (transmit-active) in bit0
/// (MAN-55 decision doc -- cross-confirmed identically by the
/// Hermes-Lite2 protocol wiki, piHPSDR's sender `old_protocol.c`, and
/// piHPSDR's own protocol-simulator/decoder `hpsdrsim.c`: three
/// independent codebases agree bit-for-bit, the highest-confidence claim
/// in that research). This driver never transmits, so MOX is always 0.
fn cc_c0(addr: u8) -> u8 {
    (addr & 0x3F) << 1
}

/// Build the 5-byte C0-C4 "General" C&C header (`ADDR=0x00`) configuring
/// sample rate and receiver count -- the two device-side settings
/// `HpsdrConfig` needs actually applied rather than assumed (MAN-55
/// Finding 1). Other `ADDR=0x00` fields (antenna select, open-collector
/// outputs, duplex, ...) are left zero/default; this driver doesn't
/// expose them. Caller must have already validated `num_receivers` is in
/// 1..=8 and `sample_rate_hz` is encodable (`HpsdrConfig::validate`).
/// Capped at 8, not the protocol's full receiver-count field range,
/// because that field's exact bit width is disputed (PR #79 review,
/// round 2, P2 -- see `HpsdrConfig::validate`'s doc comment for the full
/// reasoning): at 1-8 receivers, `(n-1)` fits in 3 bits, so the encoded
/// byte is identical whether the field is 3 or 4 bits wide, sidestepping
/// the dispute rather than taking either unverified side.
fn build_general_cc(sample_rate_hz: f64, num_receivers: usize) -> Result<[u8; 5]> {
    let rate_code = cc_sample_rate_code(sample_rate_hz)?;
    if num_receivers == 0 || num_receivers > 8 {
        bail!(
            "HPSDR general C&C receiver-count field is capped at 1-8 pending hardware \
             confirmation of its exact bit width, got {num_receivers}"
        );
    }
    let mut cc = [0u8; 5];
    cc[0] = cc_c0(0x00);
    cc[1] = rate_code; // C1 bits[1:0]
    cc[4] = ((num_receivers as u8 - 1) & 0x07) << 3; // C4 bits[5:3] (bit 6 left 0 -- disputed duplex/count-extension bit, never set at n<=8)
    Ok(cc)
}

/// Build the 5-byte C0-C4 header tuning receiver `rx_index` (0-based) to
/// `freq_hz`: a big-endian 32-bit Hz value across C1-C4, no scaling
/// (MAN-55 decision doc -- cross-confirmed against the wiki's
/// `DATA[31:24]=C1..DATA[7:0]=C4` bit-range table and piHPSDR's literal
/// `output_buffer[C1]=freq>>24` shift chain). Rejects (rather than
/// silently clamping) a frequency outside the wire's representable range
/// (PR #79 review, round 1, P2): a caller passing e.g. `u32::MAX + 1` Hz
/// used to have the tuning word silently saturate to `u32::MAX` while
/// `HpsdrIqSource::center_freq_hz()` kept reporting the original,
/// unclamped value, so a published spot's frequency would disagree with
/// what the hardware was actually tuned to. Also rejects a fractional Hz
/// value (PR #79 review, round 3, P2): rounding it for the wire while
/// `HpsdrIqSource::center_freq_hz()` kept reporting the original,
/// unrounded value would create the same kind of silent disagreement.
fn build_rx_freq_cc(rx_index: usize, freq_hz: f64) -> Result<[u8; 5]> {
    let addr = cc_rx_freq_addr(rx_index)?;
    if !freq_hz.is_finite() || !(0.0..=u32::MAX as f64).contains(&freq_hz) || freq_hz.fract() != 0.0
    {
        bail!(
            "HPSDR Protocol 1 encodes RX frequency as a whole-Hz unsigned 32-bit value in \
             0..={}, got {freq_hz}",
            u32::MAX
        );
    }
    let freq = freq_hz.round() as u32;
    let mut cc = [0u8; 5];
    cc[0] = cc_c0(addr);
    cc[1..5].copy_from_slice(&freq.to_be_bytes());
    Ok(cc)
}

/// Embed one 5-byte C0-C4 C&C header into an otherwise-zeroed 512-byte USB
/// frame (sync + header; no mic/TX-audio payload since this driver is
/// RX-only).
fn build_cc_usb_frame(cc: [u8; 5]) -> [u8; USB_FRAME_LEN] {
    let mut frame = [0u8; USB_FRAME_LEN];
    frame[0..3].copy_from_slice(&USB_SYNC);
    frame[3..8].copy_from_slice(&cc);
    frame
}

/// Build one outbound (host -> device) Metis "C&C" packet carrying two
/// C&C USB frames: `0xEF 0xFE` sync, byte 2 = `0x01` (the USB-data-packet
/// type identifier), byte 3 = `0x02` (endpoint 2, host -> device), then
/// the 4-byte sequence number in bytes 4-7 (PR #79 review, round 1, P1 --
/// the original encoding put `0x02` directly in byte 2 and shifted the
/// sequence into bytes 3-6, leaving byte 7 always zero; every real
/// Protocol 1 EP2 write starts `EF FE 01 02` followed by the sequence, so
/// hardware would never have recognized the prior encoding as a valid
/// C&C packet at all). Reuses this file's already-pinned inbound Metis
/// packet framing (8-byte header + two 512-byte USB frames) for the send
/// direction, mirroring `build_start_command`'s use of `0x04` for the
/// distinct start/stop command. Still **not independently re-verified
/// against real hardware** (MAN-55 decision doc), same caveat as
/// `build_start_command`.
fn build_cc_packet(
    seq: u32,
    frame_a: [u8; USB_FRAME_LEN],
    frame_b: [u8; USB_FRAME_LEN],
) -> [u8; METIS_PACKET_LEN] {
    let mut pkt = [0u8; METIS_PACKET_LEN];
    pkt[0] = 0xEF;
    pkt[1] = 0xFE;
    pkt[2] = 0x01;
    pkt[3] = 0x02;
    pkt[4..8].copy_from_slice(&seq.to_be_bytes());
    pkt[METIS_HEADER_LEN..METIS_HEADER_LEN + USB_FRAME_LEN].copy_from_slice(&frame_a);
    pkt[METIS_HEADER_LEN + USB_FRAME_LEN..].copy_from_slice(&frame_b);
    pkt
}

/// Best-effort encoding of the publicly documented OpenHPSDR "General"
/// start/stop C&C packet: `0xEF 0xFE` sync, command byte `0x04`, then C0
/// with bit0 set to start streaming, remaining bytes zero-padded to the
/// conventional 60-byte "General" packet length. **Not independently
/// re-verified against real hardware in this session** — see module docs.
fn build_start_command() -> [u8; 60] {
    let mut pkt = [0u8; 60];
    pkt[0] = 0xEF;
    pkt[1] = 0xFE;
    pkt[2] = 0x04;
    pkt[3] = 0x01; // C0: run=1, IQ-only (bits 1-2 = 00)
    pkt
}

/// Query one configured radio without tuning or starting it. A recognized
/// Hermes-Lite 2 reply reports its positive gateware receiver capacity.
/// Unknown or silent hardware returns `None` after at most one second of
/// receiving. Address resolution and socket errors retain their causes.
pub fn probe_receiver_capacity(host: &str, port: u16) -> Result<Option<usize>> {
    use std::net::ToSocketAddrs;
    let peer = (host, port)
        .to_socket_addrs()
        .context("resolve HPSDR capacity endpoint")?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| anyhow::anyhow!("HPSDR needs an IPv4 endpoint"))?;
    let socket =
        crate::local_bind::bind_udp_for(peer.ip()).context("bind HPSDR capacity socket")?;
    let mut request = [0; 60];
    request[..3].copy_from_slice(&[0xef, 0xfe, 2]);
    socket
        .send_to(&request, peer)
        .context("send HPSDR capacity query")?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut buf = [0; RECV_BUF_LEN];
    // A zero read timeout is an error, so an exhausted deadline ends the loop.
    while let Some(left) = deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
    {
        socket.set_read_timeout(Some(left.min(Duration::from_millis(100))))?;
        match socket.recv_from(&mut buf) {
            Ok((n, from)) if from == peer => {
                if let Some(n) = parse_receiver_capacity(&buf[..n]) {
                    return Ok(Some(n));
                }
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e).context("receive HPSDR capacity reply"),
        }
    }
    Ok(None)
}

// HL2 Protocol discovery extension: radio ID 0x06, receiver count at 0x13.
// Generic Hermes padding is not evidence of receiver capacity.
fn parse_receiver_capacity(reply: &[u8]) -> Option<usize> {
    (reply.len() == 60
        && reply[..2] == [0xef, 0xfe]
        && matches!(reply[2], 2 | 3)
        && reply[10] == 6
        && reply[19] > 0)
        .then(|| usize::from(reply[19]))
}

/// Control authority for one generation. Retire it before starting a
/// replacement. Dropping a receiver never sends a stop to a newer session.
#[derive(Clone)]
pub struct HpsdrSession {
    inner: Arc<Mutex<Inner>>,
    retired: Arc<AtomicBool>,
    authority: Arc<Mutex<()>>,
    started_at: Instant,
    worker: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    wakes: Arc<[Condvar]>,
}

/// The retuned DDC discards this much incoming IQ before exposing its new centre.
const RETUNE_SETTLE: Duration = Duration::from_millis(100);

struct PendingRetune {
    center_hz: f64,
    skip: u64,
    discarded: u64,
    ready: bool,
}

impl HpsdrSession {
    /// Change one protocol-1 receiver's frequency without restarting the radio.
    pub fn retune(&self, ddc_index: usize, freq_hz: f64) -> Result<()> {
        let frame = build_rx_freq_cc(ddc_index, freq_hz)?;
        let _authority = self.authority.lock().expect("HPSDR authority poisoned");
        if self.retired.load(Ordering::SeqCst) {
            bail!("HPSDR session retired");
        }
        let mut inner = self.inner.lock().expect("HPSDR pump lock poisoned");
        if ddc_index >= inner.num_receivers {
            bail!("HPSDR receiver index {ddc_index} is out of range");
        }
        let general = inner.cc_frames[0];
        // The pump lock is held throughout, so no sample is read between the
        // send and the commit below. Nothing changes unless the radio may
        // have the new word: a failed first send leaves the old tuning, and
        // once one copy is out, a failed repeat still commits it (keepalive
        // carries the word from then on).
        for repeat in 0..INITIAL_BURST_REPEATS {
            let packet = build_cc_packet(
                inner.cc_seq,
                build_cc_usb_frame(general),
                build_cc_usb_frame(frame),
            );
            match inner.socket.send(&packet) {
                Ok(_) => inner.cc_seq = inner.cc_seq.wrapping_add(1),
                Err(e) if repeat == 0 => {
                    return Err(e).context("send HPSDR retune C&C packet");
                }
                Err(_) => break,
            }
        }
        let cleared = inner.queues[ddc_index].len() as u64;
        inner.queues[ddc_index].clear();
        inner.queued_since[ddc_index] = None;
        inner.marks[ddc_index].delivered(cleared as usize);
        let prior = inner.retune[ddc_index].take().map_or(0, |p| p.discarded);
        inner.retune[ddc_index] = Some(PendingRetune {
            center_hz: freq_hz,
            skip: (RETUNE_SETTLE.as_secs_f64() * inner.sample_rate_hz).round() as u64,
            discarded: prior.saturating_add(cleared),
            ready: false,
        });
        inner.cc_frames[ddc_index + 1] = frame;
        Ok(())
    }
    /// Actual acquisition trigger, captured immediately before the start send.
    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    /// Stop receiving, discard pending samples and repeat the best-effort stop.
    /// Keep the immediate pair (MAN-305 D8, MAN-497), then retry over a
    /// bounded window to tolerate a burst of lost stops (MAN-474).
    /// The worker observes retirement between bounded UDP reads.
    pub fn retire(&self) {
        let _authority = self.authority.lock().expect("HPSDR retirement poisoned");
        let guard = self.inner.lock().expect("HPSDR receive lock poisoned");
        if !self.retired.swap(true, Ordering::SeqCst) {
            for wake in self.wakes.iter() {
                wake.notify_all();
            }
            drop(guard);
            if let Some(worker) = self.worker.lock().unwrap().take() {
                let _ = worker.join();
            }
            let entered = Instant::now();
            let mut inner = self.inner.lock().expect("HPSDR pump lock poisoned");
            for queue in &mut inner.queues {
                queue.clear();
            }
            // MAN-634: a fresh generation starts a fresh counter, so the
            // tracker and the marks reset with the queues.
            inner.seq.reset();
            inner.marks = fresh_marks(inner.num_receivers, inner.sample_rate_hz);
            inner.enqueued = vec![0; inner.num_receivers];
            inner.retune.iter_mut().for_each(|pending| *pending = None);
            inner.waiting.iter_mut().for_each(|wait| *wait = None);
            inner
                .queued_since
                .iter_mut()
                .for_each(|since| *since = None);
            inner.confirmed_live.store(false, Ordering::Relaxed);
            let mut stop = build_start_command();
            stop[3] = 0;
            for _ in 0..proto2::STOP_REPEATS {
                let _ = inner.socket.send(&stop);
            }
            while let Some(remaining) = STOP_RESEND_WINDOW.checked_sub(entered.elapsed()) {
                std::thread::sleep(STOP_RESEND_INTERVAL.min(remaining));
                let _ = inner.socket.send(&stop);
            }
        } else {
            drop(guard);
        }
    }
}

struct Inner {
    socket: UdpSocket,
    queues: Vec<VecDeque<Complex32>>,
    waiting: Vec<Option<Wait>>,
    queued_since: Vec<Option<Instant>>,
    failure: Option<WorkerFailure>,
    retune: Vec<Option<PendingRetune>>,
    active: Vec<bool>,
    queue_limit: usize,
    queue_gaps: Vec<u64>,
    counters: Vec<Arc<InputHealthCounters>>,
    retired: Arc<AtomicBool>,
    /// MAN-634: the device-level health handle (GapDetector's counters
    /// role, retired with the cadence estimator). Malformed datagrams and
    /// sequence-proven packet loss are counted on it; every per-DDC handle
    /// in `counters` shares its transport atomics.
    health: Arc<InputHealthCounters>,
    /// MAN-634: protocol-1 loss tracker on the Metis header counter.
    seq: MetisSeqTracker,
    /// MAN-634: per-DDC position-carrying loss marks; a wire loss is
    /// marked at each active DDC's enqueue frontier and reported by the
    /// read that first returns post-loss samples.
    marks: Vec<crate::loss_marks::LossMarks>,
    /// MAN-634: total samples ever enqueued per DDC, the mark frontier.
    enqueued: Vec<u64>,
    /// Samples per Metis packet per DDC: one lost datagram costs this many
    /// samples in every DDC of the device.
    samples_per_packet: u64,
    num_receivers: usize,
    /// MAN-634: kept so `retire` and a member's `Drop` can rebuild that
    /// DDC's `LossMarks`.
    sample_rate_hz: f64,
    last_keepalive: Instant,
    /// C&C keepalive cadence (`KEEPALIVE_INTERVAL` in production; a test
    /// knob, like `hard_stall_after`).
    keepalive_interval: Duration,
    /// MAN-682: `START_RESEND_AFTER` in production (test knob).
    start_resend_after: Duration,
    /// MAN-682: the usable-sample budget's spent time at which the next
    /// recovery start goes out. `start_resend_after` after each valid
    /// packet; pushed forward by `start_resend_after` after each re-send.
    start_resend_due: Duration,
    /// MAN-682: start commands sent after the open, to recover a stopped
    /// stream (test observability).
    #[cfg_attr(not(test), allow(dead_code))]
    start_resends: u64,
    /// Shared with every `HpsdrIqSource` handle for this device (a clone
    /// of the same `Arc`, MAN-55) -- flipped `true` the first time a
    /// datagram actually demuxes as valid IQ. A caller checking this
    /// *outside* this mutex-guarded struct (via `HpsdrIqSource`'s own
    /// copy) never needs to lock `Inner` just to poll liveness.
    confirmed_live: Arc<AtomicBool>,
    /// Every C&C setting (ADDR=0x00 general + one per configured
    /// receiver's frequency) this device needs configured, built once at
    /// `open()` time from `HpsdrConfig` (MAN-55 Finding 1). Always has
    /// `1 + ddc_count >= 2` entries (`HpsdrConfig::validate` requires
    /// `ddc_count >= 1`), so the modulo indexing in
    /// `send_next_cc_frames` never divides by a length < 2.
    cc_frames: Vec<[u8; 5]>,
    /// Round-robin position into `cc_frames` for the next keepalive tick's
    /// C&C packet (module docs: real clients cycle settings continuously
    /// rather than sending once).
    cc_cursor: usize,
    /// Outbound C&C packet sequence number (MAN-55) -- incremented on
    /// every C&C send, mirroring piHPSDR's own per-frame sequence counter.
    cc_seq: u32,
    /// MAN-489: time of the last valid Metis packet (or of the open). The
    /// shared outage evidence every DDC's soft report measures from; one
    /// member taking its one-shot report never clears it, so siblings
    /// measure the same outage. Malformed datagrams do not move it: they
    /// carry no samples, so they must not hide an IQ outage from the soft
    /// report.
    last_valid_packet: Instant,
    /// MAN-489: time of the last received datagram of any kind, malformed
    /// included (or of the open). The hard stall failure below measures
    /// from this, not from `last_valid_packet`: the timeout count it
    /// replaced only advanced while the socket stayed silent, so a
    /// garbage-only stream a caller still wants (the acceptance fake's
    /// start-up mode) must not hard-fail each bound and reconnect-loop.
    last_datagram: Instant,
    /// MAN-489 review: receive time spent waiting with no datagram since
    /// `last_datagram`. Only active waits count -- a consumer parked
    /// while other inputs open is not radio silence -- and it lives on
    /// `Inner`, so neither bounded pump windows nor the soft report reset
    /// it. The hard stall bound is judged on this.
    silent_waited: Duration,
    /// MAN-489: consecutive malformed datagrams with no valid packet
    /// between, kept on `Inner` (not per pump call) so bounded receive
    /// windows cannot reset the bound `MAX_CONSECUTIVE_MALFORMED` pins.
    consecutive_malformed: u32,
    /// MAN-489: hard stall bound (test knob; `HARD_STALL_AFTER` in
    /// production) of actively waited silence (`silent_waited`).
    hard_stall_after: Duration,
    /// MAN-533: active pump time spent since the last valid Metis packet,
    /// timeouts and malformed datagrams alike; a valid packet refills it.
    /// Lives on `Inner`, as `silent_waited` does, so sibling DDCs and
    /// bounded pump windows share one budget and a parked consumer spends
    /// none of it. Spent at `NO_USABLE_SAMPLES_AFTER` in production (a
    /// test knob here): the bound that ends a malformed-only stream the
    /// silence bound above deliberately tolerates.
    usable: UsableSampleBudget,
}

#[derive(Clone, Copy)]
struct Wait {
    target: usize,
    since: Instant,
}

struct WorkerFailure {
    message: String,
    no_usable_samples: bool,
}

/// MAN-634: one fresh `LossMarks` per DDC, at `sample_rate_hz`.
fn fresh_marks(num_receivers: usize, sample_rate_hz: f64) -> Vec<crate::loss_marks::LossMarks> {
    (0..num_receivers)
        .map(|_| crate::loss_marks::LossMarks::new(sample_rate_hz))
        .collect()
}

fn receive_worker(
    inner: Weak<Mutex<Inner>>,
    retired: Arc<AtomicBool>,
    socket: UdpSocket,
    wakes: Arc<[Condvar]>,
) {
    let mut packet = [0u8; RECV_BUF_LEN];
    let mut demuxed: Vec<Vec<Complex32>> = wakes.iter().map(|_| Vec::new()).collect();
    let mut ready = Vec::with_capacity(wakes.len());
    loop {
        if retired.load(Ordering::SeqCst) {
            break;
        }
        let started = Instant::now();
        let received = socket.recv(&mut packet);
        let elapsed = started.elapsed();
        let Some(shared) = inner.upgrade() else { break };
        let mut guard = shared.lock().unwrap();
        if guard.retired.load(Ordering::SeqCst) {
            break;
        }
        let starved_since = guard
            .waiting
            .iter()
            .enumerate()
            .filter_map(|(i, wait)| (guard.queues[i].is_empty()).then_some(wait.as_ref()?.since))
            .min();
        let waited = starved_since.map_or(Duration::ZERO, |since| elapsed.min(since.elapsed()));
        let result = guard.accept_then_send_control(received, &packet, waited, &mut demuxed);
        if let Err(error) = result {
            guard.failure = Some(WorkerFailure {
                message: format!("{error:#}"),
                no_usable_samples: error.is::<NoUsableSamples>(),
            });
            drop(guard);
            for wake in wakes.iter() {
                wake.notify_all();
            }
            break;
        }
        ready.clear();
        for i in 0..wakes.len() {
            if let Some(wait) = guard.waiting[i] {
                let available = guard.queues[i].len();
                if available >= guard.marks[i].read_limit(wait.target).max(1) {
                    guard.waiting[i] = None;
                    ready.push(i);
                }
            }
        }
        drop(guard);
        for &index in &ready {
            wakes[index].notify_one();
        }
    }
}

impl Inner {
    fn enqueue(&mut self, index: usize, samples: impl IntoIterator<Item = Complex32>) {
        if !self.active[index] {
            return;
        }
        let was_empty = self.queues[index].is_empty();
        let queue = &mut self.queues[index];
        // Insert without ever growing past the bound, even for a large batch.
        let mut dropped = 0;
        let mut pushed = 0u64;
        for sample in samples {
            if let Some(pending) = self.retune[index].as_mut() {
                if pending.skip > 0 {
                    pending.skip -= 1;
                    pending.discarded = pending.discarded.saturating_add(1);
                    self.marks[index].delivered(1);
                    self.enqueued[index] = self.enqueued[index].saturating_add(1);
                    if pending.skip == 0 {
                        pending.ready = true;
                    }
                    continue;
                }
            }
            if queue.len() == self.queue_limit {
                queue.pop_front();
                dropped += 1;
            }
            queue.push_back(sample);
            pushed += 1;
        }
        self.enqueued[index] = self.enqueued[index].saturating_add(pushed);
        if was_empty && !self.queues[index].is_empty() {
            self.queued_since[index] = Some(Instant::now());
        }
        if dropped > 0 {
            self.queue_gaps[index] += dropped;
            self.counters[index].record_queue_dropped(dropped);
            // MAN-634: the evicted samples will never be delivered, so a
            // wire-loss mark beyond them would never fire. Advancing the
            // mark frontier by the evicted count keeps the next mark
            // reachable, and the eviction's own queue-gap report lands on
            // the same read, so both counts survive without overlap.
            // `delivered` folds the marks an eviction passes into one (PR
            // #700 review), so a DDC nobody reads holds that one folded
            // mark plus at most one per packet its queue holds, however
            // long a sibling pumps.
            self.marks[index].delivered(usize::try_from(dropped).unwrap_or(usize::MAX));
            self.counters[index].record_lost(dropped);
        }
    }

    /// Accept one receive result, then send the control traffic that is due.
    /// A valid packet is queued and clears the start re-send budget first, so
    /// a failing control send cannot drop samples the reader has not seen,
    /// and a running stream does not get a start re-send.
    fn accept_then_send_control(
        &mut self,
        received: std::io::Result<usize>,
        packet: &[u8],
        waited: Duration,
        demuxed: &mut [Vec<Complex32>],
    ) -> Result<bool> {
        let accepted = self.accept_receive(received, packet, waited, demuxed)?;
        self.send_keepalive_if_due()?;
        self.resend_start_if_stopped()?;
        Ok(accepted)
    }

    /// Accept one receive result from the dedicated worker. The socket read
    /// has already completed outside the shared state lock. A valid packet
    /// fills every DDC queue; timeout and malformed traffic update the
    /// active starvation budgets.
    ///
    /// MAN-22: a malformed, truncated, or adversarially-crafted UDP
    /// datagram must not take the input pipeline down. Before this fix, a
    /// length-correct-but-bad-sync-bytes datagram propagated a `bail!` out
    /// of `demux_metis_packet` through this function's `?`, which unwound
    /// all the way out of `manta-engine::listen`'s read loop and killed
    /// the whole process — a single crafted 1032-byte packet was a full DoS.
    /// Both malformed-length and malformed-content packets are now counted
    /// and discarded, and the worker keeps receiving.
    fn accept_receive(
        &mut self,
        received: std::io::Result<usize>,
        packet: &[u8],
        waited: Duration,
        demuxed: &mut [Vec<Complex32>],
    ) -> Result<bool> {
        if self.retired.load(Ordering::SeqCst) {
            bail!("HPSDR session retired");
        }
        if self.silent_waited >= self.hard_stall_after {
            return Err(NoUsableSamples::new(format!(
                "HPSDR device stalled: no data for {} s",
                self.hard_stall_after.as_secs_f64()
            ))
            .into());
        }
        match received {
            Ok(n) if n == METIS_PACKET_LEN => {
                // MAN-489: any datagram is "data" for the hard stall
                // bound above, valid or malformed -- the timeout count
                // it replaced never advanced while packets arrived.
                self.last_datagram = Instant::now();
                self.silent_waited = Duration::ZERO;
                for samples in demuxed.iter_mut() {
                    samples.clear();
                }
                match demux_metis_packet(&packet[..n], self.num_receivers, demuxed) {
                    Ok(()) => {
                        // MAN-634: the sequence tracker runs only on
                        // packets that pass framing validation (PR #75
                        // review, round 3): the counter describes valid
                        // Metis packets specifically, and malformed
                        // traffic during a real device gap must not
                        // mask that gap once valid IQ resumes.
                        let seq = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
                        let since_last = self.last_valid_packet.elapsed();
                        match self.seq.observe(seq, since_last) {
                            MetisSeqEvent::InOrder => {}
                            // A restart resyncs with no attributable
                            // count: one gap event and nothing else.
                            MetisSeqEvent::Restart => self.health.record_gap(),
                            MetisSeqEvent::Gap(k) => {
                                self.health.record_dropped(u64::from(k));
                                self.health.record_gap();
                                let lost = u64::from(k) * self.samples_per_packet;
                                for index in 0..self.num_receivers {
                                    if self.active[index] {
                                        self.marks[index].mark(self.enqueued[index], lost);
                                        self.counters[index].record_lost(lost);
                                    }
                                }
                            }
                        }
                        // MAN-55: the first VALID Metis packet is the
                        // only real evidence a live device is on the
                        // other end -- UdpSocket::connect()/the
                        // initial start-command send() both succeed
                        // with no peer response required at all, so
                        // "HpsdrDevice::open didn't error" proves
                        // nothing about actual liveness. store()'d
                        // unconditionally on every success rather than
                        // only the first (Relaxed, no ordering
                        // requirement with anything else -- a plain
                        // liveness flag) -- redundant after the first
                        // time, cheap enough not to bother special-
                        // casing.
                        self.confirmed_live.store(true, Ordering::Relaxed);
                        if self.retired.load(Ordering::SeqCst) {
                            bail!("HPSDR session retired");
                        }
                        for (index, samples) in demuxed.iter_mut().enumerate() {
                            self.enqueue(index, samples.drain(..));
                        }
                        // MAN-489: shared outage evidence for every
                        // member's soft report, and the anchor the
                        // malformed bound resets on.
                        self.last_valid_packet = Instant::now();
                        self.consecutive_malformed = 0;
                        // MAN-533: a valid packet always carries IQ.
                        self.usable.note_delivery();
                        self.start_resend_due = self.start_resend_after;
                        return Ok(true);
                    }
                    Err(_) => {
                        // Right length, but failed sync/framing
                        // validation (e.g. adversarial or corrupt
                        // payload). Discard and keep pumping rather
                        // than propagating a fatal error for one bad
                        // packet.
                        self.health.record_malformed();
                        self.consecutive_malformed += 1;
                        if self.usable.spend(waited) {
                            return Err(self.no_usable_samples());
                        }
                    }
                }
            }
            Ok(_) => {
                // Length mismatch -- too short, or too long (now always
                // reported as a length mismatch rather than truncated
                // or WSAEMSGSIZE'd, per RECV_BUF_LEN's doc comment).
                self.last_datagram = Instant::now();
                self.silent_waited = Duration::ZERO;
                self.health.record_malformed();
                self.consecutive_malformed += 1;
                if self.usable.spend(waited) {
                    return Err(self.no_usable_samples());
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                self.silent_waited += waited;
                if self.usable.spend(waited) {
                    return Err(self.no_usable_samples());
                }
                return Ok(false);
            }
            Err(e) => return Err(e).context("HPSDR UDP read"),
        }

        if self.consecutive_malformed >= MAX_CONSECUTIVE_MALFORMED {
            // MAN-533 D4: typed, text unchanged.
            return Err(NoUsableSamples::new(format!(
                "HPSDR device stalled: {} consecutive malformed datagrams with no valid \
                     Metis packet -- corrupt hardware or a spoofed/non-Metis stream",
                MAX_CONSECUTIVE_MALFORMED
            ))
            .into());
        }
        Ok(false)
    }

    /// MAN-533: the error that ends a pump which kept receiving -- timeouts
    /// and malformed datagrams -- for the whole usable-sample budget
    /// without one valid Metis packet.
    fn no_usable_samples(&self) -> anyhow::Error {
        NoUsableSamples::new(format!(
            "HPSDR device delivered no usable samples for {} s: no valid Metis packet arrived",
            self.usable.limit().as_secs()
        ))
        .into()
    }

    /// Feed the radio's watchdog: the next pair of C&C frames once per
    /// `keepalive_interval`. Never the start command (MAN-682): on the Red
    /// Pitaya HPSDR server every start restarts the stream and drops
    /// samples, so a healthy stream must never see a second one.
    fn send_keepalive_if_due(&mut self) -> Result<()> {
        if self.last_keepalive.elapsed() >= self.keepalive_interval {
            self.send_next_cc_frames()?;
            self.last_keepalive = Instant::now();
        }
        Ok(())
    }

    /// MAN-682: re-send the start command only when the stream has
    /// actually stopped -- `start_resend_after` of actively waited pump
    /// time with no valid Metis packet -- and then again every further
    /// `start_resend_after` while the outage lasts.
    fn resend_start_if_stopped(&mut self) -> Result<()> {
        let spent = self.usable.spent();
        if spent >= self.start_resend_due {
            self.socket
                .send(&build_start_command())
                .context("re-send HPSDR start command to recover a stopped stream")?;
            self.start_resends += 1;
            self.start_resend_due = spent + self.start_resend_after;
        }
        Ok(())
    }

    /// Send the next pair of C&C settings frames in `cc_frames`' rotation
    /// (MAN-55 Finding 1): general settings (sample rate, receiver count)
    /// and each configured receiver's tuned frequency, cycled continuously
    /// on the keepalive cadence so the device's actual configuration
    /// converges even across UDP loss, rather than relying on a single
    /// fire-and-forget packet at connect time (module docs, "Sending
    /// cadence" section of the MAN-55 decision doc).
    fn send_next_cc_frames(&mut self) -> Result<()> {
        let n = self.cc_frames.len();
        let a = self.cc_frames[self.cc_cursor % n];
        let b = self.cc_frames[(self.cc_cursor + 1) % n];
        let pkt = build_cc_packet(self.cc_seq, build_cc_usb_frame(a), build_cc_usb_frame(b));
        self.socket
            .send(&pkt)
            .context("send HPSDR C&C tuning packet")?;
        self.cc_seq = self.cc_seq.wrapping_add(1);
        self.cc_cursor = (self.cc_cursor + 2) % n;
        Ok(())
    }
}

/// A live HPSDR/Hermes device connection, demultiplexing one shared UDP
/// stream into independent per-DDC [`IqSource`] handles.
pub struct HpsdrDevice;

impl HpsdrDevice {
    /// Connect to `cfg.host:cfg.port`, send the start command, and return
    /// one [`HpsdrIqSource`] per configured DDC. All returned sources share
    /// the same underlying socket and demux state (`Arc<Mutex<..>>`) so
    /// they may be moved to independent threads, matching how
    /// `manta-engine` runs each source. ARCHITECTURE §3.
    pub fn open(cfg: HpsdrConfig) -> Result<Vec<HpsdrIqSource>> {
        let entered = Instant::now();
        cfg.validate()?;

        use std::net::ToSocketAddrs;
        let peer = (cfg.host.as_str(), cfg.port)
            .to_socket_addrs()
            .with_context(|| format!("resolve HPSDR endpoint {}:{}", cfg.host, cfg.port))?
            .find(|a| a.is_ipv4())
            .ok_or_else(|| anyhow::anyhow!("HPSDR needs an IPv4 endpoint"))?;
        let socket = crate::local_bind::bind_udp_for(peer.ip()).context("bind HPSDR UDP socket")?;
        // MAN-572: request receive-buffer headroom on the IQ socket the way
        // protocol 2 (D5) and ka9q already do. A loaded runner deschedules
        // the reader, the kernel receive buffer overflows, and the samples
        // never reach the in-process queue, so the queue-drop counter stays
        // at zero while the input vanishes. A smaller grant is not an error
        // (MAN-558 finding 4).
        let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(RCVBUF_BYTES);
        // MAN-736: state the grant, so a loss under load can be read against
        // the slack it bought (macOS caps it at `kern.ipc.maxsockbuf`; Linux
        // reports twice its `rmem_max` cap).
        match socket2::SockRef::from(&socket).recv_buffer_size() {
            Ok(granted) => tracing::info!(
                endpoint = %format!("{}:{}", cfg.host, cfg.port),
                "HPSDR socket receive buffer {granted} bytes (requested {RCVBUF_BYTES})"
            ),
            Err(e) => tracing::info!(
                endpoint = %format!("{}:{}", cfg.host, cfg.port),
                "HPSDR socket receive buffer unknown ({e})"
            ),
        }
        socket
            .set_read_timeout(Some(READ_TIMEOUT))
            .context("set HPSDR UDP read timeout")?;
        socket
            .connect(peer)
            .with_context(|| format!("connect HPSDR UDP socket to {}:{}", cfg.host, cfg.port))?;
        let receive_socket = socket.try_clone().context("clone HPSDR receive socket")?;

        // MAN-55 Finding 1: build every C&C setting this device needs
        // configured once, up front -- general settings plus one
        // frequency entry per DDC. `cfg.validate()` above already
        // guarantees these can't fail (encodable sample rate, ddc_count
        // in 1..=8), so a failure here would be a real bug, not a
        // reachable runtime condition.
        let mut cc_frames = Vec::with_capacity(1 + cfg.ddc_count);
        cc_frames.push(
            build_general_cc(cfg.sample_rate_hz, cfg.ddc_count)
                .context("build HPSDR general C&C frame")?,
        );
        for (rx_index, &freq_hz) in cfg.center_freq_hz.iter().enumerate() {
            cc_frames.push(
                build_rx_freq_cc(rx_index, freq_hz)
                    .with_context(|| format!("build HPSDR RX{} C&C frame", rx_index + 1))?,
            );
        }

        let confirmed_live = Arc::new(AtomicBool::new(false));
        let cc_frame_count = cc_frames.len();

        // MAN-634: one device-level health handle; every per-DDC handle
        // shares its transport atomics but keeps its own queue-loss and
        // lost-sample counts.
        let health = Arc::new(InputHealthCounters::new());
        let health_counters: Vec<_> = (0..cfg.ddc_count)
            .map(|_| Arc::new(health.with_shared_transport()))
            .collect();
        let retired = Arc::new(AtomicBool::new(false));
        let authority = Arc::new(Mutex::new(()));

        let inner = Arc::new(Mutex::new(Inner {
            socket,
            queues: (0..cfg.ddc_count)
                .map(|_| VecDeque::with_capacity(2 * cfg.sample_rate_hz as usize))
                .collect(),
            waiting: vec![None; cfg.ddc_count],
            queued_since: vec![None; cfg.ddc_count],
            failure: None,
            retune: (0..cfg.ddc_count).map(|_| None).collect(),
            active: vec![true; cfg.ddc_count],
            queue_limit: 2 * cfg.sample_rate_hz as usize,
            queue_gaps: vec![0; cfg.ddc_count],
            counters: health_counters.clone(),
            retired: retired.clone(),
            health,
            seq: MetisSeqTracker::new(cfg.sample_rate_hz, cfg.ddc_count),
            marks: fresh_marks(cfg.ddc_count, cfg.sample_rate_hz),
            enqueued: vec![0; cfg.ddc_count],
            samples_per_packet: (USB_FRAMES_PER_PACKET * samples_per_usb_frame(cfg.ddc_count))
                as u64,
            num_receivers: cfg.ddc_count,
            sample_rate_hz: cfg.sample_rate_hz,
            last_keepalive: Instant::now(),
            keepalive_interval: KEEPALIVE_INTERVAL,
            start_resend_after: START_RESEND_AFTER,
            start_resend_due: START_RESEND_AFTER,
            start_resends: 0,
            confirmed_live: confirmed_live.clone(),
            cc_frames,
            cc_cursor: 0,
            cc_seq: 0,
            last_valid_packet: Instant::now(),
            last_datagram: Instant::now(),
            silent_waited: Duration::ZERO,
            consecutive_malformed: 0,
            hard_stall_after: HARD_STALL_AFTER,
            usable: UsableSampleBudget::new(NO_USABLE_SAMPLES_AFTER),
        }));

        // PR #79 review, round 2 P1 + round 3 P1 + round 4 P2: send every
        // C&C setting BEFORE the start command (not just before returning
        // any HpsdrIqSource, and not deferred to the first keepalive
        // tick), repeated `INITIAL_BURST_REPEATS` times for UDP-loss
        // tolerance. Round 2's fix alone still sent the start command
        // FIRST -- since that's what tells the device to begin
        // queuing/streaming IQ, a device retaining stale settings from a
        // prior session could start producing data under those stale
        // settings the instant it processes the start command, before
        // it's processed the subsequent C&C packets. Sending C&C first
        // (round 3) means the device is already configured by the time
        // it's told to start -- but UDP is lossy, and a SINGLE dropped
        // datagram among a one-shot burst would leave that one setting
        // never reaching the device before the start command, with the
        // ongoing keepalive rotation only catching up several seconds
        // later (round 4). Repeating the full rotation
        // `INITIAL_BURST_REPEATS` times means a single lost packet for
        // any one setting still leaves it configured via its other
        // transmission(s) -- redundant resends of an already-applied
        // setting are harmless and idempotent. Without any of this,
        // `manta_engine::listen`'s startup calibration buffer would
        // consume and interpret pre-configuration data using the NEWLY
        // requested (wrong-for-that-data) demux parameters -- corrupting
        // multi-DDC demux, frequency interpretation, and any spots
        // emitted from that startup data, and letting `confirmed_live`
        // flip true on pre-configuration data. `send_next_cc_frames`
        // advances by 2 frames per call, so `div_ceil(cc_frame_count, 2)`
        // calls cover every entry at least once per repeat.
        // MAN-259: the device streams from the start command on; the
        // C&C burst before it is still outage. `started_at` (MAN-307's
        // group recovery boundary) and `acquisition_start_offset` mark
        // the same instant: immediately before the start send.
        let (acquisition_start_offset, started_at) = {
            let mut guard = inner.lock().unwrap();
            for _ in 0..INITIAL_BURST_REPEATS * cc_frame_count.div_ceil(2) {
                guard
                    .send_next_cc_frames()
                    .context("send initial HPSDR C&C tuning frames")?;
            }
            let started_at = Instant::now();
            let acquisition_start_offset = entered.elapsed();
            guard
                .socket
                .send(&build_start_command())
                .context("send HPSDR start command")?;
            (acquisition_start_offset, started_at)
        };

        let wakes: Arc<[Condvar]> = (0..cfg.ddc_count).map(|_| Condvar::new()).collect();
        let task = std::thread::Builder::new()
            .name("manta-hpsdr-rx".into())
            .spawn({
                let weak = Arc::downgrade(&inner);
                let retired = retired.clone();
                let wakes = wakes.clone();
                move || receive_worker(weak, retired, receive_socket, wakes)
            });
        let task = match task {
            Ok(task) => task,
            Err(error) => {
                let guard = inner.lock().unwrap();
                let mut stop = build_start_command();
                stop[3] = 0;
                for _ in 0..proto2::STOP_REPEATS {
                    let _ = guard.socket.send(&stop);
                }
                return Err(error).context("start HPSDR receive worker");
            }
        };
        let worker = Arc::new(Mutex::new(Some(task)));
        Ok((0..cfg.ddc_count)
            .map(|ddc_index| HpsdrIqSource {
                inner: inner.clone(),
                ddc_index,
                sample_rate_hz: cfg.sample_rate_hz,
                center_freq_hz: cfg.center_freq_hz[ddc_index],
                confirmed_live: confirmed_live.clone(),
                health_counters: health_counters[ddc_index].clone(),
                discontinuity: None,
                session: HpsdrSession {
                    inner: inner.clone(),
                    retired: retired.clone(),
                    authority: authority.clone(),
                    started_at,
                    worker: worker.clone(),
                    wakes: wakes.clone(),
                },
                acquisition_start_offset,
                retire_on_drop: false,
                stall: StallEpisode::new(SOFT_STALL_AFTER),
            })
            .collect())
    }
}

pub mod proto2;

pub use discovery::{Discovery, DiscoveryReply};
pub use proto2::attenuator::{
    AttenuationCause, AttenuationChange, AttenuationNotice, AttenuationSnapshot, AutoAttenuation,
};
pub use proto2::Protocol2IqSource;

/// Which openHPSDR protocol to speak (MAN-305 D2). `Auto` asks the radio
/// with a directed discovery probe and uses protocol 2 when it answers as
/// protocol 2, protocol 1 otherwise; `One` and `Two` skip the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HpsdrProtocol {
    #[default]
    Auto,
    One,
    Two,
}

/// A receiver opened by [`open_receiver`]: the source, the protocol it
/// speaks (`One` or `Two`, never `Auto`) and what discovery found, so the
/// caller can say how the protocol was chosen.
pub struct OpenedHpsdr {
    pub source: Box<dyn IqSource + Send>,
    pub protocol: HpsdrProtocol,
    pub discovery: Discovery,
}

/// Open DDC 0 of the radio at `cfg.host:cfg.port` in `protocol` (MAN-305
/// D2/D3). Under `Auto` this runs [`discovery::probe`] first; a
/// protocol-2 radio that reports itself busy is refused, since taking it
/// over needs an explicit `Two`.
pub fn open_receiver(cfg: &HpsdrConfig, protocol: HpsdrProtocol) -> Result<OpenedHpsdr> {
    open_receiver_since(cfg, protocol, Instant::now())
}

/// [`open_receiver`], with the source's `acquisition_start_offset` measured
/// from `entered` rather than from this call (MAN-306): a caller that
/// discovers a hostless radio first passes the instant its open began, so
/// discovery counts as outage too.
pub fn open_receiver_since(
    cfg: &HpsdrConfig,
    protocol: HpsdrProtocol,
    entered: Instant,
) -> Result<OpenedHpsdr> {
    open_receiver_with(cfg, protocol, &discovery::ProbeTiming::default(), entered)
}

/// The I/O-free check `protocol`'s own open makes first, without opening
/// anything (MAN-334): [`Protocol2IqSource::open`]'s (D14) for `Two`,
/// [`HpsdrDevice::open`]'s [`HpsdrConfig::validate`] for `One`. Under
/// `Auto` [`open_receiver`] picks the protocol by discovery, which is I/O,
/// so this applies protocol 1's; a protocol-2 radio found by discovery can
/// still refuse what it accepts.
pub fn validate_before_open(cfg: &HpsdrConfig, protocol: HpsdrProtocol) -> Result<()> {
    match protocol {
        HpsdrProtocol::Two => proto2::validate_protocol2(cfg).map(|_| ()),
        HpsdrProtocol::Auto | HpsdrProtocol::One => cfg.validate(),
    }
}

pub(crate) fn open_receiver_with(
    cfg: &HpsdrConfig,
    protocol: HpsdrProtocol,
    timing: &discovery::ProbeTiming,
    entered: Instant,
) -> Result<OpenedHpsdr> {
    // MAN-259: the discovery probe runs inside the reconnect's open call
    // and streams nothing, so it is outage too, as is anything the caller
    // did since `entered` (MAN-306's discovery of a hostless radio).
    let discovery = match protocol {
        HpsdrProtocol::Auto => discovery::probe(&cfg.host, cfg.port, timing)?,
        HpsdrProtocol::One | HpsdrProtocol::Two => Discovery::Skipped,
    };
    let (protocol, board) = match (protocol, discovery) {
        (HpsdrProtocol::One, _) => (HpsdrProtocol::One, None),
        (HpsdrProtocol::Two, _) => (HpsdrProtocol::Two, None),
        (_, Discovery::Answered(DiscoveryReply::Protocol2 { status, board, .. })) => {
            if status == discovery::STATUS_BUSY {
                bail!(
                    "HPSDR radio {}:{} answered discovery as openHPSDR protocol 2 but is already \
                     streaming to another program; stop that program, or pass --hpsdr-protocol 2 \
                     to take the radio over",
                    cfg.host,
                    cfg.port
                );
            }
            (HpsdrProtocol::Two, Some(board))
        }
        _ => (HpsdrProtocol::One, None),
    };
    let before_open = entered.elapsed();
    let source: Box<dyn IqSource + Send> = match protocol {
        HpsdrProtocol::Two => {
            let mut src = Protocol2IqSource::open(cfg, proto2::wire::board_info(board))?;
            src.acquisition_start_offset += before_open;
            Box::new(src)
        }
        _ => {
            let mut src = open_protocol_1(cfg)?;
            src.acquisition_start_offset += before_open;
            Box::new(src)
        }
    };
    Ok(OpenedHpsdr {
        source,
        protocol,
        discovery,
    })
}

/// Protocol 1's DDC 0, exactly as [`HpsdrDevice::open`] has always opened it.
///
/// The lone receiver owns its session, so dropping it retires the session
/// and stops the radio (as a protocol-2 source's drop does). Otherwise a
/// reconnect's rediscovery would find the radio still streaming to the
/// dropped socket and refuse it as in use (MAN-306, PR #359 review).
fn open_protocol_1(cfg: &HpsdrConfig) -> Result<HpsdrIqSource> {
    let mut sources = HpsdrDevice::open(cfg.clone())?;
    let mut source = sources.remove(0);
    source.retire_on_drop = true;
    Ok(source)
}

/// One receiver channel (DDC) of an [`HpsdrDevice`] connection, as an
/// independent `IqSource`. ARCHITECTURE §3.
pub struct HpsdrIqSource {
    discontinuity: Option<u64>,
    session: HpsdrSession,
    inner: Arc<Mutex<Inner>>,
    ddc_index: usize,
    sample_rate_hz: f64,
    center_freq_hz: f64,
    /// Same underlying flag as `Inner::confirmed_live` (a clone of the
    /// same `Arc`, MAN-55) -- kept here too so `confirmed_live_handle()`
    /// can hand it out without locking `inner`'s mutex just to read a
    /// liveness bit.
    confirmed_live: Arc<AtomicBool>,
    /// Shared transport atomics plus this DDC's own queue-loss counter.
    /// Metrics readers never need to lock the packet pump.
    health_counters: Arc<InputHealthCounters>,
    /// MAN-259: `HpsdrDevice::open`'s runtime up to the start command,
    /// shared by every DDC of the connection.
    acquisition_start_offset: Duration,
    /// Set only for [`open_receiver`]'s lone protocol-1 receiver, which
    /// owns its session. A grouped receiver's session is retired by its
    /// group (MAN-307), never by one member's drop.
    retire_on_drop: bool,
    /// MAN-489: this DDC's one-shot soft-stall episode. The outage clock
    /// itself (`Inner::last_valid_packet`) is shared with every sibling on
    /// the same socket; the latch is per-member, so each reports the same
    /// outage exactly once.
    stall: StallEpisode,
}

impl HpsdrIqSource {
    /// Authority for retiring this receiver's entire radio generation.
    pub fn session(&self) -> HpsdrSession {
        self.session.clone()
    }

    /// Loss/reorder counters observed on this device's shared stream so
    /// far (module docs: a gap applies to every DDC demuxed from the
    /// affected packet, so these counters are shared across all of a
    /// device's `HpsdrIqSource` handles).
    pub fn gap_stats(&self) -> GapStats {
        GapStats {
            dropped_packets: self.health_counters.dropped_packets(),
            gaps_detected: self.health_counters.gaps_detected(),
            malformed_packets: self.health_counters.malformed_packets(),
        }
    }
}

impl IqSource for HpsdrIqSource {
    fn sample_rate(&self) -> f64 {
        self.sample_rate_hz
    }

    fn center_freq_hz(&self) -> f64 {
        self.center_freq_hz
    }

    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let target = buf.len().min(LIVE_READ_FILL_SAMPLES);
        let fill = (Duration::from_secs_f64(2.0 * target as f64 / self.sample_rate_hz)
            + FILL_SLACK)
            .min(READ_TIMEOUT);
        let started = Instant::now();
        loop {
            let mut inner = self.inner.lock().expect("HPSDR receive lock poisoned");
            if inner.retired.load(Ordering::SeqCst) {
                bail!("HPSDR session retired");
            }
            let index = self.ddc_index;
            let available = inner.queues[index].len();
            let limit = inner.marks[index].read_limit(target).max(1);
            let since = inner.queued_since[index].unwrap_or(started).max(started);
            let due = since + fill;
            if available > 0
                && (available >= limit || Instant::now() >= due || inner.failure.is_some())
            {
                if inner.retune[index].as_ref().is_some_and(|p| p.ready) {
                    let pending = inner.retune[index].take().expect("checked ready");
                    self.center_freq_hz = pending.center_hz;
                    self.discontinuity = Some(
                        self.discontinuity
                            .unwrap_or(0)
                            .saturating_add(pending.discarded.max(1)),
                    );
                }
                let missed = std::mem::take(&mut inner.queue_gaps[index]);
                if missed > 0 {
                    self.discontinuity = Some(self.discontinuity.unwrap_or(0) + missed);
                }
                let n = inner.marks[index].begin_read(target.min(available));
                let queue = &mut inner.queues[index];
                let (first, second) = queue.as_slices();
                let first_len = n.min(first.len());
                buf[..first_len].copy_from_slice(&first[..first_len]);
                buf[first_len..n].copy_from_slice(&second[..n - first_len]);
                queue.drain(..n);
                if queue.is_empty() {
                    inner.queued_since[index] = None;
                }
                inner.marks[index].delivered(n);
                inner.waiting[index] = None;
                self.stall.note_delivery();
                return Ok(n);
            }
            if available == 0 {
                if let Some(failure) = &inner.failure {
                    if failure.no_usable_samples {
                        return Err(NoUsableSamples::new(failure.message.clone()).into());
                    }
                    bail!("{}", failure.message);
                }
                if self.stall.due(
                    inner.last_valid_packet,
                    Instant::now(),
                    inner.hard_stall_after,
                ) {
                    inner.waiting[index] = None;
                    self.stall.report();
                    return Ok(0);
                }
            }
            inner.waiting[index] = Some(Wait {
                target,
                since: started,
            });
            let timeout = if available > 0 {
                due.saturating_duration_since(Instant::now())
            } else {
                fill
            };
            let (_guard, _) = self.session.wakes[index]
                .wait_timeout(inner, timeout.max(Duration::from_millis(1)))
                .expect("HPSDR receive lock poisoned");
        }
    }

    /// MAN-489: consumed once per sample outage; see the private
    /// `StallEpisode` episode state.
    fn take_stalled(&mut self) -> bool {
        self.stall.take()
    }

    fn take_discontinuity(&mut self) -> Option<u64> {
        // MAN-634: the queue-eviction gap (latched on the read) plus the
        // marks' pending break, each taken once and summed: the two count
        // disjoint samples (never-enqueued versus enqueued-then-evicted),
        // so a hole reported by both carries both counts.
        let marks_break = {
            let mut inner = self.inner.lock().expect("HPSDR receive lock poisoned");
            inner.marks[self.ddc_index]
                .take_discontinuity()
                .unwrap_or(0)
        };
        let queue_gap = self.discontinuity.take().unwrap_or(0);
        match queue_gap.checked_add(marks_break) {
            Some(0) => None,
            total => total,
        }
    }

    /// MAN-634: a wire loss under 0.5 s, spliced over, reported at the
    /// hole's position by the marks (see `MetisSeqTracker`).
    fn take_missing_samples(&mut self) -> Option<u64> {
        let mut inner = self.inner.lock().expect("HPSDR receive lock poisoned");
        inner.marks[self.ddc_index].take_missing()
    }

    fn confirmed_live_handle(&self) -> Option<Arc<AtomicBool>> {
        Some(self.confirmed_live.clone())
    }

    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        Some(self.health_counters.clone())
    }

    fn acquisition_start_offset(&self) -> Duration {
        self.acquisition_start_offset
    }
}

impl Drop for HpsdrIqSource {
    fn drop(&mut self) {
        {
            let mut inner = self.inner.lock().expect("HPSDR pump lock poisoned");
            inner.active[self.ddc_index] = false;
            inner.queues[self.ddc_index].clear();
            inner.waiting[self.ddc_index] = None;
            inner.queued_since[self.ddc_index] = None;
            inner.retune[self.ddc_index] = None;
            inner.queue_gaps[self.ddc_index] = 0;
            // MAN-634: this DDC's mark state goes with its queue: an
            // inactive DDC gets no further marks.
            inner.marks[self.ddc_index] = crate::loss_marks::LossMarks::new(self.sample_rate_hz);
            inner.enqueued[self.ddc_index] = 0;
        }
        // After releasing `inner`: `retire` takes the authority lock first.
        if self.retire_on_drop {
            self.session.retire();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn retune_sends_the_new_word_for_one_receiver_and_no_start() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: socket.local_addr().unwrap().port(),
            ddc_count: 8,
            sample_rate_hz: 48_000.0,
            center_freq_hz: vec![14_025_000.0; 8],
            auto_attenuation: None,
        };
        let sources = HpsdrDevice::open(cfg).unwrap();
        drain_initial_open_packets(&socket, 8);
        sources[0].session().retune(2, 7_040_000.0).unwrap();
        for _ in 0..INITIAL_BURST_REPEATS {
            let mut packet = [0; METIS_PACKET_LEN];
            let (n, _) = socket.recv_from(&mut packet).unwrap();
            assert_eq!(n, METIS_PACKET_LEN);
            let frames = decode_cc_packet(&packet);
            assert_eq!(frames[0].addr, 0);
            assert_eq!(frames[1].addr, 4);
            assert_eq!(frames[1].data, 7_040_000u32.to_be_bytes());
        }
    }

    #[test]
    fn retune_rejects_bad_requests_without_sending() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: socket.local_addr().unwrap().port(),
            ddc_count: 1,
            sample_rate_hz: 48_000.0,
            center_freq_hz: vec![7_000_000.0],
            auto_attenuation: None,
        };
        let sources = HpsdrDevice::open(cfg).unwrap();
        drain_initial_open_packets(&socket, 1);
        let session = sources[0].session();
        for (index, hz) in [
            (1, 7_040_000.0),
            (0, 7_040_000.5),
            (0, -1.0),
            (0, u32::MAX as f64 + 1.0),
        ] {
            assert!(session.retune(index, hz).is_err());
        }
        assert_eq!(
            session.inner.lock().unwrap().cc_frames[1],
            build_rx_freq_cc(0, 7_000_000.0).unwrap()
        );
        let mut packet = [0; METIS_PACKET_LEN];
        assert!(socket.recv_from(&mut packet).is_err());
    }

    #[test]
    fn a_failed_retune_send_leaves_the_driver_tuning_consistent() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: socket.local_addr().unwrap().port(),
            ddc_count: 1,
            sample_rate_hz: 48_000.0,
            center_freq_hz: vec![7_000_000.0],
            auto_attenuation: None,
        };
        let sources = HpsdrDevice::open(cfg).unwrap();
        drain_initial_open_packets(&socket, 1);
        let session = sources[0].session();
        // UDP send requires a connected socket. Use an unconnected one to
        // force the first send to fail without depending on ICMP timing.
        let connected = std::mem::replace(
            &mut session.inner.lock().unwrap().socket,
            StdUdpSocket::bind("127.0.0.1:0").unwrap(),
        );
        let result = session.retune(0, 7_010_000.0);
        let mut inner = session.inner.lock().unwrap();
        inner.socket = connected;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("send HPSDR retune C&C packet"));
        assert_eq!(
            inner.cc_frames[1],
            build_rx_freq_cc(0, 7_000_000.0).unwrap()
        );
        assert!(inner.retune[0].is_none());
    }

    #[test]
    fn keepalive_rotation_carries_a_retuned_word() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: socket.local_addr().unwrap().port(),
            ddc_count: 8,
            sample_rate_hz: 48_000.0,
            center_freq_hz: vec![14_025_000.0; 8],
            auto_attenuation: None,
        };
        let sources = HpsdrDevice::open(cfg).unwrap();
        drain_initial_open_packets(&socket, 8);
        let session = sources[0].session();
        session.retune(7, 7_040_000.0).unwrap();
        let mut packet = [0; METIS_PACKET_LEN];
        for _ in 0..INITIAL_BURST_REPEATS {
            socket.recv_from(&mut packet).unwrap();
        }
        let mut seen = Vec::new();
        {
            let mut inner = session.inner.lock().unwrap();
            for _ in 0..inner.cc_frames.len().div_ceil(2) {
                inner.send_next_cc_frames().unwrap();
            }
        }
        for _ in 0..session.inner.lock().unwrap().cc_frames.len().div_ceil(2) {
            socket.recv_from(&mut packet).unwrap();
            seen.extend(decode_cc_packet(&packet));
        }
        for (index, addr) in [2, 3, 4, 5, 6, 7, 8, 0x12].into_iter().enumerate() {
            let frame = seen.iter().find(|f| f.addr == addr).expect("receiver word");
            let expected = if index == 7 { 7_040_000 } else { 14_025_000 };
            assert_eq!(frame.data, (expected as u32).to_be_bytes());
        }
    }

    #[test]
    fn retune_keeps_the_other_seven_receivers_contiguous() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: socket.local_addr().unwrap().port(),
            ddc_count: 8,
            sample_rate_hz: 48_000.0,
            center_freq_hz: vec![14_025_000.0; 8],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        drain_initial_open_packets(&socket, 8);
        let session = sources[0].session();
        {
            let mut inner = session.inner.lock().unwrap();
            for index in 0..8 {
                inner.enqueue(index, (0..100).map(|n| Complex32::new(n as f32, 0.0)));
            }
        }
        for source in &mut sources {
            let mut buf = [Complex32::new(0.0, 0.0); 100];
            assert_eq!(source.read(&mut buf).unwrap(), 100);
            assert!(source.take_discontinuity().is_none());
        }
        session.retune(2, 7_040_000.0).unwrap();
        assert_eq!(sources[2].center_freq_hz(), 14_025_000.0);
        for n in 0..4800 {
            let mut inner = session.inner.lock().unwrap();
            for index in 0..8 {
                inner.enqueue(index, [Complex32::new((n + 100) as f32, 0.0)]);
            }
        }
        {
            let mut inner = session.inner.lock().unwrap();
            for index in 0..8 {
                inner.enqueue(index, [Complex32::new(4900.0, 0.0)]);
            }
        }
        for (index, source) in sources.iter_mut().enumerate() {
            let mut buf = [Complex32::new(0.0, 0.0); 5000];
            let n = source.read(&mut buf).unwrap();
            if index == 2 {
                assert_eq!(n, 1);
                assert_eq!(buf[0].re, 4900.0);
                assert_eq!(source.center_freq_hz(), 7_040_000.0);
                assert_eq!(source.take_discontinuity(), Some(4800));
            } else {
                let mut consumed = 0;
                let mut count = n;
                while consumed < 4801 {
                    for (offset, sample) in buf[..count].iter().enumerate() {
                        assert_eq!(
                            sample.re,
                            (consumed + offset + 100) as f32,
                            "receiver {index}, sample {}",
                            consumed + offset
                        );
                    }
                    consumed += count;
                    if consumed < 4801 {
                        count = source.read(&mut buf[..(4801 - consumed)]).unwrap();
                    }
                }
                assert_eq!(source.center_freq_hz(), 14_025_000.0);
                assert!(source.take_discontinuity().is_none());
                assert!(source.take_missing_samples().is_none());
            }
        }
    }

    #[test]
    fn retired_session_and_stale_handle_drops_cannot_control_a_replacement() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: socket.local_addr().unwrap().port(),
            ddc_count: 1,
            sample_rate_hz: 48000.0,
            center_freq_hz: vec![7e6],
            auto_attenuation: None,
        };
        let mut old = HpsdrDevice::open(cfg.clone()).unwrap();
        drain_initial_open_packets(&socket, 1);
        let session = old[0].session();
        let a = session.clone();
        let b = session.clone();
        let first = std::thread::spawn(move || a.retire());
        let second = std::thread::spawn(move || b.retire());
        first.join().unwrap();
        second.join().unwrap();
        let mut datagram = [0; 65536];
        for _ in 0..proto2::STOP_REPEATS {
            let (n, _) = socket.recv_from(&mut datagram).unwrap();
            assert_eq!(n, 60);
            assert_eq!(&datagram[..4], &[0xef, 0xfe, 4, 0]);
        }
        // Drain the timed retries before opening a replacement. Every packet
        // must still be a stop, and 300 ms of silence bounds the old generation.
        socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        loop {
            match socket.recv_from(&mut datagram) {
                Ok((n, _)) => {
                    assert_eq!(n, 60);
                    assert_eq!(&datagram[..4], &[0xef, 0xfe, 4, 0]);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => panic!("draining retirement stops: {e}"),
            }
        }
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut replacement = HpsdrDevice::open(cfg).unwrap();
        let peer = drain_initial_open_packets(&socket, 1);
        assert!(old[0].read(&mut [Complex32::default(); 1]).is_err());
        session.retire();
        drop(old);
        socket.set_nonblocking(true).unwrap();
        assert!(
            socket.recv_from(&mut datagram).is_err(),
            "no stale stop or keepalive"
        );
        socket
            .send_to(
                &synth_metis_packet(0, 1, |_| Complex32::new(0.5, 0.0)),
                peer,
            )
            .unwrap();
        let mut sample = [Complex32::default(); 1];
        assert_eq!(replacement[0].read(&mut sample).unwrap(), 1);
        assert!((sample[0].re - 0.5).abs() <= 1.0 / IQ_FULL_SCALE);
    }

    fn capacity_reply(status: u8, board: u8, count: u8) -> [u8; 60] {
        let mut reply = [0; 60];
        reply[..3].copy_from_slice(&[0xef, 0xfe, status]);
        reply[10] = board;
        reply[19] = count;
        reply
    }

    #[test]
    fn capacity_parser_accepts_only_recognized_positive_exact_replies() {
        for status in [2, 3] {
            for count in [4, 10] {
                assert_eq!(
                    parse_receiver_capacity(&capacity_reply(status, 6, count)),
                    Some(count as usize)
                );
            }
        }
        for reply in [
            capacity_reply(1, 6, 4),
            capacity_reply(2, 1, 4),
            capacity_reply(2, 6, 0),
        ] {
            assert_eq!(parse_receiver_capacity(&reply), None);
        }
        let good = capacity_reply(2, 6, 4);
        assert_eq!(parse_receiver_capacity(&good[..59]), None);
        let mut oversized = good.to_vec();
        oversized.push(0);
        assert_eq!(parse_receiver_capacity(&oversized), None);
    }

    #[test]
    fn capacity_query_is_directed_and_never_starts_the_radio() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let addr = socket.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let mut buf = [0; 100];
            let (n, peer) = socket.recv_from(&mut buf).unwrap();
            assert_eq!(n, 60);
            assert_eq!(&buf[..3], &[0xef, 0xfe, 2]);
            assert!(buf[3..n].iter().all(|&v| v == 0));
            let wrong_peer = StdUdpSocket::bind("127.0.0.1:0").unwrap();
            wrong_peer.send_to(&capacity_reply(2, 6, 1), peer).unwrap();
            socket.send_to(&capacity_reply(3, 6, 10), peer).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            assert!(socket.recv_from(&mut buf).is_err());
        });
        assert_eq!(
            probe_receiver_capacity("127.0.0.1", addr.port()).unwrap(),
            Some(10)
        );
        worker.join().unwrap();
    }

    #[test]
    fn capacity_timeout_and_malformed_flood_have_a_total_deadline() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let addr = socket.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (_, peer) = socket.recv_from(&mut [0; 100]).unwrap();
            let until = Instant::now() + Duration::from_millis(1300);
            while Instant::now() < until {
                socket.send_to(&[0; 61], peer).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let start = Instant::now();
        assert_eq!(
            probe_receiver_capacity("127.0.0.1", addr.port()).unwrap(),
            None
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        worker.join().unwrap();
        let silent = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        assert_eq!(
            probe_receiver_capacity("127.0.0.1", silent.local_addr().unwrap().port()).unwrap(),
            None
        );
    }

    #[test]
    fn bounded_queues_keep_newest_and_latch_gaps_to_the_read() {
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let mut sources = HpsdrDevice::open(HpsdrConfig {
            host: "127.0.0.1".into(),
            port: socket.local_addr().unwrap().port(),
            ddc_count: 2,
            sample_rate_hz: 48000.0,
            center_freq_hz: vec![7e6, 14e6],
            auto_attenuation: None,
        })
        .unwrap();
        let shared = sources[0].inner.clone();
        {
            let mut inner = shared.lock().unwrap();
            inner.queue_limit = 4;
            inner.queues = (0..2).map(|_| VecDeque::with_capacity(4)).collect();
            inner.enqueue(0, (0..7).map(|i| Complex32::new(i as f32, 0.0)));
            inner.enqueue(1, [Complex32::new(9.0, 0.0)]);
            assert_eq!(inner.queues[0].len(), 4);
            assert_eq!(inner.queues[0].capacity(), 4);
        }
        assert_eq!(sources[0].read(&mut []).unwrap(), 0);
        assert_eq!(sources[0].take_discontinuity(), None);
        let mut buf = [Complex32::default(); 2];
        assert_eq!(sources[0].read(&mut buf).unwrap(), 2);
        assert_eq!(buf.map(|s| s.re), [3.0, 4.0]);
        shared
            .lock()
            .unwrap()
            .enqueue(0, (7..12).map(|i| Complex32::new(i as f32, 0.0)));
        assert_eq!(sources[0].take_discontinuity(), Some(3));
        assert_eq!(sources[0].take_discontinuity(), None);
        assert_eq!(sources[0].read(&mut buf).unwrap(), 2);
        assert_eq!(buf.map(|s| s.re), [8.0, 9.0]);
        assert_eq!(sources[0].take_discontinuity(), Some(3));
        assert_eq!(
            sources[0]
                .health_counters()
                .unwrap()
                .queue_dropped_samples(),
            6
        );
        assert_eq!(sources[1].read(&mut buf).unwrap(), 1);
        assert_eq!(sources[1].take_discontinuity(), None);
        assert_eq!(
            sources[1]
                .health_counters()
                .unwrap()
                .queue_dropped_samples(),
            0
        );
        drop(sources.remove(0));
        let mut inner = shared.lock().unwrap();
        inner.enqueue(0, [Complex32::default(); 20]);
        assert!(inner.queues[0].is_empty());
        assert!(!inner.active[0]);
        drop(inner);
        drop(sources);
        assert!(shared.lock().unwrap().active.iter().all(|v| !v));
    }

    #[test]
    fn packet_errors_use_deliberate_hex_byte_lists() {
        let mut pkt = synth_metis_packet(0, 1, |_| Complex32::new(0.0, 0.0));
        let mut out = vec![Vec::new(); 1];
        pkt[0] = 0;
        assert_eq!(
            demux_metis_packet(&pkt, 1, &mut out)
                .unwrap_err()
                .to_string(),
            "Metis packet header 00 fe 01 06 does not match the IQ endpoint 6 header ef fe 01 06"
        );
        pkt[0] = 0xef;
        pkt[METIS_HEADER_LEN] = 0;
        assert_eq!(
            demux_metis_packet(&pkt, 1, &mut out)
                .unwrap_err()
                .to_string(),
            "USB frame 0 has bad sync bytes 00 7f 7f, expected 7f 7f 7f"
        );
    }

    use super::*;
    use std::net::UdpSocket as StdUdpSocket;

    fn encode_i24_be(sample: f32) -> [u8; 3] {
        let raw = (sample * IQ_FULL_SCALE).round() as i32;
        let raw = raw & 0x00FF_FFFF;
        [(raw >> 16) as u8, (raw >> 8) as u8, raw as u8]
    }

    /// Number of datagrams `HpsdrDevice::open` sends before returning, for
    /// a device configured with `ddc_count` receivers (PR #79 review,
    /// round 2 P1, round 4 P2): one start command, plus enough C&C
    /// packets to cover every general+per-RX setting `INITIAL_BURST_REPEATS`
    /// times over.
    fn initial_open_packet_count(ddc_count: usize) -> usize {
        1 + INITIAL_BURST_REPEATS * (1 + ddc_count).div_ceil(2)
    }

    /// Drains exactly `initial_open_packet_count(ddc_count)` datagrams
    /// from `device_socket` -- everything `HpsdrDevice::open` sends before
    /// returning -- so none of them are later mistaken for an IQ packet
    /// (or counted as a malformed one) by a test's own logic. Returns the
    /// client's address as observed on the last datagram.
    fn drain_initial_open_packets(
        device_socket: &StdUdpSocket,
        ddc_count: usize,
    ) -> std::net::SocketAddr {
        let mut discard = [0u8; METIS_PACKET_LEN];
        let mut addr = None;
        for _ in 0..initial_open_packet_count(ddc_count) {
            let (_, a) = device_socket.recv_from(&mut discard).unwrap();
            addr = Some(a);
        }
        addr.expect("initial_open_packet_count is always >= 1")
    }

    /// Build one synthetic Metis packet with `num_receivers` receivers,
    /// sequence counter `seq` in the Metis header's bytes 4-7, and each USB
    /// frame filled with a distinct, easily-checked IQ value per receiver
    /// so demux correctness (and per-receiver attribution) can be verified
    /// byte-for-byte, mirroring `kiwi.rs`'s synthetic-frame tests.
    fn synth_metis_packet(
        seq: u32,
        num_receivers: usize,
        value_for: impl Fn(usize) -> Complex32,
    ) -> Vec<u8> {
        let mut pkt = vec![0u8; METIS_PACKET_LEN];
        pkt[0..4].copy_from_slice(&METIS_IQ_ENDPOINT_HEADER);
        pkt[4..8].copy_from_slice(&seq.to_be_bytes());
        let stride = num_receivers * IQ_BYTES_PER_SAMPLE + MIC_AUX_BYTES;
        let n_frames = samples_per_usb_frame(num_receivers);
        for frame in 0..USB_FRAMES_PER_PACKET {
            let frame_start = METIS_HEADER_LEN + frame * USB_FRAME_LEN;
            pkt[frame_start..frame_start + 3].copy_from_slice(&USB_SYNC);
            let payload_start = frame_start + USB_SUBHEADER_LEN;
            for f in 0..n_frames {
                let base = payload_start + f * stride;
                for rx in 0..num_receivers {
                    let off = base + rx * IQ_BYTES_PER_SAMPLE;
                    let s = value_for(rx);
                    pkt[off..off + 3].copy_from_slice(&encode_i24_be(s.re));
                    pkt[off + 3..off + 6].copy_from_slice(&encode_i24_be(s.im));
                }
            }
        }
        pkt
    }

    #[test]
    fn samples_per_usb_frame_matches_spike_stride_math() {
        // 504 / (1*6+2) = 63
        assert_eq!(samples_per_usb_frame(1), 63);
        // 504 / (2*6+2) = 36
        assert_eq!(samples_per_usb_frame(2), 36);
        // 504 / (8*6+2) = 10
        assert_eq!(samples_per_usb_frame(8), 10);
        assert_eq!(samples_per_usb_frame(0), 0);
    }

    #[test]
    fn decodes_i24_be_positive_and_negative() {
        assert!((decode_i24_be(&[0x00, 0x00, 0x01]) - 1.0 / IQ_FULL_SCALE).abs() < 1e-9);
        assert!((decode_i24_be(&[0x7F, 0xFF, 0xFF]) - 1.0).abs() < 1e-6);
        assert!((decode_i24_be(&[0xFF, 0xFF, 0xFF]) - (-1.0 / IQ_FULL_SCALE)).abs() < 1e-9);
        assert!((decode_i24_be(&[0x80, 0x00, 0x00]) - (-1.0)).abs() < 1e-6);
    }

    #[test]
    fn demux_attributes_samples_to_the_right_ddc() {
        let num_receivers = 3;
        let values = [
            Complex32::new(0.25, -0.25),
            Complex32::new(0.5, 0.1),
            Complex32::new(-0.75, 0.9),
        ];
        let pkt = synth_metis_packet(0, num_receivers, |rx| values[rx]);
        let mut out = vec![Vec::new(); num_receivers];
        demux_metis_packet(&pkt, num_receivers, &mut out).unwrap();

        let expected_per_frame = USB_FRAMES_PER_PACKET * samples_per_usb_frame(num_receivers);
        for (rx, samples) in out.iter().enumerate() {
            assert_eq!(samples.len(), expected_per_frame);
            for s in samples {
                assert!((s.re - values[rx].re).abs() < 1e-4, "rx={rx} re={}", s.re);
                assert!((s.im - values[rx].im).abs() < 1e-4, "rx={rx} im={}", s.im);
            }
        }
    }

    #[test]
    fn wrong_packet_length_is_a_clean_error() {
        let mut out = vec![Vec::new(); 1];
        assert!(demux_metis_packet(&[0u8; 100], 1, &mut out).is_err());
    }

    // ---- MAN-634: the Metis sequence tracker, unit level ----

    fn tracker() -> MetisSeqTracker {
        MetisSeqTracker::new(96_000.0, 1)
    }

    #[test]
    fn a_tracker_counts_in_order_packets_without_loss() {
        let mut t = tracker();
        assert_eq!(t.observe(5, Duration::ZERO), MetisSeqEvent::InOrder);
        for seq in 6..20 {
            assert_eq!(t.observe(seq, Duration::ZERO), MetisSeqEvent::InOrder);
        }
    }

    #[test]
    fn a_jump_of_k_counts_exactly_k_lost_datagrams() {
        let mut t = tracker();
        t.observe(5, Duration::ZERO);
        // expected is 6; 10 arrives: 4 (6, 7, 8, 9) were lost.
        assert_eq!(t.observe(10, Duration::ZERO), MetisSeqEvent::Gap(4));
        assert_eq!(t.observe(11, Duration::ZERO), MetisSeqEvent::InOrder);
    }

    #[test]
    fn a_counter_wrap_counts_as_in_order() {
        let mut t = tracker();
        t.observe(0xFFFF_FFFD, Duration::ZERO);
        t.observe(0xFFFF_FFFE, Duration::ZERO);
        t.observe(0xFFFF_FFFF, Duration::ZERO);
        assert_eq!(t.observe(0, Duration::ZERO), MetisSeqEvent::InOrder);
    }

    #[test]
    fn a_small_backward_jump_is_inert_and_keeps_expected() {
        let mut t = tracker();
        t.observe(10, Duration::ZERO);
        // A reordered datagram: delivered, and `expected` must not move.
        assert_eq!(t.observe(9, Duration::ZERO), MetisSeqEvent::InOrder);
        // 11 is still the next in-order value, so this is NOT a Gap(1).
        assert_eq!(t.observe(11, Duration::ZERO), MetisSeqEvent::InOrder);
    }

    #[test]
    fn a_large_backward_jump_resyncs_as_a_restart() {
        let mut t = tracker();
        t.observe(2000, Duration::ZERO);
        assert_eq!(t.observe(3, Duration::ZERO), MetisSeqEvent::Restart);
        // The new baseline: delivery continues in order.
        assert_eq!(t.observe(4, Duration::ZERO), MetisSeqEvent::InOrder);
        assert_eq!(t.observe(5, Duration::ZERO), MetisSeqEvent::InOrder);
    }

    #[test]
    fn a_jump_beyond_the_plausibility_bound_resyncs() {
        let mut t = tracker();
        t.observe(0, Duration::ZERO);
        // One full socket buffer (BUFFERED_DATAGRAMS) is the floor of the
        // bound even with no elapsed time; jump far past it.
        let jump = BUFFERED_DATAGRAMS * 3;
        assert_eq!(
            t.observe(jump as u32, Duration::ZERO),
            MetisSeqEvent::Restart
        );
        // A jump well inside the bound is a gap, not a restart.
        let mut t = tracker();
        t.observe(0, Duration::ZERO);
        assert_eq!(
            t.observe((BUFFERED_DATAGRAMS / 2) as u32, Duration::ZERO),
            MetisSeqEvent::Gap((BUFFERED_DATAGRAMS / 2 - 1) as u32)
        );
    }

    /// MAN-634 review (PR #700): a hole met while draining the backlog a
    /// reader pause left is judged against the pause's elapsed budget, not
    /// the latest drain interval, so a loss larger than one socket buffer
    /// keeps its exact count instead of silently resyncing.
    #[test]
    fn a_parked_drain_judges_its_hole_by_the_pause_not_the_drain_interval() {
        let mut t = tracker();
        t.observe(0, Duration::ZERO);
        // The reader pauses 300 ms (the load MAN-634 describes), so the
        // radio streams on and the kernel drops past what its buffer
        // holds. Draining the backlog then returns packets
        // back-to-back: the per-packet interval collapses to zero.
        t.observe(1, Duration::from_millis(300));
        assert_eq!(t.observe(2, Duration::ZERO), MetisSeqEvent::InOrder);
        assert_eq!(t.observe(3, Duration::ZERO), MetisSeqEvent::InOrder);
        assert_eq!(t.observe(4, Duration::ZERO), MetisSeqEvent::InOrder);
        // A hole past the no-pause bound (one socket buffer) but inside
        // the pause's budget (ceil(0.3 s x 762/s x 1.01) = 231 datagrams,
        // three drained) is a gap with its exact count.
        let hole = BUFFERED_DATAGRAMS + 134;
        assert_eq!(
            t.observe(5 + hole as u32, Duration::ZERO),
            MetisSeqEvent::Gap(hole as u32)
        );
    }

    /// MAN-634 review (PR #700): a park window ends once its
    /// buffer-plus-one datagrams are accepted, so the residual budget of a
    /// long pause cannot keep vouching for jumps past it (protocol 2's
    /// `a_park_window_ends_after_its_datagrams`).
    #[test]
    fn a_park_window_ends_after_its_datagrams() {
        let mut t = tracker();
        t.observe(0, Duration::ZERO);
        // A 79 s pause (the ticket's own outage): ~60,793 datagrams of
        // budget, far more than the window's 8,133 accepted datagrams.
        t.observe(1, Duration::from_secs(79));
        for seq in 2..=(1 + PARK_WINDOW as u32) {
            assert_eq!(t.observe(seq, Duration::ZERO), MetisSeqEvent::InOrder);
        }
        // Past the window only the per-packet wall clock is plausible, so
        // a jump the residual budget would still have allowed is a
        // restart again.
        let jump = 30_000;
        let seq = 2 + PARK_WINDOW as u32 + jump;
        assert_eq!(t.observe(seq, Duration::ZERO), MetisSeqEvent::Restart);
    }

    /// MAN-634 review (PR #700): a second pause while a window is still
    /// open extends it: both pauses' radio time is unaccounted, exactly as
    /// protocol 2 keeps one park anchor across re-pauses.
    #[test]
    fn a_second_pause_extends_the_open_window() {
        let mut t = tracker();
        t.observe(0, Duration::ZERO);
        t.observe(1, Duration::from_millis(300));
        t.observe(2, Duration::ZERO);
        // A second 300 ms pause mid-drain: 231 + 231 datagrams of budget,
        // two accepted.
        t.observe(3, Duration::from_millis(300));
        let hole = BUFFERED_DATAGRAMS + 300;
        assert_eq!(
            t.observe(4 + hole as u32, Duration::ZERO),
            MetisSeqEvent::Gap(hole as u32)
        );
    }

    // ---- MAN-634: the loopback fake radio, device level ----

    /// One fake-radio protocol-1 IQ packet: `seq` in the Metis counter
    /// bytes 4-7, every receiver's samples carrying their absolute sample
    /// index as the I value (encoded exactly within 24-bit full scale), so
    /// index jumps in the delivered stream are exact ground truth. Returns
    /// the packet and the index of the next packet's first sample.
    fn fake_iq_packet(num_receivers: usize, seq: u32, first: u64) -> (Vec<u8>, u64) {
        let per_packet = USB_FRAMES_PER_PACKET * samples_per_usb_frame(num_receivers);
        let mut pkt = vec![0u8; METIS_PACKET_LEN];
        pkt[0..4].copy_from_slice(&METIS_IQ_ENDPOINT_HEADER);
        pkt[4..8].copy_from_slice(&seq.to_be_bytes());
        let stride = num_receivers * IQ_BYTES_PER_SAMPLE + MIC_AUX_BYTES;
        for frame in 0..USB_FRAMES_PER_PACKET {
            let frame_start = METIS_HEADER_LEN + frame * USB_FRAME_LEN;
            pkt[frame_start..frame_start + 3].copy_from_slice(&USB_SYNC);
            let payload_start = frame_start + USB_SUBHEADER_LEN;
            for f in 0..samples_per_usb_frame(num_receivers) {
                let base = payload_start + f * stride;
                let k = first + (frame * samples_per_usb_frame(num_receivers) + f) as u64;
                for rx in 0..num_receivers {
                    let off = base + rx * IQ_BYTES_PER_SAMPLE;
                    pkt[off..off + 3].copy_from_slice(&encode_i24_be(k as f32 / IQ_FULL_SCALE));
                }
            }
        }
        (pkt, first + per_packet as u64)
    }

    /// Decodes a sample's ground-truth index back out of its I value.
    fn sample_index(s: &Complex32) -> u64 {
        (s.re * IQ_FULL_SCALE).round() as u64
    }

    /// Open one DDC at 96 kS/s against a loopback device socket, drain the
    /// open burst, and return the source, the device socket and the
    /// client's address.
    fn open_seq_test_ddc() -> (HpsdrIqSource, StdUdpSocket, std::net::SocketAddr) {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 96_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        let src = sources.remove(0);
        let client_addr = drain_initial_open_packets(&device_socket, 1);
        (src, device_socket, client_addr)
    }

    #[test]
    fn a_read_waits_for_a_block_then_returns_what_is_queued() {
        let radio = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        radio
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let address = radio.local_addr().unwrap();
        let mut source = HpsdrDevice::open(HpsdrConfig {
            host: address.ip().to_string(),
            port: address.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        })
        .unwrap()
        .remove(0);
        let client = drain_initial_open_packets(&radio, 1);
        let (packet, _) = fake_iq_packet(1, 0, 0);
        radio.send_to(&packet, client).unwrap();
        let mut buf = [Complex32::new(0.0, 0.0); 4096];
        let started = Instant::now();
        assert_eq!(source.read(&mut buf).unwrap(), 126);
        assert!(started.elapsed() >= Duration::from_millis(25));
        assert!(started.elapsed() < Duration::from_millis(500));
        for seq in 1..=17 {
            let (packet, _) = fake_iq_packet(1, seq, seq as u64 * 126);
            radio.send_to(&packet, client).unwrap();
        }
        let started = Instant::now();
        assert_eq!(source.read(&mut buf).unwrap(), LIVE_READ_FILL_SAMPLES);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_receive_worker_failure_reports_the_socket_error() {
        let (mut source, radio, client) = open_seq_test_ddc();
        // An unconnected send socket forces a keepalive failure without ICMP.
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let cause = socket.send(&[0; METIS_PACKET_LEN]).unwrap_err();
        let connected = {
            let mut inner = source.inner.lock().unwrap();
            inner.keepalive_interval = Duration::ZERO;
            std::mem::replace(&mut inner.socket, socket)
        };
        radio.send_to(&[0], client).unwrap();
        let error = source.read(&mut [Complex32::new(0.0, 0.0)]).unwrap_err();
        source.inner.lock().unwrap().socket = connected;
        assert_eq!(
            format!("{error:#}"),
            format!("send HPSDR C&C tuning packet: {cause}"),
        );
    }

    #[test]
    fn a_valid_packet_is_queued_before_a_failing_control_send() {
        let (source, _radio, _client) = open_seq_test_ddc();
        let socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let (packet, _) = fake_iq_packet(1, 0, 0);
        let mut demuxed = vec![Vec::new()];
        let mut inner = source.inner.lock().unwrap();
        inner.keepalive_interval = Duration::ZERO;
        let connected = std::mem::replace(&mut inner.socket, socket);
        let result =
            inner.accept_then_send_control(Ok(packet.len()), &packet, Duration::ZERO, &mut demuxed);
        inner.socket = connected;
        let queued = inner.queues[0].len();
        drop(inner);
        assert!(result.is_err());
        assert_eq!(queued, 126);
    }

    #[test]
    fn retire_joins_the_receive_worker_before_the_first_stop() {
        let (source, radio, _) = open_seq_test_ddc();
        source.session.retire();
        assert!(source.session.worker.lock().unwrap().is_none());
        let mut packet = [0u8; 64];
        let (n, _) = radio.recv_from(&mut packet).unwrap();
        assert_eq!(&packet[..n], &{
            let mut stop = build_start_command();
            stop[3] = 0;
            stop
        });
    }

    #[test]
    fn the_receive_worker_ends_when_every_handle_is_dropped() {
        let (source, _radio, _) = open_seq_test_ddc();
        let weak = Arc::downgrade(&source.inner);
        drop(source);
        let deadline = Instant::now() + Duration::from_secs(1);
        while weak.upgrade().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(weak.upgrade().is_none());
    }

    /// The per-DDC sample count of one Metis packet at one receiver, 96 kS/s.
    const SEQ_TEST_SAMPLES_PER_PACKET: u64 = 126;

    /// Sends every packet of `packets`, then reads `reads` blocks of
    /// `buf_len` from `src`, returning each read's first sample index, its
    /// length, and the (missing, discontinuity) reports taken after it.
    fn drive_seq_gap(
        src: &mut HpsdrIqSource,
        device_socket: &StdUdpSocket,
        client_addr: std::net::SocketAddr,
        packets: &[(u32, u64)],
        reads: usize,
        buf_len: usize,
    ) -> Vec<(u64, usize, Option<u64>, Option<u64>)> {
        for &(seq, first) in packets {
            let (pkt, _) = fake_iq_packet(1, seq, first);
            device_socket.send_to(&pkt, client_addr).unwrap();
        }
        let mut buf = vec![Complex32::new(0.0, 0.0); buf_len];
        let mut out = Vec::new();
        for _ in 0..reads {
            let n = src.read(&mut buf).unwrap();
            let first = if n > 0 { sample_index(&buf[0]) } else { 0 };
            out.push((
                first,
                n,
                src.take_missing_samples(),
                src.take_discontinuity(),
            ));
        }
        out
    }

    /// MAN-634 (AC1): a mid-stream sequence jump under 0.5 s is reported
    /// once, with the exact sample count, at the hole's position: the read
    /// whose samples start past the hole carries `take_missing_samples`,
    /// and no read spans the hole.
    #[test]
    fn a_sequence_gap_reports_the_exact_lost_samples_before_the_next_samples() {
        let (mut src, device_socket, client_addr) = open_seq_test_ddc();
        // Packets 2 and 3 (seq) are lost: 2 datagrams x 126 samples.
        let packets: Vec<(u32, u64)> = vec![(0, 0), (1, 126), (4, 504), (5, 630)];
        let got = drive_seq_gap(&mut src, &device_socket, client_addr, &packets, 4, 126);
        // Every read starts where the previous ended, except across the
        // hole: no read spans it.
        assert_eq!(got[0], (0, 126, None, None));
        assert_eq!(got[1], (126, 126, None, None));
        // The read whose samples start past the hole (504 = 378 + 252
        // lost) reports the exact count once.
        assert_eq!(got[2], (504, 126, Some(252), None));
        assert_eq!(got[3], (630, 126, None, None));
        assert_eq!(
            src.health_counters().unwrap().lost_samples(),
            2 * SEQ_TEST_SAMPLES_PER_PACKET
        );
        assert_eq!(
            src.health_counters().unwrap().dropped_packets(),
            2,
            "the gap is sequence-proven, not estimated"
        );
        assert_eq!(src.health_counters().unwrap().gaps_detected(), 1);
    }

    /// MAN-634 (AC1): a loss of 0.5 s or more is a discontinuity with the
    /// exact count, not a splice.
    #[test]
    fn half_a_second_of_sequence_loss_is_a_discontinuity() {
        let (mut src, device_socket, client_addr) = open_seq_test_ddc();
        // 400 lost datagrams = 50400 samples >= 48000 (0.5 s at 96 kS/s).
        let lost_packets = 400u64;
        let lost = lost_packets * SEQ_TEST_SAMPLES_PER_PACKET;
        let after = lost + 2 * SEQ_TEST_SAMPLES_PER_PACKET;
        let packets: Vec<(u32, u64)> = vec![(0, 0), (1, 126), ((2 + lost_packets as u32), after)];
        let got = drive_seq_gap(&mut src, &device_socket, client_addr, &packets, 3, 126);
        assert_eq!(got[0], (0, 126, None, None));
        assert_eq!(got[1], (126, 126, None, None));
        assert_eq!(got[2], (after, 126, None, Some(lost)));
        assert_eq!(src.health_counters().unwrap().lost_samples(), lost);
    }

    /// MAN-634 (AC2): reader jitter with no packet loss reports nothing.
    #[test]
    fn reader_jitter_alone_reports_no_loss() {
        let (mut src, device_socket, client_addr) = open_seq_test_ddc();
        // Absolute-schedule packets with an irregular 1-40 ms spread: the
        // old cadence estimator flagged a 40 ms stall as 44,460 phantom
        // samples; the tracker must stay quiet.
        let mut first = 0u64;
        for seq in 0..6u32 {
            let (pkt, next) = fake_iq_packet(1, seq, first);
            device_socket.send_to(&pkt, client_addr).unwrap();
            std::thread::sleep(Duration::from_millis(1 + u64::from(seq) * 8));
            first = next;
        }
        let mut buf = vec![Complex32::new(0.0, 0.0); 126];
        for _ in 0..6 {
            assert!(src.read(&mut buf).unwrap() > 0);
            assert_eq!(src.take_missing_samples(), None);
            assert_eq!(src.take_discontinuity(), None);
        }
        let counters = src.health_counters().unwrap();
        assert_eq!(counters.lost_samples(), 0);
        assert_eq!(counters.gaps_detected(), 0);
        assert_eq!(counters.dropped_packets(), 0);
    }

    /// MAN-634 (AC2): a radio whose bytes 4-7 never advance (constant or
    /// zero field) delivers every packet's samples and reports no loss.
    #[test]
    fn an_unnumbered_sequence_field_delivers_everything_and_reports_no_loss() {
        let (mut src, device_socket, client_addr) = open_seq_test_ddc();
        let mut first = 0u64;
        for _ in 0..5 {
            // Constant zero field, exactly like `synth_metis_packet`'s
            // pre-MAN-634 packets and unnumbered gateware.
            let (pkt, next) = fake_iq_packet(1, 0, first);
            device_socket.send_to(&pkt, client_addr).unwrap();
            first = next;
        }
        let mut buf = vec![Complex32::new(0.0, 0.0); 126];
        let mut next_index = 0u64;
        for _ in 0..5 {
            let n = src.read(&mut buf).unwrap();
            assert_eq!(n, 126);
            assert_eq!(sample_index(&buf[0]), next_index);
            next_index += 126;
            assert_eq!(src.take_missing_samples(), None);
            assert_eq!(src.take_discontinuity(), None);
        }
        assert_eq!(next_index, 5 * 126);
        let counters = src.health_counters().unwrap();
        assert_eq!(counters.lost_samples(), 0);
        assert_eq!(counters.gaps_detected(), 0);
        assert_eq!(counters.dropped_packets(), 0);
    }

    /// MAN-634 (AC2): a counter restart to a small value then counting on
    /// delivers continuously, resyncs, and counts no loss.
    #[test]
    fn a_counter_restart_resyncs_without_counting_loss() {
        let (mut src, device_socket, client_addr) = open_seq_test_ddc();
        // 1000, 1001, then the counter falls far back (a restart): the
        // tracker resyncs on the small value and keeps delivering.
        let packets: Vec<(u32, u64)> = vec![(1000, 0), (1001, 126), (3, 252), (4, 378), (5, 504)];
        let got = drive_seq_gap(&mut src, &device_socket, client_addr, &packets, 5, 126);
        for (i, (first, n, missing, discontinuity)) in got.iter().enumerate() {
            assert_eq!(*first, (i as u64) * 126, "delivery stays contiguous");
            assert_eq!(*n, 126);
            assert_eq!(*missing, None);
            assert_eq!(*discontinuity, None);
        }
        let counters = src.health_counters().unwrap();
        assert_eq!(counters.lost_samples(), 0);
        assert_eq!(counters.dropped_packets(), 0);
        assert_eq!(counters.gaps_detected(), 1, "the restart is one gap event");
    }

    /// MAN-634 review (PR #700): a hole larger than one socket buffer,
    /// met while draining the backlog a reader pause left, is reported
    /// with its exact count through the discontinuity hook and counted --
    /// not resynced silently as a restart, which would lose the sample
    /// clock correction exactly when the host is overloaded.
    #[test]
    fn a_backlog_drained_hole_larger_than_the_buffer_is_reported() {
        let (mut src, device_socket, client_addr) = open_seq_test_ddc();
        // Two packets delivered, then the reader stalls 300 ms while the
        // radio streams on: the kernel buffer fills and overflows.
        let head: Vec<(u32, u64)> = vec![(0, 0), (1, 126)];
        let got = drive_seq_gap(&mut src, &device_socket, client_addr, &head, 2, 126);
        assert_eq!(got[0], (0, 126, None, None));
        assert_eq!(got[1], (126, 126, None, None));
        std::thread::sleep(Duration::from_millis(300));
        // On resume the backlog drains back-to-back (seq 2-4), and the
        // hole the overflow left (4200 datagrams, past the one
        // socket-buffer bound) meets the reader at a microsecond interval.
        let lost_datagrams = 4_200u64;
        let lost = lost_datagrams * SEQ_TEST_SAMPLES_PER_PACKET;
        let hole_seq = (5 + lost_datagrams) as u32;
        let after = u64::from(hole_seq) * SEQ_TEST_SAMPLES_PER_PACKET;
        let tail: Vec<(u32, u64)> =
            vec![(2, 2 * 126), (3, 3 * 126), (4, 4 * 126), (hole_seq, after)];
        let got = drive_seq_gap(&mut src, &device_socket, client_addr, &tail, 4, 126);
        assert_eq!(got[0], (252, 126, None, None));
        assert_eq!(got[1], (378, 126, None, None));
        assert_eq!(got[2], (504, 126, None, None));
        // The exact count, once, through the discontinuity hook: 4200
        // datagrams is 529,200 samples, past the 0.5 s splice split.
        assert_eq!(got[3], (after, 126, None, Some(lost)));
        assert_eq!(src.health_counters().unwrap().lost_samples(), lost);
        assert_eq!(
            src.health_counters().unwrap().dropped_packets(),
            lost_datagrams
        );
    }

    /// MAN-634 (AC3): wire loss and queue eviction together, no double
    /// counting: the per-DDC `lost_samples` counter equals the
    /// sequence-proven loss plus the queue-evicted samples in a run that
    /// contains both.
    #[test]
    fn lost_samples_counts_wire_loss_and_queue_eviction_without_double_counting() {
        // Two receivers: one Metis packet carries 72 samples per DDC.
        const PER: u64 = 72;
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 96_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        let client_addr = drain_initial_open_packets(&device_socket, 2);
        // Shrink the queues so eviction is deterministic (the existing
        // bounded-queue test's knob): 2 packets each.
        {
            let mut inner = sources[0].inner.lock().unwrap();
            inner.queue_limit = 2 * PER as usize;
        }
        // DDC 0 reads every packet; DDC 1 never does, so its
        // queue evicts. Packets 2 and 3 of the stream are lost on the wire.
        let packets: Vec<(u32, u64)> = vec![
            (0, 0),
            (1, PER),
            (2, 2 * PER),
            (3, 3 * PER),
            (6, 4 * PER),
            (7, 5 * PER),
        ];
        let mut buf = vec![Complex32::new(0.0, 0.0); PER as usize];
        let mut seen_missing = Vec::new();
        for &(seq, first) in &packets {
            let (pkt, _) = fake_iq_packet(2, seq, first);
            device_socket.send_to(&pkt, client_addr).unwrap();
            assert_eq!(sources[0].read(&mut buf).unwrap(), PER as usize);
            seen_missing.push(sources[0].take_missing_samples());
            assert_eq!(sources[0].take_discontinuity(), None);
        }
        // DDC 0 sees only the wire loss, once, on the post-hole read.
        assert_eq!(
            seen_missing,
            vec![None, None, None, None, Some(2 * PER), None]
        );
        // DDC 0 lost only the wire loss; DDC 1 lost the wire loss plus
        // everything its queue evicted (6 packets in, 2 kept).
        assert_eq!(
            sources[0].health_counters().unwrap().lost_samples(),
            2 * PER
        );
        assert_eq!(
            sources[1]
                .health_counters()
                .unwrap()
                .queue_dropped_samples(),
            4 * PER
        );
        assert_eq!(
            sources[1].health_counters().unwrap().lost_samples(),
            6 * PER,
            "wire loss (2 packets) plus eviction (4 packets), each counted once"
        );
        // The hole reports once each, through both hooks, on the read that
        // starts after it: the evicted prefix through the queue-gap
        // discontinuity, the wire loss through the splice.
        assert_eq!(sources[1].read(&mut buf).unwrap(), PER as usize);
        assert_eq!(sample_index(&buf[0]), 4 * PER);
        assert_eq!(sources[1].take_discontinuity(), Some(4 * PER));
        assert_eq!(sources[1].take_missing_samples(), Some(2 * PER));
        assert_eq!(sources[1].take_missing_samples(), None);
        assert_eq!(sources[1].read(&mut buf).unwrap(), PER as usize);
        assert_eq!(sample_index(&buf[0]), 5 * PER);
        assert_eq!(sources[1].take_missing_samples(), None);
        assert_eq!(sources[1].take_discontinuity(), None);
    }

    // ---- MAN-669: Red Pitaya SDRlab 122-16 burst pacing ----
    //
    // The Red Pitaya HPSDR server (red-pitaya-notes,
    // `sdr_receiver_hpsdr_122_88/server/sdr-receiver-hpsdr.c`, `handler_ep6`)
    // does not pace one datagram per 208 us. With 8 receivers a USB frame
    // slot is 8 x 6 + 2 = 50 bytes, so a frame carries 504 / 50 = 10
    // samples, and a batch is 256 / 10 = 25 packets: it waits until the
    // FPGA holds 25 x 10 x 2 = 500 samples (~5.2 ms at 96 kS/s), then sends
    // all 25 back-to-back. Bytes 4-7 are `htonl(counter++)` once per
    // packet, from 0 every time a start command spawns a fresh EP6 thread.
    // The retired arrival-cadence `GapDetector` read every burst pause as
    // ~24 lost packets (~3,500 phantom drops/s on the live station); these
    // tests prove the Metis sequence tracker does not.

    const RP_DDCS: usize = 8;
    /// Samples per DDC in one packet at 8 receivers: 2 USB frames x 10.
    const RP_SAMPLES_PER_PACKET: u64 = 20;
    const RP_PACKETS_PER_BURST: u32 = 25;
    /// 500 samples at 96 kS/s.
    const RP_BURST_PAUSE: Duration = Duration::from_micros(5_208);
    /// One 1032-byte datagram's wire time inside a burst, ~1 GbE.
    const RP_IN_BURST_INTERVAL: Duration = Duration::from_micros(9);

    #[test]
    fn red_pitaya_packet_geometry_is_twenty_samples_per_ddc_at_eight_receivers() {
        assert_eq!(samples_per_usb_frame(RP_DDCS), 10);
        assert_eq!(
            (USB_FRAMES_PER_PACKET * samples_per_usb_frame(RP_DDCS)) as u64,
            RP_SAMPLES_PER_PACKET
        );
    }

    /// Feeds a Red Pitaya-shaped stream to a tracker: `bursts` batches of
    /// 25 packets from counter 0, the first of each batch arriving
    /// `RP_BURST_PAUSE` after the previous batch's last, with every counter
    /// in `lost` never arriving. Returns every non-in-order event.
    fn feed_red_pitaya_bursts(
        t: &mut MetisSeqTracker,
        bursts: u32,
        lost: std::ops::Range<u32>,
    ) -> Vec<(u32, MetisSeqEvent)> {
        let mut events = Vec::new();
        // Time since the last packet that actually arrived.
        let mut since_last = Duration::ZERO;
        for burst in 0..bursts {
            for i in 0..RP_PACKETS_PER_BURST {
                let seq = burst * RP_PACKETS_PER_BURST + i;
                since_last += if i == 0 && burst > 0 {
                    RP_BURST_PAUSE
                } else {
                    RP_IN_BURST_INTERVAL
                };
                if lost.contains(&seq) {
                    continue;
                }
                let event = t.observe(seq, since_last);
                since_last = Duration::ZERO;
                if event != MetisSeqEvent::InOrder {
                    events.push((seq, event));
                }
            }
        }
        events
    }

    /// MAN-669 (a), tracker level: 10 s of radio time (1,920 batches,
    /// 48,000 packets) of 25-packet bursts and 5.2 ms pauses classifies
    /// every packet in order.
    #[test]
    fn ten_seconds_of_red_pitaya_burst_pacing_at_eight_ddcs_reports_no_loss() {
        let mut t = MetisSeqTracker::new(96_000.0, RP_DDCS);
        let bursts = 1_920;
        assert_eq!(bursts * RP_PACKETS_PER_BURST, 48_000);
        let events = feed_red_pitaya_bursts(&mut t, bursts, 0..0);
        assert_eq!(events, vec![], "a burst pause is not loss");
    }

    /// MAN-669 (c), tracker level: 100 packets lost mid-stream in the same
    /// 10 s burst stream are exactly one `Gap(100)`, and nothing else.
    #[test]
    fn a_hundred_lost_packets_in_ten_seconds_of_red_pitaya_bursts_are_one_gap_of_a_hundred() {
        let mut t = MetisSeqTracker::new(96_000.0, RP_DDCS);
        // Starts mid-batch (counter 20_010) and spans five batches.
        let events = feed_red_pitaya_bursts(&mut t, 1_920, 20_010..20_110);
        assert_eq!(events, vec![(20_110, MetisSeqEvent::Gap(100))]);
    }

    /// Open `RP_DDCS` DDCs at 96 kS/s against a loopback device socket,
    /// drain the open burst, and return the sources, the device socket and
    /// the client's address.
    fn open_red_pitaya_ddcs() -> (Vec<HpsdrIqSource>, StdUdpSocket, std::net::SocketAddr) {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: RP_DDCS,
            sample_rate_hz: 96_000.0,
            center_freq_hz: (0..RP_DDCS)
                .map(|i| 14_000_000.0 + 25_000.0 * i as f64)
                .collect(),
            auto_attenuation: None,
        };
        let sources = HpsdrDevice::open(cfg).unwrap();
        assert_eq!(sources.len(), RP_DDCS);
        let client_addr = drain_initial_open_packets(&device_socket, RP_DDCS);
        (sources, device_socket, client_addr)
    }

    fn run_eight_block_readers(slow_one: bool) {
        const PACKETS: usize = 14_400;
        let (sources, radio, client) = open_red_pitaya_ddcs();
        let readers: Vec<_> = sources
            .into_iter()
            .enumerate()
            .map(|(index, mut source)| {
                std::thread::spawn(move || {
                    let mut next = 0;
                    let mut reads = 0;
                    let mut buf = [Complex32::new(0.0, 0.0); LIVE_READ_FILL_SAMPLES];
                    while next < PACKETS * RP_SAMPLES_PER_PACKET as usize {
                        let room = buf
                            .len()
                            .min(PACKETS * RP_SAMPLES_PER_PACKET as usize - next);
                        let n = source.read(&mut buf[..room]).unwrap();
                        assert!(n > 0);
                        assert_eq!(source.take_missing_samples(), None);
                        assert_eq!(source.take_discontinuity(), None);
                        for sample in &buf[..n] {
                            assert_eq!(sample_index(sample), next as u64);
                            next += 1;
                        }
                        reads += 1;
                        if slow_one && index == 0 {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                    }
                    let counters = source.health_counters().unwrap();
                    assert_eq!(counters.lost_samples(), 0);
                    assert_eq!(counters.queue_dropped_samples(), 0);
                    assert_eq!(counters.dropped_packets(), 0);
                    assert_eq!(counters.gaps_detected(), 0);
                    next / reads
                })
            })
            .collect();
        let mut due = Instant::now();
        for batch in 0..(PACKETS / 25) {
            for offset in 0..25 {
                let seq = batch * 25 + offset;
                let (packet, _) = fake_iq_packet(
                    RP_DDCS,
                    seq as u32,
                    (seq * RP_SAMPLES_PER_PACKET as usize) as u64,
                );
                radio.send_to(&packet, client).unwrap();
            }
            due += Duration::from_secs_f64(25.0 / 4800.0);
            let now = Instant::now();
            if due + Duration::from_millis(10) < now {
                due = now;
            }
            if let Some(remaining) = due.checked_duration_since(now) {
                std::thread::sleep(remaining);
            }
        }
        for reader in readers {
            assert!(reader.join().unwrap() >= 1024);
        }
    }

    #[test]
    fn eight_block_readers_get_whole_blocks_with_no_loss_at_4800_packets_a_second() {
        run_eight_block_readers(false);
    }

    #[test]
    fn a_slow_reader_does_not_hold_back_its_siblings() {
        run_eight_block_readers(true);
    }

    #[cfg(unix)]
    fn process_cpu_seconds() -> f64 {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        assert_eq!(
            unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
            0
        );
        let usage = unsafe { usage.assume_init() };
        (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) as f64
            + (usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) as f64 / 1_000_000.0
    }

    #[cfg(unix)]
    type ThreadCpuTicks = Vec<(String, u64)>;

    #[cfg(target_os = "linux")]
    fn thread_cpu_ticks() -> ThreadCpuTicks {
        let mut groups = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
            let path = entry.path();
            let Some(name) = std::fs::read_to_string(path.join("comm")).ok() else {
                continue;
            };
            let Some(stat) = std::fs::read_to_string(path.join("stat")).ok() else {
                continue;
            };
            let Some((_, fields)) = stat.split_once(") ") else {
                continue;
            };
            let fields: Vec<_> = fields.split_whitespace().collect();
            let Some(ticks) = fields
                .get(11)
                .and_then(|s| s.parse::<u64>().ok())
                .zip(fields.get(12).and_then(|s| s.parse::<u64>().ok()))
                .map(|(user, system)| user + system)
            else {
                continue;
            };
            let name = name.trim();
            let group = if name.starts_with("cost-rd-") {
                "readers"
            } else if name.starts_with("manta-hpsdr-rx") {
                "manta-hpsdr-rx"
            } else if name.starts_with("manta-iq-recor") {
                "manta-iq-recorder"
            } else if name.starts_with("cost-tx") {
                "sender"
            } else {
                continue;
            };
            *groups.entry(group.to_string()).or_insert(0) += ticks;
        }
        groups.into_iter().collect()
    }

    /// MAN-817: run with MANTA_COST_SECONDS=30 to compare whole-process and
    /// thread-group CPU on a loopback radio. This is a profile, not a gate.
    #[cfg(unix)]
    #[test]
    #[ignore = "profiling harness (MAN-817), not a CI gate"]
    fn eight_receiver_live_read_cost() {
        use crate::recording::start_recording;
        use std::time::SystemTime;
        let seconds = std::env::var("MANTA_COST_SECONDS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(30);
        for recording in [false, true] {
            let (sources, radio, client) = open_red_pitaya_ddcs();
            let dir = tempfile::tempdir().unwrap();
            let mut readers = Vec::new();
            for (i, source) in sources.into_iter().enumerate() {
                let (mut input, handle): (Box<dyn IqSource + Send>, _) = if recording {
                    let (rec, handle) = start_recording(
                        Box::new(source),
                        &dir.path().join(format!("{i}.cf32")),
                        SystemTime::UNIX_EPOCH,
                        None,
                    )
                    .unwrap();
                    (Box::new(rec), Some(handle))
                } else {
                    (Box::new(source), None)
                };
                readers.push(
                    std::thread::Builder::new()
                        .name(format!("cost-rd-{i}"))
                        .spawn(move || {
                            let mut delivered = 0usize;
                            let mut reads = 0usize;
                            let mut block = [Complex32::new(0.0, 0.0); LIVE_READ_FILL_SAMPLES];
                            let total = seconds * 4800 * RP_SAMPLES_PER_PACKET as usize;
                            while delivered < total {
                                let room = block.len().min(total - delivered);
                                let n = input.read(&mut block[..room]).unwrap();
                                assert!(n > 0);
                                delivered += n;
                                reads += 1;
                            }
                            let counters = input.health_counters().unwrap();
                            let losses = (
                                counters.lost_samples(),
                                counters.queue_dropped_samples(),
                                counters.dropped_packets(),
                                counters.gaps_detected(),
                            );
                            drop(input);
                            if let Some(handle) = handle {
                                assert!(matches!(
                                    handle.finish(Duration::from_secs(10), Duration::ZERO),
                                    crate::recording::RecordingOutcome::Finished { .. }
                                ));
                            }
                            (reads, delivered, losses)
                        })
                        .unwrap(),
                );
            }
            let cpu_start = process_cpu_seconds();
            let start = Instant::now();
            let packets = seconds * 4800;
            let sender = std::thread::Builder::new()
                .name("cost-tx".into())
                .spawn(move || {
                    #[cfg(target_os = "linux")]
                    let mut first = Vec::new();
                    #[cfg(target_os = "linux")]
                    let mut second = Vec::new();
                    let mut due = Instant::now();
                    for batch in 0..packets.div_ceil(25) {
                        for offset in 0..25 {
                            let seq = batch * 25 + offset;
                            if seq >= packets {
                                break;
                            }
                            let (packet, _) = fake_iq_packet(
                                RP_DDCS,
                                seq as u32,
                                (seq * RP_SAMPLES_PER_PACKET as usize) as u64,
                            );
                            radio.send_to(&packet, client).unwrap();
                        }
                        #[cfg(target_os = "linux")]
                        {
                            if batch == 4800 / 25 {
                                first = thread_cpu_ticks();
                            }
                            if batch == 2 * 4800 / 25 {
                                second = thread_cpu_ticks();
                            }
                        }
                        due += Duration::from_secs_f64(25.0 / 4800.0);
                        let now = Instant::now();
                        if due + Duration::from_millis(10) < now {
                            due = now;
                        }
                        if let Some(remaining) = due.checked_duration_since(now) {
                            std::thread::sleep(remaining);
                        }
                    }
                    #[cfg(target_os = "linux")]
                    let stats = (first, second);
                    #[cfg(not(target_os = "linux"))]
                    let stats: (ThreadCpuTicks, ThreadCpuTicks) = (Vec::new(), Vec::new());
                    stats
                })
                .unwrap();
            let (first, second) = sender.join().unwrap();
            let results: Vec<_> = readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect();
            #[cfg(target_os = "linux")]
            {
                let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
                for (name, ticks) in second {
                    if let Some((_, prior)) =
                        first.iter().find(|(prior_name, _)| *prior_name == name)
                    {
                        println!(
                            "recording={recording} thread={name} cpu_s_per_s={:.3}",
                            (ticks - prior) as f64 / hz
                        );
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = (first, second);
            println!(
                "recording={recording} packets={packets} cpu_s={:.3} wall_s={:.3}",
                process_cpu_seconds() - cpu_start,
                start.elapsed().as_secs_f64()
            );
            for (i, (reads, delivered, losses)) in results.into_iter().enumerate() {
                println!(
                    "receiver={i} reads_per_s={:.1} mean_read={:.1} losses={losses:?}",
                    reads as f64 / seconds as f64,
                    delivered as f64 / reads as f64
                );
            }
        }
    }

    /// One DDC's view of the stream so far.
    #[derive(Debug, Default, Clone, Copy)]
    struct RpTally {
        /// Ground-truth index the next delivered sample should carry,
        /// before any reported loss.
        next_index: u64,
        delivered: u64,
        missing: u64,
        discontinuity: u64,
    }

    /// Sends `packets` (counter, absolute index of the packet's first
    /// sample) back-to-back, as one Red Pitaya batch, then has every DDC
    /// read exactly the samples that batch carried, checking each read is
    /// contiguous and starts exactly where the previous one ended plus any
    /// loss reported with it.
    fn send_red_pitaya_burst(
        sources: &mut [HpsdrIqSource],
        device_socket: &StdUdpSocket,
        client_addr: std::net::SocketAddr,
        packets: &[(u32, u64)],
        tallies: &mut [RpTally],
    ) {
        for &(seq, first) in packets {
            let (pkt, _) = fake_iq_packet(RP_DDCS, seq, first);
            device_socket.send_to(&pkt, client_addr).unwrap();
        }
        let want = packets.len() as u64 * RP_SAMPLES_PER_PACKET;
        let mut buf = vec![Complex32::new(0.0, 0.0); 512];
        for (ddc, (src, tally)) in sources.iter_mut().zip(tallies.iter_mut()).enumerate() {
            let mut got = 0u64;
            while got < want {
                let room = ((want - got) as usize).min(buf.len());
                let n = src.read(&mut buf[..room]).unwrap();
                assert!(n > 0, "DDC {ddc} stalled with {got}/{want} samples");
                let missing = src.take_missing_samples().unwrap_or(0);
                let discontinuity = src.take_discontinuity().unwrap_or(0);
                let first = sample_index(&buf[0]);
                assert_eq!(
                    first,
                    tally.next_index + missing + discontinuity,
                    "DDC {ddc}: a read starts where the last ended plus its reported loss"
                );
                for (k, s) in buf[..n].iter().enumerate() {
                    assert_eq!(
                        sample_index(s),
                        first + k as u64,
                        "DDC {ddc}: no read spans a hole"
                    );
                }
                tally.next_index = first + n as u64;
                tally.delivered += n as u64;
                tally.missing += missing;
                tally.discontinuity += discontinuity;
                got += n as u64;
            }
            assert_eq!(got, want, "DDC {ddc} read past its batch");
        }
    }

    /// Streams `bursts` Red Pitaya batches, packet `n` carrying counter
    /// `seq_of(n)`, skipping packets in `lost`, pausing
    /// `RP_BURST_PAUSE` between batches. Sample indices run on regardless
    /// of the counter (the radio's sample clock never stops).
    fn stream_red_pitaya_bursts(
        sources: &mut [HpsdrIqSource],
        device_socket: &StdUdpSocket,
        client_addr: std::net::SocketAddr,
        bursts: u32,
        seq_of: impl Fn(u32) -> u32,
        lost: std::ops::Range<u32>,
    ) -> Vec<RpTally> {
        let mut tallies = vec![RpTally::default(); RP_DDCS];
        for burst in 0..bursts {
            let packets: Vec<(u32, u64)> = (0..RP_PACKETS_PER_BURST)
                .map(|i| burst * RP_PACKETS_PER_BURST + i)
                .filter(|n| !lost.contains(n))
                .map(|n| (seq_of(n), u64::from(n) * RP_SAMPLES_PER_PACKET))
                .collect();
            if !packets.is_empty() {
                send_red_pitaya_burst(sources, device_socket, client_addr, &packets, &mut tallies);
            }
            std::thread::sleep(RP_BURST_PAUSE);
        }
        tallies
    }

    /// MAN-669 (a), socket level: real datagrams in Red Pitaya batches
    /// through an 8-DDC device deliver every sample to every DDC, and the
    /// device reports no dropped packets and no gap.
    #[test]
    fn a_red_pitaya_burst_paced_stream_delivers_every_sample_to_all_eight_ddcs_with_no_loss() {
        let (mut sources, device_socket, client_addr) = open_red_pitaya_ddcs();
        let bursts = 40;
        let tallies = stream_red_pitaya_bursts(
            &mut sources,
            &device_socket,
            client_addr,
            bursts,
            |n| n,
            0..0,
        );
        let total = u64::from(bursts * RP_PACKETS_PER_BURST) * RP_SAMPLES_PER_PACKET;
        for (ddc, tally) in tallies.iter().enumerate() {
            assert_eq!(tally.delivered, total, "DDC {ddc} delivered every sample");
            assert_eq!(tally.next_index, total);
            assert_eq!((tally.missing, tally.discontinuity), (0, 0), "DDC {ddc}");
            assert_eq!(sources[ddc].health_counters().unwrap().lost_samples(), 0);
        }
        let stats = sources[0].gap_stats();
        assert_eq!(stats.dropped_packets, 0);
        assert_eq!(stats.gaps_detected, 0);
        assert_eq!(stats.malformed_packets, 0);
    }

    /// MAN-669 (b): a second start command restarts the Red Pitaya counter
    /// at 0 mid-stream. That is one gap event, no dropped packets and no
    /// lost samples, and delivery stays contiguous on every DDC.
    #[test]
    fn a_red_pitaya_counter_restart_mid_stream_is_one_gap_event_with_no_loss() {
        let (mut sources, device_socket, client_addr) = open_red_pitaya_ddcs();
        // 12 batches (counter 0..299), then the EP6 thread restarts and
        // the next 8 batches count 0..199 again.
        let restart_at = 12 * RP_PACKETS_PER_BURST;
        let bursts = 20;
        let tallies = stream_red_pitaya_bursts(
            &mut sources,
            &device_socket,
            client_addr,
            bursts,
            |n| if n < restart_at { n } else { n - restart_at },
            0..0,
        );
        let total = u64::from(bursts * RP_PACKETS_PER_BURST) * RP_SAMPLES_PER_PACKET;
        for (ddc, tally) in tallies.iter().enumerate() {
            assert_eq!(tally.delivered, total, "DDC {ddc} delivered every sample");
            assert_eq!((tally.missing, tally.discontinuity), (0, 0), "DDC {ddc}");
            assert_eq!(sources[ddc].health_counters().unwrap().lost_samples(), 0);
        }
        let stats = sources[0].gap_stats();
        assert_eq!(stats.dropped_packets, 0, "a restart is not loss");
        assert_eq!(stats.gaps_detected, 1, "the restart is one gap event");
    }

    /// MAN-669 (c): 100 consecutive packets lost from the 8-DDC burst
    /// stream are exactly 100 dropped packets, one gap, and 100 x 20 =
    /// 2,000 lost samples marked at the hole in each DDC.
    #[test]
    fn a_hundred_lost_packets_in_a_red_pitaya_burst_stream_mark_two_thousand_samples_in_every_ddc()
    {
        let (mut sources, device_socket, client_addr) = open_red_pitaya_ddcs();
        // 12 batches (300 packets); counters 110..209 never arrive: the
        // hole starts mid-batch and swallows four whole batches.
        let bursts = 12;
        let lost = 110..210;
        let tallies = stream_red_pitaya_bursts(
            &mut sources,
            &device_socket,
            client_addr,
            bursts,
            |n| n,
            lost.clone(),
        );
        let sent = u64::from(bursts * RP_PACKETS_PER_BURST - lost.len() as u32);
        for (ddc, tally) in tallies.iter().enumerate() {
            assert_eq!(tally.delivered, sent * RP_SAMPLES_PER_PACKET, "DDC {ddc}");
            assert_eq!(tally.missing, 2_000, "DDC {ddc}: the hole, spliced, once");
            assert_eq!(tally.discontinuity, 0, "DDC {ddc}: under 0.5 s is a splice");
            assert_eq!(
                sources[ddc].health_counters().unwrap().lost_samples(),
                2_000,
                "DDC {ddc}"
            );
        }
        let stats = sources[0].gap_stats();
        assert_eq!(stats.dropped_packets, 100);
        assert_eq!(stats.gaps_detected, 1);
    }

    #[test]
    fn bad_usb_sync_is_a_clean_error() {
        let mut pkt = synth_metis_packet(0, 1, |_| Complex32::new(0.0, 0.0));
        pkt[METIS_HEADER_LEN] = 0x00; // corrupt first USB frame's sync
        let mut out = vec![Vec::new(); 1];
        assert!(demux_metis_packet(&pkt, 1, &mut out).is_err());
    }

    #[test]
    fn on_wire_mbps_matches_spike_derivation() {
        // 8 DDCs @ 192 kHz: spike doc's own ~78 Mbps figure.
        let mbps = on_wire_mbps(192_000.0, 8);
        assert!((mbps - 78.15).abs() < 0.1, "got {mbps}");
    }

    #[test]
    fn validate_ddc_config_accepts_the_8_ddc_192khz_ceiling() {
        assert!(validate_ddc_config(192_000.0, 8).is_ok());
    }

    #[test]
    fn validate_ddc_config_rejects_hl2_skimmer_gateware_at_192khz() {
        // Spike doc: HL2's 9-10 DDC skimmer gateware exceeds the 100 Mbps
        // link ceiling at 192 kHz.
        assert!(validate_ddc_config(192_000.0, 9).is_err());
        assert!(validate_ddc_config(192_000.0, 10).is_err());
    }

    #[test]
    fn validate_ddc_config_allows_more_ddcs_at_lower_rates() {
        // Same 8-DDC-equivalent budget scales down proportionally at 48 kHz.
        assert!(validate_ddc_config(48_000.0, 32).is_ok());
        assert!(validate_ddc_config(48_000.0, 40).is_err());
    }

    #[test]
    fn validate_ddc_config_rejects_zero_ddcs() {
        assert!(validate_ddc_config(192_000.0, 0).is_err());
    }

    #[test]
    fn cc_sample_rate_code_matches_protocol_encoding() {
        assert_eq!(cc_sample_rate_code(48_000.0).unwrap(), 0b00);
        assert_eq!(cc_sample_rate_code(96_000.0).unwrap(), 0b01);
        assert_eq!(cc_sample_rate_code(192_000.0).unwrap(), 0b10);
        assert_eq!(cc_sample_rate_code(384_000.0).unwrap(), 0b11);
        assert!(cc_sample_rate_code(44_100.0).is_err());
    }

    /// PR #79 review, round 1, P2: a near-miss rate must be rejected, not
    /// silently treated as the nearest canonical rate -- the prior
    /// tolerance-based match accepted values like 191999.75 Hz as 192 kHz
    /// while `sample_rate()` kept reporting the original, subtly-wrong
    /// value.
    #[test]
    fn cc_sample_rate_code_rejects_a_near_miss_rate() {
        assert!(cc_sample_rate_code(191_999.75).is_err());
        assert!(cc_sample_rate_code(192_000.25).is_err());
    }

    #[test]
    fn cc_rx_freq_addr_matches_protocol_gap_at_0x09_through_0x11() {
        assert_eq!(cc_rx_freq_addr(0).unwrap(), 0x02);
        assert_eq!(cc_rx_freq_addr(6).unwrap(), 0x08);
        assert_eq!(cc_rx_freq_addr(7).unwrap(), 0x12);
        assert_eq!(cc_rx_freq_addr(11).unwrap(), 0x16);
        assert!(cc_rx_freq_addr(12).is_err());
    }

    #[test]
    fn build_general_cc_encodes_rate_and_receiver_count() {
        let cc = build_general_cc(192_000.0, 3).unwrap();
        assert_eq!(cc[0], cc_c0(0x00));
        assert_eq!(cc[1] & 0x03, 0b10);
        assert_eq!((cc[4] >> 3) & 0x0F, 2); // 3 receivers - 1
    }

    #[test]
    fn build_rx_freq_cc_encodes_big_endian_hz_no_scaling() {
        let cc = build_rx_freq_cc(0, 14_200_000.0).unwrap();
        assert_eq!(cc[0], cc_c0(0x02));
        let freq = u32::from_be_bytes([cc[1], cc[2], cc[3], cc[4]]);
        assert_eq!(freq, 14_200_000);

        // RX8 resumes at 0x12, skipping the 0x09-0x11 TX/Alex/CW gap.
        let cc8 = build_rx_freq_cc(7, 21_050_000.0).unwrap();
        assert_eq!(cc8[0], cc_c0(0x12));
    }

    /// PR #79 review, round 1, P2: a frequency outside the wire's u32 Hz
    /// range must be rejected, not silently clamped -- the prior
    /// `.clamp(0.0, u32::MAX as f64)` saturated a too-large value to
    /// `u32::MAX` while `HpsdrIqSource::center_freq_hz()` kept reporting
    /// the original, unclamped value.
    #[test]
    fn build_rx_freq_cc_rejects_out_of_range_frequencies() {
        assert!(build_rx_freq_cc(0, u32::MAX as f64 + 1.0).is_err());
        assert!(build_rx_freq_cc(0, -1.0).is_err());
        assert!(build_rx_freq_cc(0, f64::NAN).is_err());
        assert!(build_rx_freq_cc(0, f64::INFINITY).is_err());
    }

    /// PR #79 review, round 3, P2: a fractional Hz value must be rejected,
    /// not silently rounded for the wire while `center_freq_hz()` keeps
    /// reporting the original unrounded value.
    #[test]
    fn build_rx_freq_cc_rejects_fractional_hz() {
        assert!(build_rx_freq_cc(0, 14_025_000.5).is_err());
        assert!(build_rx_freq_cc(0, 14_025_000.0).is_ok());
    }

    #[test]
    fn build_cc_packet_uses_the_real_usb_data_endpoint_2_header() {
        // PR #79 review, round 1, P1: every real Protocol 1 host->device
        // USB data packet starts `EF FE 01 02` followed by the 4-byte
        // sequence number -- not `0x02` directly in byte 2 with the
        // sequence shifted into bytes 3-6 (the original, hardware-
        // unrecognizable encoding).
        let frame = [0u8; USB_FRAME_LEN];
        let pkt = build_cc_packet(0x1234_5678, frame, frame);
        assert_eq!(&pkt[0..4], &[0xEF, 0xFE, 0x01, 0x02]);
        assert_eq!(&pkt[4..8], &0x1234_5678u32.to_be_bytes());
    }

    #[test]
    fn hpsdr_config_validate_rejects_unencodable_sample_rate() {
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: CONTROL_PORT,
            ddc_count: 1,
            sample_rate_hz: 44_100.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        assert!(cfg.validate().is_err());
    }

    /// PR #79 review, round 2, P2: capped at 8 (not 12) pending hardware
    /// confirmation of the general packet's receiver-count field width --
    /// see `HpsdrConfig::validate`'s doc comment for the full reasoning.
    #[test]
    fn hpsdr_config_validate_rejects_more_than_8_receivers() {
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: CONTROL_PORT,
            ddc_count: 1,
            sample_rate_hz: 44_100.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        assert!(cfg.validate().is_err());
    }

    /// MAN-489: two DDCs reading one shared Metis stream must EACH get the
    /// stopped stream's soft report once, promptly (not one at the soft
    /// deadline and its sibling only at the hard failure), resume on the
    /// same session, report a second outage, and still hit the original
    /// hard failure when the outage is permanent.
    #[test]
    fn concurrent_ddcs_each_report_a_stalled_shared_stream_and_re_arm() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        assert_eq!(sources.len(), 2);
        let client_addr = drain_initial_open_packets(&device_socket, 2);

        // Shorten both knobs through the same private fields production
        // fills: the soft episode per member, the hard bound on the
        // shared `Inner`.
        let soft = Duration::from_millis(300);
        let hard = Duration::from_secs(2);
        for src in &mut sources {
            src.stall = StallEpisode::new(soft);
        }
        sources[0].inner.lock().unwrap().hard_stall_after = hard;

        #[derive(Debug)]
        enum Step {
            Delivered,
            Reported(Duration),
            Resumed,
            Failed(String, Duration),
        }
        let (tx, rx) = std::sync::mpsc::channel::<Step>();
        let readers: Vec<_> = sources
            .into_iter()
            .map(|mut src| {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
                    // A: both DDCs deliver from the shared packet.
                    assert!(src.read(&mut buf).unwrap() > 0);
                    tx.send(Step::Delivered).unwrap();
                    // B: the stream stops; each member reports once,
                    // promptly, without losing the session.
                    let started = Instant::now();
                    assert_eq!(src.read(&mut buf).unwrap(), 0);
                    let reported = started.elapsed();
                    assert!(src.take_stalled());
                    assert!(!src.take_stalled());
                    tx.send(Step::Reported(reported)).unwrap();
                    // C: the same session resumes.
                    assert!(src.read(&mut buf).unwrap() > 0);
                    assert!(!src.take_stalled());
                    tx.send(Step::Resumed).unwrap();
                    // D: a permanent outage reports once more, then the
                    // original hard failure still occurs.
                    let started = Instant::now();
                    assert_eq!(src.read(&mut buf).unwrap(), 0);
                    assert!(src.take_stalled());
                    let err = src.read(&mut buf).unwrap_err().to_string();
                    tx.send(Step::Failed(err, started.elapsed())).unwrap();
                })
            })
            .collect();
        drop(tx);

        let pkt = synth_metis_packet(0, 2, |rx| Complex32::new(0.1 * (rx as f32 + 1.0), 0.0));
        let next = |what: &str| rx.recv_timeout(Duration::from_secs(10)).expect(what);
        // A: one packet delivers to both queues.
        device_socket.send_to(&pkt, client_addr).unwrap();
        for _ in 0..2 {
            match next("delivery") {
                Step::Delivered => {}
                other => panic!("expected delivery, got {other:?}"),
            }
        }
        // B: the outage reports to both members inside the bound.
        for _ in 0..2 {
            match next("report") {
                Step::Reported(elapsed) => {
                    assert!(
                        elapsed >= soft.saturating_sub(Duration::from_millis(150))
                            && elapsed < Duration::from_secs(5),
                        "report due near the soft deadline, got {elapsed:?}"
                    );
                }
                other => panic!("expected a report, got {other:?}"),
            }
        }
        // C: one more packet resumes both.
        std::thread::sleep(Duration::from_millis(100));
        device_socket.send_to(&pkt, client_addr).unwrap();
        for _ in 0..2 {
            assert!(matches!(next("resume"), Step::Resumed));
        }
        // D: permanent outage: report, then the hard failure.
        for _ in 0..2 {
            match next("failure") {
                Step::Failed(err, elapsed) => {
                    assert!(err.contains("no data for"), "{err}");
                    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
                }
                other => panic!("expected the hard failure, got {other:?}"),
            }
        }
        for reader in readers {
            reader.join().expect("reader thread must not panic");
        }
    }

    /// MAN-489 phase 5: at production durations (the real
    /// `SOFT_STALL_AFTER` and hard bound, no shortened knob) both active
    /// DDC readers of one radio report a stopped stream inside the
    /// ticket's 5 s bound.
    #[test]
    fn both_ddcs_report_a_stopped_stream_within_the_production_five_second_bound() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let sources = HpsdrDevice::open(cfg).unwrap();
        assert_eq!(sources.len(), 2);
        let client_addr = drain_initial_open_packets(&device_socket, 2);
        let (tx, rx) = std::sync::mpsc::channel::<Option<Duration>>();
        let readers: Vec<_> = sources
            .into_iter()
            .map(|mut src| {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
                    assert!(src.read(&mut buf).unwrap() > 0);
                    tx.send(None).unwrap();
                    let started = Instant::now();
                    assert_eq!(src.read(&mut buf).unwrap(), 0);
                    let reported = started.elapsed();
                    assert!(src.take_stalled());
                    tx.send(Some(reported)).unwrap();
                })
            })
            .collect();
        drop(tx);
        let pkt = synth_metis_packet(0, 2, |rx| Complex32::new(0.1 * (rx as f32 + 1.0), 0.0));
        device_socket.send_to(&pkt, client_addr).unwrap();
        let next = || {
            rx.recv_timeout(Duration::from_secs(10))
                .expect("reader step")
        };
        assert_eq!((next(), next()), (None, None));
        for _ in 0..2 {
            let reported = next().expect("a report");
            assert!(reported < Duration::from_secs(5), "{reported:?}");
        }
        for reader in readers {
            reader.join().expect("reader thread must not panic");
        }
    }

    /// MAN-489 review (Codex P2 on #511): time nobody spent reading -- a
    /// consumer parked while other inputs open (`multi::open_inputs`) --
    /// is not silence. A radio that streamed throughout must still be
    /// readable after a pause longer than the hard bound, with its queued
    /// datagrams intact, instead of being retired as stalled.
    #[test]
    fn a_parked_consumer_does_not_spend_the_hard_stall_budget() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        let mut src = sources.remove(0);
        let client_addr = drain_initial_open_packets(&device_socket, 1);
        let hard = Duration::from_millis(400);
        src.inner.lock().unwrap().hard_stall_after = hard;
        let pkt = synth_metis_packet(0, 1, |_| Complex32::new(0.25, 0.0));
        device_socket.send_to(&pkt, client_addr).unwrap();
        // Nobody reads for longer than the hard bound.
        std::thread::sleep(hard * 2);
        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let n = src
            .read(&mut buf)
            .expect("a parked consumer is not a stalled radio");
        assert!(n > 0);
    }

    /// MAN-489 remediation: the hard stall bound is the old "40
    /// consecutive read timeouts" budget, and *any* arriving datagram --
    /// malformed ones included -- kept that counter from accumulating. Its
    /// time-domain translation must therefore measure from the last
    /// received datagram, not the last valid one: a stream that only ever
    /// sends garbage (the multi-input acceptance fake's start-up mode)
    /// stays tolerated on the same session, as before, until the
    /// `MAX_CONSECUTIVE_MALFORMED` bound owns it. Anchoring on the last
    /// valid packet instead made such a source hard-fail every bound and
    /// reconnect-loop (`multi_input_hpsdr`'s radio-outage acceptance).
    #[test]
    fn a_malformed_only_stream_survives_the_hard_stall_bound() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        let mut src = sources.remove(0);
        let client_addr = drain_initial_open_packets(&device_socket, 1);
        let hard = Duration::from_millis(700);
        src.inner.lock().unwrap().hard_stall_after = hard;

        // The acceptance fake's malformed cadence (one 0xff datagram per
        // 20 ms) for well past the hard bound, then one valid packet.
        let sender = std::thread::spawn(move || {
            for index in 0..100 {
                // Exercise both malformed-content and malformed-length arrivals.
                let packet = [0xFFu8; METIS_PACKET_LEN];
                let len = if index % 2 == 0 { packet.len() } else { 1 };
                let _ = device_socket.send_to(&packet[..len], client_addr);
                std::thread::sleep(Duration::from_millis(20));
            }
            let pkt = synth_metis_packet(0, 1, |_| Complex32::new(0.25, 0.0));
            device_socket.send_to(&pkt, client_addr).unwrap();
        });

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let started = Instant::now();
        let n = src.read(&mut buf).unwrap();
        sender.join().unwrap();
        assert!(
            n > 0,
            "the session must survive to deliver the valid packet"
        );
        assert!(
            started.elapsed() >= hard + hard,
            "the read must have outlasted the hard bound, got {:?}",
            started.elapsed()
        );
        assert!((buf[0].re - 0.25).abs() < 1e-4);
    }

    /// Open a one-DDC session against a loopback "device" socket and
    /// return the source, the device socket and the client's address.
    fn open_single_ddc_for_usable_tests() -> (HpsdrIqSource, StdUdpSocket, std::net::SocketAddr) {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        let src = sources.remove(0);
        let client_addr = drain_initial_open_packets(&device_socket, 1);
        (src, device_socket, client_addr)
    }

    /// MAN-533: a stream that only ever sends malformed datagrams keeps
    /// the silence bound from firing (any datagram resets it) and, before
    /// MAN-533, held `read()` until 10,000 had arrived. The usable-sample
    /// budget now ends it after the window of pumping.
    #[test]
    fn a_malformed_only_stream_ends_in_no_usable_samples_after_the_window() {
        let (mut src, device_socket, client_addr) = open_single_ddc_for_usable_tests();
        let budget = Duration::from_millis(600);
        src.inner.lock().unwrap().usable = UsableSampleBudget::new(budget);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = stop.clone();
        let sender = std::thread::spawn(move || {
            let mut index = 0usize;
            while !stop_sender.load(Ordering::Relaxed) {
                let packet = [0xFFu8; METIS_PACKET_LEN];
                let len = if index.is_multiple_of(2) {
                    packet.len()
                } else {
                    1
                };
                let _ = device_socket.send_to(&packet[..len], client_addr);
                index += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
        });

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let started = Instant::now();
        let err = src
            .read(&mut buf)
            .expect_err("a malformed-only stream must end in an error");
        let took = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        sender.join().unwrap();

        assert!(
            crate::is_no_usable_samples(&err),
            "expected NoUsableSamples, got: {err:#}"
        );
        assert!(
            err.to_string().contains("no usable samples"),
            "unexpected text: {err}"
        );
        assert!(took >= budget, "ended before the window: {took:?}");
        assert!(
            took < Duration::from_millis(1_500),
            "ended too late: {took:?}"
        );
        assert!(src.gap_stats().malformed_packets > 0);
    }

    /// MAN-533 D1: time nobody spent reading is not spent from the usable
    /// budget either -- the twin of
    /// `a_parked_consumer_does_not_spend_the_hard_stall_budget`.
    #[test]
    fn a_parked_consumer_does_not_spend_the_usable_sample_budget() {
        let (mut src, device_socket, client_addr) = open_single_ddc_for_usable_tests();
        let budget = Duration::from_millis(400);
        src.inner.lock().unwrap().usable = UsableSampleBudget::new(budget);
        let pkt = synth_metis_packet(0, 1, |_| Complex32::new(0.25, 0.0));
        device_socket.send_to(&pkt, client_addr).unwrap();
        // Nobody reads for longer than the budget.
        std::thread::sleep(budget * 2);
        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let n = src
            .read(&mut buf)
            .expect("a parked consumer is not a useless stream");
        assert!(n > 0);
    }

    /// MAN-533 D4: the existing silence bound's error carries the shared
    /// type, with its text unchanged.
    #[test]
    fn the_silence_bound_error_is_no_usable_samples() {
        let (mut src, _device_socket, _client_addr) = open_single_ddc_for_usable_tests();
        src.inner.lock().unwrap().hard_stall_after = Duration::from_millis(500);
        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let err = src
            .read(&mut buf)
            .expect_err("a silent device must hit the silence bound");
        assert!(
            err.to_string()
                .contains("HPSDR device stalled: no data for"),
            "unexpected text: {err}"
        );
        assert!(
            crate::is_no_usable_samples(&err),
            "the silence bound must be NoUsableSamples, got: {err:#}"
        );
    }

    #[test]
    fn build_general_cc_never_sets_the_disputed_duplex_bit_at_the_new_8_receiver_ceiling() {
        let cc = build_general_cc(48_000.0, 8).unwrap();
        assert_eq!(
            cc[4] & 0x40,
            0,
            "bit 6 (disputed duplex/count-extension) must never be set at the capped ceiling"
        );
        assert!(build_general_cc(48_000.0, 9).is_err());
    }

    #[test]
    fn config_validate_checks_center_freq_len() {
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: CONTROL_PORT,
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0], // only one, need two
            auto_attenuation: None,
        };
        assert!(cfg.validate().is_err());
    }

    /// PR #79 review, round 1, P2: caught at config-validate time for
    /// every caller (not just `manta-cli`'s own `--hpsdr-freq` parser,
    /// which only rejects non-finite/non-positive values), before any
    /// device is opened.
    #[test]
    fn config_validate_rejects_out_of_range_center_freq() {
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: CONTROL_PORT,
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![u32::MAX as f64 + 1.0],
            auto_attenuation: None,
        };
        assert!(cfg.validate().is_err());
    }

    /// PR #79 review, round 3, P2.
    #[test]
    fn config_validate_rejects_fractional_center_freq() {
        let cfg = HpsdrConfig {
            host: "127.0.0.1".into(),
            port: CONTROL_PORT,
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.5],
            auto_attenuation: None,
        };
        assert!(cfg.validate().is_err());
    }

    /// Loopback integration test: a fake "device" thread sends real
    /// Metis-shaped packets to a bound UDP socket; `HpsdrDevice::open`
    /// connects to it and each returned per-DDC `IqSource::read()` yields
    /// the expected demuxed samples. No external hardware involved.
    #[test]
    fn reads_two_ddcs_from_a_loopback_device() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        assert_eq!(sources.len(), 2);

        // Consume every datagram HpsdrDevice::open sends before returning
        // so none of it gets mistaken for or counted against an IQ packet,
        // then reply with one real IQ packet.
        let client_addr = drain_initial_open_packets(&device_socket, 2);

        let values = [Complex32::new(0.2, -0.3), Complex32::new(-0.4, 0.6)];
        let pkt = synth_metis_packet(0, 2, |rx| values[rx]);
        device_socket.send_to(&pkt, client_addr).unwrap();

        let mut buf0 = vec![Complex32::new(0.0, 0.0); 4096];
        let n0 = sources[0].read(&mut buf0).unwrap();
        assert!(n0 > 0);
        assert!((buf0[0].re - values[0].re).abs() < 1e-4);
        assert!((buf0[0].im - values[0].im).abs() < 1e-4);

        let mut buf1 = vec![Complex32::new(0.0, 0.0); 4096];
        let n1 = sources[1].read(&mut buf1).unwrap();
        assert!(n1 > 0);
        assert!((buf1[0].re - values[1].re).abs() < 1e-4);
        assert!((buf1[0].im - values[1].im).abs() < 1e-4);

        assert_eq!(sources[0].sample_rate(), 192_000.0);
        assert_eq!(sources[0].center_freq_hz(), 14_025_000.0);
        assert_eq!(sources[1].center_freq_hz(), 14_030_000.0);
        assert_eq!(sources[0].gap_stats(), GapStats::default());
    }

    /// MAN-55: `HpsdrDevice::open` succeeding must not be mistaken for
    /// confirmed liveness -- `UdpSocket::connect`/the initial start-command
    /// `send` both require no peer response at all, so a source pointed at
    /// an address nothing is listening on "opens" successfully with zero
    /// evidence anything real is there. `confirmed_live_handle()` must
    /// start false and flip true only once a real Metis packet actually
    /// demuxes -- both DDCs on the same device share one handle (the
    /// underlying flag lives on the shared `Inner`, module docs), so
    /// observing it via a DDC that never itself calls `read()` still
    /// proves the shared state updated correctly, not just the reading
    /// DDC's own local view.
    #[test]
    fn confirmed_live_handle_starts_false_and_flips_true_on_first_valid_packet() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();

        let live0 = sources[0].confirmed_live_handle().expect(
            "HpsdrIqSource must report Some(handle) -- open() alone never confirms liveness",
        );
        let live1 = sources[1]
            .confirmed_live_handle()
            .expect("every DDC on the same device shares the same liveness flag");
        assert!(
            !live0.load(Ordering::Relaxed),
            "must start false immediately after open() -- nothing has responded yet"
        );
        assert!(!live1.load(Ordering::Relaxed));

        let client_addr = drain_initial_open_packets(&device_socket, 2);

        // Still false -- only a genuinely valid Metis packet counts.
        device_socket
            .send_to(&[0xFFu8; METIS_PACKET_LEN], client_addr)
            .unwrap();
        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        // DDC 0's read() drives the shared pump; the malformed packet
        // above is silently discarded (MAN-22) so this call blocks until
        // a real one arrives below -- send it from a second thread so
        // this call doesn't deadlock waiting on a packet the test hasn't
        // sent yet.
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let pkt = synth_metis_packet(0, 2, |_| Complex32::new(0.1, 0.1));
            device_socket.send_to(&pkt, client_addr).unwrap();
        });
        let n = sources[0].read(&mut buf).unwrap();
        sender.join().unwrap();
        assert!(n > 0);

        assert!(
            live0.load(Ordering::Relaxed),
            "must flip true once a valid packet is actually processed"
        );
        assert!(
            live1.load(Ordering::Relaxed),
            "DDC 1's handle must observe the same flip -- it's the same shared flag, \
             even though DDC 1 itself never called read()"
        );
    }

    /// MAN-22 regression: a malformed, truncated, or adversarially-crafted
    /// UDP datagram must not crash or wedge the input pipeline, and the
    /// rejection must be counted rather than silent. Sends a mix of
    /// too-short, too-long, and correct-length-but-bad-sync-bytes datagrams
    /// (the exact shape that used to `bail!` out of `demux_metis_packet`
    /// and kill the whole read via `?` propagation) at a live loopback
    /// `HpsdrDevice`, then confirms the source is still alive and correctly
    /// reads a subsequent genuine packet.
    #[test]
    fn malformed_udp_packets_are_discarded_and_counted_not_fatal() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        assert_eq!(sources.len(), 1);

        // Consume everything open() sends before returning so it isn't
        // mistaken for or counted against a test-injected datagram.
        let client_addr = drain_initial_open_packets(&device_socket, 1);

        // 1. Too short.
        device_socket.send_to(&[0u8; 10], client_addr).unwrap();
        // 2. Too long.
        device_socket
            .send_to(&[0u8; METIS_PACKET_LEN + 50], client_addr)
            .unwrap();
        // 3. Correct length, but adversarial garbage (all 0xFF) -- fails
        //    the USB sync-byte check inside demux_metis_packet, which used
        //    to be fatal via `?`.
        device_socket
            .send_to(&[0xFFu8; METIS_PACKET_LEN], client_addr)
            .unwrap();
        // 4. Correct length, all-zero -- also fails the sync-byte check.
        device_socket
            .send_to(&[0u8; METIS_PACKET_LEN], client_addr)
            .unwrap();

        // Now a genuine packet -- the pipeline must still be able to
        // produce real samples after four malformed/adversarial datagrams.
        let value = Complex32::new(0.42, -0.17);
        let pkt = synth_metis_packet(0, 1, |_| value);
        device_socket.send_to(&pkt, client_addr).unwrap();

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let n = sources[0]
            .read(&mut buf)
            .expect("read must succeed despite preceding malformed packets");
        assert!(n > 0, "expected real samples after malformed packets");
        assert!((buf[0].re - value.re).abs() < 1e-4);
        assert!((buf[0].im - value.im).abs() < 1e-4);

        let stats = sources[0].gap_stats();
        assert_eq!(
            stats.malformed_packets, 4,
            "all four malformed/adversarial datagrams must be counted, not silently dropped"
        );
    }

    /// MAN-56: the counters MAN-22 added must be readable through a shared
    /// handle that survives `manta_engine::listen` taking ownership of the
    /// source -- and readable without taking the packet pump's mutex.
    #[test]
    fn health_counters_handle_observes_malformed_packets_and_matches_gap_stats() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();
        let client_addr = drain_initial_open_packets(&device_socket, 1);

        // Grabbed BEFORE any read, exactly as manta-cli does before handing
        // `src` to listen().
        let counters = sources[0]
            .health_counters()
            .expect("HpsdrIqSource must expose health counters");
        assert_eq!(counters.malformed_packets(), 0);

        device_socket.send_to(&[0u8; 10], client_addr).unwrap();
        device_socket
            .send_to(&[0xFFu8; METIS_PACKET_LEN], client_addr)
            .unwrap();
        let value = Complex32::new(0.42, -0.17);
        let pkt = synth_metis_packet(0, 1, |_| value);
        device_socket.send_to(&pkt, client_addr).unwrap();

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        assert!(sources[0].read(&mut buf).unwrap() > 0);

        assert_eq!(counters.malformed_packets(), 2);
        assert_eq!(
            counters.malformed_packets(),
            sources[0].gap_stats().malformed_packets,
            "the handle and the legacy snapshot getter must never disagree"
        );
    }

    /// A gap applies to every DDC demuxed from the affected packet (module
    /// docs), so every handle from one device must share ONE counter set --
    /// not per-DDC copies that would each undercount.
    #[test]
    fn health_counters_are_shared_across_a_devices_ddc_handles() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let sources = HpsdrDevice::open(cfg).unwrap();
        let a = sources[0].health_counters().unwrap();
        let b = sources[1].health_counters().unwrap();
        a.record_dropped(3);
        assert_eq!(b.dropped_packets(), 3);
        a.record_queue_dropped(7);
        assert_eq!(a.queue_dropped_samples(), 7);
        assert_eq!(b.queue_dropped_samples(), 0);
    }

    /// PR #75 review, round 1, finding 1: a receive buffer sized exactly to
    /// `METIS_PACKET_LEN` can't tell an oversized datagram apart from a
    /// truncated read of it. Craft a datagram whose FIRST `METIS_PACKET_LEN`
    /// bytes are a perfectly valid Metis packet, with extra garbage bytes
    /// appended past that boundary. With the old exactly-sized buffer, this
    /// would truncate on read and be silently ACCEPTED as valid IQ -- the
    /// trailing tampering invisible. It must now be rejected outright as a
    /// length mismatch instead.
    #[test]
    fn an_oversized_datagram_with_a_valid_prefix_is_rejected_not_silently_truncated() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();

        let client_addr = drain_initial_open_packets(&device_socket, 1);

        // A genuinely valid packet, content-wise -- but with 50 extra
        // tampered bytes appended, which a truncating read would silently
        // drop, making this indistinguishable from the clean packet sent
        // right after it.
        let tampered_value = Complex32::new(0.11, 0.22);
        let mut tampered = synth_metis_packet(0, 1, |_| tampered_value);
        tampered.extend_from_slice(&[0xAAu8; 50]);
        assert_eq!(tampered.len(), METIS_PACKET_LEN + 50);
        device_socket.send_to(&tampered, client_addr).unwrap();

        let clean_value = Complex32::new(-0.33, 0.44);
        let clean_pkt = synth_metis_packet(0, 1, |_| clean_value);
        device_socket.send_to(&clean_pkt, client_addr).unwrap();

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let n = sources[0]
            .read(&mut buf)
            .expect("read must succeed via the clean packet");
        assert!(n > 0);
        assert!(
            (buf[0].re - clean_value.re).abs() < 1e-4,
            "must have skipped the tampered/oversized packet's samples entirely, got {:?} \
             (would equal the tampered packet's {:?} if it were silently truncated and accepted)",
            buf[0],
            tampered_value
        );

        assert_eq!(
            sources[0].gap_stats().malformed_packets,
            1,
            "the oversized tampered packet must be counted as malformed, not accepted"
        );
    }

    /// PR #75 review, round 1, finding 2: a continuous flood of
    /// length-correct-but-bad-sync-bytes packets must not loop forever --
    /// `read()` must eventually give up
    /// with a clear error, the same way a silent/stalled device already
    /// does via `MAX_CONSECUTIVE_TIMEOUTS`.
    #[test]
    fn a_sustained_flood_of_malformed_packets_eventually_gives_up_cleanly() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();

        let client_addr = drain_initial_open_packets(&device_socket, 1);

        // A background sender keeps the socket continuously fed rather
        // than one giant up-front burst, which would overflow the OS's UDP
        // receive buffer long before `read()` starts draining it and make
        // the exact malformed count below unreliable. Never sends a single
        // valid packet -- purely a malformed flood.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = stop.clone();
        let sender_socket = device_socket.try_clone().unwrap();
        let sender = std::thread::spawn(move || {
            let garbage = [0xFFu8; METIS_PACKET_LEN];
            while !stop_sender.load(Ordering::Relaxed) {
                let _ = sender_socket.send_to(&garbage, client_addr);
            }
        });

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let err = sources[0].read(&mut buf).expect_err(
            "a sustained malformed flood must eventually surface as a clear error, not hang",
        );

        stop.store(true, Ordering::Relaxed);
        sender.join().unwrap();

        assert!(
            err.to_string().contains("malformed"),
            "expected a malformed-flood stall error, got: {err}"
        );
        // MAN-533 D4: the malformed bound carries the shared type.
        assert!(
            crate::is_no_usable_samples(&err),
            "the malformed bound must be NoUsableSamples, got: {err:#}"
        );
        assert_eq!(
            sources[0].gap_stats().malformed_packets,
            MAX_CONSECUTIVE_MALFORMED as u64,
            "must have counted exactly the bound's worth of malformed packets before giving up"
        );
    }

    /// One USB frame from a C&C packet, decoded into its ADDR and raw
    /// C1-C4 data bytes, for order-independent assertions across a
    /// rotation (test helper only).
    struct DecodedCcFrame {
        addr: u8,
        data: [u8; 4],
    }

    fn decode_cc_frame(frame: &[u8]) -> DecodedCcFrame {
        assert_eq!(
            &frame[0..3],
            &USB_SYNC,
            "every USB frame must have valid sync bytes"
        );
        DecodedCcFrame {
            addr: frame[3] >> 1,
            data: [frame[4], frame[5], frame[6], frame[7]],
        }
    }

    fn decode_cc_packet(pkt: &[u8]) -> [DecodedCcFrame; 2] {
        assert_eq!(
            pkt[2], 0x01,
            "C&C packets are Metis USB-data-packet type 0x01"
        );
        assert_eq!(
            pkt[3], 0x02,
            "C&C packets target endpoint 2 (host -> device)"
        );
        [
            decode_cc_frame(&pkt[METIS_HEADER_LEN..METIS_HEADER_LEN + USB_FRAME_LEN]),
            decode_cc_frame(&pkt[METIS_HEADER_LEN + USB_FRAME_LEN..]),
        ]
    }

    /// PR #79 review, round 2, P1: `HpsdrDevice::open` must send every
    /// C&C setting BEFORE returning any `HpsdrIqSource`, not defer the
    /// first send to the next keepalive tick -- otherwise the device
    /// keeps streaming under stale/default settings while
    /// `manta_engine::listen`'s startup calibration buffer consumes and
    /// misinterprets that data. Drains every packet `open()` sends (the
    /// start command plus enough C&C packets to cover general settings +
    /// both RX frequencies at least once) and asserts each required
    /// setting appears somewhere in that initial burst, correctly
    /// encoded -- order-independent, since the rotation's exact packing
    /// across packets is an implementation detail, not part of the
    /// contract.
    #[test]
    fn open_sends_every_cc_setting_before_returning_any_source() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let _sources = HpsdrDevice::open(cfg).unwrap();

        let mut start_commands = 0;
        let mut frames = Vec::new();
        for _ in 0..initial_open_packet_count(2) {
            let mut buf = [0u8; METIS_PACKET_LEN];
            let (n, _) = device_socket.recv_from(&mut buf).unwrap();
            if buf[2] == 0x04 {
                start_commands += 1;
                continue; // build_start_command's 60-byte packet, not METIS_PACKET_LEN
            }
            assert_eq!(n, METIS_PACKET_LEN, "a C&C packet is a full Metis packet");
            frames.extend(decode_cc_packet(&buf));
        }
        assert_eq!(start_commands, 1, "exactly one start command up front");

        let general = frames
            .iter()
            .find(|f| f.addr == 0x00)
            .expect("general settings (ADDR 0x00) must appear in the initial burst");
        assert_eq!(general.data[0] & 0x03, 0b10, "192 kHz sample rate code");
        assert_eq!(
            (general.data[3] >> 3) & 0x0F,
            1,
            "2 receivers encoded as (2-1)"
        );

        let rx1 = frames
            .iter()
            .find(|f| f.addr == 0x02)
            .expect("RX1 frequency (ADDR 0x02) must appear in the initial burst");
        assert_eq!(u32::from_be_bytes(rx1.data), 14_025_000);

        let rx2 = frames
            .iter()
            .find(|f| f.addr == 0x03)
            .expect("RX2 frequency (ADDR 0x03) must appear in the initial burst");
        assert_eq!(u32::from_be_bytes(rx2.data), 14_030_000);
    }

    /// PR #79 review, round 4, P2: UDP is lossy, so a setting sent only
    /// ONCE in the initial burst could be dropped and never reach the
    /// device before the start command -- each setting must appear
    /// `INITIAL_BURST_REPEATS` times over, so a single lost packet still
    /// leaves it configured via another transmission.
    #[test]
    fn open_repeats_every_cc_setting_for_udp_loss_tolerance() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let _sources = HpsdrDevice::open(cfg).unwrap();

        let mut frames = Vec::new();
        for _ in 0..initial_open_packet_count(2) {
            let mut buf = [0u8; METIS_PACKET_LEN];
            let (n, _) = device_socket.recv_from(&mut buf).unwrap();
            if buf[2] == 0x04 {
                continue; // the (single) start command
            }
            assert_eq!(n, METIS_PACKET_LEN);
            frames.extend(decode_cc_packet(&buf));
        }

        for addr in [0x00u8, 0x02, 0x03] {
            let count = frames.iter().filter(|f| f.addr == addr).count();
            assert!(
                count >= INITIAL_BURST_REPEATS,
                "ADDR {addr:#04x} appeared {count} time(s) in the initial burst, \
                 need at least {INITIAL_BURST_REPEATS} for single-packet-loss tolerance"
            );
        }
    }

    /// PR #79 review, round 3, P1: the start command (which tells the
    /// device to begin queuing/streaming IQ) must be sent AFTER every
    /// initial C&C setting, not before -- round 2's fix only guaranteed
    /// C&C went out before `open()` RETURNED, which the start command
    /// still preceded. A device retaining stale settings from a prior
    /// session could otherwise start producing data under those stale
    /// settings the instant it processes the start command, before it's
    /// processed the C&C packets that follow it.
    #[test]
    fn open_sends_the_start_command_after_every_initial_cc_setting() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let _sources = HpsdrDevice::open(cfg).unwrap();

        for i in 0..initial_open_packet_count(1) {
            let mut buf = [0u8; METIS_PACKET_LEN];
            device_socket.recv_from(&mut buf).unwrap();
            let is_start_command = buf[2] == 0x04;
            if i < initial_open_packet_count(1) - 1 {
                assert!(
                    !is_start_command,
                    "packet {i} must be a C&C packet, not the start command -- \
                     the start command must be last"
                );
            } else {
                assert!(
                    is_start_command,
                    "the LAST packet of the initial burst must be the start command"
                );
            }
        }
    }

    /// The keepalive cadence must keep resending C&C settings AFTER the
    /// initial burst (module docs, "Sending cadence" -- resilience against
    /// UDP loss), not just once at `open()` time. No explicit sleep: the
    /// background thread just blocks on `recv_from` (inheriting
    /// `device_socket`'s read timeout via `try_clone`) until `read()`'s
    /// internal pump loop crosses `KEEPALIVE_INTERVAL` on its own.
    #[test]
    fn keepalive_continues_resending_cc_packets_after_the_initial_burst() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 2,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0, 14_030_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).unwrap();

        // Drain everything open() sends before returning so the sender
        // thread below only matches a KEEPALIVE-triggered C&C packet, not
        // one already sitting in the kernel receive buffer from open()'s
        // own initial send.
        drain_initial_open_packets(&device_socket, 2);

        let sender_socket = device_socket.try_clone().unwrap();
        let sender = std::thread::spawn(move || {
            loop {
                let mut buf = [0u8; METIS_PACKET_LEN];
                let (n, from) = sender_socket
                    .recv_from(&mut buf)
                    .expect("expected a C&C packet within the keepalive window");
                if n == METIS_PACKET_LEN && buf[2] == 0x01 && buf[3] == 0x02 {
                    let pkt = synth_metis_packet(0, 2, |_| Complex32::new(0.1, 0.1));
                    sender_socket.send_to(&pkt, from).unwrap();
                    return buf;
                }
                // Anything else is not the C&C packet -- keep waiting. (MAN-682:
                // the keepalive no longer re-sends the start command.)
            }
        });

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let n = sources[0].read(&mut buf).unwrap();
        assert!(n > 0);
        let cc_pkt = sender.join().unwrap();

        // Content correctness (which setting lands in which frame) is
        // already covered by open_sends_every_cc_setting_before_returning_
        // any_source -- this test only needs to confirm the resend
        // mechanism keeps firing at all, and that whatever it sends is
        // still well-formed.
        let frames = decode_cc_packet(&cc_pkt);
        assert!(
            frames.iter().any(|f| matches!(f.addr, 0x00 | 0x02 | 0x03)),
            "resent C&C packet must carry a recognized setting"
        );
    }

    // ---- MAN-682: the keepalive never restarts a healthy stream ----

    /// A datagram the client sent, classified by its command byte.
    fn is_start_command(d: &[u8]) -> bool {
        d.len() >= 3 && d[..3] == [0xEF, 0xFE, 0x04]
    }

    fn is_cc_packet(d: &[u8]) -> bool {
        d.len() == METIS_PACKET_LEN && d[..4] == [0xEF, 0xFE, 0x01, 0x02]
    }

    /// Scales the keepalive (and the recovery threshold) down so a test
    /// covers many keepalive intervals in a short wall-clock run.
    fn set_keepalive_knobs(src: &HpsdrIqSource, keepalive: Duration, resend_after: Duration) {
        let mut inner = src.inner.lock().unwrap();
        inner.keepalive_interval = keepalive;
        inner.start_resend_after = resend_after;
        inner.start_resend_due = resend_after;
    }

    /// MAN-682 (a): a radio that never stops streaming sees the start
    /// command exactly once -- at open -- however many keepalive intervals
    /// pass, while C&C frames keep feeding its watchdog every interval.
    /// 20 scaled intervals (100 ms each, recovery threshold 500 ms) stand
    /// in for 20 s of production keepalives; packets arrive every ~2 ms,
    /// far inside the threshold. The interval is coarse enough that a
    /// throttled test host (timer coalescing under `taskpolicy -b`) still
    /// sees the cadence.
    #[test]
    fn a_healthy_stream_gets_one_start_and_cc_frames_every_keepalive_interval() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_millis(1)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 96_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut src = HpsdrDevice::open(cfg).unwrap().remove(0);
        let keepalive = Duration::from_millis(100);
        set_keepalive_knobs(&src, keepalive, Duration::from_millis(500));
        let run = Duration::from_millis(2_000);

        let radio = std::thread::spawn(move || {
            let mut starts = 0u32;
            let mut cc = 0u32;
            let mut client = None;
            let mut seq = 0u32;
            let mut buf = [0u8; 2048];
            let end = Instant::now() + run + Duration::from_millis(200);
            while Instant::now() < end {
                // Everything the client sent since the last packet.
                while let Ok((n, from)) = device_socket.recv_from(&mut buf) {
                    client = Some(from);
                    if is_start_command(&buf[..n]) {
                        starts += 1;
                    } else if is_cc_packet(&buf[..n]) {
                        cc += 1;
                    }
                }
                if let Some(to) = client {
                    let pkt = synth_metis_packet(seq, 1, |_| Complex32::new(0.1, 0.1));
                    device_socket.send_to(&pkt, to).unwrap();
                    seq = seq.wrapping_add(1);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            (starts, cc)
        });

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let end = Instant::now() + run;
        while Instant::now() < end {
            src.read(&mut buf).unwrap();
        }
        let (starts, cc) = radio.join().unwrap();
        let resends = src.inner.lock().unwrap().start_resends;
        let initial_cc = (initial_open_packet_count(1) - 1) as u32;
        let keepalive_cc = cc.saturating_sub(initial_cc);
        assert_eq!(
            starts, 1,
            "a healthy stream must see exactly the open's start command"
        );
        assert_eq!(resends, 0, "no recovery start on a healthy stream");
        let intervals = (run.as_millis() / keepalive.as_millis()) as u32;
        // Half the intervals as the floor: scheduling slack on a loaded
        // host, while still proving the C&C cadence is periodic.
        assert!(
            keepalive_cc >= intervals / 2,
            "C&C frames must keep flowing every keepalive interval: \
             {keepalive_cc} keepalive C&C packets over {intervals} intervals"
        );
    }

    /// MAN-682 (b): when the radio really stops streaming, the pump
    /// re-sends the start command once the recovery threshold of silence
    /// has passed (not before), and the stream resumes. The radio here
    /// acts like the Red Pitaya server: silent until it gets a start, then
    /// streams again with its counter back at 0.
    #[test]
    fn a_radio_that_stopped_streaming_gets_a_start_after_the_threshold_and_resumes() {
        let device_socket = StdUdpSocket::bind("127.0.0.1:0").unwrap();
        let device_addr = device_socket.local_addr().unwrap();
        device_socket
            .set_read_timeout(Some(Duration::from_millis(1)))
            .unwrap();
        let cfg = HpsdrConfig {
            host: device_addr.ip().to_string(),
            port: device_addr.port(),
            ddc_count: 1,
            sample_rate_hz: 96_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut src = HpsdrDevice::open(cfg).unwrap().remove(0);
        let resend_after = Duration::from_millis(300);
        set_keepalive_knobs(&src, Duration::from_millis(20), resend_after);

        let radio = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut client = None;
            let mut starts = 0u32;
            let mut seq = 0u32;
            // Phase 1: stream for 200 ms.
            let phase1_end = Instant::now() + Duration::from_millis(200);
            while Instant::now() < phase1_end {
                while let Ok((n, from)) = device_socket.recv_from(&mut buf) {
                    client = Some(from);
                    if is_start_command(&buf[..n]) {
                        starts += 1;
                    }
                }
                if let Some(to) = client {
                    let pkt = synth_metis_packet(seq, 1, |_| Complex32::new(0.1, 0.1));
                    device_socket.send_to(&pkt, to).unwrap();
                    seq += 1;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(starts, 1, "only the open's start while streaming");
            // Phase 2: silent until a start arrives.
            let stopped = Instant::now();
            let deadline = stopped + Duration::from_secs(4);
            let to = loop {
                assert!(Instant::now() < deadline, "no recovery start arrived");
                if let Ok((n, from)) = device_socket.recv_from(&mut buf) {
                    if is_start_command(&buf[..n]) {
                        break from;
                    }
                }
            };
            let silence = stopped.elapsed();
            // Phase 3: a fresh stream, counter from 0, distinct samples.
            for seq in 0..100u32 {
                let pkt = synth_metis_packet(seq, 1, |_| Complex32::new(0.5, 0.5));
                device_socket.send_to(&pkt, to).unwrap();
                std::thread::sleep(Duration::from_millis(2));
            }
            silence
        });

        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut resumed = false;
        while !resumed {
            assert!(Instant::now() < deadline, "the stream never resumed");
            let n = src.read(&mut buf).unwrap();
            resumed = buf[..n].iter().any(|s| (s.re - 0.5).abs() < 1e-3);
        }
        let silence = radio.join().unwrap();
        assert!(
            silence >= resend_after,
            "the recovery start went out after {silence:?}, before the {resend_after:?} threshold"
        );
        let resends = src.inner.lock().unwrap().start_resends;
        assert!(
            resends >= 1,
            "the pump recorded no recovery start: {resends}"
        );
    }

    /// Real, live integration test against actual hardware. #[ignore]'d:
    /// no HPSDR device is reachable in this session (spike doc's "Needs
    /// real hardware" section) — run manually against the volunteer
    /// operator's HL2/Red Pitaya before this driver ships.
    #[test]
    #[ignore]
    fn connects_to_a_real_device_and_streams_iq() {
        let cfg = HpsdrConfig {
            host: "192.168.1.100".into(),
            port: CONTROL_PORT,
            ddc_count: 1,
            sample_rate_hz: 192_000.0,
            center_freq_hz: vec![14_025_000.0],
            auto_attenuation: None,
        };
        let mut sources = HpsdrDevice::open(cfg).expect("connect to a real HPSDR device");
        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        let n = sources[0].read(&mut buf).expect("read real IQ samples");
        assert!(n > 0, "expected real samples from a live device");
    }
    #[test]
    fn demux_metis_packet_never_panics_on_arbitrary_bytes() {
        let mut state: u64 = 0x6870_3173_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        for i in 0..10_000 {
            // Three in four inputs carry the IQ-endpoint header and both USB
            // syncs, so the sample demux runs. The odd-numbered inputs are
            // then resized to any length, so a quarter are cut short with
            // their framing intact as far as it reaches.
            let mut packet: Vec<u8> = (0..METIS_PACKET_LEN).map(|_| next() as u8).collect();
            if i % 4 != 3 {
                packet[..4].copy_from_slice(&METIS_IQ_ENDPOINT_HEADER);
                for frame in 0..USB_FRAMES_PER_PACKET {
                    let at = METIS_HEADER_LEN + frame * USB_FRAME_LEN;
                    packet[at..at + 3].copy_from_slice(&USB_SYNC);
                }
            }
            if i % 2 == 1 {
                packet.resize((next() % 1100) as usize, next() as u8);
            }
            let receivers = (next() % 9) as usize;
            let mut out = vec![Vec::new(); (next() % 10) as usize];
            let _ = demux_metis_packet(&packet, receivers, &mut out);
        }
    }

    #[test]
    fn parse_receiver_capacity_never_panics_on_arbitrary_bytes() {
        let mut state: u64 = 0x6870_3174_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        for i in 0..10_000 {
            // Three in four inputs carry a Hermes-Lite 2 reply header, so
            // the capacity byte is read. The odd-numbered inputs are then
            // resized to any length, so a quarter are cut short with the
            // header intact as far as it reaches.
            let mut reply: Vec<u8> = (0..60).map(|_| next() as u8).collect();
            if i % 4 != 3 {
                reply[..2].copy_from_slice(&[0xef, 0xfe]);
                reply[2] = 2 + (next() % 2) as u8;
                reply[10] = 6;
            }
            if i % 2 == 1 {
                reply.resize((next() % 80) as usize, next() as u8);
            }
            let _ = parse_receiver_capacity(&reply);
        }
    }

    #[test]
    fn metis_seq_tracker_never_panics_on_arbitrary_sequence_numbers() {
        let mut state: u64 = 0x6870_3175_5eed_0001;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as u32
        };
        let mut tracker = MetisSeqTracker::new(96_000.0, 2);
        let mut seq = 0u32;
        for _ in 0..10_000 {
            // Mostly near the last value (in order, a small gap, a repeat),
            // sometimes anywhere, so every branch and the wrap run.
            seq = match next() % 4 {
                0 => next(),
                1 => seq.wrapping_sub(next() % 100),
                _ => seq.wrapping_add(next() % 4),
            };
            let since_last = Duration::from_millis(u64::from(next() % 20_000));
            let _ = tracker.observe(seq, since_last);
            if next() % 1000 == 0 {
                tracker.reset();
            }
        }
    }
}

/// MAN-305 Phase 4: protocol selection in [`open_receiver`], against the
/// loopback [`proto2::fake::FakeP2Radio`] (every port ephemeral).
#[cfg(test)]
mod open_receiver_tests {
    use super::discovery::{protocol1_request, protocol2_request, ProbeTiming};
    use super::proto2::fake::FakeP2Radio;
    use super::proto2::wire;
    use super::*;
    use std::net::SocketAddr;
    use std::thread;

    const MAC: [u8; 6] = [0x00, 0x1C, 0xC0, 0xA2, 0x13, 0x5D];

    fn p1_reply() -> Vec<u8> {
        let mut r = vec![0u8; 60];
        r[0..3].copy_from_slice(&[0xEF, 0xFE, discovery::STATUS_IDLE]);
        r[3..9].copy_from_slice(&MAC);
        r[9] = 73; // firmware
        r[10] = 6; // board: Hermes Lite
        r
    }

    fn p2_reply(status: u8, board: u8) -> Vec<u8> {
        let mut r = vec![0u8; 60];
        r[4] = status;
        r[5..11].copy_from_slice(&MAC);
        r[11] = board;
        r[12] = 39; // protocol version
        r[13] = 21; // firmware
        r[20] = 1; // DDC count
        r
    }

    /// Short probe timings so the tests do not each wait a second.
    fn fast() -> ProbeTiming {
        ProbeTiming {
            tries: 4,
            interval: Duration::from_millis(50),
            window: Duration::from_millis(300),
            grace: Duration::from_millis(60),
        }
    }

    fn is_discovery(d: &[u8]) -> bool {
        d == protocol2_request() || d == protocol1_request()
    }

    fn open(fake: &FakeP2Radio, protocol: HpsdrProtocol, timing: &ProbeTiming) -> OpenedHpsdr {
        open_receiver_with(&fake.cfg(), protocol, timing, Instant::now()).expect("open_receiver")
    }

    /// Wait (up to 1 s) until the fake has logged a datagram on
    /// `base + offset` that `pred` accepts.
    fn wait_for(fake: &FakeP2Radio, offset: u16, pred: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(d) = fake.received(offset).into_iter().find(|d| pred(d)) {
                return d;
            }
            assert!(Instant::now() < deadline, "the fake never saw the datagram");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn auto_selects_protocol_2_when_the_radio_answers_as_protocol_2() {
        let fake = FakeP2Radio::with_discovery(vec![(
            Duration::ZERO,
            p2_reply(discovery::STATUS_IDLE, 5),
        )]);
        let mut opened = open(&fake, HpsdrProtocol::Auto, &fast());
        assert_eq!(opened.protocol, HpsdrProtocol::Two);
        match opened.discovery {
            Discovery::Answered(DiscoveryReply::Protocol2 {
                status,
                board,
                protocol_version,
                firmware,
                ..
            }) => {
                assert_eq!(status, discovery::STATUS_IDLE);
                assert_eq!(board, 5);
                assert_eq!(protocol_version, 39);
                assert_eq!(firmware, 21);
            }
            other => panic!("expected a protocol-2 answer, got {other:?}"),
        }
        // The opened source really is the protocol-2 stream.
        fake.send_iq(0);
        let mut buf = vec![Complex32::new(0.0, 0.0); 4096];
        assert_eq!(opened.source.read(&mut buf).unwrap(), 238);
    }

    #[test]
    fn auto_prefers_protocol_2_when_both_answers_arrive() {
        let fake = FakeP2Radio::with_discovery(vec![
            (Duration::ZERO, p1_reply()),
            (
                Duration::from_millis(20),
                p2_reply(discovery::STATUS_IDLE, 4),
            ),
        ]);
        // A wide grace: the fake's 20 ms gap between replies overran the
        // production 100 ms on a loaded macOS runner (MAN-305). Grace
        // expiry has its own test in discovery.rs.
        let timing = ProbeTiming {
            grace: Duration::from_secs(1),
            ..ProbeTiming::default()
        };
        let opened = open(&fake, HpsdrProtocol::Auto, &timing);
        assert_eq!(opened.protocol, HpsdrProtocol::Two);
        assert!(matches!(
            opened.discovery,
            Discovery::Answered(DiscoveryReply::Protocol2 { board: 4, .. })
        ));
    }

    #[test]
    fn auto_uses_protocol_1_when_only_a_protocol_1_answer_arrives() {
        let fake = FakeP2Radio::with_discovery(vec![(Duration::ZERO, p1_reply())]);
        let opened = open(&fake, HpsdrProtocol::Auto, &fast());
        assert_eq!(opened.protocol, HpsdrProtocol::One);
        assert!(matches!(
            opened.discovery,
            Discovery::Answered(DiscoveryReply::Protocol1 {
                board: 6,
                firmware: 73,
                ..
            })
        ));
        // After discovery, the control port sees protocol 1's C&C burst
        // (`EF FE 01`, 1032 bytes) and no protocol-2 bring-up anywhere.
        let first = wait_for(&fake, 0, |d| !is_discovery(d));
        assert_eq!(first.len(), METIS_PACKET_LEN);
        assert_eq!(first[..3], [0xEF, 0xFE, 0x01]);
        thread::sleep(Duration::from_millis(50));
        for offset in 1..=3 {
            assert!(
                fake.received(offset).is_empty(),
                "protocol-2 datagram on base+{offset}"
            );
        }
    }

    #[test]
    fn auto_open_of_a_protocol_1_radio_leaves_the_handle_unengaged() {
        let fake = FakeP2Radio::with_discovery(vec![(Duration::ZERO, p1_reply())]);
        let handle = Arc::new(AutoAttenuation::new(Box::new(|_| {})));
        let cfg = HpsdrConfig {
            auto_attenuation: Some(handle.clone()),
            ..fake.cfg()
        };
        let opened = open_receiver_with(&cfg, HpsdrProtocol::Auto, &fast(), Instant::now())
            .expect("open_receiver");
        assert_eq!(opened.protocol, HpsdrProtocol::One);
        assert_eq!(handle.snapshot(), None, "protocol 1 never engages");
    }

    #[test]
    fn auto_falls_back_to_protocol_1_after_one_second_of_silence() {
        let fake = FakeP2Radio::start();
        let start = Instant::now();
        let opened = open(&fake, HpsdrProtocol::Auto, &ProbeTiming::default());
        let took = start.elapsed();
        assert_eq!(opened.protocol, HpsdrProtocol::One);
        assert_eq!(opened.discovery, Discovery::NoAnswer);
        assert!(
            took >= Duration::from_secs(1) && took < Duration::from_millis(1500),
            "open took {took:?}"
        );
        // MAN-259: the silent probe is outage, so acquisition starts after it.
        let offset = opened.source.acquisition_start_offset();
        assert!(
            offset >= Duration::from_secs(1) && offset <= took,
            "offset {offset:?}, open took {took:?}"
        );
        let first = wait_for(&fake, 0, |d| !is_discovery(d));
        assert_eq!(first[..3], [0xEF, 0xFE, 0x01]);
    }

    /// A protocol-1 radio that, like gateware which keeps its streaming
    /// state until told to stop, answers discovery as in use from a start
    /// command until a stop command.
    struct StatefulP1Radio {
        port: u16,
        streaming: Arc<AtomicBool>,
        commands: Arc<Mutex<Vec<(bool, SocketAddr)>>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl StatefulP1Radio {
        fn start() -> Self {
            let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            sock.set_read_timeout(Some(Duration::from_millis(10)))
                .unwrap();
            let port = sock.local_addr().unwrap().port();
            let streaming = Arc::new(AtomicBool::new(false));
            let commands = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let handle = {
                let (streaming, commands, stop) =
                    (streaming.clone(), commands.clone(), stop.clone());
                thread::spawn(move || {
                    let mut buf = [0u8; 2048];
                    while !stop.load(Ordering::SeqCst) {
                        let Ok((n, from)) = sock.recv_from(&mut buf) else {
                            continue;
                        };
                        let d = &buf[..n];
                        if d == protocol1_request() {
                            let mut reply = p1_reply();
                            if streaming.load(Ordering::SeqCst) {
                                reply[2] = discovery::STATUS_BUSY;
                            }
                            let _ = sock.send_to(&reply, from);
                        } else if n >= 4 && d[..3] == [0xEF, 0xFE, 0x04] {
                            let run = d[3] & 1 == 1;
                            commands.lock().unwrap().push((run, from));
                            streaming.store(run, Ordering::SeqCst);
                        }
                    }
                })
            };
            Self {
                port,
                streaming,
                commands,
                stop,
                handle: Some(handle),
            }
        }

        fn cfg(&self) -> HpsdrConfig {
            HpsdrConfig {
                host: "127.0.0.1".into(),
                port: self.port,
                ddc_count: 1,
                sample_rate_hz: 192_000.0,
                center_freq_hz: vec![7_030_000.0],
                auto_attenuation: None,
            }
        }

        fn wait_streaming(&self, want: bool) {
            // Harness budget matches MAX_CONSECUTIVE_TIMEOUTS x READ_TIMEOUT, 10 s.
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.streaming.load(Ordering::SeqCst) != want {
                assert!(
                    Instant::now() < deadline,
                    "radio never saw streaming = {want}; commands: {:?}",
                    self.commands.lock().unwrap()
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for StatefulP1Radio {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// MAN-306 (PR #359 review): dropping the lone protocol-1 receiver
    /// stops the radio, so a hostless reconnect's rediscovery finds it
    /// available instead of refusing manta's own dropped session as in use.
    #[test]
    fn dropping_a_lone_protocol_1_receiver_stops_the_radio_for_rediscovery() {
        let radio = StatefulP1Radio::start();
        let dest = [SocketAddr::from(([127, 0, 0, 1], radio.port))];
        let opened = open_receiver_with(&radio.cfg(), HpsdrProtocol::One, &fast(), Instant::now())
            .expect("open_receiver");
        radio.wait_streaming(true);
        // While streaming, discovery reports the radio in use.
        let found = discovery::discover(radio.port, &dest, Duration::from_millis(300)).unwrap();
        assert!(
            found
                .iter()
                .all(|r| r.status == discovery::DiscoveryStatus::InUse),
            "{found:?}"
        );
        drop(opened);
        radio.wait_streaming(false);
        let selected = discovery::select_radio(radio.port, &dest, None)
            .expect("rediscovery after the receiver dropped");
        assert_eq!(selected.status, discovery::DiscoveryStatus::Available);
        let _reopened =
            open_receiver_with(&radio.cfg(), HpsdrProtocol::One, &fast(), Instant::now())
                .expect("reopen");
        radio.wait_streaming(true);
    }

    /// MAN-307: a grouped receiver's drop only detaches its slot; the
    /// group retires the shared session.
    #[test]
    fn dropping_a_grouped_protocol_1_receiver_leaves_the_session_to_its_group() {
        let radio = StatefulP1Radio::start();
        let mut sources = HpsdrDevice::open(radio.cfg()).expect("open");
        radio.wait_streaming(true);
        let session = sources[0].session();
        drop(sources.remove(0));
        thread::sleep(Duration::from_millis(100));
        assert!(
            radio.streaming.load(Ordering::SeqCst),
            "a member drop stopped the radio"
        );
        session.retire();
        radio.wait_streaming(false);
    }

    /// MAN-306: a caller's discovery before the open (`entered` earlier
    /// than this call) is outage, so the offset counts it.
    #[test]
    fn open_receiver_since_counts_time_before_the_call_as_outage() {
        let before = Duration::from_millis(300);
        for protocol in [HpsdrProtocol::One, HpsdrProtocol::Two] {
            let fake = FakeP2Radio::start();
            let entered = Instant::now() - before;
            let start = Instant::now();
            let opened =
                open_receiver_with(&fake.cfg(), protocol, &fast(), entered).expect("open_receiver");
            let took = start.elapsed();
            let offset = opened.source.acquisition_start_offset();
            assert!(
                offset >= before && offset <= before + took,
                "{protocol:?}: offset {offset:?}, open took {took:?}"
            );
        }
    }

    #[test]
    fn auto_refuses_a_busy_protocol_2_radio() {
        // Repeat the same busy answer: one dropped loopback reply must not turn
        // this into a false "no radio" result under Windows runner load.
        let fake = FakeP2Radio::with_discovery(vec![
            (Duration::ZERO, p2_reply(discovery::STATUS_BUSY, 5)),
            (
                Duration::from_millis(5),
                p2_reply(discovery::STATUS_BUSY, 5),
            ),
            (
                Duration::from_millis(5),
                p2_reply(discovery::STATUS_BUSY, 5),
            ),
        ]);
        let err = open_receiver_with(&fake.cfg(), HpsdrProtocol::Auto, &fast(), Instant::now())
            .err()
            .expect("a busy radio is refused under auto");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "HPSDR radio 127.0.0.1:{} answered discovery as openHPSDR protocol 2 but is \
                 already streaming to another program; stop that program, or pass \
                 --hpsdr-protocol 2 to take the radio over",
                fake.base
            )
        );
        // Nothing was started: no bring-up reached the radio.
        thread::sleep(Duration::from_millis(50));
        assert!(fake.received(3).is_empty());
    }

    /// MAN-551: the 2026-10-23 Windows run lost the single busy discovery
    /// reply on loopback, so auto read a busy radio as unanswered. One
    /// dropped reply must not change the verdict; this control fails when
    /// the fake schedules only one busy reply.
    #[test]
    fn auto_refuses_a_busy_protocol_2_radio_after_a_lost_reply() {
        let fake = FakeP2Radio::with_discovery(vec![
            (Duration::ZERO, p2_reply(discovery::STATUS_BUSY, 5)),
            (
                Duration::from_millis(5),
                p2_reply(discovery::STATUS_BUSY, 5),
            ),
            (
                Duration::from_millis(5),
                p2_reply(discovery::STATUS_BUSY, 5),
            ),
        ]);
        fake.drop_first_discovery_reply();
        let err = open_receiver_with(&fake.cfg(), HpsdrProtocol::Auto, &fast(), Instant::now())
            .err()
            .expect("a busy radio is still refused after one lost reply");
        assert!(
            format!("{err:#}").contains("already streaming to another program"),
            "{err:#}"
        );
    }

    #[test]
    fn forced_protocols_send_no_discovery() {
        for protocol in [HpsdrProtocol::One, HpsdrProtocol::Two] {
            let fake = FakeP2Radio::start();
            let opened = open(&fake, protocol, &fast());
            assert_eq!(opened.protocol, protocol);
            assert_eq!(opened.discovery, Discovery::Skipped);
            // Something reached the radio, and none of it was discovery.
            wait_for(&fake, 0, |_| true);
            thread::sleep(Duration::from_millis(50));
            assert!(
                fake.records().iter().all(|r| !is_discovery(&r.1)),
                "{protocol:?} sent a discovery datagram"
            );
        }
    }

    #[test]
    fn forced_protocol_2_uses_bypass_filter_words() {
        let fake = FakeP2Radio::start();
        let _opened = open(&fake, HpsdrProtocol::Two, &fast());
        let hp = wait_for(&fake, 3, |d| {
            d.len() == wire::HIGH_PRIORITY_LEN && d[4] & 1 == 1
        });
        let word = |at: usize| u32::from_be_bytes(hp[at..at + 4].try_into().unwrap());
        assert_eq!(word(1428), 0x2000_0000, "alex1: 6 m/bypass low-pass");
        assert_eq!(
            word(1432),
            0x2000_1000,
            "alex0: bypass high-pass and low-pass"
        );
        let general = wait_for(&fake, 0, |d| d.len() == wire::GENERAL_LEN);
        assert_eq!(general[59], 0x01, "filter board enabled");
    }

    #[test]
    fn discovery_socket_is_closed_before_streaming() {
        let fake = FakeP2Radio::with_discovery(vec![(
            Duration::ZERO,
            p2_reply(discovery::STATUS_IDLE, 5),
        )]);
        let _opened = open(&fake, HpsdrProtocol::Auto, &fast());
        let streaming = fake.wait_for_run();
        let probes: Vec<SocketAddr> = fake
            .records()
            .into_iter()
            .filter(|r| is_discovery(&r.1))
            .map(|r| r.2)
            .collect();
        assert!(!probes.is_empty());
        for probe in probes {
            assert_ne!(
                probe.port(),
                streaming.port(),
                "streaming reused the discovery socket"
            );
        }
        // The discovery socket is gone: its port can be bound again.
        let probe_port = fake
            .records()
            .into_iter()
            .find(|r| is_discovery(&r.1))
            .unwrap()
            .2
            .port();
        assert!(UdpSocket::bind(("127.0.0.1", probe_port)).is_ok());
    }
}
