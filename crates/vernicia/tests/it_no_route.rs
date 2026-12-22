//! IT-TST-002, IT-TST-003: `tools/test-it.sh` runs the IT tier with no route to a real host. A connect to a
//! TEST-NET address (RFC 5737, RFC 3849) must fail at once with ENETUNREACH (`assert_no_route` of the testkit). The
//! test sends no data. Outside the namespace the connect waits for the timeout or gets a refusal, and the test fails.
#![cfg(feature = "it")]

use std::net::TcpStream;

#[test]
fn no_route_to_a_public_address() {
    vernicia_testkit::net::assert_no_route();
}

#[test]
fn loopback_is_up() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    TcpStream::connect(listener.local_addr().unwrap()).unwrap();
}
