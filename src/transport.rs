//! Loopback TCP transport: connect-once-per-request, non-blocking, fire-and-forget.
//!
//! Robustness rules: connect to `127.0.0.1:<port>` only,
//! with a tiny timeout; attempt the connect at most once per request; on any
//! failure, mark the connection dead for the rest of the request and silently
//! no-op. A down server must be invisible to the user's app.
//!
//! The one exception (trace mode only) is the request summary: it is sent with
//! [`Conn::send_final`], which makes a single fresh connect attempt (same
//! timeout) if the request's connection is already dead, because Yerd needs the
//! summary to account for drops.

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::time::Duration;

/// Connect timeout — small enough to never perceptibly delay a request.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(50);

/// Per-request connection state. Held in thread-local request context.
pub enum Conn {
    /// Connect not yet attempted this request.
    Idle,
    /// Live connection to the dump server.
    Live(TcpStream),
    /// Connect failed this request; do not retry until next request.
    Dead,
}

impl Conn {
    /// Write one already-serialized, newline-terminated frame line. Returns
    /// whether the whole line was written.
    ///
    /// Lazily connects on first use. All errors are swallowed; a failed connect
    /// transitions to [`Conn::Dead`] so we attempt it at most once per request.
    pub fn send(&mut self, port: u16, line: &str) -> bool {
        if matches!(self, Conn::Idle) {
            *self = match Self::connect(port) {
                Some(stream) => Conn::Live(stream),
                None => Conn::Dead,
            };
        }

        if let Conn::Live(stream) = self {
            // Fire-and-forget. On a full kernel buffer (slow/absent reader) a
            // non-blocking `write_all` may emit a partial line then `WouldBlock`;
            // we mark the connection Dead so we never send a corrupt continuation
            // afterwards. Yerd drops the one unparseable line. Telemetry is
            // best-effort and must never stall the request.
            if stream.write_all(line.as_bytes()).is_err() {
                *self = Conn::Dead;
                return false;
            }
            return true;
        }
        false
    }

    /// Send the request's last frame (the trace-mode summary). Like [`send`],
    /// but if the connection was already unusable (dead from an earlier failed
    /// connect/write, or the write fails now) it makes **one** fresh connect
    /// attempt, bounded by the same connect timeout, and writes the line there.
    ///
    /// If the connection was never attempted (`Idle`), the normal lazy connect
    /// *is* that one attempt — no second try. Returns whether the line was sent.
    ///
    /// [`send`]: Conn::send
    pub fn send_final(&mut self, port: u16, line: &str) -> bool {
        let was_idle = matches!(self, Conn::Idle);
        if !matches!(self, Conn::Dead) && self.send(port, line) {
            return true;
        }
        if was_idle {
            return false;
        }
        // Replacing the old stream drops (closes) it, so any partial line left
        // on it is discarded by Yerd rather than glued to the summary.
        *self = Conn::Idle;
        self.send(port, line)
    }

    fn connect(port: u16) -> Option<TcpStream> {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let stream = TcpStream::connect_timeout(&addr.into(), CONNECT_TIMEOUT).ok()?;
        // Non-blocking so a slow/full receiver can never block the FPM worker.
        stream.set_nonblocking(true).ok()?;
        let _ = stream.set_nodelay(true);
        Some(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::time::Instant;

    fn listener() -> (TcpListener, u16) {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    /// A loopback port with nothing listening on it.
    fn closed_port() -> u16 {
        let (l, port) = listener();
        drop(l);
        port
    }

    fn read_line(l: &TcpListener) -> String {
        let (s, _) = l.accept().expect("accept");
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).expect("read");
        line
    }

    #[test]
    fn send_reports_success_and_failure() {
        let (l, port) = listener();
        let mut c = Conn::Idle;
        assert!(c.send(port, "a\n"));
        assert!(c.send(port, "b\n"));
        drop(c);
        let (s, _) = l.accept().unwrap();
        let lines: Vec<String> = BufReader::new(s).lines().map(Result::unwrap).collect();
        assert_eq!(lines, ["a", "b"]);

        let mut dead = Conn::Idle;
        assert!(!dead.send(closed_port(), "x\n"));
        assert!(matches!(dead, Conn::Dead));
        assert!(!dead.send(closed_port(), "x\n"));
    }

    #[test]
    fn final_send_reconnects_once_after_dead_connection() {
        let (l, port) = listener();
        let mut c = Conn::Dead; // e.g. an earlier write hit WouldBlock
        assert!(c.send_final(port, "summary\n"));
        drop(c);
        assert_eq!(read_line(&l), "summary\n");
        // Exactly one fresh connection was made.
        l.set_nonblocking(true).unwrap();
        assert!(l.accept().is_err());
    }

    #[test]
    fn final_send_on_idle_does_not_retry_and_never_blocks() {
        let port = closed_port();
        let t = Instant::now();
        let mut c = Conn::Idle;
        assert!(!c.send_final(port, "summary\n"));
        assert!(matches!(c, Conn::Dead));
        let mut d = Conn::Dead;
        assert!(!d.send_final(port, "summary\n"));
        // Two bounded attempts in total; each is capped by CONNECT_TIMEOUT.
        assert!(t.elapsed() < CONNECT_TIMEOUT * 2 + Duration::from_millis(100));
    }
}
