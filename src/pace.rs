//! A connection that fills the line of an upload, and not the queue in front of it.
//!
//! A router queues what the line cannot take, and TCP sends until that queue overflows. Megabytes then
//! wait there, and every other request on the line waits behind them, for seconds. The round trip shows how
//! long the queue is. So a write waits while more than a window of bytes is on its way, and the window
//! follows the round trip. On a line without a queue the window grows until only TCP limits the upload.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, Transport};
use ureq::Error;

/// The seconds of queue to keep. With less, the line runs dry between two looks at it.
const QUEUE: f64 = 0.03;
/// The bytes that may always be on their way.
const FLOOR: usize = 64 << 10;
/// How long the shortest round trip counts. Then the queue drains for a moment and the round trip is
/// measured again, because the route can change, and because another upload can hold a queue of its own.
const AGE: Duration = Duration::from_secs(10);
/// The bytes of one write: what goes out above the window when `HOLD` is over.
const PART: usize = 16 << 10;
/// The longest wait of one write. The upload goes on, whatever the round trip says.
const HOLD: Duration = Duration::from_millis(250);

/// Opens the connection of a request without a proxy and without a timeout for the whole request.
/// It keeps the limits on one write and on the wait for the answer.
#[derive(Debug)]
pub struct Tcp;

impl Connector for Tcp {
    type Out = Paced;

    fn connect(&self, details: &ConnectionDetails, _: Option<()>) -> Result<Option<Paced>, Error> {
        let stream = match details.timeout.not_zero() {
            None => TcpStream::connect(&details.addrs[..])?,
            Some(within) => {
                let mut tries = details.addrs.iter().map(|addr| TcpStream::connect_timeout(addr, *within));
                let first = tries.next().ok_or(Error::HostNotFound)?;
                tries.fold(first, |stream, next| stream.or(next))?
            }
        };
        stream.set_nodelay(true)?;
        let buffers = LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size());
        let now = Instant::now();
        Ok(Some(Paced { stream, buffers, window: FLOOR, base: f64::MAX, aged: now + AGE, turn: now }))
    }
}

#[derive(Debug)]
pub struct Paced {
    stream: TcpStream,
    buffers: LazyBuffers,
    /// The bytes that may be on their way.
    window: usize,
    /// The shortest round trip, in seconds.
    base: f64,
    /// When to measure `base` again.
    aged: Instant,
    /// When to change the window again: a change shows after one round trip.
    turn: Instant,
}

impl Paced {
    /// Wait until the window has room.
    fn hold(&mut self) {
        let since = Instant::now();
        while let Some((trip, sent)) = line(&self.stream) {
            let now = Instant::now();
            let full = sent >= self.window;
            self.base = self.base.min(trip);
            if now >= self.turn && (full || trip > self.base + QUEUE) {
                self.turn = now + Duration::from_secs_f64(trip);
                if trip < self.base + QUEUE / 2.0 {
                    self.window += self.window / 2;
                } else if now >= self.aged || self.window == FLOOR {
                    (self.base, self.window, self.aged) = (trip, (self.window / 4).max(FLOOR), now + AGE);
                } else {
                    self.window = ((self.window as f64 * (self.base + QUEUE) / trip) as usize).max(FLOOR);
                }
            }
            if !full || since.elapsed() >= HOLD {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Transport for Paced {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        match self.stream.set_write_timeout(timeout.for_write().not_zero().map(|left| *left)) {
            // As in `await_input`: the write then says that the connection is closed.
            Err(error) if cfg!(target_os = "macos") && error.kind() == std::io::ErrorKind::InvalidInput => {}
            set => set?,
        }
        for at in (0..amount).step_by(PART) {
            self.hold();
            self.stream.write_all(&self.buffers.output()[at..amount.min(at + PART)]).map_err(silent)?;
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        match self.stream.set_read_timeout(timeout.not_zero().map(|left| *left)) {
            // macOS refuses this once the other side has closed the connection. A read then returns at once,
            // with what came before.
            Err(error) if cfg!(target_os = "macos") && error.kind() == std::io::ErrorKind::InvalidInput => {}
            set => set?,
        }
        let amount = self.stream.read(self.buffers.input_append_buf()).map_err(silent)?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        false // each upload has a connection of its own
    }
}

/// The system reports a time limit of a socket as if there were nothing to do yet.
fn silent(error: std::io::Error) -> std::io::Error {
    match error.kind() {
        std::io::ErrorKind::WouldBlock => std::io::Error::new(std::io::ErrorKind::TimedOut, "the server was silent for too long"),
        _ => error,
    }
}

/// The smoothed round trip in seconds, and the bytes written but not acknowledged. None if the system does
/// not say: the write then goes ahead.
fn line(stream: &TcpStream) -> Option<(f64, usize)> {
    #[cfg(target_os = "macos")]
    use libc::{tcp_connection_info as Info, TCP_CONNECTION_INFO as INFO};
    #[cfg(not(target_os = "macos"))]
    use libc::{tcp_info as Info, TCP_INFO as INFO};

    let mut size = std::mem::size_of::<Info>() as libc::socklen_t;
    // SAFETY: `Info` holds only integers, for which zero is valid.
    let mut info: Info = unsafe { std::mem::zeroed() };
    // SAFETY: the system writes at most `size` bytes, the size of `info`, and `stream` keeps the socket open.
    if unsafe { libc::getsockopt(stream.as_raw_fd(), libc::IPPROTO_TCP, INFO, (&raw mut info).cast(), &mut size) } != 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    return Some((f64::from(info.tcpi_srtt.max(1)) / 1e3, info.tcpi_snd_sbbytes as usize));
    #[cfg(not(target_os = "macos"))]
    {
        let mut sent: libc::c_int = 0;
        // SAFETY: TIOCOUTQ writes one int.
        let known = unsafe { libc::ioctl(stream.as_raw_fd(), libc::TIOCOUTQ, &mut sent) } == 0;
        known.then_some((f64::from(info.tcpi_rtt.max(1)) / 1e6, sent as usize))
    }
}
