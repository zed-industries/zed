use crate::host::{Session, client_dir, context, network, run, tcp_echo_server, udp_echo_server};
use sandbox_linux::{
    Access::{Allow, Deny},
    NetRule, NetTarget, PortSet,
};
use std::net::UdpSocket;

#[test]
fn remembered_network_answer_applies_to_later_executions() {
    use sandbox_linux::{Access, Decision, Handler, NetHost, Protocol, RequestedAccess, Rule};
    let context = context();
    let dir = client_dir();
    let port = tcp_echo_server(2);
    let destination = format!("tcp/127.0.0.1:{port}");
    let remembered = NetRule::parse(&destination, Allow).unwrap();
    let (send, prompts) = std::sync::mpsc::channel();
    let handler = Handler::new(move |request, responder| {
        send.send(request.items).unwrap();
        responder.respond(Decision {
            allow: true,
            remember: vec![Rule::Net(remembered.clone())],
        });
    });
    let sandbox = network(
        &context,
        vec![NetRule::parse(&destination, Access::Ask(handler)).unwrap()],
    );
    for _ in 0..2 {
        run(
            &sandbox,
            dir.path(),
            &format!("python3 client.py tcp 127.0.0.1 {port}"),
        );
    }
    assert_eq!(
        prompts.try_iter().collect::<Vec<_>>(),
        [vec![RequestedAccess::Net {
            host: NetHost::Ip("127.0.0.1".parse().unwrap()),
            protocol: Protocol::Tcp,
            port,
        }]]
    );
}

#[test]
fn one_unconnected_udp_socket_checks_each_destination() {
    use crate::harness::{denials, wait_for_denial};
    use sandbox_linux::{NetHost, Protocol, RequestedAccess};
    let context = context();
    let dir = tempfile::tempdir().unwrap();
    let allowed = udp_echo_server();
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    let denied = peer.local_addr().unwrap().port();
    let sandbox = network(
        &context,
        vec![
            NetRule::parse(&format!("udp/loopback:{allowed},{denied}"), Allow).unwrap(),
            NetRule::parse(&format!("udp/127.0.0.1:{denied}"), Deny).unwrap(),
            NetRule::new(NetTarget::Any, Allow).tcp_only(),
        ],
    );
    let reports = denials(&sandbox);
    let mut guest = Session::start(
        &sandbox,
        dir.path(),
        &format!(
            r#"python3 -c '
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
for port in [{allowed}, {denied}, {allowed}]:
    s.sendto(b"x", ("127.0.0.1", port))
    if port == {allowed}:
        assert s.recv(1) == b"x"
print("sent", flush=True)
input()
'"#
        ),
    );
    assert_eq!(guest.line(), "sent");
    wait_for_denial(
        &reports,
        RequestedAccess::Net {
            host: NetHost::Ip("127.0.0.1".parse().unwrap()),
            port: denied,
            protocol: Protocol::Udp,
        },
    )
    .unwrap();
    guest.resume();
    guest.finish();
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        peer.recv(&mut [0]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn only_the_last_matching_protocol_port_and_address_count() {
    let context = context();
    let dir = client_dir();
    let port = tcp_echo_server(1);
    let sandbox = network(
        &context,
        vec![
            NetRule::new(NetTarget::Any, Deny),
            NetRule::new(NetTarget::Ip("127.0.0.0/24".parse().unwrap()), Allow)
                .tcp_only()
                .ports(PortSet::Ranges(vec![1..=10, port - 1..=port])),
            NetRule::new(NetTarget::Loopback, Deny).udp_only(),
            NetRule::new(NetTarget::Loopback, Deny).ports(PortSet::single(port - 1)),
            NetRule::new(NetTarget::LocalNetwork, Deny),
        ],
    );
    run(
        &sandbox,
        dir.path(),
        &format!("python3 client.py tcp 127.0.0.1 {port}"),
    );
}

#[test]
fn widening_to_all_ports_preserves_unconnected_udp_on_the_next_execution() {
    let context = context();
    let dir = client_dir();
    let port = udp_echo_server();
    let rule = NetRule::new(NetTarget::Loopback, Allow).udp_only();
    let sandbox = network(&context, vec![rule.clone().ports(PortSet::single(port))]);
    let script = format!("python3 client.py udp 127.0.0.1 {port} sendto");
    run(&sandbox, dir.path(), &script);
    sandbox
        .update_policy(&sandbox_linux::SandboxPolicy {
            fs: vec![sandbox_linux::FsRule::new("/").unwrap().read(Allow)],
            net: vec![rule],
        })
        .unwrap();
    run(&sandbox, dir.path(), &script);
}

#[test]
fn widening_to_a_large_explicit_range_preserves_unconnected_udp() {
    let context = context();
    let dir = client_dir();
    let port = udp_echo_server();
    let sandbox = network(
        &context,
        vec![
            NetRule::new(NetTarget::Loopback, Allow)
                .udp_only()
                .ports(PortSet::Ranges(vec![port - 256..=port])),
        ],
    );
    run(
        &sandbox,
        dir.path(),
        &format!("python3 client.py udp 127.0.0.1 {port} sendto"),
    );
}

#[test]
fn unrestricted_udp_can_choose_its_dns_server() {
    let context = context();
    let dir = client_dir();
    let server = UdpSocket::bind("10.91.0.1:53").unwrap();
    let sandbox = network(&context, vec![NetRule::new(NetTarget::Any, Allow)]);
    // A valid DNS query. A synthetic answer isn't evidence of delivery.
    let guest = Session::start(
        &sandbox,
        dir.path(),
        r#"python3 -c '
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
s.sendto(bytes.fromhex("123401000001000000000000076578616d706c6503636f6d0000010001"), ("10.91.0.1",53))
print("sent", flush=True)
assert s.recv(512)[3] & 15 == 3
'"#,
    );
    assert_eq!(guest.line(), "sent");
    server
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .unwrap();
    let mut query = [0; 512];
    let (length, peer) = server
        .recv_from(&mut query)
        .expect("chosen DNS server did not receive query");
    query[2..4].copy_from_slice(&[0x81, 0x83]);
    server.send_to(&query[..length], peer).unwrap();
    guest.finish();
}

#[test]
fn unrestricted_tcp_can_choose_its_dns_server() {
    use std::io::{Read as _, Write as _};
    use std::time::Duration;
    let context = context();
    let dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("10.91.0.1:53").unwrap();
    let sandbox = network(&context, vec![NetRule::new(NetTarget::Any, Allow)]);
    let guest = Session::start(
        &sandbox,
        dir.path(),
        r#"python3 -c '
import socket
s = socket.create_connection(("10.91.0.1", 53), timeout=5)
s.sendall(bytes.fromhex("001d123401000001000000000000076578616d706c6503636f6d0000010001"))
print("sent", flush=True)
assert s.makefile("rb").read(31)[5] & 15 == 3
'"#,
    );
    assert_eq!(guest.line(), "sent");
    listener.set_nonblocking(true).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "chosen DNS server received no connection"
                );
                std::thread::yield_now();
            }
            Err(error) => panic!("accepting DNS connection: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut query = [0; 31];
    stream.read_exact(&mut query).unwrap();
    query[4..6].copy_from_slice(&[0x81, 0x83]);
    stream.write_all(&query).unwrap();
    guest.finish();
}
