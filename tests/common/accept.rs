//! Wait for a known fixture client without making another connection.

use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

pub fn pending_connection(listener: &TcpListener) -> TcpStream {
    // A successful client connect can precede readiness of the accept queue.
    let timeout = Duration::from_secs(2);
    let mut entry = [PollFd::new(listener, PollFlags::IN)];
    let deadline = Instant::now() + timeout;
    let ready = rustix::io::retry_on_intr(|| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        poll(&mut entry, Some(&Timespec::try_from(remaining).unwrap()))
    })
    .unwrap();
    assert_eq!(ready, 1, "no pending connection");
    let (stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream
}
