//! MAN-734: the NCDXF/IARU International Beacon Project, in one place.
//!
//! The roster is the 18 stations of
//! <https://www.ncdxf.org/beacon/beaconlocations.html>; the bands, the
//! 3-minute cycle and the 10-second slots are those of
//! <https://www.ncdxf.org/beacon/beaconschedule.html>. 4U1UN starts each
//! cycle on 14.100 MHz, and each higher band runs one slot later. The
//! keying constants are the beacon controller's
//! (<https://www.ncdxf.org/beacon/beaconcontroller.html>): the call at a
//! 54 ms dot, a word space, then four one-second dashes at 100, 10, 1 and
//! 0.1 W separated by letter spaces.
//!
//! RBN's feed labels a spot of a roster member `NCDXF B` (MAN-94); the
//! server's label, the band plan, `manta calibrate`'s beacon references and
//! `manta beacons` all read this module, so there is no second copy.

use manta_decode::tree::pattern_for;

/// The 18 beacons, in schedule order. A member stays listed while it is off
/// the air; the list changes only when the network does.
pub const ROSTER: [&str; 18] = [
    "4U1UN", "VE8AT", "W6WX", "KH6RS", "ZL6B", "VK6RBP", "JA2IGY", "RR9O", "VR2B", "4S7B", "ZS6DN",
    "5Z4B", "4X6TU", "OH2B", "CS3B", "LU4AA", "OA4B", "YV5B",
];

/// One of the five beacon bands.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BeaconBand {
    /// The band's name, as the band plan writes it (`"20m"`).
    pub band: &'static str,
    /// The beacon frequency, Hz.
    pub freq_hz: f64,
}

/// The five beacon frequencies, in schedule order (lowest first).
pub const BANDS: [BeaconBand; 5] = [
    BeaconBand {
        band: "20m",
        freq_hz: 14_100_000.0,
    },
    BeaconBand {
        band: "17m",
        freq_hz: 18_110_000.0,
    },
    BeaconBand {
        band: "15m",
        freq_hz: 21_150_000.0,
    },
    BeaconBand {
        band: "12m",
        freq_hz: 24_930_000.0,
    },
    BeaconBand {
        band: "10m",
        freq_hz: 28_200_000.0,
    },
];

/// The schedule repeats every 3 minutes, counted from each UTC 3-minute mark.
pub const CYCLE_S: u32 = 180;
/// Each beacon transmits for one 10-second slot per band per cycle.
pub const SLOT_S: u32 = 10;
/// One code element (dot), seconds.
pub const DOT_S: f64 = 0.054;
/// The space after the call, in dots.
pub const WORD_SPACE_DOTS: u32 = 7;
/// The space between the dashes, in dots.
pub const LETTER_SPACE_DOTS: u32 = 3;
/// Each power dash lasts one second.
pub const DASH_S: f64 = 1.0;
/// The power of each dash, watts, in the order they are sent.
pub const DASH_WATTS: [f64; 4] = [100.0, 10.0, 1.0, 0.1];

/// Seconds into the cycle at which `beacon` (a [`ROSTER`] index) starts on
/// `band` (a [`BANDS`] index).
pub const fn slot_start_s(beacon: usize, band: usize) -> u32 {
    (((beacon + band) % ROSTER.len()) as u32) * SLOT_S
}

/// The [`ROSTER`] index of the beacon that holds `slot` (0 to 17) on `band`.
/// The inverse of [`slot_start_s`].
pub const fn beacon_in_slot(band: usize, slot: usize) -> usize {
    let n = ROSTER.len();
    (slot % n + n - band % n) % n
}

/// The [`ROSTER`] index of `call`, matched exactly: a portable or suffixed
/// form of a member's call is not a member.
pub fn roster_index(call: &str) -> Option<usize> {
    ROSTER.iter().position(|c| *c == call)
}

/// Whether `call` is exactly one of the [`ROSTER`] calls.
pub fn is_member(call: &str) -> bool {
    roster_index(call).is_some()
}

/// Keyed length of one character, in dots: dot 1, dash 3, 1 between elements.
fn char_dots(c: char) -> Option<u32> {
    let pattern = pattern_for(c)?;
    let elements: u32 = pattern.chars().map(|e| if e == '-' { 3 } else { 1 }).sum();
    Some(elements + pattern.len() as u32 - 1)
}

/// Keyed length of `call`, in dots, from its first mark to the end of its
/// last: characters plus a 3-dot space between them. `None` when a
/// character has no Morse code.
pub fn keyed_dots(call: &str) -> Option<u32> {
    let mut total = 0u32;
    let mut count = 0u32;
    for c in call.chars() {
        total += char_dots(c)?;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Some(total + (count - 1) * LETTER_SPACE_DOTS)
}

/// Keyed length of `call`'s first character, in dots.
pub fn first_char_dots(call: &str) -> Option<u32> {
    char_dots(call.chars().next()?)
}

/// Seconds from the start of the call to the start of the first (100 W)
/// dash: the keyed call plus the word space.
pub fn first_dash_offset_s(call: &str) -> Option<f64> {
    Some(f64::from(keyed_dots(call)? + WORD_SPACE_DOTS) * DOT_S)
}

/// Seconds from one dash's start to the next: a dash plus a letter space.
pub fn dash_pitch_s() -> f64 {
    DASH_S + f64::from(LETTER_SPACE_DOTS) * DOT_S
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The published schedule, start seconds into the cycle, per call, in
    /// band order 20m, 17m, 15m, 12m, 10m.
    const TABLE: [(&str, [u32; 5]); 18] = [
        ("4U1UN", [0, 10, 20, 30, 40]),
        ("VE8AT", [10, 20, 30, 40, 50]),
        ("W6WX", [20, 30, 40, 50, 60]),
        ("KH6RS", [30, 40, 50, 60, 70]),
        ("ZL6B", [40, 50, 60, 70, 80]),
        ("VK6RBP", [50, 60, 70, 80, 90]),
        ("JA2IGY", [60, 70, 80, 90, 100]),
        ("RR9O", [70, 80, 90, 100, 110]),
        ("VR2B", [80, 90, 100, 110, 120]),
        ("4S7B", [90, 100, 110, 120, 130]),
        ("ZS6DN", [100, 110, 120, 130, 140]),
        ("5Z4B", [110, 120, 130, 140, 150]),
        ("4X6TU", [120, 130, 140, 150, 160]),
        ("OH2B", [130, 140, 150, 160, 170]),
        ("CS3B", [140, 150, 160, 170, 0]),
        ("LU4AA", [150, 160, 170, 0, 10]),
        ("OA4B", [160, 170, 0, 10, 20]),
        ("YV5B", [170, 0, 10, 20, 30]),
    ];

    #[test]
    fn schedule_matches_the_published_table() {
        for (i, (call, starts)) in TABLE.iter().enumerate() {
            assert_eq!(ROSTER[i], *call);
            for (k, start) in starts.iter().enumerate() {
                assert_eq!(slot_start_s(i, k), *start, "{call} band {k}");
                let slot = (*start / SLOT_S) as usize;
                assert_eq!(beacon_in_slot(k, slot), i, "{call} band {k}");
            }
        }
        for k in 0..BANDS.len() {
            for slot in 0..(CYCLE_S / SLOT_S) as usize {
                let b = beacon_in_slot(k, slot);
                assert_eq!(slot_start_s(b, k), slot as u32 * SLOT_S);
            }
        }
    }

    #[test]
    fn roster_and_bands_are_the_published_ones() {
        assert_eq!(
            ROSTER,
            [
                "4U1UN", "VE8AT", "W6WX", "KH6RS", "ZL6B", "VK6RBP", "JA2IGY", "RR9O", "VR2B",
                "4S7B", "ZS6DN", "5Z4B", "4X6TU", "OH2B", "CS3B", "LU4AA", "OA4B", "YV5B"
            ]
        );
        let bands: Vec<(&str, f64)> = BANDS.iter().map(|b| (b.band, b.freq_hz)).collect();
        assert_eq!(
            bands,
            vec![
                ("20m", 14_100_000.0),
                ("17m", 18_110_000.0),
                ("15m", 21_150_000.0),
                ("12m", 24_930_000.0),
                ("10m", 28_200_000.0),
            ]
        );
        assert_eq!(CYCLE_S, ROSTER.len() as u32 * SLOT_S);
    }

    #[test]
    fn keyed_lengths_use_the_54_ms_dot() {
        assert_eq!(keyed_dots("4U1UN"), Some(59));
        assert_eq!(keyed_dots("VE8AT"), Some(45));
        assert_eq!(keyed_dots("JA2IGY"), Some(73));
        assert_eq!(first_char_dots("4U1UN"), Some(11));
        let mut longest = (0.0f64, "");
        for call in ROSTER {
            let train = first_dash_offset_s(call).unwrap()
                + 4.0 * DASH_S
                + 3.0 * f64::from(LETTER_SPACE_DOTS) * DOT_S;
            assert!(train <= f64::from(SLOT_S), "{call}: {train}");
            if train > longest.0 {
                longest = (train, call);
            }
        }
        assert_eq!(longest.1, "JA2IGY");
        assert!((longest.0 - 8.806).abs() < 1e-9, "{}", longest.0);
        assert!((dash_pitch_s() - 1.162).abs() < 1e-12);
        assert_eq!(roster_index("W6WX"), Some(2));
        assert_eq!(roster_index("W6WX/P"), None);
        assert!(is_member("YV5B"));
        assert!(!is_member("4U1UNX"));
    }
}
