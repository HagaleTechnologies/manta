//! Socket receive timestamps converted to the monotonic clock used by lag reporting.
use std::net::UdpSocket;
use std::time::Instant;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsRawFd;

/// A missing or implausible kernel timestamp falls back to dequeue time.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn monotonic_estimate(seconds: i64, nanos: i64, now: Instant, wall: SystemTime) -> Option<Instant> {
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return None;
    }
    let observed = Duration::new(seconds as u64, nanos as u32);
    let wall = wall.duration_since(UNIX_EPOCH).ok()?;
    let age = wall.checked_sub(observed)?;
    // An hour-old kernel timestamp is a clock step or stale ancillary data,
    // not a usable estimate for a live receive queue.
    if age > Duration::from_secs(3600) {
        return None;
    }
    now.checked_sub(age)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct ReceiveClock {
    wall: SystemTime,
    mono: Instant,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ReceiveClock {
    pub(super) fn new() -> Self {
        Self {
            wall: SystemTime::now(),
            mono: Instant::now(),
        }
    }
    fn wall_is_stable(&self, wall: SystemTime) -> bool {
        let expected = self.wall + self.mono.elapsed();
        let delta = wall
            .duration_since(expected)
            .or_else(|_| expected.duration_since(wall));
        delta.is_ok_and(|delta| delta <= Duration::from_millis(200))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) struct ReceiveClock;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl ReceiveClock {
    pub(super) fn new() -> Self {
        Self
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn enable(socket: &UdpSocket) {
    #[cfg(target_os = "linux")]
    let option = libc::SO_TIMESTAMPNS;
    #[cfg(target_os = "macos")]
    let option = libc::SO_TIMESTAMP;
    let enabled: libc::c_int = 1;
    // SAFETY: the option pointer and length describe the live `enabled` value.
    unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&enabled as *const libc::c_int).cast(),
            std::mem::size_of_val(&enabled) as _,
        );
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn enable(_socket: &UdpSocket) {}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn recv(
    socket: &UdpSocket,
    buf: &mut [u8],
    clock: &ReceiveClock,
) -> std::io::Result<(usize, Instant)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut ancillary = [0usize; 16];
    // SAFETY: zero initialization is valid for msghdr; all pointers below
    // reference live buffers for the duration of recvmsg.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ancillary.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&ancillary) as _;
    // SAFETY: recvmsg writes only within the iovec and ancillary buffers.
    let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let now = Instant::now();
    let wall = SystemTime::now();
    if !clock.wall_is_stable(wall) {
        return Ok((n as usize, now));
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Ok((n as usize, now));
    }
    // SAFETY: CMSG_FIRSTHDR returns null or a header inside msg_control.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    while !header.is_null() {
        // SAFETY: a non-null header returned by libc belongs to msg_control.
        let h = unsafe { &*header };
        #[cfg(target_os = "linux")]
        let expected = libc::SO_TIMESTAMPNS;
        #[cfg(target_os = "macos")]
        let expected = libc::SO_TIMESTAMP;
        if h.cmsg_level == libc::SOL_SOCKET && h.cmsg_type == expected {
            #[cfg(target_os = "linux")]
            let stamp = {
                // SAFETY: cmsg_len is checked before reading the payload.
                if (h.cmsg_len as usize)
                    < unsafe { libc::CMSG_LEN(std::mem::size_of::<libc::timespec>() as _) } as usize
                {
                    break;
                }
                unsafe {
                    std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<libc::timespec>())
                }
            };
            #[cfg(target_os = "macos")]
            let stamp = {
                if (h.cmsg_len as usize)
                    < unsafe { libc::CMSG_LEN(std::mem::size_of::<libc::timeval>() as _) } as usize
                {
                    break;
                }
                unsafe { std::ptr::read_unaligned(libc::CMSG_DATA(header).cast::<libc::timeval>()) }
            };
            #[cfg(target_os = "linux")]
            let nanos = stamp.tv_nsec as i64;
            #[cfg(target_os = "macos")]
            let nanos = (stamp.tv_usec as i64) * 1000;
            return Ok((
                n as usize,
                monotonic_estimate(stamp.tv_sec as i64, nanos, now, wall).unwrap_or(now),
            ));
        }
        // SAFETY: libc bounds iteration to the supplied control buffer.
        header = unsafe { libc::CMSG_NXTHDR(&msg, header) };
    }
    Ok((n as usize, now))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn recv(
    socket: &UdpSocket,
    buf: &mut [u8],
    _clock: &ReceiveClock,
) -> std::io::Result<(usize, Instant)> {
    socket.recv(buf).map(|n| (n, Instant::now()))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    #[test]
    fn rejects_future_and_malformed_wall_clock_timestamps() {
        let now = Instant::now();
        let wall = SystemTime::now();
        assert!(monotonic_estimate(-1, 0, now, wall).is_none());
        assert!(monotonic_estimate(1, 1_000_000_000, now, wall).is_none());
        let future = SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + Duration::from_secs(5);
        assert!(monotonic_estimate(
            future.as_secs() as i64,
            future.subsec_nanos() as i64,
            now,
            wall
        )
        .is_none());
    }
    #[test]
    fn falls_back_when_realtime_clock_steps_after_anchor() {
        let anchor = ReceiveClock::new();
        assert!(anchor.wall_is_stable(SystemTime::now()));
        assert!(!anchor.wall_is_stable(SystemTime::now() + Duration::from_secs(5)));
        assert!(!anchor.wall_is_stable(SystemTime::now() - Duration::from_secs(5)));
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_loopback_datagram_has_a_current_receive_timestamp() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        enable(&receiver);
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender
            .send_to(b"iq", receiver.local_addr().unwrap())
            .unwrap();
        let mut buf = [0u8; 8];
        let (n, at) = recv(&receiver, &mut buf, &ReceiveClock::new()).unwrap();
        assert_eq!(&buf[..n], b"iq");
        assert!(at.elapsed() < Duration::from_secs(1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_socket_timestamp_preserves_a_datagram_held_over_one_second() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        enable(&receiver);
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender
            .send_to(b"old", receiver.local_addr().unwrap())
            .unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        let mut buf = [0u8; 8];
        let clock = ReceiveClock::new();
        let (n, at) = recv(&receiver, &mut buf, &clock).unwrap();
        assert_eq!(&buf[..n], b"old");
        assert!(
            at.elapsed() > Duration::from_secs(1),
            "kernel ingress time must precede dequeue"
        );
    }
}
