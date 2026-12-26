//! Wait for a known fixture client without making another connection.

use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};

pub fn pending_connection(listener: &TcpListener) -> TcpStream {
    // A successful client connect can precede readiness of the accept queue.
    let timeout = Duration::from_secs(2);
    let mut entry = [PollFd::new(listener, PollFlags::IN)];
    let wait = Timespec::try_from(timeout).unwrap();
    assert_eq!(
        poll(&mut entry, Some(&wait)).unwrap(),
        1,
        "no pending connection"
    );
    let (stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream
}
