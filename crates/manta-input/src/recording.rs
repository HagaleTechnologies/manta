//! Recording the IQ a source delivers while it is decoded (MAN-309).
//!
//! `RecordingSource` wraps the source handed to the engine and passes every
//! read, error, property and discontinuity through unchanged. A copy of each
//! read is gathered into 4096-frame blocks through a non-blocking queue
//! bounded at 16 MiB of payload (a short block is charged as 64 frames) to
//! one writer thread per recording, which alone touches the files.
//! A full queue stops the recording (the file keeps a contiguous prefix) and
//! never makes the decoder wait; a write failure stops it too. Neither
//! becomes a source error. `RecordingHandle` reports the outcome.

use crate::recording_format::{
    metadata_path, partial_metadata_path, ChunkInfo, EndReason, MetadataRecord, RecordingHeader,
};
use crate::{InputHealthCounters, IqSource};
use anyhow::Result;
use num_complex::Complex32;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Frames per queued block.
pub const RECORDING_BLOCK_FRAMES: usize = 4096;
/// Payload bytes the queue may hold per recording.
pub const RECORDING_QUEUE_BYTES: usize = 16 * 1024 * 1024;
/// The least a queued message is charged, in frames: it bounds the number
/// of queued messages, and so their bookkeeping, for any block size.
const MIN_CHARGED_FRAMES: usize = 64;

/// MAN-617: how a `RecordingOutcome::RequiredFailure` cause begins when the
/// failure was the metadata or its publication itself, so the close error
/// is the cause and is said once.
pub const CLOSE_FAILURE: &str = "could not close recording";

/// Called once, from whichever thread sees it, when a recording stops early.
pub type RecordingNotice = Box<dyn Fn(&str) + Send + Sync>;

/// How a recording ended, as `RecordingHandle::finish` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingOutcome {
    /// The pair was published: payload plus final metadata. `lost_samples`
    /// is the recording's marked loss total, breaks and splices together
    /// (MAN-634).
    Finished {
        path: PathBuf,
        samples: u64,
        reason: EndReason,
        lost_samples: u64,
    },
    /// The recording failed; the message says why.
    Failed(String),
    /// The writer did not finish within the deadline. The final metadata
    /// is not published and will not be, unless publication had begun and
    /// itself outlasted the grace (MAN-453); completion is unconfirmed.
    TimedOut(PathBuf),
    /// MAN-617: a required recording could not continue and asked the run
    /// to stop. `cause` says why; `closure` is the samples saved when the
    /// pair was closed at the last complete frame and published, or why it
    /// could not be (the partial metadata then keeps its name).
    RequiredFailure {
        cause: String,
        closure: std::result::Result<u64, String>,
    },
}

/// One gap the recording carries (MAN-634): a break closes a replay's
/// tracks at the hole, a splice advances its sample clock over a short
/// (under 0.5 s) loss without closing them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GapReport {
    /// A short loss the source spliced over: `spliced: true` in the
    /// metadata, replayed through `take_missing_samples`.
    Splice(u64),
    /// A break: a discontinuity (0.5 s or more), or a stall's zero-length
    /// gap. Today's record, byte-identical when the count is what it was.
    Break(u64),
}

impl GapReport {
    /// The missing-sample count, whichever kind this is.
    fn count(self) -> u64 {
        match self {
            GapReport::Splice(n) | GapReport::Break(n) => n,
        }
    }
}

/// Two gap reports for one position become one record: a break subsumes a
/// splice at the same sample, exactly as the engine treats them (MAN-634).
fn merge_gap(a: Option<GapReport>, b: Option<GapReport>) -> Option<GapReport> {
    match (a, b) {
        (None, None) => None,
        (one, None) | (None, one) => one,
        (Some(a), Some(b)) => Some(match (a, b) {
            (GapReport::Splice(x), GapReport::Splice(y)) => GapReport::Splice(x + y),
            (GapReport::Splice(x), GapReport::Break(y))
            | (GapReport::Break(y), GapReport::Splice(x)) => GapReport::Break(x + y),
            (GapReport::Break(x), GapReport::Break(y)) => GapReport::Break(x + y),
        }),
    }
}

enum Msg {
    Block {
        gap: Option<GapReport>,
        samples: Vec<Complex32>,
    },
    TerminalGap(GapReport),
}

impl Msg {
    /// What this message counts against `RECORDING_QUEUE_BYTES` while
    /// queued.
    fn charge(&self) -> usize {
        let frames = match self {
            Msg::Block { samples, .. } => samples.len(),
            Msg::TerminalGap(_) => 0,
        };
        frames.max(MIN_CHARGED_FRAMES) * 8
    }
}

const REASON_STOPPED: u8 = 0;
const REASON_EOF: u8 = 1;
const REASON_BACKPRESSURE: u8 = 2;

// `Shared::state` (MAN-453): `finish` and the writer each move it once,
// with a compare-exchange, so exactly one decides whether the pair is
// published.
/// The writer has not begun publishing, and `finish` is still waiting.
const PENDING: u8 = 0;
/// The writer has claimed publication; `finish` waits for it.
const PUBLISHING: u8 = 1;
/// The writer's outcome is final and on its way to `finish`.
const SETTLED: u8 = 2;
/// `finish` reported `TimedOut`: the writer publishes nothing it has not
/// begun and reports nothing.
const CANCELLED: u8 = 3;

struct Shared {
    sender: Mutex<Option<Sender<Msg>>>,
    /// The charge of every message sent and not yet written.
    queued: AtomicUsize,
    #[cfg(test)]
    sent_blocks: AtomicUsize,
    reason: AtomicU8,
    /// `PENDING`, `PUBLISHING`, `SETTLED` or `CANCELLED`.
    state: AtomicU8,
    /// The writer's outcome, stored before it moves `state` to `SETTLED`,
    /// so `finish` has it even while the writer's warning blocks.
    outcome: Mutex<Option<RecordingOutcome>>,
    notified: AtomicBool,
    notice: Option<RecordingNotice>,
    /// MAN-617: the run's stop flag, for a required recording only.
    stop: Option<Arc<AtomicBool>>,
    path: PathBuf,
}

impl Shared {
    fn close(&self) {
        if let Ok(mut sender) = self.sender.lock() {
            sender.take();
        }
    }

    /// MAN-617: asks the run to stop, when the recording is required.
    fn request_stop(&self) {
        if let Some(stop) = &self.stop {
            stop.store(true, Ordering::Release);
        }
    }

    /// Reports `msg` once across the producer and the writer.
    fn notify(&self, msg: &str) {
        if !self.notified.swap(true, Ordering::AcqRel) {
            if let Some(notice) = &self.notice {
                notice(msg);
            }
        }
    }
}

/// The wrapper the engine reads through; see the module docs.
pub struct RecordingSource<S: ?Sized> {
    inner: Box<S>,
    shared: Arc<Shared>,
    pending_gap: Option<u64>,
    /// MAN-634: a spliced loss taken from the inner source, pending for
    /// `take_missing_samples()` exactly as `pending_gap` is for
    /// `take_discontinuity()`.
    pending_missing: Option<u64>,
    /// MAN-201: the inner source reported a stall, pending for
    /// `take_stalled()`.
    stalled: bool,
    stop: Option<Arc<AtomicBool>>,
    held: Vec<Complex32>,
    held_gap: Option<GapReport>,
}

/// The completion side of a recording, kept outside the source.
pub struct RecordingHandle {
    path: PathBuf,
    shared: Arc<Shared>,
    done: Receiver<RecordingOutcome>,
}

/// Starts recording `inner` to `path` (payload) and `PATH.meta.jsonl`, with
/// sample zero at `start`. Never overwrites: fails when the payload, the
/// metadata or its partial marker already exists. `notice` hears the one
/// early-stop warning, if any.
pub fn start_recording<S: IqSource + ?Sized>(
    inner: Box<S>,
    path: &Path,
    start: std::time::SystemTime,
    notice: Option<RecordingNotice>,
) -> Result<(RecordingSource<S>, RecordingHandle)> {
    start_recording_with(inner, path, start, notice, None, spawn_writer)
}

/// MAN-617: `start_recording` for a run that must not outlive its
/// recording. A payload write failure or a full queue sets `stop`; after a
/// write failure the writer drops what it buffered, cuts the payload at its
/// last complete frame, ends the metadata there as `stopped` and publishes
/// the pair, and `finish` reports `RecordingOutcome::RequiredFailure`, as
/// for a metadata or publication failure. A full queue still finishes as
/// `Finished` with `EndReason::Backpressure`. The returned source labels
/// an end of input after `stop` as `stopped`.
pub fn start_required_recording<S: IqSource + ?Sized>(
    inner: Box<S>,
    path: &Path,
    start: std::time::SystemTime,
    notice: Option<RecordingNotice>,
    stop: Arc<AtomicBool>,
) -> Result<(RecordingSource<S>, RecordingHandle)> {
    let (rec, handle) =
        start_recording_with(inner, path, start, notice, Some(stop.clone()), spawn_writer)?;
    Ok((rec.with_stop_flag(stop), handle))
}

fn start_recording_with<S: IqSource + ?Sized>(
    inner: Box<S>,
    path: &Path,
    start: std::time::SystemTime,
    notice: Option<RecordingNotice>,
    stop: Option<Arc<AtomicBool>>,
    spawn: SpawnWriter,
) -> Result<(RecordingSource<S>, RecordingHandle)> {
    let header = RecordingHeader::for_source(&*inner, start);
    start_file_recording(inner, path, header, notice, stop, spawn)
}

fn start_file_recording<S: IqSource + ?Sized>(
    inner: Box<S>,
    path: &Path,
    header: RecordingHeader,
    notice: Option<RecordingNotice>,
    stop: Option<Arc<AtomicBool>>,
    spawn: SpawnWriter,
) -> Result<(RecordingSource<S>, RecordingHandle)> {
    let meta = metadata_path(path);
    let partial = partial_metadata_path(path);
    if path.exists() {
        anyhow::bail!(
            "IQ recording destination already exists: {}",
            path.display()
        );
    }
    if meta.exists() || partial.exists() {
        anyhow::bail!(
            "IQ recording destination already exists: {}",
            if meta.exists() { &meta } else { &partial }.display()
        );
    }
    let create = |p: &Path| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(p)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    anyhow::anyhow!("IQ recording destination already exists: {}", p.display())
                } else {
                    anyhow::Error::new(e).context(format!("create IQ recording {}", p.display()))
                }
            })
    };
    let payload = create(path)?;
    let meta_file = match create(&partial) {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
    };
    let publish_path = path.to_path_buf();
    let publish: Publish = Box::new(move || publish_metadata(&publish_path));
    let payload = std::io::BufWriter::with_capacity(1 << 20, payload);
    let (payload, required): (Box<dyn Write + Send>, _) = match stop {
        None => (Box::new(payload), None),
        Some(stop) => {
            let (sink, required) = required_file_sinks(payload, path, stop);
            (sink, Some(required))
        }
    };
    start_with_sinks(
        inner,
        path,
        header,
        payload,
        Box::new(std::io::BufWriter::new(meta_file)),
        publish,
        notice,
        required,
        spawn,
    )
    .inspect_err(|_| {
        // The writer never ran: both files are this call's (`create_new`
        // above), still empty, and closed, since the refused spawn dropped
        // the task that owned them.
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::remove_file(path);
    })
}

type Publish = Box<dyn FnOnce() -> std::io::Result<()> + Send>;

/// MAN-617: closes a required recording's files at the last complete frame
/// and returns the samples kept; a seam, as `Publish` is.
type Recover = Box<dyn FnOnce() -> std::io::Result<u64> + Send>;

/// MAN-617: what a required recording's writer needs beyond an optional
/// one's.
struct Required {
    stop: Arc<AtomicBool>,
    /// Drops the payload's buffered bytes unwritten, so closing the sink
    /// cannot retry the write that failed.
    discard_payload: Box<dyn FnOnce() + Send>,
    recover: Recover,
}

/// MAN-617: a buffered sink whose buffer `Required::discard_payload` can
/// drop through a shared handle; writes after that fail.
struct DiscardableSink<W: Write>(Arc<Mutex<Option<std::io::BufWriter<W>>>>);

impl<W: Write> Write for DiscardableSink<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(w) => w.write(buf),
            None => Err(std::io::Error::other(
                "the IQ recording payload was discarded",
            )),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_mut().map_or(Ok(()), |w| w.flush())
    }
}

/// MAN-617: the payload sink and recovery steps of a required recording at
/// `path` whose payload is written through `payload`.
fn required_file_sinks<W: Write + Send + 'static>(
    payload: std::io::BufWriter<W>,
    path: &Path,
    stop: Arc<AtomicBool>,
) -> (Box<dyn Write + Send>, Required) {
    let cell = Arc::new(Mutex::new(Some(payload)));
    let discard = cell.clone();
    let recover_path = path.to_path_buf();
    (
        Box::new(DiscardableSink(cell)),
        Required {
            stop,
            discard_payload: Box::new(move || {
                let taken = discard.lock().unwrap_or_else(|e| e.into_inner()).take();
                // `into_parts` hands back the unwritten bytes instead of
                // writing them, as dropping a `BufWriter` would.
                drop(taken.map(std::io::BufWriter::into_parts));
            }),
            recover: Box::new(move || recover_pair(&recover_path)),
        },
    )
}

/// MAN-617: cuts the payload at `path` to its last complete cf32 frame,
/// keeps the partial metadata's header and the gaps at or before that
/// frame count, and appends an `end` record (`stopped`) there. Returns the
/// samples kept. The metadata keeps its partial name: publication is the
/// caller's claim.
fn recover_pair(path: &Path) -> std::io::Result<u64> {
    use std::io::{Seek, SeekFrom};
    let frame = crate::raw::RawIqFormat::Cf32.frame_bytes() as u64;
    let payload = std::fs::OpenOptions::new().write(true).open(path)?;
    let len = payload.metadata()?.len();
    let samples = len / frame;
    if len % frame != 0 {
        payload.set_len(samples * frame)?;
    }
    drop(payload);
    let partial = partial_metadata_path(path);
    let mut meta = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&partial)?;
    let keep = crate::recording_format::recoverable_metadata_len(
        &mut std::io::BufReader::new(&meta),
        samples,
        &partial,
    )
    .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
    meta.set_len(keep)?;
    // The reader above may have moved the cursor past the kept lines.
    meta.seek(SeekFrom::Start(keep))?;
    let end = MetadataRecord::End {
        sample_count: samples,
        reason: EndReason::Stopped,
    };
    meta.write_all(end.to_line().as_bytes())?;
    meta.flush()?;
    Ok(samples)
}

/// The writer's work, handed to `SpawnWriter`.
type WriterTask = Box<dyn FnOnce() + Send>;

/// Starts the writer thread: a parameter so a test can refuse it
/// (MAN-453), as `Publish` lets a test fail publication.
type SpawnWriter = fn(WriterTask) -> std::io::Result<()>;

fn spawn_writer(task: WriterTask) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("manta-iq-recorder".into())
        .spawn(task)
        .map(drop)
}

/// Renames `PATH.meta.jsonl.partial` to `PATH.meta.jsonl` without replacing
/// an existing file: a hard link fails on an existing target.
fn publish_metadata(path: &Path) -> std::io::Result<()> {
    let partial = partial_metadata_path(path);
    let meta = metadata_path(path);
    match std::fs::hard_link(&partial, &meta) {
        Ok(()) => std::fs::remove_file(&partial),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        // A filesystem without hard links: check, then rename.
        Err(_) if !meta.exists() => std::fs::rename(&partial, &meta),
        Err(e) => Err(e),
    }
}

// The sinks, publication and spawn steps are seams the tests replace.
#[allow(clippy::too_many_arguments)]
fn start_with_sinks<S: IqSource + ?Sized>(
    inner: Box<S>,
    path: &Path,
    header: RecordingHeader,
    payload: Box<dyn Write + Send>,
    meta: Box<dyn Write + Send>,
    publish: Publish,
    notice: Option<RecordingNotice>,
    required: Option<Required>,
    spawn: SpawnWriter,
) -> Result<(RecordingSource<S>, RecordingHandle)> {
    let (tx, rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        sender: Mutex::new(Some(tx)),
        queued: AtomicUsize::new(0),
        #[cfg(test)]
        sent_blocks: AtomicUsize::new(0),
        reason: AtomicU8::new(REASON_STOPPED),
        state: AtomicU8::new(PENDING),
        outcome: Mutex::new(None),
        notified: AtomicBool::new(false),
        notice,
        stop: required.as_ref().map(|r| r.stop.clone()),
        path: path.to_path_buf(),
    });
    let worker_shared = shared.clone();
    let worker_path = path.to_path_buf();
    let task: WriterTask = Box::new(move || {
        let outcome = write_recording(
            &worker_path,
            header,
            rx,
            payload,
            meta,
            publish,
            &worker_shared,
            required,
        );
        if let Ok(mut slot) = worker_shared.outcome.lock() {
            *slot = Some(outcome.clone());
        }
        // Settled unless `finish` gave up first; only a settled failure is
        // reported, since a timed-out `finish` has already said "unconfirmed".
        let settled = worker_shared
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |s| {
                (s != CANCELLED).then_some(SETTLED)
            })
            .is_ok();
        if let (true, RecordingOutcome::Failed(msg)) = (settled, &outcome) {
            worker_shared.notify(msg);
        }
        let _ = done_tx.send(outcome);
    });
    spawn(task).map_err(|e| {
        anyhow::Error::new(e).context(format!(
            "cannot start the IQ recording writer for {}",
            path.display()
        ))
    })?;
    Ok((
        RecordingSource {
            inner,
            shared: shared.clone(),
            pending_gap: None,
            pending_missing: None,
            stalled: false,
            stop: None,
            held: Vec::with_capacity(RECORDING_BLOCK_FRAMES),
            held_gap: None,
        },
        RecordingHandle {
            path: path.to_path_buf(),
            shared,
            done: done_rx,
        },
    ))
}

/// Which file a writer step failed on (MAN-617): a required recording
/// recovers a prefix only after a payload fault.
enum Fault {
    Payload(std::io::Error),
    Sidecar(std::io::Error),
}

/// Writes the header, every queued block and the final records; returns
/// the samples written, the end reason and the marked loss total (breaks
/// and splices together, MAN-634).
fn write_stream(
    header: RecordingHeader,
    rx: &Receiver<Msg>,
    payload: &mut Box<dyn Write + Send>,
    meta: &mut Box<dyn Write + Send>,
    shared: &Shared,
) -> std::result::Result<(u64, EndReason, u64), Fault> {
    // MAN-625: the header reaches the OS before any payload is written, so
    // a process killed mid-recording leaves a readable partial sidecar.
    meta.write_all(MetadataRecord::Header(header).to_line().as_bytes())
        .and_then(|()| meta.flush())
        .map_err(Fault::Sidecar)?;
    let mut samples: u64 = 0;
    let mut lost_samples: u64 = 0;
    // A gap is held until the next block or the end so that two gaps at one
    // position become one record.
    let mut pending: Option<GapReport> = None;
    let mut bytes = Vec::with_capacity(RECORDING_BLOCK_FRAMES * 8);
    // Checked: an overflowing sum fails the recording, not the decoder.
    let add_gap = |pending: &mut Option<GapReport>, g: GapReport| {
        let sum = pending
            .map_or(0, GapReport::count)
            .checked_add(g.count())
            .ok_or_else(|| {
                Fault::Sidecar(std::io::Error::other(
                    "input gaps overflow the sample clock",
                ))
            })?;
        *pending = match merge_gap(pending.take(), Some(g)) {
            Some(report) => {
                debug_assert_eq!(report.count(), sum);
                Some(report)
            }
            // merge_gap(Some(g), _) is always Some.
            None => unreachable!("one side of the merge is always Some"),
        };
        Ok(())
    };
    let flush_gap = |pending: &mut Option<GapReport>,
                     meta: &mut Box<dyn Write + Send>,
                     at: u64,
                     lost: &mut u64| match pending.take() {
        Some(report) => {
            let missing_samples = report.count();
            *lost = lost
                .checked_add(missing_samples)
                .ok_or_else(|| Fault::Sidecar(std::io::Error::other("input gaps overflow")))?;
            meta.write_all(
                MetadataRecord::Gap {
                    before_sample: at,
                    missing_samples,
                    spliced: matches!(report, GapReport::Splice(_)),
                }
                .to_line()
                .as_bytes(),
            )
            // MAN-625: flushed before the samples after it, so a reader of
            // an unfinished recording sees every gap inside its prefix.
            .and_then(|()| meta.flush())
            .map_err(Fault::Sidecar)
        }
        None => Ok(()),
    };
    while let Ok(msg) = rx.recv() {
        let charge = msg.charge();
        let result = match msg {
            Msg::Block {
                gap,
                samples: block,
            } => {
                bytes.clear();
                for s in &block {
                    bytes.extend_from_slice(&s.re.to_bits().to_le_bytes());
                    bytes.extend_from_slice(&s.im.to_bits().to_le_bytes());
                }
                gap.map_or(Ok(()), |g| add_gap(&mut pending, g))
                    .and_then(|()| flush_gap(&mut pending, meta, samples, &mut lost_samples))
                    .and_then(|()| {
                        payload.write_all(&bytes).map_err(Fault::Payload)?;
                        samples += block.len() as u64;
                        Ok(())
                    })
            }
            Msg::TerminalGap(g) => add_gap(&mut pending, g),
        };
        shared.queued.fetch_sub(charge, Ordering::AcqRel);
        result?;
    }
    let reason = match shared.reason.load(Ordering::Acquire) {
        REASON_EOF => EndReason::Eof,
        REASON_BACKPRESSURE => EndReason::Backpressure,
        _ => EndReason::Stopped,
    };
    let end = MetadataRecord::End {
        sample_count: samples,
        reason,
    };
    flush_gap(&mut pending, meta, samples, &mut lost_samples)?;
    payload.flush().map_err(Fault::Payload)?;
    meta.write_all(end.to_line().as_bytes())
        .and_then(|()| meta.flush())
        .map_err(Fault::Sidecar)?;
    Ok((samples, reason, lost_samples))
}

/// Publication is a claim (MAN-453): only a writer that moves the state
/// from `PENDING` publishes, so a `finish` that cancelled first has
/// reported the truth. `false` when `finish` gave up first.
fn claim_publication(shared: &Shared) -> bool {
    shared
        .state
        .compare_exchange(PENDING, PUBLISHING, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

#[allow(clippy::too_many_arguments)]
fn write_recording(
    path: &Path,
    header: RecordingHeader,
    rx: Receiver<Msg>,
    mut payload: Box<dyn Write + Send>,
    mut meta: Box<dyn Write + Send>,
    publish: Publish,
    shared: &Shared,
    required: Option<Required>,
) -> RecordingOutcome {
    let fail = |e: std::io::Error| {
        // Stop the producer: a failed recording stays failed.
        shared.close();
        RecordingOutcome::Failed(format!(
            "IQ recording stopped: write failed for {}: {e}; decoding continues",
            path.display()
        ))
    };
    let written = write_stream(header, &rx, &mut payload, &mut meta, shared);
    let (samples, reason, lost_samples) = match (written, required) {
        (Ok(done), _) => done,
        (Err(Fault::Payload(e) | Fault::Sidecar(e)), None) => return fail(e),
        (Err(fault), Some(required)) => {
            return required_failure(fault, required, payload, meta, publish, shared);
        }
    };
    drop(payload);
    drop(meta);
    if !claim_publication(shared) {
        return RecordingOutcome::Failed(format!(
            "IQ recording finalization timed out: {}; completion is unconfirmed",
            path.display()
        ));
    }
    if let Err(e) = publish() {
        if shared.stop.is_some() {
            shared.close();
            shared.request_stop();
            return RecordingOutcome::RequiredFailure {
                cause: format!("{CLOSE_FAILURE}: {e}"),
                closure: Err(e.to_string()),
            };
        }
        return fail(e);
    }
    RecordingOutcome::Finished {
        path: path.to_path_buf(),
        samples,
        reason,
        lost_samples,
    }
}

/// MAN-617: a required recording's writer failed. Stops the producer and
/// asks the run to stop before any recovery I/O. After a payload fault it
/// drops the payload's unwritten buffer, flushes the metadata once, closes
/// the pair at the last complete frame and publishes it unless `finish`
/// gave up first; a sidecar fault leaves the pair unclosed.
fn required_failure(
    fault: Fault,
    required: Required,
    payload: Box<dyn Write + Send>,
    mut meta: Box<dyn Write + Send>,
    publish: Publish,
    shared: &Shared,
) -> RecordingOutcome {
    shared.close();
    required.stop.store(true, Ordering::Release);
    let e = match fault {
        Fault::Payload(e) => e,
        Fault::Sidecar(e) => {
            // The pair stays unclosed; the payload keeps what it buffered.
            drop(payload);
            drop(meta);
            return RecordingOutcome::RequiredFailure {
                cause: format!("{CLOSE_FAILURE}: {e}"),
                closure: Err(e.to_string()),
            };
        }
    };
    (required.discard_payload)();
    drop(payload);
    let flushed = meta.flush();
    drop(meta);
    let closure = flushed
        .and_then(|()| {
            // A `finish` that gave up already said "unconfirmed": leave the
            // files as they are.
            if shared.state.load(Ordering::Acquire) == CANCELLED {
                return Err(std::io::Error::other(
                    "finalization timed out; completion is unconfirmed",
                ));
            }
            (required.recover)()
        })
        .and_then(|samples| {
            if !claim_publication(shared) {
                return Err(std::io::Error::other(
                    "finalization timed out; completion is unconfirmed",
                ));
            }
            publish().map(|()| samples)
        });
    RecordingOutcome::RequiredFailure {
        cause: format!("write failed: {e}"),
        closure: closure.map_err(|e| e.to_string()),
    }
}

impl<S: ?Sized> RecordingSource<S> {
    /// Finalizes as `stopped`, not `eof`, when the source ends after `stop`
    /// is set: a live source answers a stop request with EOF.
    pub fn with_stop_flag(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Copies `samples` (and the gaps before them) into the queue; when a
    /// block would take the queue past `RECORDING_QUEUE_BYTES`, stops the
    /// recording at the last accepted block.
    fn enqueue(&mut self, gap: Option<GapReport>, samples: &[Complex32]) {
        if gap.is_some() {
            self.flush_held();
            self.held_gap = gap;
        }
        if samples.is_empty() {
            if let Some(gap) = self.held_gap.take() {
                self.send_msg(Msg::TerminalGap(gap));
            }
            return;
        }
        for chunk in samples.chunks(RECORDING_BLOCK_FRAMES) {
            let mut remaining = chunk;
            while !remaining.is_empty() {
                let take = remaining
                    .len()
                    .min(RECORDING_BLOCK_FRAMES - self.held.len());
                self.held.extend_from_slice(&remaining[..take]);
                remaining = &remaining[take..];
                if self.held.len() == RECORDING_BLOCK_FRAMES {
                    self.flush_held();
                }
            }
        }
    }

    fn flush_held(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let samples = std::mem::replace(&mut self.held, Vec::with_capacity(RECORDING_BLOCK_FRAMES));
        let gap = self.held_gap.take();
        self.send_msg(Msg::Block { gap, samples });
    }

    fn send_msg(&self, msg: Msg) {
        let Ok(mut guard) = self.shared.sender.lock() else {
            return;
        };
        let Some(tx) = guard.as_ref() else {
            return;
        };
        let charge = msg.charge();
        let queued = self.shared.queued.fetch_add(charge, Ordering::AcqRel);
        if queued + charge > RECORDING_QUEUE_BYTES {
            self.shared.queued.fetch_sub(charge, Ordering::AcqRel);
            self.shared
                .reason
                .store(REASON_BACKPRESSURE, Ordering::Release);
            guard.take();
            drop(guard);
            if self.shared.stop.is_some() {
                // MAN-617: the run stops before anyone reads the notice.
                self.shared.request_stop();
                self.shared.notify(&format!(
                    "IQ recording stopped: writer queue full for {}. Stopping the run.",
                    self.shared.path.display()
                ));
            } else {
                self.shared
                    .notify("IQ recording stopped: writer queue full; decoding continues");
            }
            return;
        }
        // Unbounded, so it never waits; the charge above bounds it.
        #[cfg(test)]
        let is_block = matches!(msg, Msg::Block { .. });
        let sent = tx.send(msg).is_ok();
        if !sent {
            // The writer has stopped (and reported why).
            self.shared.queued.fetch_sub(charge, Ordering::AcqRel);
            guard.take();
        }
        #[cfg(test)]
        if sent && is_block {
            self.shared.sent_blocks.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl<S: IqSource + ?Sized> IqSource for RecordingSource<S> {
    fn sample_rate(&self) -> f64 {
        self.inner.sample_rate()
    }

    fn center_freq_hz(&self) -> f64 {
        self.inner.center_freq_hz()
    }

    fn rf_passband_hz(&self) -> (f64, f64) {
        self.inner.rf_passband_hz()
    }

    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.inner.trusted_band_hz()
    }

    fn analytic_guard_hz(&self) -> f64 {
        self.inner.analytic_guard_hz()
    }

    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let n = self.inner.read(buf)?;
        // Consumed here, recorded with the block it precedes, and handed to
        // the engine unchanged. MAN-634: a spliced loss joins the break in
        // the metadata -- a splice and a break at one position merge into
        // one break record, so the writer's merge sees them together.
        let gap = self.inner.take_discontinuity();
        let missing = self.inner.take_missing_samples();
        self.pending_gap = gap;
        self.pending_missing = missing;
        let merged = merge_gap(gap.map(GapReport::Break), missing.map(GapReport::Splice));
        // A report on an EOF read (n == 0) has no following block, so it
        // lands as a terminal gap record at `sample_count` (MAN-634).
        self.enqueue(merged, &buf[..n]);
        if n == 0 {
            self.flush_held();
        }
        // MAN-201: a stalled stream's `0` is not an end of input. The engine
        // closes its tracks here, so a replay must too: a zero-length `gap`
        // record, in the existing format, has that effect.
        self.stalled = n == 0 && self.inner.take_stalled();
        if self.stalled {
            self.enqueue(Some(GapReport::Break(0)), &[]);
        }
        if n == 0 && !self.stalled {
            // A live source answers a stop request with EOF: that is a
            // stopped session, not an input that ended.
            let stopping = self
                .stop
                .as_ref()
                .is_some_and(|stop| stop.load(Ordering::Relaxed));
            if !stopping && self.shared.reason.load(Ordering::Acquire) == REASON_STOPPED {
                self.shared.reason.store(REASON_EOF, Ordering::Release);
            }
            self.shared.close();
        }
        Ok(n)
    }

    fn confirmed_live_handle(&self) -> Option<Arc<AtomicBool>> {
        self.inner.confirmed_live_handle()
    }

    fn take_discontinuity(&mut self) -> Option<u64> {
        self.pending_gap.take()
    }

    // MAN-305/MAN-634: a spliced loss reaches the engine AND is recorded,
    // with the block it precedes, as a `gap` record with `spliced: true`.
    fn take_missing_samples(&mut self) -> Option<u64> {
        self.pending_missing.take()
    }

    // MAN-202: an unknown-length loss reaches the engine too, and is not
    // recorded either: a new record type would change the recording format,
    // so a replay runs the samples on either side of it together.
    fn take_unknown_gap(&mut self) -> bool {
        self.inner.take_unknown_gap()
    }

    fn take_stalled(&mut self) -> bool {
        std::mem::take(&mut self.stalled)
    }

    fn acquisition_start_offset(&self) -> std::time::Duration {
        self.inner.acquisition_start_offset()
    }

    fn iq_swapped(&self) -> bool {
        self.inner.iq_swapped()
    }

    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        self.inner.health_counters()
    }
}

impl<S: ?Sized> Drop for RecordingSource<S> {
    fn drop(&mut self) {
        self.flush_held();
        self.shared.close();
    }
}

impl RecordingHandle {
    /// The payload path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Closes the queue, so the writer finalizes what it accepted while
    /// the caller does other shutdown work; `finish` collects the outcome.
    pub fn close(&self) {
        self.shared.close();
    }

    /// Closes the queue and waits at most `timeout` for the writer. A
    /// timeout cancels publication if the writer has not begun it; if it
    /// has, `finish` waits at most `grace` more and reports how it ended.
    /// So `TimedOut` means the final metadata is not published and will not
    /// be, unless publication itself outlasted `grace` (MAN-453).
    pub fn finish(self, timeout: Duration, grace: Duration) -> RecordingOutcome {
        self.shared.close();
        if let Ok(outcome) = self.done.recv_timeout(timeout) {
            return outcome;
        }
        let grace_end = Instant::now() + grace;
        let state = &self.shared.state;
        match state.compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return RecordingOutcome::TimedOut(self.path.clone()),
            Err(PUBLISHING) => {
                if let Ok(outcome) = self.done.recv_timeout(grace) {
                    return outcome;
                }
                if state
                    .compare_exchange(PUBLISHING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return RecordingOutcome::TimedOut(self.path.clone());
                }
            }
            Err(_) => {}
        }
        // Settled: the writer sends once its one warning, if any, returns.
        // Wait for that for what is left of the grace, then take the stored
        // outcome: a warning that takes longer can follow the report.
        match self
            .done
            .recv_timeout(grace_end.saturating_duration_since(Instant::now()))
        {
            Ok(outcome) => outcome,
            Err(_) => self
                .shared
                .outcome
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .unwrap_or_else(|| RecordingOutcome::TimedOut(self.path.clone())),
        }
    }
}

impl Drop for RecordingHandle {
    fn drop(&mut self) {
        self.shared.close();
    }
}

/// Selection details added to each scheduled recording header.
#[derive(Debug, Clone)]
pub struct ChunkExtra {
    pub input: String,
    pub band: String,
    pub chunk: ChunkInfo,
}

/// When a scheduled command may begin writing.
#[derive(Debug, Clone, Copy)]
pub enum When {
    Now,
    CentreIs { hz: f64, give_up_after: Duration },
}

/// A command replaces any command that has not reached a read boundary.
#[derive(Debug, Clone)]
pub enum ChunkCommand {
    Start {
        path: PathBuf,
        extra: Box<ChunkExtra>,
        when: When,
    },
    Stop {
        when: When,
    },
}

/// A completed chunk whose writer may still be finishing.
pub struct ClosedChunk {
    pub header: RecordingHeader,
    pub samples: u64,
    pub handle: RecordingHandle,
}

struct ActiveChunk {
    header: RecordingHeader,
    samples: u64,
    source: RecordingSource<EmptySource>,
    handle: RecordingHandle,
}

struct PendingCommand {
    command: ChunkCommand,
    posted: Instant,
}

#[derive(Default)]
struct ChunkState {
    pending: Option<PendingCommand>,
    active: Option<ActiveChunk>,
    closed: Vec<ClosedChunk>,
    closing: bool,
}

/// A closed chunk's header, sample count and payload path.
pub type RecordedChunk = (RecordingHeader, u64, PathBuf);

/// Thread-safe command and completion side of a chunked source.
#[derive(Clone)]
pub struct ChunkControl(Arc<Mutex<ChunkState>>);

impl ChunkControl {
    pub fn post(&self, command: ChunkCommand) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.closing {
            state.pending = Some(PendingCommand {
                command,
                posted: Instant::now(),
            });
        }
    }

    pub fn take_closed(&self) -> Vec<ClosedChunk> {
        std::mem::take(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()).closed)
    }

    /// The open chunk and the chunks closed since the last `take_closed`
    /// (with their payload paths: their writers may not have published
    /// metadata yet), read under one lock so a roll cannot hide a chunk.
    pub fn recorded_chunks(&self) -> (Option<(RecordingHeader, u64)>, Vec<RecordedChunk>) {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        (
            state.active.as_ref().map(|a| (a.header.clone(), a.samples)),
            state
                .closed
                .iter()
                .map(|c| (c.header.clone(), c.samples, c.handle.path().to_path_buf()))
                .collect(),
        )
    }

    pub fn open_chunk(&self) -> Option<(RecordingHeader, u64)> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .as_ref()
            .map(|a| (a.header.clone(), a.samples))
    }

    pub fn close_all(&self) -> Vec<RecordingHandle> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.closing = true;
        state.pending = None;
        if let Some(active) = state.active.take() {
            drop(active.source);
            active.handle.close();
            state.closed.push(ClosedChunk {
                header: active.header,
                samples: active.samples,
                handle: active.handle,
            });
        }
        state.closed.drain(..).map(|c| c.handle).collect()
    }
}

/// Names a new chunk after a live centre change and supplies its new band.
pub type ChunkNamer = Arc<dyn Fn(&str, f64) -> Result<(PathBuf, String)> + Send + Sync>;
type ChunkNotice = Arc<dyn Fn(&str) + Send + Sync>;

/// A source that records selected reads without interrupting decoding.
pub struct ChunkedRecordingSource<S: ?Sized> {
    inner: Box<S>,
    control: ChunkControl,
    start: SystemTime,
    timeline_samples: u64,
    pending_gap: Option<u64>,
    pending_missing: Option<u64>,
    stalled: bool,
    notice: Option<ChunkNotice>,
    namer: ChunkNamer,
}

/// Wrap a source for scheduled recording. File creation happens only after
/// the first `Start` command reaches a read boundary.
pub fn start_chunked_recording<S: IqSource + ?Sized>(
    inner: Box<S>,
    start: SystemTime,
    notice: Option<RecordingNotice>,
    namer: ChunkNamer,
) -> (ChunkedRecordingSource<S>, ChunkControl) {
    let control = ChunkControl(Arc::new(Mutex::new(ChunkState::default())));
    (
        ChunkedRecordingSource {
            inner,
            control: control.clone(),
            start,
            timeline_samples: 0,
            pending_gap: None,
            pending_missing: None,
            stalled: false,
            notice: notice.map(Arc::from),
            namer,
        },
        control,
    )
}

struct EmptySource;
impl IqSource for EmptySource {
    fn sample_rate(&self) -> f64 {
        1.0
    }
    fn center_freq_hz(&self) -> f64 {
        0.0
    }
    fn read(&mut self, _buf: &mut [Complex32]) -> Result<usize> {
        Ok(0)
    }
}

impl<S: IqSource + ?Sized> ChunkedRecordingSource<S> {
    fn close_active(state: &mut ChunkState) {
        if let Some(active) = state.active.take() {
            drop(active.source);
            active.handle.close();
            state.closed.push(ClosedChunk {
                header: active.header,
                samples: active.samples,
                handle: active.handle,
            });
        }
    }

    fn open(&self, state: &mut ChunkState, path: PathBuf, extra: ChunkExtra, at: SystemTime) {
        let mut header = RecordingHeader::for_source(&*self.inner, at);
        header.input = Some(extra.input);
        header.band = Some(extra.band);
        header.chunk = Some(Box::new(extra.chunk));
        let notice = self.notice.as_ref().map(|callback| {
            let callback = Arc::clone(callback);
            Box::new(move |msg: &str| callback(msg)) as RecordingNotice
        });
        match start_file_recording(
            Box::new(EmptySource),
            &path,
            header.clone(),
            notice,
            None,
            spawn_writer,
        ) {
            Ok((source, handle)) => {
                state.active = Some(ActiveChunk {
                    header,
                    samples: 0,
                    source,
                    handle,
                })
            }
            Err(e) => {
                if let Some(callback) = &self.notice {
                    callback(&format!(
                        "IQ chunk {} could not start: {e:#}",
                        path.display()
                    ));
                }
            }
        }
    }

    fn read_boundary(&mut self, gap: Option<GapReport>, samples: &[Complex32], n: usize) {
        let rate = self.inner.sample_rate();
        self.timeline_samples = self
            .timeline_samples
            .saturating_add(gap.map_or(0, GapReport::count));
        let at = self.start + Duration::from_secs_f64(self.timeline_samples as f64 / rate);
        let center = self.inner.center_freq_hz();
        let mut state = self.control.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.closing {
            return;
        }
        let ready = state.pending.as_ref().is_some_and(|pending| {
            let when = match &pending.command {
                ChunkCommand::Start { when, .. } | ChunkCommand::Stop { when } => *when,
            };
            match when {
                When::Now => true,
                When::CentreIs { hz, give_up_after } => {
                    center == hz || pending.posted.elapsed() >= give_up_after
                }
            }
        });
        let centre_changed = state
            .active
            .as_ref()
            .is_some_and(|a| a.header.center_freq_hz != center);
        // A header written on this read already counts this read's gap.
        let mut opened_now = false;
        if centre_changed && !ready {
            if let Some(active) = state.active.as_ref() {
                let mut extra = ChunkExtra {
                    input: active.header.input.clone().unwrap_or_default(),
                    band: active.header.band.clone().unwrap_or_default(),
                    chunk: *active.header.chunk.clone().expect("chunk header"),
                };
                extra.chunk.started_by = "retune".into();
                match (self.namer)(&extra.input, center) {
                    Ok((path, band)) => {
                        extra.band = band;
                        Self::close_active(&mut state);
                        self.open(&mut state, path, extra, at);
                        opened_now = true;
                    }
                    Err(e) => {
                        Self::close_active(&mut state);
                        if let Some(callback) = &self.notice {
                            callback(&format!("IQ retune chunk could not be named: {e:#}"));
                        }
                    }
                }
            }
        }
        if ready {
            let pending = state.pending.take().expect("ready command");
            Self::close_active(&mut state);
            if let ChunkCommand::Start { path, extra, when } = pending.command {
                let mut extra = *extra;
                if let When::CentreIs { hz, .. } = when {
                    if center != hz {
                        // The deadline passed before the retune: label the
                        // chunk by the centre it records, never the target.
                        match (self.namer)(&extra.input, center) {
                            Ok((_, band)) => {
                                extra.chunk.summary = format!(
                                    "{}; planned {} at {hz} Hz, recorded {band} at {center} Hz \
                                     because the retune had not landed when the wait ended",
                                    extra.chunk.summary, extra.band
                                );
                                extra.band = band;
                            }
                            Err(e) => {
                                if let Some(callback) = &self.notice {
                                    callback(&format!(
                                        "IQ chunk {} skipped: input {} stayed at {center} Hz \
                                         and its band could not be named: {e:#}",
                                        path.display(),
                                        extra.input
                                    ));
                                }
                                self.timeline_samples =
                                    self.timeline_samples.saturating_add(n as u64);
                                return;
                            }
                        }
                    }
                }
                self.open(&mut state, path, extra, at);
                opened_now = true;
            }
        }
        if let Some(active) = state.active.as_mut() {
            // A gap at a roll belongs before the new header, not inside its
            // file. A chunk opened on an earlier read (even an empty one)
            // keeps the gap: its header predates it.
            let report = if opened_now { None } else { gap };
            active.source.enqueue(report, samples);
            active.samples += n as u64;
        }
        if state.active.as_ref().is_some_and(|active| {
            active
                .source
                .shared
                .sender
                .lock()
                .is_ok_and(|sender| sender.is_none())
        }) {
            Self::close_active(&mut state);
        }
        self.timeline_samples = self.timeline_samples.saturating_add(n as u64);
    }
}

impl<S: IqSource + ?Sized> IqSource for ChunkedRecordingSource<S> {
    fn sample_rate(&self) -> f64 {
        self.inner.sample_rate()
    }
    fn center_freq_hz(&self) -> f64 {
        self.inner.center_freq_hz()
    }
    fn rf_passband_hz(&self) -> (f64, f64) {
        self.inner.rf_passband_hz()
    }
    fn trusted_band_hz(&self) -> Option<(f64, f64)> {
        self.inner.trusted_band_hz()
    }
    fn analytic_guard_hz(&self) -> f64 {
        self.inner.analytic_guard_hz()
    }
    fn confirmed_live_handle(&self) -> Option<Arc<AtomicBool>> {
        self.inner.confirmed_live_handle()
    }
    fn acquisition_start_offset(&self) -> Duration {
        self.inner.acquisition_start_offset()
    }
    fn iq_swapped(&self) -> bool {
        self.inner.iq_swapped()
    }
    fn health_counters(&self) -> Option<Arc<InputHealthCounters>> {
        self.inner.health_counters()
    }
    fn take_unknown_gap(&mut self) -> bool {
        self.inner.take_unknown_gap()
    }
    fn take_discontinuity(&mut self) -> Option<u64> {
        self.pending_gap.take()
    }
    fn take_missing_samples(&mut self) -> Option<u64> {
        self.pending_missing.take()
    }
    fn take_stalled(&mut self) -> bool {
        std::mem::take(&mut self.stalled)
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let n = self.inner.read(buf)?;
        self.pending_gap = self.inner.take_discontinuity();
        self.pending_missing = self.inner.take_missing_samples();
        self.stalled = n == 0 && self.inner.take_stalled();
        // Replay must close its tracks at the stall just as live decode does.
        let discontinuity = self.pending_gap.or(self.stalled.then_some(0));
        let gap = merge_gap(
            discontinuity.map(GapReport::Break),
            self.pending_missing.map(GapReport::Splice),
        );
        self.read_boundary(gap, &buf[..n], n);
        if n == 0 && !self.stalled {
            let mut state = self.control.0.lock().unwrap_or_else(|e| e.into_inner());
            Self::close_active(&mut state);
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whole 4096-frame blocks the queue holds.
    const QUEUE_BLOCKS: usize = RECORDING_QUEUE_BYTES / (RECORDING_BLOCK_FRAMES * 8);

    /// Endless constant source, `n` frames per read.
    struct Endless;

    impl IqSource for Endless {
        fn sample_rate(&self) -> f64 {
            48_000.0
        }
        fn center_freq_hz(&self) -> f64 {
            0.0
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            buf.fill(Complex32::new(0.25, -0.25));
            Ok(buf.len())
        }
    }

    /// A sink that waits for `gate` before its first write, then fails or
    /// counts (and keeps) bytes; `fail_flush` fails every flush instead.
    struct Sink {
        gate: Option<std::sync::mpsc::Receiver<()>>,
        fail: bool,
        fail_flush: bool,
        bytes: Arc<AtomicUsize>,
        kept: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Some(gate) = self.gate.take() {
                let _ = gate.recv();
            }
            if self.fail {
                return Err(std::io::Error::other("disk on fire"));
            }
            self.bytes.fetch_add(buf.len(), Ordering::Relaxed);
            self.kept.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if self.fail_flush {
                return Err(std::io::Error::other("flush lost"));
            }
            Ok(())
        }
    }

    fn sink(gate: Option<std::sync::mpsc::Receiver<()>>, fail: bool) -> (Sink, Arc<AtomicUsize>) {
        let (sink, bytes, _) = kept_sink(gate, fail, false);
        (sink, bytes)
    }

    /// A sink, its byte count and the bytes it kept.
    type KeptSink = (Sink, Arc<AtomicUsize>, Arc<Mutex<Vec<u8>>>);

    fn kept_sink(
        gate: Option<std::sync::mpsc::Receiver<()>>,
        fail: bool,
        fail_flush: bool,
    ) -> KeptSink {
        let bytes = Arc::new(AtomicUsize::new(0));
        let kept = Arc::new(Mutex::new(Vec::new()));
        (
            Sink {
                gate,
                fail,
                fail_flush,
                bytes: bytes.clone(),
                kept: kept.clone(),
            },
            bytes,
            kept,
        )
    }

    /// Endless constant source whose read number `gap_after` (1-based) is
    /// followed by a `missing`-sample discontinuity, or (MAN-202) by an
    /// unknown-length gap when `missing` is 0 and `unknown` is set, or
    /// (MAN-634) by a `missing`-sample spliced loss when `spliced` is set.
    struct GapOnce {
        reads: usize,
        gap_after: usize,
        missing: u64,
        pending: Option<u64>,
        unknown: bool,
        pending_unknown: bool,
        spliced: bool,
    }

    impl IqSource for GapOnce {
        fn sample_rate(&self) -> f64 {
            48_000.0
        }
        fn center_freq_hz(&self) -> f64 {
            0.0
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            buf.fill(Complex32::new(0.25, -0.25));
            self.reads += 1;
            if self.reads == self.gap_after {
                if self.unknown {
                    self.pending_unknown = true;
                } else {
                    self.pending = Some(self.missing);
                }
            }
            Ok(buf.len())
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            if self.spliced {
                None
            } else {
                self.pending.take()
            }
        }
        fn take_missing_samples(&mut self) -> Option<u64> {
            if self.spliced {
                self.pending.take()
            } else {
                None
            }
        }
        fn take_unknown_gap(&mut self) -> bool {
            std::mem::take(&mut self.pending_unknown)
        }
    }

    struct Notices(Arc<Mutex<Vec<String>>>);

    impl Notices {
        fn new() -> (Self, RecordingNotice) {
            let log = Arc::new(Mutex::new(Vec::new()));
            let sink = log.clone();
            (
                Notices(log),
                Box::new(move |m: &str| sink.lock().unwrap().push(m.to_string())),
            )
        }
        fn get(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    fn start(
        payload: Sink,
        meta: Sink,
        published: Arc<AtomicBool>,
        notice: RecordingNotice,
    ) -> (RecordingSource<Endless>, RecordingHandle) {
        let header = RecordingHeader::for_source(&Endless, std::time::UNIX_EPOCH);
        start_with_sinks(
            Box::new(Endless),
            Path::new("test.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(move || {
                published.store(true, Ordering::Release);
                Ok(())
            }),
            Some(notice),
            None,
            spawn_writer,
        )
        .unwrap()
    }

    #[test]
    fn packet_sized_reads_reach_the_writer_in_full_blocks() {
        for read_size in [20, 126, 2048] {
            let (payload, _) = sink(None, false);
            let (meta, _) = sink(None, false);
            let (notices, notice) = Notices::new();
            let (mut rec, handle) = start(payload, meta, Arc::new(AtomicBool::new(false)), notice);
            let mut buf = vec![Complex32::new(0.0, 0.0); read_size];
            let mut left = 960_000;
            while left > 0 {
                let take = left.min(read_size);
                assert_eq!(rec.read(&mut buf[..take]).unwrap(), take);
                left -= take;
            }
            drop(rec);
            assert!(notices.get().is_empty());
            assert_eq!(handle.shared.sent_blocks.load(Ordering::Relaxed), 235);
            assert!(matches!(
                handle.finish(Duration::from_secs(10), Duration::ZERO),
                RecordingOutcome::Finished {
                    samples: 960_000,
                    ..
                }
            ));
        }
    }

    struct FixedEvents {
        position: usize,
        stalled: bool,
        gap: Option<u64>,
        splice: Option<u64>,
        stop_at: usize,
    }

    impl IqSource for FixedEvents {
        fn sample_rate(&self) -> f64 {
            48_000.0
        }
        fn center_freq_hz(&self) -> f64 {
            0.0
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            if self.position == 3000 && !self.stalled {
                self.stalled = true;
                return Ok(0);
            }
            if self.position == self.stop_at {
                return Ok(0);
            }
            if self.position == 1000 {
                self.gap = Some(777);
            }
            if self.position == 2000 {
                self.splice = Some(13);
            }
            let next = [1000, 2000, 3000, self.stop_at]
                .into_iter()
                .find(|&point| point > self.position)
                .unwrap();
            let n = buf.len().min(next - self.position);
            for (offset, sample) in buf[..n].iter_mut().enumerate() {
                let value = (self.position + offset) as f32;
                *sample = Complex32::new(value, -value);
            }
            self.position += n;
            Ok(n)
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            self.gap.take()
        }
        fn take_missing_samples(&mut self) -> Option<u64> {
            self.splice.take()
        }
        fn take_stalled(&mut self) -> bool {
            self.stalled && self.position == 3000
        }
    }

    fn record_fixed_events(schedule: &[usize]) -> (Vec<u8>, Vec<u8>, RecordingOutcome) {
        let source = FixedEvents {
            position: 0,
            stalled: false,
            gap: None,
            splice: None,
            stop_at: 5000,
        };
        let header = RecordingHeader::for_source(&source, std::time::UNIX_EPOCH);
        let (payload, _, payload_bytes) = kept_sink(None, false, false);
        let (meta, _, meta_bytes) = kept_sink(None, false, false);
        let (mut rec, handle) = start_with_sinks(
            Box::new(source),
            Path::new("test.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(|| Ok(())),
            None,
            None,
            spawn_writer,
        )
        .unwrap();
        for index in 0..10_000 {
            let mut buf = vec![Complex32::new(0.0, 0.0); schedule[index % schedule.len()]];
            let n = rec.read(&mut buf).unwrap();
            if n == 0 && !rec.take_stalled() {
                break;
            }
        }
        drop(rec);
        let outcome = handle.finish(Duration::from_secs(10), Duration::ZERO);
        let payload = payload_bytes.lock().unwrap().clone();
        let meta = meta_bytes.lock().unwrap().clone();
        (payload, meta, outcome)
    }

    #[test]
    fn the_record_is_byte_identical_at_any_read_size() {
        let reference = record_fixed_events(&[20]);
        for schedule in [
            &[125][..],
            &[1000],
            &[97, 1500, 4000, 333, 2048, 1, 1999, 777],
        ] {
            let actual = record_fixed_events(schedule);
            assert_eq!(actual.0, reference.0);
            assert_eq!(actual.1, reference.1);
            assert_eq!(actual.2, reference.2);
        }
        assert_eq!(reference.0.len(), 5000 * 8);
    }

    #[test]
    fn held_samples_reach_the_file_when_the_source_ends_mid_block() {
        struct ShortEnding {
            reads: usize,
            mode: &'static str,
        }
        impl IqSource for ShortEnding {
            fn sample_rate(&self) -> f64 {
                48_000.0
            }
            fn center_freq_hz(&self) -> f64 {
                0.0
            }
            fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
                self.reads += 1;
                if self.reads == 1 {
                    buf[..2000].fill(Complex32::new(0.25, -0.25));
                    return Ok(2000);
                }
                if self.mode == "error" {
                    anyhow::bail!("source failed");
                }
                Ok(0)
            }
            fn take_stalled(&mut self) -> bool {
                self.mode == "stall" && self.reads > 1
            }
        }
        for mode in ["eof", "stall", "error", "drop"] {
            let source = ShortEnding { reads: 0, mode };
            let header = RecordingHeader::for_source(&source, std::time::UNIX_EPOCH);
            let (payload, _, payload_bytes) = kept_sink(None, false, false);
            let (meta, _, _) = kept_sink(None, false, false);
            let (mut rec, handle) = start_with_sinks(
                Box::new(source),
                Path::new("short.cf32"),
                header,
                Box::new(payload),
                Box::new(meta),
                Box::new(|| Ok(())),
                None,
                None,
                spawn_writer,
            )
            .unwrap();
            let mut buf = vec![Complex32::new(0.0, 0.0); 2000];
            assert_eq!(rec.read(&mut buf).unwrap(), 2000);
            if mode != "drop" {
                let result = rec.read(&mut buf);
                if mode == "error" {
                    assert!(result.is_err());
                } else {
                    assert_eq!(result.unwrap(), 0);
                }
            }
            drop(rec);
            assert!(matches!(
                handle.finish(Duration::from_secs(10), Duration::ZERO),
                RecordingOutcome::Finished { samples: 2000, .. }
            ));
            assert_eq!(payload_bytes.lock().unwrap().len(), 2000 * 8);
        }
    }

    #[test]
    fn a_full_queue_stops_recording_without_blocking_reads() {
        let (release, gate) = std::sync::mpsc::channel();
        let (payload, payload_bytes) = sink(None, false);
        // The metadata header write blocks the writer before any block.
        let (meta, _) = sink(Some(gate), false);
        let published = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let (mut rec, handle) = start(payload, meta, published.clone(), notice);
        let mut buf = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES * 100];
        // 6 reads x 100 blocks overflow the 16 MiB (512-block) queue; none
        // waits.
        for _ in 0..6 {
            assert_eq!(rec.read(&mut buf).unwrap(), buf.len());
        }
        assert_eq!(
            notices.get(),
            vec!["IQ recording stopped: writer queue full; decoding continues".to_string()]
        );
        // Reads keep working after the recording stopped.
        assert_eq!(rec.read(&mut buf).unwrap(), buf.len());
        release.send(()).unwrap();
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished {
                samples, reason, ..
            } => {
                assert_eq!(reason, EndReason::Backpressure);
                // Exactly the accepted contiguous prefix: whole blocks.
                assert_eq!(samples, (QUEUE_BLOCKS * RECORDING_BLOCK_FRAMES) as u64);
                assert_eq!(payload_bytes.load(Ordering::Relaxed), samples as usize * 8);
            }
            other => panic!("{other:?}"),
        }
        assert!(published.load(Ordering::Acquire));
        // Queued payload never exceeded the bound.
        const { assert!(QUEUE_BLOCKS * RECORDING_BLOCK_FRAMES * 8 <= RECORDING_QUEUE_BYTES) };
    }

    /// The 16 MiB bound counts queued bytes, not reads: small live reads
    /// (an HPSDR packet is 126 frames) fill it as 4096-frame blocks do.
    #[test]
    fn packet_sized_reads_fill_the_byte_bound_in_whole_blocks() {
        const PACKET: usize = 126;
        let (release, gate) = std::sync::mpsc::channel();
        let (payload, payload_bytes) = sink(None, false);
        // The metadata header write blocks the writer before any block.
        let (meta, _) = sink(Some(gate), false);
        let published = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let (mut rec, handle) = start(payload, meta, published.clone(), notice);
        let mut buf = vec![Complex32::new(0.0, 0.0); PACKET];
        let fits = RECORDING_QUEUE_BYTES / (RECORDING_BLOCK_FRAMES * 8);
        for _ in 0..=(fits * RECORDING_BLOCK_FRAMES / PACKET + RECORDING_BLOCK_FRAMES) {
            assert_eq!(rec.read(&mut buf).unwrap(), PACKET);
            if !notices.get().is_empty() {
                break;
            }
        }
        assert_eq!(notices.get().len(), 1, "{:?}", notices.get());
        release.send(()).unwrap();
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished {
                samples, reason, ..
            } => {
                assert_eq!(reason, EndReason::Backpressure);
                assert_eq!(samples, (fits * RECORDING_BLOCK_FRAMES) as u64);
                assert_eq!(payload_bytes.load(Ordering::Relaxed), samples as usize * 8);
            }
            other => panic!("{other:?}"),
        }
        assert!(published.load(Ordering::Acquire));
    }

    /// A read below `MIN_CHARGED_FRAMES` is charged as that many frames,
    /// so tiny reads cannot queue unbounded bookkeeping.
    #[test]
    fn short_blocks_are_charged_the_minimum_block() {
        struct GapEvery;
        impl IqSource for GapEvery {
            fn sample_rate(&self) -> f64 {
                48_000.0
            }
            fn center_freq_hz(&self) -> f64 {
                0.0
            }
            fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
                buf[0] = Complex32::new(0.0, 0.0);
                Ok(1)
            }
            fn take_discontinuity(&mut self) -> Option<u64> {
                Some(1)
            }
        }
        let (release, gate) = std::sync::mpsc::channel();
        let (payload, _) = sink(None, false);
        let (meta, _) = sink(Some(gate), false);
        let published = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let (mut rec, handle) = start_with_sinks(
            Box::new(GapEvery),
            Path::new("short.cf32"),
            RecordingHeader::for_source(&GapEvery, std::time::UNIX_EPOCH),
            Box::new(payload),
            Box::new(meta),
            Box::new(move || {
                published.store(true, Ordering::Release);
                Ok(())
            }),
            Some(notice),
            None,
            spawn_writer,
        )
        .unwrap();
        let mut buf = vec![Complex32::new(0.0, 0.0); 1];
        let fits = RECORDING_QUEUE_BYTES / (MIN_CHARGED_FRAMES * 8);
        for _ in 0..=fits + 1 {
            assert_eq!(rec.read(&mut buf).unwrap(), 1);
        }
        assert_eq!(notices.get().len(), 1, "{:?}", notices.get());
        release.send(()).unwrap();
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished { samples, .. } => assert_eq!(samples, fits as u64),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_write_failure_is_reported_once_and_reading_continues() {
        for fail_payload in [true, false] {
            let (payload, _) = sink(None, fail_payload);
            let (meta, _) = sink(None, !fail_payload);
            let published = Arc::new(AtomicBool::new(false));
            let (notices, notice) = Notices::new();
            let (mut rec, handle) = start(payload, meta, published.clone(), notice);
            let mut buf = vec![Complex32::new(0.0, 0.0); 5000];
            for _ in 0..50 {
                assert_eq!(rec.read(&mut buf).unwrap(), 5000);
            }
            drop(rec);
            let outcome = handle.finish(Duration::from_secs(10), Duration::ZERO);
            assert_eq!(
                outcome,
                RecordingOutcome::Failed(
                    "IQ recording stopped: write failed for test.cf32: disk on fire; decoding \
                     continues"
                        .into()
                )
            );
            assert_eq!(notices.get().len(), 1, "{:?}", notices.get());
            assert!(!published.load(Ordering::Acquire));
        }
    }

    #[test]
    fn a_publication_failure_is_a_failed_recording() {
        let (payload, _) = sink(None, false);
        let (meta, _) = sink(None, false);
        let header = RecordingHeader::for_source(&Endless, std::time::UNIX_EPOCH);
        let (rec, handle) = start_with_sinks(
            Box::new(Endless),
            Path::new("p.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(|| Err(std::io::Error::other("exists"))),
            None,
            None,
            spawn_writer,
        )
        .unwrap();
        drop(rec);
        assert!(matches!(
            handle.finish(Duration::from_secs(10), Duration::ZERO),
            RecordingOutcome::Failed(_)
        ));
    }

    #[test]
    fn finish_honours_its_deadline_and_cancels_publication() {
        let (release, gate) = std::sync::mpsc::channel();
        let (payload, _) = sink(None, false);
        let (meta, _) = sink(Some(gate), false);
        let published = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let (rec, handle) = start(payload, meta, published.clone(), notice);
        drop(rec);
        let started = std::time::Instant::now();
        // MAN-453: a writer that has not claimed publication does not use
        // up the grace.
        assert_eq!(
            handle.finish(Duration::from_millis(50), Duration::from_secs(5)),
            RecordingOutcome::TimedOut(PathBuf::from("test.cf32"))
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        // Unblock the writer: it must neither publish nor report later.
        release.send(()).unwrap();
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!published.load(Ordering::Acquire));
        assert!(notices.get().is_empty());
    }

    #[test]
    fn a_flush_failure_is_a_failed_recording() {
        for flush_payload in [true, false] {
            let (payload, _, _) = kept_sink(None, false, flush_payload);
            let (meta, _, _) = kept_sink(None, false, !flush_payload);
            let published = Arc::new(AtomicBool::new(false));
            let (notices, notice) = Notices::new();
            let (mut rec, handle) = start(payload, meta, published.clone(), notice);
            let mut buf = vec![Complex32::new(0.0, 0.0); 5000];
            for _ in 0..10 {
                assert_eq!(rec.read(&mut buf).unwrap(), 5000);
            }
            drop(rec);
            match handle.finish(Duration::from_secs(10), Duration::ZERO) {
                RecordingOutcome::Failed(msg) => {
                    assert!(msg.contains("flush lost"), "{msg}");
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(notices.get().len(), 1, "{:?}", notices.get());
            assert!(!published.load(Ordering::Acquire));
        }
    }

    #[test]
    fn a_gap_refused_by_a_full_queue_describes_no_unrecorded_samples() {
        let (release, gate) = std::sync::mpsc::channel();
        let (payload, payload_bytes, _) = kept_sink(None, false, false);
        // The metadata header write holds the writer before any block.
        let (meta, _, meta_kept) = kept_sink(Some(gate), false, false);
        let published = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let src = GapOnce {
            reads: 0,
            gap_after: 2,
            missing: 1000,
            pending: None,
            unknown: false,
            pending_unknown: false,
            spliced: false,
        };
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        let (mut rec, handle) = start_with_sinks(
            Box::new(src),
            Path::new("gap.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(move || {
                published.store(true, Ordering::Release);
                Ok(())
            }),
            Some(notice),
            None,
            spawn_writer,
        )
        .unwrap();
        // Read 1 fills the queue exactly; read 2 carries the gap and is
        // refused, so the recording ends before it.
        let mut full = vec![Complex32::new(0.0, 0.0); QUEUE_BLOCKS * RECORDING_BLOCK_FRAMES];
        assert_eq!(rec.read(&mut full).unwrap(), full.len());
        assert_eq!(rec.take_discontinuity(), None);
        let mut one = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        // The engine still sees the gap.
        assert_eq!(rec.take_discontinuity(), Some(1000));
        assert_eq!(notices.get().len(), 1, "{:?}", notices.get());
        release.send(()).unwrap();
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished {
                samples, reason, ..
            } => {
                assert_eq!(reason, EndReason::Backpressure);
                assert_eq!(samples, (QUEUE_BLOCKS * RECORDING_BLOCK_FRAMES) as u64);
                assert_eq!(payload_bytes.load(Ordering::Relaxed), samples as usize * 8);
            }
            other => panic!("{other:?}"),
        }
        let meta = String::from_utf8(meta_kept.lock().unwrap().clone()).unwrap();
        assert!(!meta.contains("\"gap\""), "{meta}");
        assert!(meta.contains("\"backpressure\""), "{meta}");
    }

    /// A metadata sink that, when dropped (after the `End` record is
    /// flushed and before the publication claim), says so and then holds
    /// the writer until released.
    struct HoldOnDrop {
        inner: Sink,
        dropping: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl Write for HoldOnDrop {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.inner.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    impl Drop for HoldOnDrop {
        fn drop(&mut self) {
            let _ = self.dropping.send(());
            let _ = self.release.recv();
        }
    }

    /// A `Publish` step that says it has begun, waits for `release`, then
    /// sets `published` and returns `result`.
    fn held_publish(
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
        published: Arc<AtomicBool>,
        result: std::io::Result<()>,
    ) -> Publish {
        Box::new(move || {
            let _ = entered.send(());
            let _ = release.recv();
            published.store(true, Ordering::Release);
            result
        })
    }

    /// Waits until the writer has dropped its `Publish` step (called or
    /// not): the step held the only other reference to `probe`.
    fn wait_until_dropped(probe: &Arc<AtomicBool>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(probe) > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "the writer kept its publication step"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// MAN-453: a writer that cannot start fails the call, removes the
    /// payload and partial metadata the call created, and frees the
    /// destination for the next start.
    #[test]
    fn a_writer_that_cannot_start_fails_the_recording_and_leaves_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.wav");
        let refuse: SpawnWriter = |_| Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
        let Err(err) = start_recording_with(
            Box::new(Endless),
            &path,
            std::time::UNIX_EPOCH,
            None,
            None,
            refuse,
        ) else {
            panic!("a refused writer thread still started a recording");
        };
        assert_eq!(
            format!("{err:#}"),
            format!(
                "cannot start the IQ recording writer for {}: {}",
                path.display(),
                std::io::Error::from(std::io::ErrorKind::WouldBlock)
            )
        );
        assert!(!path.exists());
        assert!(!partial_metadata_path(&path).exists());
        assert!(!metadata_path(&path).exists());
        // The destination is free again.
        let (rec, handle) =
            start_recording(Box::new(Endless), &path, std::time::UNIX_EPOCH, None).unwrap();
        drop(rec);
        assert!(matches!(
            handle.finish(Duration::from_secs(10), Duration::ZERO),
            RecordingOutcome::Finished { .. }
        ));
        assert!(metadata_path(&path).exists());
    }

    /// MAN-453, scenario 1: all writes are done and publication is next when
    /// the deadline passes. The timeout wins: `TimedOut` at once (no grace),
    /// and the writer, released afterwards, never publishes or reports.
    #[test]
    fn a_timeout_before_publication_begins_cancels_it_for_good() {
        let (payload, _) = sink(None, false);
        let (meta, _) = sink(None, false);
        let (dropping_tx, dropping) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let meta = HoldOnDrop {
            inner: meta,
            dropping: dropping_tx,
            release: release_rx,
        };
        let published = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let header = RecordingHeader::for_source(&Endless, std::time::UNIX_EPOCH);
        let probe = published.clone();
        let (rec, handle) = start_with_sinks(
            Box::new(Endless),
            Path::new("test.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(move || {
                probe.store(true, Ordering::Release);
                Ok(())
            }),
            Some(notice),
            None,
            spawn_writer,
        )
        .unwrap();
        drop(rec);
        dropping.recv_timeout(Duration::from_secs(10)).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            handle.finish(Duration::from_millis(50), Duration::from_secs(5)),
            RecordingOutcome::TimedOut(PathBuf::from("test.cf32"))
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        release.send(()).unwrap();
        wait_until_dropped(&published);
        assert!(!published.load(Ordering::Acquire));
        // Give the writer's settle-and-report step time to run, had it not
        // been cancelled.
        std::thread::sleep(Duration::from_millis(50));
        assert!(notices.get().is_empty(), "{:?}", notices.get());
    }

    /// MAN-453: the writer is already publishing when the deadline passes.
    /// `finish` waits for it (within the grace) and reports what happened.
    #[test]
    fn a_timeout_during_publication_waits_for_it_and_reports_the_result() {
        let (payload, _) = sink(None, false);
        let (meta, _) = sink(None, false);
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let published = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let header = RecordingHeader::for_source(&Endless, std::time::UNIX_EPOCH);
        let (rec, handle) = start_with_sinks(
            Box::new(Endless),
            Path::new("test.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            held_publish(entered_tx, release_rx, published.clone(), Ok(())),
            Some(notice),
            None,
            spawn_writer,
        )
        .unwrap();
        drop(rec);
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            release.send(()).unwrap();
        });
        match handle.finish(Duration::from_millis(20), Duration::from_secs(10)) {
            RecordingOutcome::Finished { path, reason, .. } => {
                assert_eq!(path, PathBuf::from("test.cf32"));
                assert_eq!(reason, EndReason::Stopped);
            }
            other => panic!("{other:?}"),
        }
        assert!(published.load(Ordering::Acquire));
        assert!(notices.get().is_empty(), "{:?}", notices.get());
        releaser.join().unwrap();
    }

    /// MAN-453: a publication that outlasts the grace is reported as
    /// unconfirmed on time, and the writer stays silent afterwards.
    #[test]
    fn a_publication_that_outlasts_the_grace_is_reported_unconfirmed_and_stays_quiet() {
        let (payload, _) = sink(None, false);
        let (meta, _) = sink(None, false);
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let probe = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let header = RecordingHeader::for_source(&Endless, std::time::UNIX_EPOCH);
        let (rec, handle) = start_with_sinks(
            Box::new(Endless),
            Path::new("test.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            held_publish(
                entered_tx,
                release_rx,
                probe.clone(),
                Err(std::io::Error::other("link failed")),
            ),
            Some(notice),
            None,
            spawn_writer,
        )
        .unwrap();
        drop(rec);
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            handle.finish(Duration::from_millis(20), Duration::from_millis(200)),
            RecordingOutcome::TimedOut(PathBuf::from("test.cf32"))
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        release.send(()).unwrap();
        wait_until_dropped(&probe);
        // Give the writer's settle-and-report step time to run, had it not
        // been cancelled.
        std::thread::sleep(Duration::from_millis(50));
        assert!(notices.get().is_empty(), "{:?}", notices.get());
    }

    /// MAN-453: a writer that settled a failure and is stuck in its warning
    /// has still settled: `finish` reports that failure within its timeout
    /// and grace instead of waiting for the warning to return.
    #[test]
    fn a_settled_failure_whose_warning_blocks_is_reported_on_time() {
        let (payload, _) = sink(None, true);
        let (meta, _) = sink(None, false);
        let (warning_tx, warning) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let notice: RecordingNotice = Box::new(move |_| {
            let _ = warning_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        });
        let header = RecordingHeader::for_source(&Endless, std::time::UNIX_EPOCH);
        let (mut rec, handle) = start_with_sinks(
            Box::new(Endless),
            Path::new("test.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(|| Ok(())),
            Some(notice),
            None,
            spawn_writer,
        )
        .unwrap();
        let mut buf = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        assert_eq!(rec.read(&mut buf).unwrap(), buf.len());
        drop(rec);
        warning.recv_timeout(Duration::from_secs(10)).unwrap();
        let (outcome_tx, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = outcome_tx.send(handle.finish(Duration::from_millis(20), Duration::ZERO));
        });
        let outcome = outcome.recv_timeout(Duration::from_secs(5));
        release.send(()).unwrap();
        assert_eq!(
            outcome,
            Ok(RecordingOutcome::Failed(
                "IQ recording stopped: write failed for test.cf32: disk on fire; decoding \
                 continues"
                    .into()
            ))
        );
    }

    /// MAN-201: a stall closes the live engine's tracks, so it is recorded
    /// as a zero-length gap that closes a replay's too.
    #[test]
    fn a_stall_keeps_recording_and_leaves_a_zero_length_gap() {
        struct Stalling {
            reads: usize,
            stalled: bool,
        }
        impl IqSource for Stalling {
            fn sample_rate(&self) -> f64 {
                48_000.0
            }
            fn center_freq_hz(&self) -> f64 {
                14_000_000.0
            }
            fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
                self.reads += 1;
                match self.reads {
                    2 => {
                        self.stalled = true;
                        Ok(0)
                    }
                    1 | 3 => Ok(buf.len()),
                    _ => Ok(0),
                }
            }
            fn take_stalled(&mut self) -> bool {
                std::mem::take(&mut self.stalled)
            }
        }
        let (payload, _, _) = kept_sink(None, false, false);
        let (meta, _, meta_kept) = kept_sink(None, false, false);
        let src = Stalling {
            reads: 0,
            stalled: false,
        };
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        let (mut rec, handle) = start_with_sinks(
            Box::new(src),
            Path::new("stall.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(|| Ok(())),
            None,
            None,
            spawn_writer,
        )
        .unwrap();
        let mut one = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        assert_eq!(rec.read(&mut one).unwrap(), 0);
        assert!(rec.take_stalled());
        assert!(!rec.take_stalled());
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished { samples, .. } => {
                assert_eq!(samples, 2 * RECORDING_BLOCK_FRAMES as u64);
            }
            other => panic!("{other:?}"),
        }
        let meta = String::from_utf8(meta_kept.lock().unwrap().clone()).unwrap();
        assert!(meta.contains("\"gap\""), "{meta}");
        assert_eq!(meta.lines().count(), 3, "header, gap and end: {meta}");
    }

    /// MAN-202: an unknown gap reaches the engine on the read it precedes,
    /// once, but the recording gains no record for it.
    #[test]
    fn an_unknown_gap_reaches_the_engine_and_is_not_recorded() {
        let (payload, _, _) = kept_sink(None, false, false);
        let (meta, _, meta_kept) = kept_sink(None, false, false);
        let src = GapOnce {
            reads: 0,
            gap_after: 2,
            missing: 0,
            pending: None,
            unknown: true,
            pending_unknown: false,
            spliced: false,
        };
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        let (mut rec, handle) = start_with_sinks(
            Box::new(src),
            Path::new("unknown.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(|| Ok(())),
            None,
            None,
            spawn_writer,
        )
        .unwrap();
        let mut one = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        let mut seen = Vec::new();
        for _ in 0..3 {
            assert_eq!(rec.read(&mut one).unwrap(), one.len());
            seen.push((rec.take_discontinuity(), rec.take_unknown_gap()));
        }
        assert_eq!(seen, vec![(None, false), (None, true), (None, false)]);
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished { samples, .. } => {
                assert_eq!(samples, 3 * RECORDING_BLOCK_FRAMES as u64);
            }
            other => panic!("{other:?}"),
        }
        let meta = String::from_utf8(meta_kept.lock().unwrap().clone()).unwrap();
        assert!(!meta.contains("\"gap\""), "{meta}");
        assert_eq!(meta.lines().count(), 2, "header and end only: {meta}");
    }

    /// MAN-634 (AC4): a spliced loss is recorded as a gap record with
    /// `spliced: true` at the right `before_sample`, before the post-loss
    /// block, and `RecordingOutcome::Finished` carries the marked loss.
    #[test]
    fn a_spliced_loss_is_recorded_as_a_gap_record() {
        let (payload, _, _) = kept_sink(None, false, false);
        let (meta, _, meta_kept) = kept_sink(None, false, false);
        let src = GapOnce {
            reads: 0,
            gap_after: 2,
            missing: 9_600,
            pending: None,
            unknown: false,
            pending_unknown: false,
            spliced: true,
        };
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        let (mut rec, handle) = start_with_sinks(
            Box::new(src),
            Path::new("spliced.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(|| Ok(())),
            None,
            None,
            spawn_writer,
        )
        .unwrap();
        let mut one = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        assert_eq!(rec.take_missing_samples(), None);
        // The read whose block follows the splice reports it to the engine
        // and records it with that block.
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        assert_eq!(rec.take_missing_samples(), Some(9_600));
        assert_eq!(rec.take_discontinuity(), None);
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        assert_eq!(rec.take_missing_samples(), None);
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished {
                samples,
                lost_samples,
                ..
            } => {
                assert_eq!(samples, 3 * RECORDING_BLOCK_FRAMES as u64);
                assert_eq!(lost_samples, 9_600);
            }
            other => panic!("{other:?}"),
        }
        let meta = String::from_utf8(meta_kept.lock().unwrap().clone()).unwrap();
        assert!(
            meta.contains(
                MetadataRecord::Gap {
                    before_sample: RECORDING_BLOCK_FRAMES as u64,
                    missing_samples: 9_600,
                    spliced: true,
                }
                .to_line()
                .trim()
            ),
            "{meta}"
        );
        assert_eq!(meta.lines().count(), 3, "header, gap and end: {meta}");
    }

    /// MAN-634 (AC4): a splice and a break reported at one position merge
    /// into one break record with the summed count, byte-identical to
    /// today's break record (no `spliced` field).
    #[test]
    fn a_splice_and_a_break_at_one_position_merge_into_one_break() {
        /// Reports a splice and a break together on read number 2.
        struct SpliceAndBreak {
            reads: usize,
            splice: Option<u64>,
            brk: Option<u64>,
        }
        impl IqSource for SpliceAndBreak {
            fn sample_rate(&self) -> f64 {
                48_000.0
            }
            fn center_freq_hz(&self) -> f64 {
                0.0
            }
            fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
                buf.fill(Complex32::new(0.25, -0.25));
                self.reads += 1;
                if self.reads == 2 {
                    self.splice = Some(30);
                    self.brk = Some(70);
                }
                Ok(buf.len())
            }
            fn take_discontinuity(&mut self) -> Option<u64> {
                self.brk.take()
            }
            fn take_missing_samples(&mut self) -> Option<u64> {
                self.splice.take()
            }
        }
        let (payload, _, _) = kept_sink(None, false, false);
        let (meta, _, meta_kept) = kept_sink(None, false, false);
        let src = SpliceAndBreak {
            reads: 0,
            splice: None,
            brk: None,
        };
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        let (mut rec, handle) = start_with_sinks(
            Box::new(src),
            Path::new("merged.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(|| Ok(())),
            None,
            None,
            spawn_writer,
        )
        .unwrap();
        let mut one = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        assert_eq!(rec.take_missing_samples(), Some(30));
        assert_eq!(rec.take_discontinuity(), Some(70));
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished { lost_samples, .. } => {
                assert_eq!(lost_samples, 100);
            }
            other => panic!("{other:?}"),
        }
        let meta = String::from_utf8(meta_kept.lock().unwrap().clone()).unwrap();
        let want = MetadataRecord::Gap {
            before_sample: RECORDING_BLOCK_FRAMES as u64,
            missing_samples: 100,
            spliced: false,
        }
        .to_line();
        assert!(
            meta.contains(want.trim()),
            "{meta}\nwant {want} (a break record, byte-identical to today's)"
        );
        assert!(!meta.contains("spliced"), "{meta}");
    }

    /// MAN-634 (AC4): a spliced loss reported on the source's last read
    /// writes a terminal gap record at `sample_count`.
    #[test]
    fn a_terminal_spliced_gap_is_recorded_at_sample_count() {
        /// Two blocks, then an EOF read that still carries a splice.
        struct LastReadSplice {
            reads: usize,
            pending: Option<u64>,
        }
        impl IqSource for LastReadSplice {
            fn sample_rate(&self) -> f64 {
                48_000.0
            }
            fn center_freq_hz(&self) -> f64 {
                0.0
            }
            fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
                self.reads += 1;
                if self.reads > 2 {
                    self.pending = Some(50);
                    return Ok(0);
                }
                buf.fill(Complex32::new(0.25, -0.25));
                Ok(buf.len())
            }
            fn take_missing_samples(&mut self) -> Option<u64> {
                self.pending.take()
            }
        }
        let (payload, _, _) = kept_sink(None, false, false);
        let (meta, _, meta_kept) = kept_sink(None, false, false);
        let src = LastReadSplice {
            reads: 0,
            pending: None,
        };
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        let (mut rec, handle) = start_with_sinks(
            Box::new(src),
            Path::new("terminal.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            Box::new(|| Ok(())),
            None,
            None,
            spawn_writer,
        )
        .unwrap();
        let mut one = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        assert_eq!(rec.read(&mut one).unwrap(), one.len());
        // The last read returns 0 with the splice still pending.
        assert_eq!(rec.read(&mut one).unwrap(), 0);
        assert_eq!(rec.take_missing_samples(), Some(50));
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished {
                samples,
                lost_samples,
                ..
            } => {
                assert_eq!(samples, 2 * RECORDING_BLOCK_FRAMES as u64);
                assert_eq!(lost_samples, 50);
            }
            other => panic!("{other:?}"),
        }
        let meta = String::from_utf8(meta_kept.lock().unwrap().clone()).unwrap();
        assert!(
            meta.contains(
                MetadataRecord::Gap {
                    before_sample: 2 * RECORDING_BLOCK_FRAMES as u64,
                    missing_samples: 50,
                    spliced: true,
                }
                .to_line()
                .trim()
            ),
            "{meta}"
        );
    }
    /// MAN-617: a file that takes writes up to `fail_at` bytes (the last
    /// one short), fails once there, then takes writes again, so a retried
    /// flush (a dropped `BufWriter`) would show in the file.
    struct FailOnceAt {
        file: std::fs::File,
        written: u64,
        fail_at: u64,
        failed: bool,
    }

    impl Write for FailOnceAt {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.failed && self.written + buf.len() as u64 > self.fail_at {
                let room = (self.fail_at - self.written) as usize;
                if room == 0 {
                    self.failed = true;
                    return Err(std::io::Error::other("disk full"));
                }
                let n = self.file.write(&buf[..room])?;
                self.written += n as u64;
                return Ok(n);
            }
            let n = self.file.write(buf)?;
            self.written += n as u64;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    /// MAN-617: sample `i` is `(i, -i)`; read number `k` (1-based) listed
    /// in `gaps` is preceded by that many missing samples; the input ends
    /// after `limit` samples, if set.
    struct Counting {
        next: u64,
        reads: usize,
        gaps: Vec<(usize, u64)>,
        pending: Option<u64>,
        limit: Option<u64>,
    }

    impl Counting {
        fn new(gaps: Vec<(usize, u64)>, limit: Option<u64>) -> Self {
            Counting {
                next: 0,
                reads: 0,
                gaps,
                pending: None,
                limit,
            }
        }
    }

    impl IqSource for Counting {
        fn sample_rate(&self) -> f64 {
            48_000.0
        }
        fn center_freq_hz(&self) -> f64 {
            0.0
        }
        fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
            let left = self.limit.map_or(u64::MAX, |l| l.saturating_sub(self.next));
            let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            for s in &mut buf[..n] {
                *s = Complex32::new(self.next as f32, -(self.next as f32));
                self.next += 1;
            }
            if n > 0 {
                self.reads += 1;
                if let Some(&(_, missing)) = self.gaps.iter().find(|(k, _)| *k == self.reads) {
                    self.pending = Some(missing);
                }
            }
            Ok(n)
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            self.pending.take()
        }
    }

    /// The payload bytes of `Counting`'s first `n` samples.
    fn counting_bytes(n: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(n as usize * 8);
        for i in 0..n {
            out.extend_from_slice(&(i as f32).to_bits().to_le_bytes());
            out.extend_from_slice(&(-(i as f32)).to_bits().to_le_bytes());
        }
        out
    }

    /// MAN-617: a required recording to real files at `path` whose payload
    /// fails once at `fail_at` bytes. The metadata buffer holds one gap
    /// line, so earlier gaps reach the file and the last stays buffered.
    fn required_file(
        path: &Path,
        fail_at: u64,
        src: Counting,
        stop: &Arc<AtomicBool>,
        publish: Option<Publish>,
    ) -> (RecordingSource<Counting>, RecordingHandle) {
        let create = |p: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(p)
                .unwrap()
        };
        let payload = std::io::BufWriter::with_capacity(
            1 << 20,
            FailOnceAt {
                file: create(path),
                written: 0,
                fail_at,
                failed: false,
            },
        );
        let meta = std::io::BufWriter::with_capacity(100, create(&partial_metadata_path(path)));
        let (payload, required) = required_file_sinks(payload, path, stop.clone());
        let publish_path = path.to_path_buf();
        let publish = publish.unwrap_or_else(|| Box::new(move || publish_metadata(&publish_path)));
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        start_with_sinks(
            Box::new(src),
            path,
            header,
            payload,
            Box::new(meta),
            publish,
            None,
            Some(required),
            spawn_writer,
        )
        .unwrap()
    }

    /// Reads `reads` blocks through `rec`, then closes it and finishes.
    fn drive(
        mut rec: RecordingSource<Counting>,
        handle: RecordingHandle,
        reads: usize,
    ) -> RecordingOutcome {
        let mut buf = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        for _ in 0..reads {
            rec.read(&mut buf).unwrap();
        }
        drop(rec);
        handle.finish(Duration::from_secs(10), Duration::ZERO)
    }

    /// MAN-617 (AC3): after a short write to an odd offset, a required
    /// recording drops what it buffered, cuts the payload at the last
    /// complete frame, keeps only the gaps at or before it and publishes a
    /// pair the production reader accepts, whether the fault comes from a
    /// block write, the final flush, or leaves no complete frame.
    #[test]
    fn required_payload_failure_closes_at_the_last_complete_frame() {
        let dir = tempfile::tempdir().unwrap();
        let block = RECORDING_BLOCK_FRAMES as u64;
        // (fail_at bytes, gaps, input end, reads, kept samples, kept gaps)
        type Case = (u64, Vec<(usize, u64)>, Option<u64>, usize, u64, u64);
        let cases: [Case; 3] = [
            // A block write fails 5 bytes into the 4th MiB: 128 blocks were
            // accepted, 96 reached the file. Gaps before, at, beyond
            // (flushed) and beyond (buffered) the kept count.
            (
                3 * (1 << 20) + 5,
                vec![(2, 3), (97, 3), (101, 3), (120, 3)],
                None,
                140,
                3 * (1 << 20) / 8,
                2,
            ),
            // The final flush fails: every block fit in the buffer.
            (
                100_003,
                vec![(2, 3), (5, 3)],
                Some(10 * block),
                11,
                12_500,
                1,
            ),
            // No complete frame reached the file.
            (5, vec![(2, 3)], Some(2 * block), 3, 0, 0),
        ];
        for (i, (fail_at, gaps, limit, reads, kept, kept_gaps)) in cases.into_iter().enumerate() {
            let path = dir.path().join(format!("case{i}.cf32"));
            let stop = Arc::new(AtomicBool::new(false));
            let (rec, handle) =
                required_file(&path, fail_at, Counting::new(gaps, limit), &stop, None);
            match drive(rec, handle, reads) {
                RecordingOutcome::RequiredFailure { cause, closure } => {
                    assert_eq!(cause, "write failed: disk full", "case {i}");
                    assert_eq!(closure, Ok(kept), "case {i}");
                }
                other => panic!("case {i}: {other:?}"),
            }
            assert!(stop.load(Ordering::Acquire), "case {i}");
            assert!(!partial_metadata_path(&path).exists(), "case {i}");
            let summary = crate::read_recording_summary(&path).unwrap();
            assert_eq!(summary.sample_count, kept, "case {i}");
            assert_eq!(summary.reason, Some(EndReason::Stopped), "case {i}");
            assert_eq!(summary.gap_count, kept_gaps, "case {i}");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                counting_bytes(kept),
                "case {i}"
            );
        }
    }

    /// An in-memory required recording's extra steps: nothing to discard,
    /// and `recover` as given.
    fn mem_required(stop: &Arc<AtomicBool>, recover: Recover) -> Required {
        Required {
            stop: stop.clone(),
            discard_payload: Box::new(|| {}),
            recover,
        }
    }

    fn start_required(
        payload: Sink,
        meta: impl Write + Send + 'static,
        publish: Publish,
        required: Required,
        notice: Option<RecordingNotice>,
    ) -> (RecordingSource<Endless>, RecordingHandle) {
        let header = RecordingHeader::for_source(&Endless, std::time::UNIX_EPOCH);
        start_with_sinks(
            Box::new(Endless),
            Path::new("test.cf32"),
            header,
            Box::new(payload),
            Box::new(meta),
            publish,
            notice,
            Some(required),
            spawn_writer,
        )
        .unwrap()
    }

    /// MAN-617 (AC4): a fault that keeps the pair from closing stops the
    /// run, keeps the partial marker and never claims a saved prefix:
    /// a refused publication after a payload fault, a metadata flush that
    /// fails during recovery, and a failed metadata write on its own.
    #[test]
    fn a_required_recording_reports_a_close_failure() {
        // Payload fault, then publication refused, on real files.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refused.cf32");
        let stop = Arc::new(AtomicBool::new(false));
        let refuse: Publish = Box::new(|| Err(std::io::Error::other("rename refused")));
        let (rec, handle) =
            required_file(&path, 5, Counting::new(vec![], None), &stop, Some(refuse));
        assert_eq!(
            drive(rec, handle, 300),
            RecordingOutcome::RequiredFailure {
                cause: "write failed: disk full".into(),
                closure: Err("rename refused".into()),
            }
        );
        assert!(stop.load(Ordering::Acquire));
        assert!(partial_metadata_path(&path).exists());
        assert!(!metadata_path(&path).exists());

        // Payload fault, then the metadata cannot be flushed: no recovery.
        // MAN-625: the header's flush (the first) succeeds; recovery's
        // flush (the second) fails.
        let stop = Arc::new(AtomicBool::new(false));
        let (payload, _) = sink(None, true);
        let (kept, _, _) = kept_sink(None, false, false);
        let meta = FlushFailsAt {
            inner: Box::new(kept),
            flushes: 0,
            fail_on: 2,
        };
        let recovered = Arc::new(AtomicBool::new(false));
        let probe = recovered.clone();
        let published = Arc::new(AtomicBool::new(false));
        let publish_probe = published.clone();
        let (mut rec, handle) = start_required(
            payload,
            meta,
            Box::new(move || {
                publish_probe.store(true, Ordering::Release);
                Ok(())
            }),
            mem_required(
                &stop,
                Box::new(move || {
                    probe.store(true, Ordering::Release);
                    Ok(0)
                }),
            ),
            None,
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        rec.read(&mut buf).unwrap();
        drop(rec);
        assert_eq!(
            handle.finish(Duration::from_secs(10), Duration::ZERO),
            RecordingOutcome::RequiredFailure {
                cause: "write failed: disk on fire".into(),
                closure: Err("metadata flush lost".into()),
            }
        );
        assert!(stop.load(Ordering::Acquire));
        assert!(!recovered.load(Ordering::Acquire));
        assert!(!published.load(Ordering::Acquire));

        // The metadata itself fails: reported as the close failure, once.
        let stop = Arc::new(AtomicBool::new(false));
        let (payload, _) = sink(None, false);
        let (meta, _) = sink(None, true);
        let (notices, notice) = Notices::new();
        let (rec, handle) = start_required(
            payload,
            meta,
            Box::new(|| Ok(())),
            mem_required(
                &stop,
                Box::new(|| panic!("no recovery after a sidecar fault")),
            ),
            Some(notice),
        );
        drop(rec);
        assert_eq!(
            handle.finish(Duration::from_secs(10), Duration::ZERO),
            RecordingOutcome::RequiredFailure {
                cause: "could not close recording: disk on fire".into(),
                closure: Err("disk on fire".into()),
            }
        );
        assert!(stop.load(Ordering::Acquire));
        // The outcome carries the cause; no generic warning repeats it.
        assert!(notices.get().is_empty(), "{:?}", notices.get());
    }

    /// MAN-617 (AC8): a full queue asks the run to stop while the writer is
    /// still held, names the file, and the accepted prefix still closes as
    /// `backpressure`.
    #[test]
    fn required_queue_backpressure_requests_stop_and_closes_the_prefix() {
        let (release, gate) = std::sync::mpsc::channel();
        let (payload, payload_bytes) = sink(None, false);
        let (meta, _) = sink(Some(gate), false);
        let published = Arc::new(AtomicBool::new(false));
        let probe = published.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let (notices, notice) = Notices::new();
        let (mut rec, handle) = start_required(
            payload,
            meta,
            Box::new(move || {
                probe.store(true, Ordering::Release);
                Ok(())
            }),
            mem_required(&stop, Box::new(|| panic!("no recovery after backpressure"))),
            Some(notice),
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES * 100];
        for _ in 0..6 {
            assert_eq!(rec.read(&mut buf).unwrap(), buf.len());
        }
        assert!(
            stop.load(Ordering::Acquire),
            "stop is set before the writer runs"
        );
        assert_eq!(
            notices.get(),
            vec![
                "IQ recording stopped: writer queue full for test.cf32. Stopping the run."
                    .to_string()
            ]
        );
        release.send(()).unwrap();
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished {
                samples, reason, ..
            } => {
                assert_eq!(reason, EndReason::Backpressure);
                assert_eq!(samples, (QUEUE_BLOCKS * RECORDING_BLOCK_FRAMES) as u64);
                assert_eq!(payload_bytes.load(Ordering::Relaxed), samples as usize * 8);
            }
            other => panic!("{other:?}"),
        }
        assert!(published.load(Ordering::Acquire));
    }

    /// MAN-617 (AC9): a deadline that passes while a required recording is
    /// still recovering cancels publication for good, even when the
    /// recovery then succeeds.
    #[test]
    fn a_timeout_cancels_required_prefix_publication() {
        let (payload, _) = sink(None, true);
        let (meta, _) = sink(None, false);
        let (entered_tx, entered) = std::sync::mpsc::channel();
        // Dropped on a failed assertion too, which releases the writer.
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let published = Arc::new(AtomicBool::new(false));
        let probe = published.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let (mut rec, handle) = start_required(
            payload,
            meta,
            Box::new(move || {
                probe.store(true, Ordering::Release);
                Ok(())
            }),
            mem_required(
                &stop,
                Box::new(move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Ok(7)
                }),
            ),
            None,
        );
        let mut buf = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        rec.read(&mut buf).unwrap();
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(stop.load(Ordering::Acquire), "stop is set before recovery");
        drop(rec);
        assert_eq!(
            handle.finish(Duration::from_millis(50), Duration::from_millis(50)),
            RecordingOutcome::TimedOut(PathBuf::from("test.cf32"))
        );
        release.send(()).unwrap();
        wait_until_dropped(&published);
        assert!(!published.load(Ordering::Acquire));
    }

    /// MAN-625: a payload sink that snapshots the partial sidecar on disk at
    /// each payload write, while the writer is running.
    struct Observe {
        partial: PathBuf,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Write for Observe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let now = std::fs::read_to_string(&self.partial)?;
            self.seen.lock().unwrap().push(now);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// MAN-625: records `reads` blocks of `src` to a real partial file behind
    /// a production-style `BufWriter`; returns what the partial held at each
    /// payload write and the header line.
    fn record_observed<S: IqSource + 'static>(src: S, reads: usize) -> (Vec<String>, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observed.cf32");
        let partial = partial_metadata_path(&path);
        let meta = std::io::BufWriter::new(std::fs::File::create(&partial).unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
        let header_line = MetadataRecord::Header(header.clone()).to_line();
        let (mut rec, handle) = start_with_sinks(
            Box::new(src),
            &path,
            header,
            Box::new(Observe {
                partial: partial.clone(),
                seen: seen.clone(),
            }),
            Box::new(meta),
            Box::new(|| Ok(())),
            None,
            None,
            spawn_writer,
        )
        .unwrap();
        let mut one = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
        for _ in 0..reads {
            assert_eq!(rec.read(&mut one).unwrap(), one.len());
        }
        drop(rec);
        match handle.finish(Duration::from_secs(10), Duration::ZERO) {
            RecordingOutcome::Finished { .. } => {}
            other => panic!("{other:?}"),
        }
        let seen = seen.lock().unwrap().clone();
        (seen, header_line)
    }

    /// MAN-625 (AC1): the header reaches the partial file before the first
    /// payload byte, so a killed recorder leaves a readable header.
    #[test]
    fn recording_header_is_flushed_before_payload() {
        let (seen, header) = record_observed(Endless, 2);
        assert!(!seen.is_empty(), "no payload write observed");
        assert_eq!(seen[0], header, "the partial at the first payload write");
        let parsed: MetadataRecord = serde_json::from_str(header.trim()).unwrap();
        assert!(matches!(parsed, MetadataRecord::Header(_)));
    }

    /// MAN-625 (AC2): a break or a splice reaches the partial file before
    /// the payload bytes that follow it.
    #[test]
    fn recording_gap_is_flushed_before_following_payload() {
        for spliced in [false, true] {
            let src = GapOnce {
                reads: 0,
                gap_after: 2,
                missing: 9_600,
                pending: None,
                unknown: false,
                pending_unknown: false,
                spliced,
            };
            let (seen, header) = record_observed(src, 3);
            let gap = MetadataRecord::Gap {
                before_sample: RECORDING_BLOCK_FRAMES as u64,
                missing_samples: 9_600,
                spliced,
            }
            .to_line();
            assert!(seen.len() >= 2, "spliced {spliced}: {seen:?}");
            assert_eq!(seen[0], header, "spliced {spliced}: before the gap");
            assert_eq!(
                seen[1],
                format!("{header}{gap}"),
                "spliced {spliced}: the write after the gap"
            );
        }
    }

    /// MAN-625: a metadata sink whose flush number `fail_on` (1-based)
    /// fails; it keeps every byte written to it.
    struct FlushFailsAt {
        inner: Box<dyn Write + Send>,
        flushes: usize,
        fail_on: usize,
    }

    impl Write for FlushFailsAt {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.inner.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            if self.flushes == self.fail_on {
                return Err(std::io::Error::other("metadata flush lost"));
            }
            self.inner.flush()
        }
    }

    /// MAN-625 (AC4): a failed header or gap flush follows the optional
    /// recording's failure notice and the required recording's stop, and a
    /// failed recovery flush after a payload fault (MAN-617) is its closure
    /// error.
    #[test]
    fn header_flush_failure_uses_recording_failure_policy() {
        // Optional: flush 1 is the header's, flush 2 the gap's.
        for fail_on in [1, 2] {
            let (payload, _, _) = kept_sink(None, false, false);
            let (kept, _, _) = kept_sink(None, false, false);
            let meta = FlushFailsAt {
                inner: Box::new(kept),
                flushes: 0,
                fail_on,
            };
            let src = GapOnce {
                reads: 0,
                gap_after: 1,
                missing: 7,
                pending: None,
                unknown: false,
                pending_unknown: false,
                spliced: false,
            };
            let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
            let (notices, notice) = Notices::new();
            let published = Arc::new(AtomicBool::new(false));
            let flag = published.clone();
            let (mut rec, handle) = start_with_sinks(
                Box::new(src),
                Path::new("optional.cf32"),
                header,
                Box::new(payload),
                Box::new(meta),
                Box::new(move || {
                    flag.store(true, Ordering::Release);
                    Ok(())
                }),
                Some(notice),
                None,
                spawn_writer,
            )
            .unwrap();
            let mut one = vec![Complex32::new(0.0, 0.0); RECORDING_BLOCK_FRAMES];
            for _ in 0..4 {
                // Reading continues after the recording fails.
                assert_eq!(rec.read(&mut one).unwrap(), one.len());
            }
            drop(rec);
            match handle.finish(Duration::from_secs(10), Duration::ZERO) {
                RecordingOutcome::Failed(msg) => {
                    assert!(msg.contains("metadata flush lost"), "{fail_on}: {msg}")
                }
                other => panic!("flush {fail_on}: {other:?}"),
            }
            assert_eq!(
                notices.get().len(),
                1,
                "flush {fail_on}: {:?}",
                notices.get()
            );
            assert!(!published.load(Ordering::Acquire), "flush {fail_on}");
        }

        let dir = tempfile::tempdir().unwrap();
        let create = |p: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(p)
                .unwrap()
        };
        // Required: (payload fault byte, expected cause prefix). Without a
        // payload fault the header flush fails; with one, the header flush
        // passes and MAN-617's recovery flush (the second) fails.
        for (i, (fail_at, fail_on, cause)) in [
            (u64::MAX, 1, CLOSE_FAILURE),
            (5, 2, "write failed: disk full"),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(format!("required{i}.cf32"));
            let payload = std::io::BufWriter::with_capacity(
                64,
                FailOnceAt {
                    file: create(&path),
                    written: 0,
                    fail_at,
                    failed: false,
                },
            );
            let meta = FlushFailsAt {
                inner: Box::new(std::io::BufWriter::new(create(&partial_metadata_path(
                    &path,
                )))),
                flushes: 0,
                fail_on,
            };
            let stop = Arc::new(AtomicBool::new(false));
            let (payload, required) = required_file_sinks(payload, &path, stop.clone());
            let src = Counting::new(Vec::new(), Some(2 * RECORDING_BLOCK_FRAMES as u64));
            let header = RecordingHeader::for_source(&src, std::time::UNIX_EPOCH);
            let (rec, handle) = start_with_sinks(
                Box::new(src),
                &path,
                header,
                payload,
                Box::new(meta),
                Box::new(|| Ok(())),
                None,
                Some(required),
                spawn_writer,
            )
            .unwrap();
            match drive(rec, handle, 3) {
                RecordingOutcome::RequiredFailure {
                    cause: got,
                    closure,
                } => {
                    assert!(got.starts_with(cause), "case {i}: {got}");
                    let err = closure.unwrap_err();
                    assert!(err.contains("metadata flush lost"), "case {i}: {err}");
                }
                other => panic!("case {i}: {other:?}"),
            }
            assert!(stop.load(Ordering::Acquire), "case {i}");
        }
    }
}
