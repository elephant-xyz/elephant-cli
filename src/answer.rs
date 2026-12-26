//! The answer of a server that does not wait for the whole request.
//!
//! ureq reads an answer only after the last byte of the request. A server that refuses or gives up
//! earlier answers and closes the connection. The next write fails, and the answer, the only place that
//! says why, stays unread.

use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use ureq::unversioned::transport::{
    time::Duration, Buffers, ConnectProxyConnector, ConnectionDetails, Connector, NextTimeout, RustlsConnector, SocksConnector,
    TcpConnector, Transport,
};
use ureq::Error;

/// The connectors ureq uses by default, with a transport on both sides of TLS. TLS does not read while a
/// write is pending, so the lower one reports a failed write as done and leaves its error to the upper one.
pub fn connector() -> impl Connector {
    let broken = Broken::default();
    ().chain(SocksConnector::default())
        .chain(ConnectProxyConnector::default())
        .chain(TcpConnector::default())
        .chain(Below(broken.clone()))
        .chain(RustlsConnector::default())
        .chain(Above(broken))
}

/// The error of the write that failed.
type Broken = Arc<Mutex<Option<io::Error>>>;

#[derive(Debug)]
struct Below(Broken);

#[derive(Debug)]
struct Above(Broken);

#[derive(Debug)]
struct Wire<T> {
    inner: T,
    broken: Broken,
}

#[derive(Debug)]
struct Request<T> {
    inner: T,
    broken: Broken,
    started: Instant,
    sent: u64,
}

impl<T: Transport> Connector<T> for Below {
    type Out = Wire<T>;

    fn connect(&self, _: &ConnectionDetails, chained: Option<T>) -> Result<Option<Wire<T>>, Error> {
        Ok(chained.map(|inner| Wire { inner, broken: self.0.clone() }))
    }
}

impl<T: Transport> Connector<T> for Above {
    type Out = Request<T>;

    fn connect(&self, _: &ConnectionDetails, chained: Option<T>) -> Result<Option<Request<T>>, Error> {
        Ok(chained.map(|inner| Request { inner, broken: self.0.clone(), started: Instant::now(), sent: 0 }))
    }
}

impl<T: Transport> Transport for Wire<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        match self.inner.transmit_output(amount, timeout) {
            Err(Error::Io(error)) => {
                self.broken.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(error);
                Ok(())
            }
            other => other,
        }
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

impl<T: Transport> Transport for Request<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let done = self.inner.transmit_output(amount, timeout);
        let Some(error) = self.broken.lock().unwrap_or_else(PoisonError::into_inner).take() else {
            self.sent += amount as u64;
            return done;
        };
        let mut limit = timeout;
        limit.after = Duration::from_secs(5);
        while self.inner.buffers().input().len() < 4096 && matches!(self.inner.await_input(limit), Ok(true)) {}
        let answer = String::from_utf8_lossy(self.inner.buffers().input()).into_owned();
        let answer = if answer.is_empty() { "it sent no answer".into() } else { format!("the server answered: {answer}") };
        let seconds = self.started.elapsed().as_secs();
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
