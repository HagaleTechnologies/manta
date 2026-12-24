//! MAN-760: gathers a source's reads into full blocks, as a file's reads arrive.
//!
//! A file hands the engine [`crate::listen`]'s full 2048-sample block on every
//! read. A live network source returns whatever one radio packet carried (20
//! to 72 samples for HPSDR protocol 1), and a loop that treats each read as
//! its own batch runs the channelizer, the track manager and the decoder pool
//! 28 to 100 times as often for the same samples. Both live loops
//! (`listen_with_observers` and `run_input_front`) read through one
//! `BlockFill`, so a live band does the per-batch work exactly as often as its
//! recording does, and its decode no longer depends on the packet size.
//!
//! The rules (docs/DECISIONS/2026-12-24-man760-live-reads-fill-full-blocks.md):
//! - no read is offered more room than the block has left, so blocks fall on
//!   the same sample boundaries whatever the read size;
//! - a read that reports any continuity (missing samples, an unknown gap, a
//!   discontinuity), or the first read after a stall, ends the held block
//!   before itself; its samples open the next block at offset 0, which is
//!   where the loops' continuity handling has always run;
//! - a stall, the end of the stream, a read error and a stop request each
//!   hand over the held samples as a block first, then report themselves;
//! - nothing is read after a stop is seen.
//!
//! There is no wall-clock flush (D3): a source that goes quiet ends the block
//! through its own stall report, end of stream or error.

use manta_input::{IqSource, ReadContinuity};
use num_complex::Complex32;
use std::sync::atomic::{AtomicBool, Ordering};

/// What [`BlockFill::next`] produced.
#[derive(Debug)]
pub(crate) enum Fill {
    /// `n` samples just read into `block()[at..at + n]`, with the continuity
    /// the source reported for that read. A non-empty `cont` only ever
    /// arrives with `at == 0` (D2); the first read after a stall carries at
    /// least `discontinuity: Some(0)` (MAN-201).
    Read {
        at: usize,
        n: usize,
        cont: ReadContinuity,
    },
    /// `block()[..len]` is complete: full, or ended early by a continuity
    /// report, a stall, the end of the stream, a read error or a stop. The
    /// caller processes it as one batch now; the reason comes on the next
    /// call.
    Block(usize),
    /// The source reported a stall (`take_stalled`); no samples are held.
    Stalled,
    /// End of stream (a 0 read without a stall), or `stop` was set; no
    /// samples are held.
    End,
    /// The read failed; no samples are held.
    Error(anyhow::Error),
}

/// Whether `cont` reports anything at all.
fn reports_continuity(cont: &ReadContinuity) -> bool {
    cont.missing_samples.is_some() || cont.discontinuity.is_some() || cont.unknown_gap
}

/// Gathers [`IqSource::read`] results into blocks of a fixed length.
pub(crate) struct BlockFill {
    block: Vec<Complex32>,
    /// Samples held in `block[..filled]`.
    filled: usize,
    /// The last result was a `Block`: the next call starts a new one.
    reset_pending: bool,
    /// A read that reported continuity while samples were held: its
    /// continuity, where its samples landed and how many there are.
    carried: Option<(ReadContinuity, usize, usize)>,
    /// A stall, end, error or stop that waits behind the held samples' block.
    deferred: Option<Fill>,
    /// The last read was a stall: the next samples open a new segment.
    stalled: bool,
}

impl BlockFill {
    pub(crate) fn new(len: usize) -> Self {
        assert!(len > 0, "a block holds at least one sample");
        Self {
            block: vec![Complex32::new(0.0, 0.0); len],
            filled: 0,
            reset_pending: false,
            carried: None,
            deferred: None,
            stalled: false,
        }
    }

    /// The block buffer. `Fill::Read` and `Fill::Block` index into it.
    pub(crate) fn block(&self) -> &[Complex32] {
        &self.block
    }

    /// Whether the `Block` just returned was handed over ahead of a stall.
    /// A live source reports its outage (a reconnecting source zeroes the
    /// published track count) inside the read that stalls, before the held
    /// samples are processed, so a loop must not republish that block's
    /// active-track count: the stall teardown that follows closes every
    /// track anyway.
    pub(crate) fn stall_follows(&self) -> bool {
        matches!(self.deferred, Some(Fill::Stalled))
    }

    /// Hand over the held samples as a block, with `then` waiting behind it,
    /// or return `then` now when nothing is held.
    fn flush_then(&mut self, then: Fill) -> Fill {
        if self.filled > 0 {
            self.deferred = Some(then);
            self.reset_pending = true;
            Fill::Block(self.filled)
        } else {
            then
        }
    }

    /// The next step of the fill: one read, or a block, or what ended one.
    pub(crate) fn next(&mut self, src: &mut dyn IqSource, stop: &AtomicBool) -> Fill {
        if std::mem::take(&mut self.reset_pending) {
            self.filled = 0;
        }
        if let Some(deferred) = self.deferred.take() {
            return deferred;
        }
        if let Some((cont, at, n)) = self.carried.take() {
            self.block.copy_within(at..at + n, 0);
            self.filled = n;
            return Fill::Read { at: 0, n, cont };
        }
        let len = self.block.len();
        if self.filled == len {
            self.reset_pending = true;
            return Fill::Block(len);
        }
        if stop.load(Ordering::Relaxed) {
            return self.flush_then(Fill::End);
        }
        let n = match src.read(&mut self.block[self.filled..]) {
            Ok(n) => n,
            Err(e) => return self.flush_then(Fill::Error(e)),
        };
        if n == 0 {
            let outcome = if src.take_stalled() {
                self.stalled = true;
                Fill::Stalled
            } else {
                Fill::End
            };
            return self.flush_then(outcome);
        }
        let mut cont = ReadContinuity::take(src);
        // MAN-201: samples after a stall start a fresh segment, a
        // zero-length discontinuity, as a replay of its `gap` record does.
        if std::mem::take(&mut self.stalled) {
            cont.discontinuity.get_or_insert(0);
        }
        let at = self.filled;
        if reports_continuity(&cont) && at > 0 {
            self.carried = Some((cont, at, n));
            self.reset_pending = true;
            return Fill::Block(at);
        }
        self.filled += n;
        Fill::Read { at, n, cont }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    /// One scripted read.
    enum Step {
        /// Deliver up to `n` samples (as many as the read was offered room
        /// for), with this continuity report.
        Deliver(usize, ReadContinuity),
        /// Return 0 and report a stall.
        Stall,
        /// Return 0 without a stall: end of stream.
        Zero,
        /// Fail the read.
        Fail,
        /// Deliver up to `n` samples and set the stop flag during the read.
        DeliverAndStop(usize),
    }

    fn deliver(n: usize) -> Step {
        Step::Deliver(n, ReadContinuity::default())
    }

    /// A scripted source. Sample `i` of the stream is `i + 0j`, so a moved
    /// sample is checkable.
    struct Script {
        steps: VecDeque<Step>,
        next_value: usize,
        offered: Vec<usize>,
        pending: ReadContinuity,
        stalled: bool,
        stop: Arc<AtomicBool>,
    }

    impl Script {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                steps: steps.into(),
                next_value: 0,
                offered: Vec::new(),
                pending: ReadContinuity::default(),
                stalled: false,
                stop: Arc::new(AtomicBool::new(false)),
            }
        }

        fn fill(&mut self, buf: &mut [Complex32], n: usize) -> usize {
            let n = n.min(buf.len());
            for s in &mut buf[..n] {
                *s = Complex32::new(self.next_value as f32, 0.0);
                self.next_value += 1;
            }
            n
        }
    }

    impl IqSource for Script {
        fn sample_rate(&self) -> f64 {
            48_000.0
        }
        fn center_freq_hz(&self) -> f64 {
            0.0
        }
        fn read(&mut self, buf: &mut [Complex32]) -> anyhow::Result<usize> {
            self.offered.push(buf.len());
            match self.steps.pop_front() {
                Some(Step::Deliver(n, cont)) => {
                    self.pending = cont;
                    Ok(self.fill(buf, n))
                }
                Some(Step::Stall) => {
                    self.stalled = true;
                    Ok(0)
                }
                Some(Step::Zero) | None => Ok(0),
                Some(Step::Fail) => Err(anyhow::anyhow!("scripted read failure")),
                Some(Step::DeliverAndStop(n)) => {
                    self.stop.store(true, Ordering::Relaxed);
                    Ok(self.fill(buf, n))
                }
            }
        }
        fn take_missing_samples(&mut self) -> Option<u64> {
            self.pending.missing_samples.take()
        }
        fn take_discontinuity(&mut self) -> Option<u64> {
            self.pending.discontinuity.take()
        }
        fn take_unknown_gap(&mut self) -> bool {
            std::mem::take(&mut self.pending.unknown_gap)
        }
        fn take_stalled(&mut self) -> bool {
            std::mem::take(&mut self.stalled)
        }
    }

    /// A comparable record of one `Fill`, with a block's sample values.
    #[derive(Debug, PartialEq)]
    enum Out {
        Read {
            at: usize,
            n: usize,
            cont: ReadContinuity,
        },
        Block(Vec<usize>),
        Stalled,
        End,
        Error,
    }

    fn values(block: &[Complex32]) -> Vec<usize> {
        block.iter().map(|s| s.re as usize).collect()
    }

    /// Drive `fill` over `src` until it reports an end or an error.
    fn drive(fill: &mut BlockFill, src: &mut Script) -> Vec<Out> {
        let stop = src.stop.clone();
        let mut out = Vec::new();
        for _ in 0..100_000 {
            let o = match fill.next(src, &stop) {
                Fill::Read { at, n, cont } => {
                    if reports_continuity(&cont) {
                        assert_eq!(at, 0, "a continuity report arrives at offset 0");
                    }
                    Out::Read { at, n, cont }
                }
                Fill::Block(len) => Out::Block(values(&fill.block()[..len])),
                Fill::Stalled => Out::Stalled,
                Fill::End => Out::End,
                Fill::Error(_) => Out::Error,
            };
            let done = matches!(o, Out::End | Out::Error);
            out.push(o);
            if done {
                return out;
            }
        }
        panic!("the fill never ended");
    }

    fn read(at: usize, n: usize) -> Out {
        Out::Read {
            at,
            n,
            cont: ReadContinuity::default(),
        }
    }

    fn block(range: std::ops::Range<usize>) -> Out {
        Out::Block(range.collect())
    }

    fn blocks(out: &[Out]) -> Vec<&Out> {
        out.iter().filter(|o| matches!(o, Out::Block(_))).collect()
    }

    #[test]
    fn full_reads_pass_through_one_read_per_block() {
        let mut src = Script::new(vec![
            deliver(2048),
            deliver(2048),
            deliver(2048),
            Step::Zero,
        ]);
        let mut fill = BlockFill::new(2048);
        let out = drive(&mut fill, &mut src);
        assert_eq!(
            out,
            vec![
                read(0, 2048),
                block(0..2048),
                read(0, 2048),
                block(2048..4096),
                read(0, 2048),
                block(4096..6144),
                Out::End,
            ]
        );
        assert_eq!(src.offered, vec![2048; 4]);
    }

    #[test]
    fn short_reads_fill_one_block() {
        let steps = (0..210).map(|_| deliver(20)).chain([Step::Zero]).collect();
        let mut src = Script::new(steps);
        let mut fill = BlockFill::new(2048);
        let out = drive(&mut fill, &mut src);
        // 102 reads of 20, then one of the 8 the block has left.
        let mut want: Vec<Out> = (0..102).map(|i| read(20 * i, 20)).collect();
        want.push(read(2040, 8));
        want.push(block(0..2048));
        assert_eq!(out[..want.len()], want[..]);
        let got = blocks(&out);
        assert_eq!(got.len(), 3);
        assert_eq!(*got[1], block(2048..4096));
        // 103 reads fill each block (the last read of each takes 8), so 210
        // reads are two full blocks and a tail of four reads.
        assert_eq!(*got[2], block(4096..4176));
        assert_eq!(out.last(), Some(&Out::End));
    }

    #[test]
    fn a_read_is_never_offered_more_than_the_room_left() {
        let steps = (0..8).map(|_| deliver(30)).chain([Step::Zero]).collect();
        let mut src = Script::new(steps);
        let mut fill = BlockFill::new(100);
        let out = drive(&mut fill, &mut src);
        assert_eq!(src.offered, vec![100, 70, 40, 10, 100, 70, 40, 10, 100]);
        assert_eq!(
            blocks(&out),
            vec![&block(0..100), &block(100..200)],
            "reads of 30 into blocks of 100 keep the block boundaries"
        );
    }

    #[test]
    fn a_continuity_report_ends_the_block_before_its_read() {
        let reports = [
            ReadContinuity {
                missing_samples: Some(40),
                ..Default::default()
            },
            ReadContinuity {
                unknown_gap: true,
                ..Default::default()
            },
            ReadContinuity {
                discontinuity: Some(1200),
                ..Default::default()
            },
        ];
        for cont in reports {
            let mut src = Script::new(vec![
                deliver(30),
                Step::Deliver(30, cont),
                deliver(70),
                deliver(5),
                Step::Zero,
            ]);
            let mut fill = BlockFill::new(100);
            let out = drive(&mut fill, &mut src);
            assert_eq!(
                out,
                vec![
                    read(0, 30),
                    block(0..30),
                    Out::Read { at: 0, n: 30, cont },
                    read(30, 70),
                    block(30..130),
                    read(0, 5),
                    block(130..135),
                    Out::End,
                ],
                "{cont:?}"
            );
            // The reported read was offered the held block's room; its
            // samples moved to the front, and the next read had the rest.
            assert_eq!(src.offered, vec![100, 70, 70, 100, 95], "{cont:?}");
        }
        // A report on the first read of a block needs no early end.
        let cont = ReadContinuity {
            discontinuity: Some(7),
            ..Default::default()
        };
        let mut src = Script::new(vec![Step::Deliver(30, cont), Step::Zero]);
        let mut fill = BlockFill::new(100);
        assert_eq!(
            drive(&mut fill, &mut src),
            vec![Out::Read { at: 0, n: 30, cont }, block(0..30), Out::End]
        );
    }

    #[test]
    fn a_stall_hands_over_the_held_samples_then_opens_a_segment() {
        let mut src = Script::new(vec![
            deliver(30),
            Step::Stall,
            deliver(30),
            Step::Stall,
            Step::Deliver(
                10,
                ReadContinuity {
                    discontinuity: Some(500),
                    ..Default::default()
                },
            ),
            Step::Zero,
        ]);
        let mut fill = BlockFill::new(100);
        let out = drive(&mut fill, &mut src);
        let after_stall = |d: u64, n: usize| Out::Read {
            at: 0,
            n,
            cont: ReadContinuity {
                discontinuity: Some(d),
                ..Default::default()
            },
        };
        assert_eq!(
            out,
            vec![
                read(0, 30),
                block(0..30),
                Out::Stalled,
                // At least a zero-length discontinuity after a stall.
                after_stall(0, 30),
                block(30..60),
                Out::Stalled,
                // A discontinuity the source reported itself is kept.
                after_stall(500, 10),
                block(60..70),
                Out::End,
            ]
        );
        // Only the block handed over ahead of a stall says so.
        let mut src = Script::new(vec![deliver(30), Step::Stall, deliver(5), Step::Zero]);
        let mut fill = BlockFill::new(100);
        let stop = src.stop.clone();
        let mut follows = Vec::new();
        loop {
            match fill.next(&mut src, &stop) {
                Fill::Block(_) => follows.push(fill.stall_follows()),
                Fill::End => break,
                _ => {}
            }
        }
        assert_eq!(follows, vec![true, false]);
        // A stall with nothing held reports itself at once.
        let mut src = Script::new(vec![Step::Stall, deliver(4), Step::Zero]);
        let mut fill = BlockFill::new(100);
        assert_eq!(
            drive(&mut fill, &mut src),
            vec![Out::Stalled, after_stall(0, 4), block(0..4), Out::End]
        );
    }

    #[test]
    fn the_end_of_the_stream_hands_over_the_held_samples_first() {
        let mut src = Script::new(vec![deliver(30), deliver(20), Step::Zero]);
        let mut fill = BlockFill::new(100);
        assert_eq!(
            drive(&mut fill, &mut src),
            vec![read(0, 30), read(30, 20), block(0..50), Out::End]
        );
        let mut src = Script::new(vec![Step::Zero]);
        let mut fill = BlockFill::new(100);
        assert_eq!(drive(&mut fill, &mut src), vec![Out::End]);
    }

    #[test]
    fn a_read_error_hands_over_the_held_samples_first() {
        let mut src = Script::new(vec![deliver(30), Step::Fail]);
        let mut fill = BlockFill::new(100);
        assert_eq!(
            drive(&mut fill, &mut src),
            vec![read(0, 30), block(0..30), Out::Error]
        );
        let mut src = Script::new(vec![Step::Fail]);
        let mut fill = BlockFill::new(100);
        assert_eq!(drive(&mut fill, &mut src), vec![Out::Error]);
    }

    #[test]
    fn a_stop_hands_over_the_held_samples_and_reads_no_more() {
        let mut src = Script::new(vec![deliver(30), Step::DeliverAndStop(20), deliver(10)]);
        let mut fill = BlockFill::new(100);
        assert_eq!(
            drive(&mut fill, &mut src),
            vec![read(0, 30), read(30, 20), block(0..50), Out::End]
        );
        assert_eq!(src.offered, vec![100, 70], "no read after the stop");
        // A stop with nothing held ends at once, without a read.
        let mut src = Script::new(vec![deliver(10)]);
        src.stop.store(true, Ordering::Relaxed);
        let mut fill = BlockFill::new(100);
        assert_eq!(drive(&mut fill, &mut src), vec![Out::End]);
        assert!(src.offered.is_empty());
    }
}
