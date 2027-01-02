use super::*;
use crate::test_support::*;
use std::path::PathBuf;

#[test]
fn epoch_for_replay_path_rejects_a_pre_unix_epoch_mtime() {
    // Regression (round-8 review): a Unix filesystem can represent an
    // mtime before 1970 (rare, but real). Left unvalidated, that
    // SystemTime would stamp spots at 1970 instead of their real time,
    // so it needs a clear error at startup.
    let f = write_temp_file(b"pre-epoch mtime fixture");
    let pre_epoch = std::time::SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(1);
    // Windows requires FILE_WRITE_ATTRIBUTES on the handle to call
    // SetFileTime; a read-only `File::open` handle (as used previously)
    // fails with PermissionDenied there regardless of the target time
    // value -- open with write access instead.
    std::fs::OpenOptions::new()
        .write(true)
        .open(f.path())
        .unwrap()
        .set_modified(pre_epoch)
        .expect("this platform must support setting mtime for the test to be meaningful");

    let result = epoch_for_replay_path(f.path());
    assert!(
        result.is_err(),
        "a pre-1970 mtime must be rejected at startup, not deferred to a later panic"
    );
}

#[test]
fn resolve_epoch_ignores_replay_epoch_for_a_live_session() {
    // Regression (round-8 review): --replay-epoch's own doc comment
    // says "ignored for a live source," but the old match applied it
    // unconditionally on `Some(secs)` regardless of `replay_path`. A
    // live session given the flag would then publish spots with a
    // fabricated historical timestamp AND derive its session_nonce
    // from that same fixed value instead of a fresh nanosecond-
    // precision now -- breaking the "two live sessions started within
    // the same wall-clock second don't collide" guarantee entirely,
    // since every live start with the same flag value would collide.
    let before = std::time::SystemTime::now();
    let epoch = resolve_epoch(None, Some(1_751_635_200)).unwrap();
    let after = std::time::SystemTime::now();
    assert!(
        epoch >= before && epoch <= after,
        "a live session (no replay_path) must ignore --replay-epoch and use now(), got {epoch:?}"
    );
}

#[test]
fn resolve_epoch_prefers_an_explicit_replay_epoch_over_file_mtime() {
    // --replay-epoch must win even when a replay path is also given --
    // it's the escape hatch for exactly the case where mtime isn't
    // trustworthy (a copy/download that didn't preserve it).
    let f = write_temp_file(b"resolve_epoch fixture");
    let explicit =
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_751_635_200);
    assert_eq!(
        resolve_epoch(Some(f.path()), Some(1_751_635_200)).unwrap(),
        explicit
    );
}

#[test]
fn resolve_epoch_falls_back_to_file_mtime_for_replay_without_an_explicit_epoch() {
    let f = write_temp_file(b"resolve_epoch fixture");
    assert_eq!(
        resolve_epoch(Some(f.path()), None).unwrap(),
        epoch_for_replay_path(f.path()).unwrap()
    );
}

/// MAN-309: a manta IQ recording pair in `dir`, `gap` its one gap.
fn native_pair(dir: &Path, name: &str, start_secs: i64, gap: u64) -> PathBuf {
    use manta_input::recording_format::MetadataRecord;
    let path = dir.join(name);
    std::fs::write(&path, [0u8; 80]).unwrap();
    let header = manta_input::RecordingHeader {
        schema: "manta-iq.v1".into(),
        sample_format: "cf32_le".into(),
        sample_rate_hz: 48_000.0,
        center_freq_hz: 14_000_000.0,
        start_unix_seconds: start_secs,
        start_nanoseconds: 500,
        rf_passband_hz: [-24_000.0, 24_000.0],
        trusted_band_hz: None,
        analytic_guard_hz: 0.0,
        iq_swapped: false,
        input: None,
        band: None,
        chunk: None,
    };
    let meta = MetadataRecord::Header(header).to_line()
        + &MetadataRecord::Gap {
            before_sample: 5,
            missing_samples: gap,
            spliced: false,
        }
        .to_line()
        + &MetadataRecord::End {
            sample_count: 10,
            reason: manta_input::EndReason::Stopped,
        }
        .to_line();
    std::fs::write(manta_input::metadata_path(&path), meta).unwrap();
    path
}

#[test]
fn ftx_epoch_preserves_live_acquisition_before_startup_finishes() {
    let opened = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_792_407_602);
    let acquired = opened - std::time::Duration::from_millis(1500);
    assert_eq!(
        resolve_ftx_epoch(&LiveSourceSpec::AudioDevice(None), Some(123), acquired).unwrap(),
        acquired
    );
}

#[test]
fn ftx_epoch_uses_each_native_input_and_keeps_live_time_in_a_mixed_session() {
    let dir = tempfile::tempdir().unwrap();
    let acquired = std::time::SystemTime::now();
    for (name, seconds) in [("a.cf32", 1_792_407_600), ("b.cf32", 1_792_407_615)] {
        let path = native_pair(dir.path(), name, seconds, 0);
        let spec = LiveSourceSpec::File {
            path,
            source_iq: true,
            raw: None,
        };
        assert_eq!(
            resolve_ftx_epoch(&spec, None, acquired).unwrap(),
            std::time::UNIX_EPOCH + std::time::Duration::new(seconds as u64, 500)
        );
    }
    assert_eq!(
        resolve_ftx_epoch(&LiveSourceSpec::AudioDevice(None), None, acquired).unwrap(),
        acquired
    );
}

#[test]
fn a_native_recording_replays_at_its_recorded_start_not_its_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let rec = native_pair(dir.path(), "a.cf32", 1_792_407_600, 7);
    let recorded = std::time::UNIX_EPOCH + std::time::Duration::new(1_792_407_600, 500);
    assert_eq!(resolve_epoch(Some(&rec), None).unwrap(), recorded);
    // --replay-epoch still wins.
    assert_eq!(
        resolve_epoch(Some(&rec), Some(1_751_635_200)).unwrap(),
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_751_635_200)
    );
    // A pre-1970 recorded start is refused, as a pre-1970 mtime is.
    let old = native_pair(dir.path(), "old.cf32", -5, 7);
    assert!(
        format!("{:#}", resolve_epoch(Some(&old), None).unwrap_err())
            .contains("1969-12-31T23:59:55Z (Unix -5)")
    );
}

#[test]
fn a_native_recordings_nonce_covers_its_metadata_but_not_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let a = native_pair(dir.path(), "a.cf32", 1_792_407_600, 7);
    let renamed = native_pair(dir.path(), "renamed.cf32", 1_792_407_600, 7);
    let other_gap = native_pair(dir.path(), "gap.cf32", 1_792_407_600, 8);
    let other_start = native_pair(dir.path(), "start.cf32", 1_792_407_601, 7);
    let nonce = session_nonce_for_replay_path(&a).unwrap();
    assert_eq!(session_nonce_for_replay_path(&renamed).unwrap(), nonce);
    assert_ne!(session_nonce_for_replay_path(&other_gap).unwrap(), nonce);
    assert_ne!(session_nonce_for_replay_path(&other_start).unwrap(), nonce);
    // A plain file's nonce is still its bytes' hash alone.
    let plain = dir.path().join("plain.cf32");
    std::fs::write(&plain, [0u8; 80]).unwrap();
    assert_eq!(
        session_nonce_for_replay_path(&plain).unwrap(),
        u128::from(fnv1a_bytes(0xcbf29ce484222325, &[0u8; 80]))
    );
    assert_ne!(session_nonce_for_replay_path(&plain).unwrap(), nonce);
}

/// MAN-309: copying a recording pair and touching its mtime keeps the
/// server's epoch and spot identity; how the capture ended (the end
/// reason) and the metadata's formatting are not part of the identity.
#[test]
fn a_copied_recording_with_a_new_mtime_keeps_its_epoch_and_nonce() {
    let dir = tempfile::tempdir().unwrap();
    let a = native_pair(dir.path(), "a.cf32", 1_792_407_600, 7);
    let copy = dir.path().join("copy.cf32");
    std::fs::copy(&a, &copy).unwrap();
    std::fs::copy(
        manta_input::metadata_path(&a),
        manta_input::metadata_path(&copy),
    )
    .unwrap();
    let touched = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    for p in [copy.clone(), manta_input::metadata_path(&copy)] {
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(touched)
            .unwrap();
    }
    assert_eq!(
        std::fs::metadata(&copy).unwrap().modified().unwrap(),
        touched
    );
    assert_eq!(
        resolve_epoch(Some(&copy), None).unwrap(),
        resolve_epoch(Some(&a), None).unwrap()
    );
    let nonce = session_nonce_for_replay_path(&a).unwrap();
    assert_eq!(session_nonce_for_replay_path(&copy).unwrap(), nonce);

    // Same samples, start and gaps, but ended `eof` and written with
    // the keys spaced out: the same recording.
    let meta = manta_input::metadata_path(&copy);
    let text = std::fs::read_to_string(&meta)
        .unwrap()
        .replace("\"stopped\"", "\"eof\"")
        .replace("\":", "\": ");
    std::fs::write(&meta, text).unwrap();
    assert_eq!(
        manta_input::read_recording_summary(&copy).unwrap().reason,
        Some(manta_input::EndReason::Eof)
    );
    assert_eq!(session_nonce_for_replay_path(&copy).unwrap(), nonce);
}

#[test]
fn resolve_epoch_is_now_for_a_live_session_with_no_replay_path() {
    let before = std::time::SystemTime::now();
    let epoch = resolve_epoch(None, None).unwrap();
    let after = std::time::SystemTime::now();
    assert!(epoch >= before && epoch <= after);
}

#[test]
fn epoch_for_replay_path_is_a_real_deterministic_timestamp() {
    // Regression (round-6 review): the epoch fed into SpotBus (and
    // from there into every JSON `timestamp`/RBN Zulu field) must be
    // BOTH a genuine wall-clock instant (not a content-hash reinterpreted
    // as nanoseconds, which produced dates spanning 1970-2554) AND
    // stable across reruns of the same replay file (a fresh
    // SystemTime::now() every run broke reproducible replay output,
    // the specific regression this round's finding flagged). A file's
    // own mtime satisfies both: it's a real filesystem fact, and it
    // doesn't change between two reads of the same untouched file.
    let f = write_temp_file(b"replay epoch fixture");
    let a = epoch_for_replay_path(f.path()).unwrap();
    let b = epoch_for_replay_path(f.path()).unwrap();
    assert_eq!(a, b, "must be stable across reruns of the same file");

    let now = std::time::SystemTime::now();
    let drift = now
        .duration_since(a)
        .or_else(|_| a.duration_since(now))
        .unwrap();
    assert!(
        drift < std::time::Duration::from_secs(60),
        "must be a genuine near-present timestamp, not a fabricated far date; drift was {drift:?}"
    );
}

#[test]
fn session_nonce_for_replay_path_matches_the_published_fnv_1a_algorithm() {
    // Regression (round-12 review): std::collections::hash_map::
    // DefaultHasher's algorithm is explicitly documented as
    // UNSPECIFIED across Rust releases, so the same replay file could
    // hash differently across builds/toolchains -- and this value
    // feeds every JSON spot `id`. FNV-1a-64 is a small, independently
    // published, versioned algorithm with no dependency on any std or
    // compiler internals: `hash = (hash XOR byte) * FNV_PRIME`,
    // starting from the published offset basis. Recomputed here from
    // the same published constants via a separate expression (not
    // just self-consistency) to pin the implementation against the
    // actual formula, catching e.g. an accidentally swapped
    // XOR/multiply order or wrong constant.
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let expected_empty = OFFSET_BASIS as u128;
    let expected_a = (OFFSET_BASIS ^ 0x61u64).wrapping_mul(PRIME) as u128;
    let expected_ab =
        (((OFFSET_BASIS ^ 0x61u64).wrapping_mul(PRIME) ^ 0x62u64).wrapping_mul(PRIME)) as u128;

    assert_eq!(
        session_nonce_for_replay_path(write_temp_file(b"").path()).unwrap(),
        expected_empty
    );
    assert_eq!(
        session_nonce_for_replay_path(write_temp_file(b"a").path()).unwrap(),
        expected_a
    );
    assert_eq!(
        session_nonce_for_replay_path(write_temp_file(b"ab").path()).unwrap(),
        expected_ab
    );
}

#[test]
fn session_nonce_for_replay_path_is_deterministic_for_the_same_content() {
    let f = write_temp_file(b"same recording bytes");
    assert_eq!(
        session_nonce_for_replay_path(f.path()).unwrap(),
        session_nonce_for_replay_path(f.path()).unwrap()
    );
}

#[test]
fn session_nonce_for_replay_path_is_stable_across_different_paths_for_the_same_content() {
    // The exact bug this fix exists to prevent: the same recording,
    // re-read from a different path (a rename, a different mount, a
    // different checkout) must derive the SAME replay session nonce.
    let a = write_temp_file(b"identical recording bytes");
    let b = write_temp_file(b"identical recording bytes");
    assert_eq!(
        session_nonce_for_replay_path(a.path()).unwrap(),
        session_nonce_for_replay_path(b.path()).unwrap(),
        "the same content at two different paths must derive the same nonce"
    );
}

#[test]
fn session_nonce_for_replay_path_differs_across_different_recordings() {
    let a =
        session_nonce_for_replay_path(write_temp_file(b"contest-weekend bytes").path()).unwrap();
    let b =
        session_nonce_for_replay_path(write_temp_file(b"quiet-weeknight bytes").path()).unwrap();
    assert_ne!(
        a, b,
        "two different recordings must not collide on the same replay session nonce"
    );
}

/// MAN-632: a named pipe is a live stream; a regular file is not.
#[cfg(unix)]
#[test]
fn a_named_pipe_is_a_live_stream_and_a_regular_file_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("iq.fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    assert!(is_live_stream_path(&fifo));
    let file = write_temp_file(b"recording");
    assert!(!is_live_stream_path(file.path()));
    assert!(!is_live_stream_path(&dir.path().join("missing")));
}

/// MAN-632: hashing a pipe for a replay identity would block forever
/// waiting for an end the stream never has; it is refused at once instead.
#[cfg(unix)]
#[test]
fn a_named_pipe_has_no_replay_identity() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("iq.fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let err = session_nonce_for_replay_path(&fifo)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a recording"), "{err}");
}

#[test]
fn a_native_recording_that_starts_after_2100_is_refused_naming_its_start() {
    let dir = tempfile::tempdir().unwrap();
    let bound = native_pair(dir.path(), "bound.cf32", 4_102_444_800, 0);
    assert_eq!(
        resolve_epoch(Some(&bound), None).unwrap(),
        std::time::UNIX_EPOCH + std::time::Duration::new(4_102_444_800, 500)
    );
    for (name, secs, date) in [
        ("one.cf32", 4_102_444_801, "2100-01-01T00:00:01Z"),
        ("far.cf32", 253_402_300_799, "9999-12-31T23:59:59Z"),
        ("max.cf32", i64::MAX, "292277026596-12-04T15:30:07Z"),
    ] {
        let rec = native_pair(dir.path(), name, secs, 0);
        let err = format!("{:#}", resolve_epoch(Some(&rec), None).unwrap_err());
        assert!(
            err.contains(name)
                && err.contains("records a start time of")
                && err.contains(date)
                && err.contains(&format!("Unix {secs}")),
            "{err}"
        );
        assert_eq!(
            format!(
                "{:#}",
                cw_replay_epoch(&rec, None, true, "file").unwrap_err()
            ),
            err
        );
        if name == "far.cf32" {
            assert_eq!(
                resolve_epoch(Some(&rec), Some(1_751_635_200)).unwrap(),
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_751_635_200)
            );
        }
    }
}

/// MAN-625 (AC9): an unfinished recording's nonce covers only what it
/// replays (whole frames, gaps inside them), so it equals its finalized
/// equivalent's; a retained gap still changes it, and MAN-791's start check
/// reads the partial sidecar.
#[test]
fn an_unfinished_recording_hashes_only_its_replayable_prefix() {
    use manta_input::recording_format::MetadataRecord;
    let dir = tempfile::tempdir().unwrap();
    let unfinished = |name: &str, start: i64, gap: u64| {
        let finished = native_pair(dir.path(), name, start, gap);
        let meta = manta_input::metadata_path(&finished);
        let text = std::fs::read_to_string(&meta).unwrap();
        let end = text.lines().last().unwrap().len() + 1;
        let kept = &text[..text.len() - end];
        let extra = MetadataRecord::Gap {
            before_sample: 11,
            missing_samples: 3,
            spliced: false,
        }
        .to_line();
        std::fs::write(
            manta_input::partial_metadata_path(&finished),
            format!("{kept}{extra}{{\"type\":\"gap\",\"bef"),
        )
        .unwrap();
        std::fs::remove_file(&meta).unwrap();
        let mut payload = std::fs::read(&finished).unwrap();
        payload.extend_from_slice(&[1, 2, 3, 4, 5]);
        std::fs::write(&finished, payload).unwrap();
        finished
    };
    let control = native_pair(dir.path(), "control.cf32", 1_792_407_600, 7);
    let partial = unfinished("partial.cf32", 1_792_407_600, 7);
    assert_eq!(
        manta_input::read_recording_summary(&partial)
            .unwrap()
            .reason,
        None
    );
    let nonce = session_nonce_for_replay_path(&control).unwrap();
    assert_eq!(session_nonce_for_replay_path(&partial).unwrap(), nonce);
    let other_gap = unfinished("other.cf32", 1_792_407_600, 8);
    assert_ne!(session_nonce_for_replay_path(&other_gap).unwrap(), nonce);
    // MAN-791: the recorded start is checked in the partial sidecar too.
    let late = unfinished("late.cf32", MAX_REPLAY_EPOCH_SECS + 1, 7);
    let err = format!("{:#}", check_recorded_start(&late, i64::MIN).unwrap_err());
    assert!(err.contains("pass --replay-epoch explicitly"), "{err}");
}

#[test]
fn replay_nonce_keeps_the_source_snapshot_when_the_recording_grows() {
    use manta_input::recording_format::MetadataRecord;
    use std::io::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let control = native_pair(dir.path(), "control.cf32", 1_792_407_600, 7);
    let growing = native_pair(dir.path(), "growing.cf32", 1_792_407_600, 7);
    let final_meta = manta_input::metadata_path(&growing);
    let partial_meta = manta_input::partial_metadata_path(&growing);
    let meta = std::fs::read_to_string(&final_meta).unwrap();
    let (prefix, _) = meta.trim_end_matches('\n').rsplit_once('\n').unwrap();
    std::fs::write(&partial_meta, format!("{prefix}\n")).unwrap();
    std::fs::remove_file(final_meta).unwrap();

    let (mut source, nonce) =
        manta_input::open_iq_file_inspecting_recording(&growing, Default::default(), |metadata| {
            // The writer advances after validation pins the source's prefix.
            let gap = MetadataRecord::Gap {
                before_sample: 11,
                missing_samples: 3,
                spliced: false,
            };
            std::fs::OpenOptions::new()
                .append(true)
                .open(&partial_meta)?
                .write_all(gap.to_line().as_bytes())?;
            std::fs::OpenOptions::new()
                .append(true)
                .open(&growing)?
                .write_all(&[0u8; 16])?;
            session_nonce_for_recording(&growing, metadata)
        })
        .unwrap();

    let expected_nonce = session_nonce_for_replay_path(&control).unwrap();
    assert_eq!(nonce, Some(expected_nonce));
    assert_ne!(
        session_nonce_for_replay_path(&growing).unwrap(),
        expected_nonce
    );
    let mut buf = [Default::default(); 16];
    assert_eq!(source.read(&mut buf).unwrap(), 5);
    assert_eq!(source.read(&mut buf).unwrap(), 5);
    assert_eq!(source.take_discontinuity(), Some(7));
    assert_eq!(source.read(&mut buf).unwrap(), 0);
    assert_eq!(source.take_discontinuity(), None);
}
