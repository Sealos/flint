//! A local port on which every connection is refused, for tests of the core and its front ends
//! (feature `test-support`).

use std::net::{Ipv4Addr, SocketAddr};

use tokio::net::TcpSocket;

/// A port of 127.0.0.1 that nothing listens on, held until this is dropped: its socket is bound and
/// never listens. A port that was only looked up and given back may go to another test's server.
#[derive(Debug)]
pub struct ClosedPort(TcpSocket);

impl ClosedPort {
    /// # Panics
    /// If the system has no port to give.
    #[must_use = "the port is given back when this is dropped"]
    pub fn hold() -> Self {
        let socket = TcpSocket::new_v4().expect("a socket");
        let any = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        socket.bind(any).expect("a free local port");
        Self(socket)
    }

    /// The port's number.
    pub fn port(&self) -> u16 {
        self.0.local_addr().expect("a bound socket").port()
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::net::{TcpListener, TcpStream};

    use super::*;

    #[test]
    fn it_refuses_connections_and_no_one_else_can_take_it() {
        let closed = ClosedPort::hold();
        let at = (Ipv4Addr::LOCALHOST, closed.port());
        let refused = TcpStream::connect(at).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
        let taken = TcpListener::bind(at).unwrap_err();
        assert_eq!(taken.kind(), ErrorKind::AddrInUse);
    }
}
