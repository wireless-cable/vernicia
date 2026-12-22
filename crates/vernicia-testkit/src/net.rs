//! Network checks for the IT tier. `tools/test-it.sh` runs the tests in a network namespace with only loopback.

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// Panics when a route to a public address exists, that is, when the test runs outside `tools/test-it.sh`. A
/// connect to a TEST-NET address (RFC 5737, RFC 3849) must fail at once with ENETUNREACH. It sends no data. Outside
/// the namespace the connect waits for the timeout or gets a refusal.
pub fn assert_no_route() {
    for addr in ["192.0.2.1:9", "[2001:db8::1]:9"] {
        let addr: SocketAddr = addr.parse().unwrap();
        match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
            Err(e) if e.kind() == ErrorKind::NetworkUnreachable => {}
            other => panic!(
                "connect to {addr}: {other:?}. A route exists: the test runs outside tools/test-it.sh"
            ),
        }
    }
}
