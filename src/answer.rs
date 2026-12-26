//! The answer of a server that does not wait for the whole request.
//!
//! ureq reads an answer only after the last byte of the request. A server that refuses or gives up
//! earlier answers and closes the connection. The next write fails, and the answer, the only place that
//! says why, stays unread.

use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, NextTimeout, RustlsConnector, Transport};
use ureq::Error;

/// The most of an answer that an error shows, in bytes.
const SHOWN: usize = 4096;
/// How long to wait for the answer after the connection broke.
const WAIT: Duration = Duration::from_secs(5);

/// TLS as ureq does it, with a transport on both sides. TLS does not read while a write is pending, so the
/// lower one reports a failed write as done and leaves its error to the upper one, which then reads.
#[derive(Debug, Default)]
pub struct Tls(RustlsConnector);

impl<T: Transport> Connector<T> for Tls {
    type Out = Above<<RustlsConnector as Connector<Below<T>>>::Out>;

    fn connect(&self, details: &ConnectionDetails, chained: Option<T>) -> Result<Option<Self::Out>, Error> {
        let broken = Broken::default();
        let below = chained.map(|inner| Below { inner, broken: broken.clone() });
        let inner = self.0.connect(details, below)?;
        // The handshake is over: from here on `Above` sees every write.
        *lock(&broken) = Some(Ok(()));
        Ok(inner.map(|inner| Above { inner, broken, started: Instant::now(), sent: 0 }))
    }
}

/// How the last write went. None until `Above` looks at it.
type Broken = Arc<Mutex<Option<io::Result<()>>>>;

fn lock(broken: &Broken) -> std::sync::MutexGuard<'_, Option<io::Result<()>>> {
    broken.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
pub struct Below<T> {
    inner: T,
    broken: Broken,
}

#[derive(Debug)]
pub struct Above<T> {
    inner: T,
    broken: Broken,
    started: Instant,
    sent: u64,
}

impl<T: Transport> Transport for Below<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let done = self.inner.transmit_output(amount, timeout);
        match (done, &mut *lock(&self.broken)) {
            // One write of `Above` can be several here. The first error is the cause.
            (Err(Error::Io(error)), Some(last)) => {
                if last.is_ok() {
                    *last = Err(error);
                }
                Ok(())
            }
            (done, _) => done,
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }
}

impl<T: Transport> Transport for Above<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.inner.transmit_output(amount, timeout)?;
        let Some(Err(error)) = lock(&self.broken).replace(Ok(())) else {
            self.sent += amount as u64;
            return Ok(());
        };
        let (seconds, broke) = (self.started.elapsed().as_secs(), Instant::now());
        while self.inner.buffers().input().len() < SHOWN {
            let left = WAIT.saturating_sub(broke.elapsed());
            let limit = NextTimeout { after: left.into(), ..timeout };
            if left.is_zero() || !matches!(self.inner.await_input(limit), Ok(true)) {
                break;
            }
        }
        let input = self.inner.buffers().input();
        let answer = match String::from_utf8_lossy(&input[..input.len().min(SHOWN)]) {
            text if text.is_empty() => "no answer came from the server".to_string(),
            text => format!("the server answered: {text}"),
        };
        let text = format!("the connection broke after {} bytes and {seconds} s: {error}; {answer}", self.sent);
        Err(Error::Io(io::Error::new(error.kind(), text)))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}
