//! Common HF digital-mode dial frequencies. This is a CW spawn policy,
//! not a transmit band plan. Each USB dial starts a half-open 3000 Hz window.

// Pinned WSJT-X and JS8Call defaults; provenance and policy in
// docs/DECISIONS/2026-10-19-man311-digital-window-exclusions.md.
// Rows: 160, 80, 60, 40, 30, 20, 17, 15, 12, 10 m. Columns: FT8, FT4, WSPR, JS8.
const DIALS_HZ: [[Option<u32>; 4]; 10] = [
    [Some(1_840_000), None, Some(1_836_600), Some(1_842_000)],
    [
        Some(3_573_000),
        Some(3_575_000),
        Some(3_568_600),
        Some(3_578_000),
    ],
    [Some(5_357_000), Some(5_357_000), None, None],
    [
        Some(7_074_000),
        Some(7_047_500),
        Some(7_038_600),
        Some(7_078_000),
    ],
    [
        Some(10_136_000),
        Some(10_140_000),
        Some(10_138_700),
        Some(10_130_000),
    ],
    [
        Some(14_074_000),
        Some(14_080_000),
        Some(14_095_600),
        Some(14_078_000),
    ],
    [
        Some(18_100_000),
        Some(18_104_000),
        Some(18_104_600),
        Some(18_104_000),
    ],
    [
        Some(21_074_000),
        Some(21_140_000),
        Some(21_094_600),
        Some(21_078_000),
    ],
    [
        Some(24_915_000),
        Some(24_919_000),
        Some(24_924_600),
        Some(24_922_000),
    ],
    [
        Some(28_074_000),
        Some(28_180_000),
        Some(28_124_600),
        Some(28_078_000),
    ],
];

/// MAN-611: WSPR transmits only in audio 1400-1600 Hz above its dial, so
/// its window is those 200 Hz, not 3000 (the full window hid 7.040, the
/// 40 m QRP CW calling frequency, and contest CW around it).
const WSPR_AUDIO_HZ: (f64, f64) = (1400.0, 1600.0);

/// MAN-611: FT4 dials inside the CW contest segment. A CQ WW CW recording
/// lost 9 of one reference skimmer's spotted calls in 7.0475-7.0505 MHz
/// alone; CW is not masked there. The FT4 decoder still uses these dials.
const FT4_INSIDE_CW_HZ: [u32; 2] = [3_575_000, 7_047_500];

/// The half-open CW-spawn veto windows: [dial, dial + 3000) for FT8, FT4
/// and JS8, the WSPR audio band for WSPR, minus `FT4_INSIDE_CW_HZ`.
fn veto_windows() -> impl Iterator<Item = (f64, f64)> {
    DIALS_HZ.iter().flat_map(|row| {
        row.iter().enumerate().filter_map(|(column, dial)| {
            let dial = (*dial)?;
            let start = f64::from(dial);
            match column {
                1 if FT4_INSIDE_CW_HZ.contains(&dial) => None,
                2 => Some((start + WSPR_AUDIO_HZ.0, start + WSPR_AUDIO_HZ.1)),
                _ => Some((start, start + 3000.0)),
            }
        })
    })
}

/// Membership of the union of the CW-spawn veto windows
/// (`veto_windows`). Called only while constructing a receiver's channel
/// mask.
pub(crate) fn contains(freq_hz: f64) -> bool {
    veto_windows().any(|(start, end)| (start..end).contains(&freq_hz))
}

/// The dials of one table column (0 FT8, 1 FT4, 2 WSPR, 3 JS8), low band
/// first, skipping bands without one. MAN-323 reads the FT8 and FT4 columns.
pub(crate) fn dials(column: usize) -> impl Iterator<Item = u32> {
    DIALS_HZ.iter().filter_map(move |row| row[column])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digital_window_dials_match_the_pinned_defaults() {
        // Rows are 160, 80, 60, 40, 30, 20, 17, 15, 12 and 10 metres;
        // columns are FT8, FT4, WSPR and JS8, all in integer Hz.
        assert_eq!(
            DIALS_HZ,
            [
                [Some(1_840_000), None, Some(1_836_600), Some(1_842_000)],
                [
                    Some(3_573_000),
                    Some(3_575_000),
                    Some(3_568_600),
                    Some(3_578_000)
                ],
                [Some(5_357_000), Some(5_357_000), None, None],
                [
                    Some(7_074_000),
                    Some(7_047_500),
                    Some(7_038_600),
                    Some(7_078_000)
                ],
                [
                    Some(10_136_000),
                    Some(10_140_000),
                    Some(10_138_700),
                    Some(10_130_000)
                ],
                [
                    Some(14_074_000),
                    Some(14_080_000),
                    Some(14_095_600),
                    Some(14_078_000)
                ],
                [
                    Some(18_100_000),
                    Some(18_104_000),
                    Some(18_104_600),
                    Some(18_104_000)
                ],
                [
                    Some(21_074_000),
                    Some(21_140_000),
                    Some(21_094_600),
                    Some(21_078_000)
                ],
                [
                    Some(24_915_000),
                    Some(24_919_000),
                    Some(24_924_600),
                    Some(24_922_000)
                ],
                [
                    Some(28_074_000),
                    Some(28_180_000),
                    Some(28_124_600),
                    Some(28_078_000)
                ],
            ]
        );
        for (column, dial) in DIALS_HZ
            .iter()
            .flat_map(|row| row.iter().copied().enumerate())
            .filter_map(|(c, d)| Some((c, d?)))
        {
            if column == 2 || (column == 1 && FT4_INSIDE_CW_HZ.contains(&dial)) {
                continue;
            }
            assert!(contains(f64::from(dial)), "start {dial}");
            assert!(contains(f64::from(dial) + 2999.999), "end {dial}");
        }
    }

    /// MAN-611: WSPR vetoes only its 200 Hz audio band; 7.040 MHz (the
    /// 40 m QRP CW calling frequency) and the rest of the old window are
    /// open to CW.
    #[test]
    fn wspr_vetoes_only_its_audio_band() {
        assert!(!contains(7_038_600.0));
        assert!(!contains(7_039_999.999));
        assert!(contains(7_040_000.0));
        assert!(contains(7_040_199.999));
        assert!(!contains(7_040_200.0));
        assert!(!contains(7_041_000.0));
        assert!(contains(14_097_000.0));
        assert!(!contains(14_096_000.0));
    }

    /// MAN-611: 40 m and 80 m FT4 sit inside contest CW and are not vetoed;
    /// the FT4 decoder's dial list keeps them, and other bands' FT4 windows
    /// still veto.
    #[test]
    fn ft4_inside_the_cw_segment_is_not_vetoed() {
        for freq in [7_047_500.0, 7_049_000.0, 7_050_499.0, 3_576_000.0] {
            assert!(!contains(freq), "{freq}");
        }
        assert!(dials(1).any(|d| d == 7_047_500));
        assert!(dials(1).any(|d| d == 3_575_000));
        assert!(contains(10_141_000.0));
        // 80 m JS8 (3.578) overlaps the old FT4 window and still vetoes.
        assert!(contains(3_578_500.0));
    }

    #[test]
    fn digital_window_boundaries_and_overlaps() {
        // Isolated 20 m FT8 window.
        assert!(!contains(14_073_999.999));
        assert!(contains(14_074_000.0));
        assert!(contains(14_074_500.0));
        assert!(contains(14_076_999.999));
        assert!(!contains(14_077_000.0));
        // JS8 and FT4 overlap. JS8's endpoint is still inside FT4.
        assert!(contains(14_078_000.0));
        assert!(contains(14_081_000.0));
        assert!(contains(14_082_999.999));
        assert!(!contains(14_083_000.0));
        for freq in [0.0, 1_800_000.0, 14_050_000.0, 50_313_000.0, f64::NAN] {
            assert!(!contains(freq), "outside table: {freq}");
        }
    }
}
