use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

const FIXTURE_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) struct TestListener {
    listener: TcpListener,
}

impl TestListener {
    pub fn bind() -> io::Result<(Self, SocketAddr)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        Ok((Self { listener }, address))
    }

    pub fn accept(&self) -> io::Result<TcpStream> {
        self.accept_for(FIXTURE_TIMEOUT)
    }

    pub fn accept_for(&self, timeout: Duration) -> io::Result<TcpStream> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(false)?;
                    socket.set_read_timeout(Some(FIXTURE_TIMEOUT))?;
                    socket.set_write_timeout(Some(FIXTURE_TIMEOUT))?;
                    return Ok(socket);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "test client did not connect",
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

pub(crate) fn read_request(socket: &mut TcpStream) -> io::Result<Vec<u8>> {
    read_request_within(socket, FIXTURE_TIMEOUT)
}

pub(crate) fn read_request_within(
    socket: &mut TcpStream,
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut request = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "incomplete test request",
            ));
        }
        socket.set_read_timeout(Some(remaining))?;
        let read = socket.read(&mut buffer)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete test request",
            ));
        }
        if request.len() + read > 16 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "test request headers exceed 16 KiB",
            ));
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            return Ok(request);
        }
    }
}

pub(crate) fn write_all(socket: &mut TcpStream, bytes: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + FIXTURE_TIMEOUT;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "test response write timed out",
            ));
        }
        socket.set_write_timeout(Some(timeout))?;
        let written = socket.write(remaining)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "test response write stopped",
            ));
        }
        remaining = &remaining[written..];
    }
    Ok(())
}

pub(crate) struct TestServer {
    address: SocketAddr,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    maximum: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    thread: Option<thread::JoinHandle<thread::Result<()>>>,
}
impl TestServer {
    pub fn start(handler: impl Fn(TcpStream) + Send + Sync + 'static) -> io::Result<Self> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        let (listener, address) = TestListener::bind()?;
        let stop = Arc::new(AtomicBool::new(false));
        let maximum = Arc::new(AtomicUsize::new(0));
        let signal = stop.clone();
        let high = maximum.clone();
        let handler = Arc::new(handler);
        let worker = thread::spawn(move || {
            let active = Arc::new(AtomicUsize::new(0));
            let mut workers = Vec::new();
            let mut sockets = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !signal.load(Ordering::SeqCst) && Instant::now() < deadline {
                let Ok(socket) = listener.accept_for(Duration::from_millis(20)) else {
                    continue;
                };
                // A fixture must not accidentally turn a failing test into unbounded threads.
                if active.load(Ordering::SeqCst) >= 8 {
                    continue;
                }
                if let Ok(control) = socket.try_clone() {
                    sockets.push(control);
                }
                let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                high.fetch_max(count, Ordering::SeqCst);
                let active = active.clone();
                let handler = handler.clone();
                workers.push(thread::spawn(move || {
                    struct Guard(Arc<AtomicUsize>, Option<TcpStream>);
                    impl Drop for Guard {
                        fn drop(&mut self) {
                            if let Some(control) = &self.1 {
                                let _ = control.shutdown(std::net::Shutdown::Both);
                            }
                            self.0.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    let _guard = Guard(active, socket.try_clone().ok());
                    handler(socket);
                }));
                // Control handles are bounded by the fixture's total request limit.
                if sockets.len() >= 256 {
                    break;
                }
            }
            for socket in sockets {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
            let mut failure = None;
            for worker in workers {
                if let Err(error) = worker.join() {
                    failure.get_or_insert(error);
                }
            }
            match failure {
                Some(error) => Err(error),
                None => Ok(()),
            }
        });
        Ok(Self {
            address,
            stop,
            maximum,
            thread: Some(worker),
        })
    }
    pub fn address(&self) -> SocketAddr {
        self.address
    }
    pub fn maximum(&self) -> usize {
        self.maximum.load(std::sync::atomic::Ordering::SeqCst)
    }
}
impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(worker) = self.thread.take() {
            let outcome = worker.join().and_then(|result| result);
            if let Err(error) = outcome
                && !thread::panicking()
            {
                std::panic::resume_unwind(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_handler_panic_is_not_silently_successful() {
        let server = TestServer::start(|mut socket| {
            read_request(&mut socket).unwrap();
            panic!("intentional fixture assertion failure");
        })
        .unwrap();
        let mut socket = TcpStream::connect(server.address()).unwrap();
        socket.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let _ = socket.read_to_end(&mut Vec::new());
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(server))).is_err());
    }

    #[test]
    fn server_drop_stops_idle_connections() {
        let server = TestServer::start(|mut socket| {
            let _ = read_request(&mut socket);
        })
        .unwrap();
        let _idle = TcpStream::connect(server.address()).unwrap();
        let started = Instant::now();
        drop(server);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn server_reports_max_active_requests() {
        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gate = active.clone();
        let server = TestServer::start(move |mut socket| {
            read_request(&mut socket).unwrap();
            gate.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_millis(500);
            while gate.load(std::sync::atomic::Ordering::SeqCst) < 3 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            write_all(&mut socket, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
        })
        .unwrap();
        let clients: Vec<_> = (0..3)
            .map(|_| {
                let address = server.address();
                thread::spawn(move || {
                    let mut socket = TcpStream::connect(address).unwrap();
                    socket.set_read_timeout(Some(FIXTURE_TIMEOUT)).unwrap();
                    socket.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
                    let mut response = Vec::new();
                    socket.read_to_end(&mut response).unwrap();
                    assert!(response.starts_with(b"HTTP/1.1 200"));
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }
        assert_eq!(server.maximum(), 3);
        drop(server);
    }

    #[test]
    fn server_handles_split_headers_and_stops_on_deadline() {
        let (listener, address) = TestListener::bind().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let sender = thread::spawn(move || {
            let mut socket = TcpStream::connect(address).unwrap();
            socket
                .write_all(b"GET / HTTP/1.1\r\nRange: bytes=0-")
                .unwrap();
            sent.send(()).unwrap();
            thread::sleep(Duration::from_millis(300));
            socket.write_all(b"65535\r\n\r\n").unwrap();
        });
        received.recv_timeout(FIXTURE_TIMEOUT).unwrap();
        let mut socket = listener.accept().unwrap();
        let request = read_request(&mut socket).unwrap();
        sender.join().unwrap();
        assert_eq!(request, b"GET / HTTP/1.1\r\nRange: bytes=0-65535\r\n\r\n");

        let oversized = thread::spawn(move || {
            let mut socket = TcpStream::connect(address).unwrap();
            let _ = socket.write_all(&vec![b'x'; 17 * 1024]);
        });
        let mut socket = listener.accept().unwrap();
        assert!(
            read_request(&mut socket).is_err(),
            "oversized headers must be rejected"
        );
        oversized.join().unwrap();

        let started = Instant::now();
        assert!(listener.accept_for(Duration::from_millis(40)).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        let mut idle = TcpStream::connect(address).unwrap();
        idle.write_all(b"GET / HTTP/1.1\r\n").unwrap();
        let mut socket = listener.accept().unwrap();
        let started = Instant::now();
        assert!(read_request(&mut socket).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
