//! IT-TST-003: in `tools/test-it.sh` a request to a public host fails, and the failure names the host.
//!
//! The test first proves that no route exists. Outside the script that check fails at the TEST-NET connect, before
//! a name lookup, so the test never contacts a public host.
#![cfg(feature = "it")]

use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;
use vernicia_testkit::http::{FakeServer, Response};
use vernicia_testkit::net::assert_no_route;

const PUBLIC_HOSTS: [&str; 3] = [
    "tile.openstreetmap.org",
    "a.tile.openstreetmap.org",
    "example.com",
];

/// A connect as an HTTPS client makes it: a name lookup, then a connect to each address.
fn connect(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let mut last = None;
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
            Ok(conn) => return Ok(conn),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no address")))
}

/// Fails with the name of the first host that a connect reaches.
fn check(hosts: &[(&str, u16)]) {
    for &(host, port) in hosts {
        match connect(host, port) {
            Ok(conn) => panic!(
                "a test reached the public host {host} at {:?}",
                conn.peer_addr()
            ),
            Err(e) => eprintln!("{host}: blocked: {e}"),
        }
    }
}

#[test]
fn no_request_reaches_a_public_host() {
    assert_no_route();
    check(&PUBLIC_HOSTS.map(|h| (h, 443)));
}

/// The control of the message: a connect that gets through, by name, to a local server.
#[test]
#[should_panic(expected = "a test reached the public host localhost at")]
fn guard_names_the_host() {
    let server = FakeServer::start(|_| Response::ok(""));
    check(&[("localhost", server.addr().port())]);
}
