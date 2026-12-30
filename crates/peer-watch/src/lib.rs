//! Notices a TCP peer that vanished without closing its connection: its
//! power, its cable, its Wi-Fi. A receiver would otherwise wait for its
//! stream forever.
//!
//! A peer that only sends nothing stays connected, however long: its system
//! answers for it.

use std::io::{Error, ErrorKind, Result};
use std::time::Duration;

pub use socket2::SockRef;
use socket2::TcpKeepalive;

/// How long a connection may be quiet before the peer's system is asked
/// whether it is still there.
pub const QUIET: Duration = Duration::from_secs(5);
/// How often it is asked then, and how many times without an answer before
/// the connection is lost: 15 s after the last sign of the peer.
pub const ASK_EVERY: Duration = Duration::from_secs(2);
pub const ASKED: u32 = 5;

/// Has the system watch a connection (a `&TcpStream` of std's or tokio's):
/// once the peer has vanished, reading fails, with an error that
/// [`vanished`] knows.
pub fn notice_vanished<'a>(stream: impl Into<SockRef<'a>>) -> Result<()> {
    let socket = stream.into();
    socket.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(QUIET)
            .with_interval(ASK_EVERY)
            .with_retries(ASKED),
    )?;
    // The system doesn't ask while something it sent isn't confirmed, and
    // Linux waits about 15 minutes for that by itself.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    socket.set_tcp_user_timeout(Some(QUIET + ASK_EVERY * ASKED))?;
    Ok(())
}

/// Whether [`notice_vanished`] is on for a connection, as far as the system
/// tells.
pub fn is_watched<'a>(stream: impl Into<SockRef<'a>>) -> Result<bool> {
    let socket = stream.into();
    let watched = socket.keepalive()? && socket.tcp_keepalive_retries()? == ASKED;
    // (Windows doesn't tell these.)
    #[cfg(not(windows))]
    let watched = watched
        && socket.tcp_keepalive_time()? == QUIET
        && socket.tcp_keepalive_interval()? == ASK_EVERY;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let watched = watched && socket.tcp_user_timeout()? == Some(QUIET + ASK_EVERY * ASKED);
    Ok(watched)
}

/// Whether an error from reading a connection says that the peer didn't
/// answer, which each system does in its own way. (A read that a timeout of
/// the socket's own ended can look the same.)
pub fn vanished(e: &Error) -> bool {
    use ErrorKind::{ConnectionAborted, HostUnreachable, NetworkUnreachable, TimedOut};
    matches!(
        e.kind(),
        TimedOut | ConnectionAborted | HostUnreachable | NetworkUnreachable
    )
        // WSAENETRESET
        || cfg!(windows) && e.raw_os_error() == Some(10052)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn a_connection_is_watched_once_asked_for() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert!(!is_watched(&stream).unwrap());
        notice_vanished(&stream).unwrap();
        assert!(is_watched(&stream).unwrap());
    }

    #[test]
    fn a_peer_that_didnt_answer_vanished() {
        for kind in [
            ErrorKind::TimedOut,
            ErrorKind::ConnectionAborted,
            ErrorKind::HostUnreachable,
        ] {
            assert!(vanished(&kind.into()), "{kind:?}");
        }
        #[cfg(windows)]
        for code in [10052, 10053, 10060] {
            assert!(vanished(&Error::from_raw_os_error(code)), "{code}");
        }
        assert!(!vanished(&ErrorKind::ConnectionReset.into()));
    }
}
