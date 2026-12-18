use super::*;
use crate::SHUTDOWN_DRAIN_DEADLINE;

/// MAN-453: every recording waits out the rest of one 5 s deadline, then
/// the rest of one 2 s publication grace after it, not a grace each.
#[test]
fn recording_finish_budget_shares_one_grace_after_the_deadline() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let s = std::time::Duration::from_secs;
    assert_eq!(
        recording_finish_budget(deadline, deadline - s(3)),
        (s(3), RECORDING_PUBLICATION_GRACE)
    );
    assert_eq!(
        recording_finish_budget(deadline, deadline + s(1)),
        (s(0), RECORDING_PUBLICATION_GRACE - s(1))
    );
    assert_eq!(
        recording_finish_budget(deadline, deadline + s(9)),
        (s(0), s(0))
    );
}

/// MAN-453: recordings finish inside the client drain, so the grace adds
/// nothing to the stop budget `TimeoutStopSec=60` covers.
#[test]
fn recording_finalization_ends_inside_the_client_drain() {
    assert!(RECORDING_FINISH_TIMEOUT + RECORDING_PUBLICATION_GRACE <= SHUTDOWN_DRAIN_DEADLINE);
}

/// MAN-617 (AC4): a required failure says whether the prefix was saved,
/// and never claims it was when the pair could not be closed.
#[test]
fn required_failure_reports_whether_the_prefix_was_saved() {
    let path = Path::new("./session.cf32");
    let cause = "write failed: File too large (os error 27)";
    assert_eq!(
        required_failure_message(path, cause, &Ok(262_144)),
        "required IQ recording ./session.cf32 stopped: write failed: File too large (os error \
         27). Saved 262144 samples."
    );
    let closed =
        required_failure_message(path, cause, &Err("Permission denied (os error 13)".into()));
    assert_eq!(
        closed,
        "required IQ recording ./session.cf32 stopped: write failed: File too large (os error \
         27). Could not close recording: Permission denied (os error 13)."
    );
    assert!(!closed.contains("Saved"));
    assert_eq!(
        required_failure_message(
            path,
            "could not close recording: Permission denied (os error 13)",
            &Err("Permission denied (os error 13)".into()),
        ),
        "required IQ recording ./session.cf32 stopped: could not close recording: Permission \
         denied (os error 13)."
    );
    // A recovery that fails with the payload's own OS error still says the
    // pair was not closed.
    let same = "No space left on device (os error 28)";
    assert!(
        required_failure_message(path, &format!("write failed: {same}"), &Err(same.into()))
            .ends_with(&format!("Could not close recording: {same}."))
    );
    let err = report_recording(
        path,
        manta_input::RecordingOutcome::RequiredFailure {
            cause: cause.into(),
            closure: Err("Permission denied (os error 13)".into()),
        },
    )
    .unwrap_err();
    assert_eq!(err.to_string(), closed);
}

/// MAN-617 (AC7): the destination check's three wordings.
#[test]
fn a_required_recording_without_a_destination_is_refused() {
    assert!(check_required_destination(false, None, false, None).is_ok());
    assert!(check_required_destination(true, Some(Path::new("s.cf32")), true, None).is_ok());
    assert_eq!(
        check_required_destination(true, None, true, None)
            .unwrap_err()
            .to_string(),
        "--record-required needs an IQ recording destination (--record-iq or input.record_iq)"
    );
    assert_eq!(
        check_required_destination(true, None, false, None)
            .unwrap_err()
            .to_string(),
        "input.record_required needs an IQ recording destination (input.record_iq or \
         --record-iq)"
    );
    assert_eq!(
        check_required_destination(true, None, false, Some("west"))
            .unwrap_err()
            .to_string(),
        "input \"west\": record_required needs record_iq"
    );
}

/// MAN-634 (AC9): the finished line gains `, M samples lost` exactly when
/// the recording's marked loss is nonzero, and no other outcome line
/// changes.
#[test]
fn the_finished_line_reports_lost_samples_only_when_nonzero() {
    let path = Path::new("/data/manta-rec/20261217/rp20m_20.cf32");
    assert_eq!(
        finished_line(path, 337_056_000, 0),
        "recording finished: /data/manta-rec/20261217/rp20m_20.cf32, 337056000 samples"
    );
    assert_eq!(
        finished_line(path, 337_056_000, 7_584_000),
        "recording finished: /data/manta-rec/20261217/rp20m_20.cf32, 337056000 samples, \
         7584000 samples lost"
    );
    // A quiet recording reports Ok; a marked loss still does (the loss is
    // in the line, not an error).
    assert!(report_recording(
        path,
        manta_input::RecordingOutcome::Finished {
            path: path.to_path_buf(),
            samples: 100,
            reason: manta_input::EndReason::Stopped,
            lost_samples: 0,
        }
    )
    .is_ok());
    // Backpressure keeps its existing failure line.
    let err = report_recording(
        path,
        manta_input::RecordingOutcome::Finished {
            path: path.to_path_buf(),
            samples: 100,
            reason: manta_input::EndReason::Backpressure,
            lost_samples: 7,
        },
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "IQ recording /data/manta-rec/20261217/rp20m_20.cf32 holds only the first 100 samples: \
         the writer fell behind"
    );
}
