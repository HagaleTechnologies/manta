//! MAN-804: a `TcpStream` whose reads never wait past a deadline.
//!
//! tungstenite's `WebSocket::read` loops inside one call until a whole
//! message has arrived: it keeps calling the stream's `read` while a frame
//! is partial, and only a stream error ends the call (tungstenite 0.30.0,
//! `protocol/frame/mod.rs:161-209`, `read_in` at `:234-241`). A socket read
//! timeout therefore bounds each `recv`, not the call: a peer that trickles
//! one byte of a 64 KiB frame every 200 ms holds one `WebSocket::read` for
//! hours. The same loop makes the WebSocket upgrade unbounded as a whole.
//!
//! [`DeadlineStream`] wraps the socket and refuses to start a `recv` at or
//! after its deadline, returning [`io::ErrorKind::TimedOut`] instead, and
//! clamps the socket's own receive timeout to the time left. tungstenite
//! keeps a partial header and payload in its input buffer across a stream
//! error, so a read ended mid-frame resumes on the next call without losing
//! data. The wrapper owns `SO_RCVTIMEO`: callers set the longest single wait
//! with [`DeadlineStream::set_poll`], never through the `Deref` to the
//! `TcpStream`.
//!
//! KiwiSDR is the only user (docs/DECISIONS/2027-01-02-man804-kiwi-stall-deadlines.md);
//! TCI and SDRconnect drive tungstenite the same way and can reuse it.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::ops::Deref;
use std::time::{Duration, Instant};

/// The shortest receive wait the wrapper arms. std rejects a zero socket
/// timeout, and Windows rounds one to whole milliseconds, so a deadline
/// closer than this ends the read without touching the socket.
const MIN_WAIT: Duration = Duration::from_millis(1);

/// A `TcpStream` whose reads never wait past an optional deadline. See the
/// module docs.
#[derive(Debug)]
pub(crate) struct DeadlineStream {
    tcp: TcpStream,
    /// The longest one `recv` may wait.
    poll: Duration,
    /// No `recv` starts at or after this instant.
    deadline: Option<Instant>,
    /// The `SO_RCVTIMEO` last set, so it is set only on change.
    applied: Option<Duration>,
}

impl DeadlineStream {
    /// Wrap `tcp`, with no deadline and `poll` as its receive timeout.
    pub(crate) fn new(tcp: TcpStream, poll: Duration) -> io::Result<Self> {
        let mut stream = Self {
            tcp,
            poll,
            deadline: None,
            applied: None,
        };
        stream.apply(poll)?;
        Ok(stream)
    }

    /// Set the longest single receive wait. Takes effect on the next read.
    pub(crate) fn set_poll(&mut self, poll: Duration) {
        self.poll = poll;
    }

    /// Set (or, with `None`, clear) the instant after which no receive
    /// starts.
    pub(crate) fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn apply(&mut self, timeout: Duration) -> io::Result<()> {
        if self.applied != Some(timeout) {
            self.tcp.set_read_timeout(Some(timeout))?;
            self.applied = Some(timeout);
        }
        Ok(())
    }
}

fn deadline_passed() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "KiwiSDR read deadline passed")
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let (timeout, clamped) = match self.deadline {
                None => (self.poll, false),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left < MIN_WAIT {
                        // Wait out a sub-millisecond remainder, so an error
                        // caused by the deadline never arrives before it.
                        std::thread::sleep(left);
                        return Err(deadline_passed());
                    }
                    if left < self.poll {
                        (left, true)
                    } else {
                        (self.poll, false)
                    }
                }
            };
            self.apply(timeout)?;
            match self.tcp.read(buf) {
                // A receive clamped to the deadline timed out: go round so
                // the error is the deadline's, at or after it, even if the
                // socket timer fired a little early.
                Err(e) if clamped && is_timeout(&e) => continue,
                other => return other,
            }
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

impl Deref for DeadlineStream {
    type Target = TcpStream;

    fn deref(&self) -> &TcpStream {
        &self.tcp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair() -> (TcpListener, TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (listener, client, server)
    }

    /// AC12: with a 10 s poll and nothing arriving, a read armed 100 ms
    /// ahead ends near the deadline, not at the poll.
    #[test]
    fn a_read_never_waits_past_its_deadline() {
        let (_listener, client, _server) = pair();
        let mut stream = DeadlineStream::new(client, Duration::from_secs(10)).unwrap();
        let started = Instant::now();
        stream.set_deadline(Some(started + Duration::from_millis(100)));
        let mut buf = [0u8; 16];
        let err = stream.read(&mut buf).unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ),
            "{err:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(80) && elapsed <= Duration::from_secs(1),
            "read returned after {elapsed:?}"
        );
    }

    /// AC12: a read after the deadline fails at once and leaves waiting
    /// bytes for the next read without a deadline.
    #[test]
    fn a_read_after_the_deadline_fails_at_once_and_keeps_the_data() {
        let (_listener, client, mut server) = pair();
        server.write_all(b"abc").unwrap();
        server.flush().unwrap();
        let mut stream = DeadlineStream::new(client, Duration::from_secs(10)).unwrap();
        // Let the bytes land in the client's receive buffer first.
        std::thread::sleep(Duration::from_millis(50));
        let past = Instant::now();
        stream.set_deadline(Some(past));
        let mut buf = [0u8; 16];
        let started = Instant::now();
        let err = stream.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err:?}");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "a passed deadline must fail at once, took {:?}",
            started.elapsed()
        );
        stream.set_deadline(None);
        let n = stream.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"abc");
    }
}
