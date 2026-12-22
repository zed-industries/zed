use crate::host::{client_dir, context, network, run};
use sandbox_linux::{
    Access::{Allow, Deny},
    AddressClass, NetRule, NetTarget,
};
use std::net::TcpListener;

#[test]
fn loopback_includes_unspecified_addresses_and_the_whole_ipv4_block() {
    for ip in ["127.0.0.0", "127.255.255.255", "::1", "0.0.0.0", "::"] {
        assert_eq!(
            AddressClass::of(ip.parse().unwrap()),
            AddressClass::Loopback,
            "{ip}"
        );
    }
}

#[test]
fn local_network_includes_private_link_local_multicast_shared_and_broadcast() {
    for ip in [
        "10.0.0.1",
        "172.16.0.0",
        "172.31.255.255",
        "192.168.1.1",
        "fc00::1",
        "fdff::1",
        "169.254.1.1",
        "fe80::1",
        "febf::1",
        "224.0.0.1",
        "239.255.255.255",
        "ff02::1",
        "100.64.0.0",
        "100.127.255.255",
        "255.255.255.255",
    ] {
        assert_eq!(
            AddressClass::of(ip.parse().unwrap()),
            AddressClass::LocalNetwork,
            "{ip}"
        );
    }
    for ip in [
        "100.63.255.255",
        "100.128.0.0",
        "172.15.255.255",
        "172.32.0.0",
        "192.0.2.1",
        "2001:db8::1",
    ] {
        assert_eq!(
            AddressClass::of(ip.parse().unwrap()),
            AddressClass::Public,
            "{ip}"
        );
    }
}

#[test]
fn ipv6_literal_matches_a_containing_cidr_but_not_an_adjacent_one() {
    let context = context();
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("[::1]:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sandbox = network(
        &context,
        vec![
            NetRule::parse(&format!("tcp/[::/127]:{port}"), Allow).unwrap(),
            NetRule::parse(&format!("tcp/[::2/127]:{port}"), Deny).unwrap(),
        ],
    );
    run(
        &sandbox,
        dir.path(),
        &format!(
            r#"python3 -c 'import socket; socket.socket(socket.AF_INET6).connect(("::1", {port}))'"#
        ),
    );
    listener.set_nonblocking(true).unwrap();
    listener.accept().unwrap();
}

#[test]
fn domain_needs_a_separate_local_grant_unless_explicitly_opted_in() {
    let context = context();
    let dir = client_dir();
    let listener = TcpListener::bind("10.91.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let domain = NetRule::parse("tcp/private.test", Allow).unwrap();
    let local = NetRule::new(NetTarget::LocalNetwork, Allow);
    for (rules, expected) in [
        (vec![domain.clone()], "deny"),
        (vec![domain.clone(), local], "allow"),
        (vec![domain.reaching_local_network()], "allow"),
    ] {
        let sandbox = network(&context, rules);
        run(
            &sandbox,
            dir.path(),
            &format!("python3 client.py domain private.test {port} {expected}"),
        );
    }
}

#[test]
fn local_network_opt_in_never_grants_host_loopback() {
    let context = context();
    let dir = client_dir();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sandbox = network(
        &context,
        vec![
            NetRule::parse("tcp/localhost", Allow)
                .unwrap()
                .reaching_local_network(),
        ],
    );
    run(
        &sandbox,
        dir.path(),
        &format!("python3 client.py tcp-name localhost {port} EACCES"),
    );
}

#[test]
fn exact_and_wildcard_domains_ignore_case_and_trailing_dot() {
    let context = context();
    let dir = client_dir();
    let listener = TcpListener::bind("192.0.2.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sandbox = network(
        &context,
        vec![NetRule::parse("tcp/Example.COM.", Allow).unwrap()],
    );
    run(
        &sandbox,
        dir.path(),
        &format!(
            "python3 client.py domain EXAMPLE.com {port} allow && python3 client.py domain api.example.com {port} deny"
        ),
    );
    let sandbox = network(
        &context,
        vec![NetRule::parse("tcp/*.EXAMPLE.com.", Allow).unwrap()],
    );
    for (domain, verdict) in [
        ("API.example.Com", "allow"),
        ("v2.api.example.com", "allow"),
        ("example.com", "deny"),
    ] {
        run(
            &sandbox,
            dir.path(),
            &format!("python3 client.py domain {domain} {port} {verdict}"),
        );
    }
}

#[test]
fn any_matches_names_and_literals_and_ip_rules_only_override_literals() {
    let context = context();
    let dir = client_dir();
    let listener = TcpListener::bind("192.0.2.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sandbox = network(
        &context,
        vec![
            NetRule::new(NetTarget::Any, Allow),
            NetRule::new(NetTarget::Ip("192.0.2.0/24".parse().unwrap()), Deny),
            NetRule::new(NetTarget::Ip("192.0.2.2".parse().unwrap()), Allow),
        ],
    );
    run(
        &sandbox,
        dir.path(),
        &format!(
            "python3 client.py tcp 192.0.2.1 {port} EACCES && python3 client.py domain example.com {port} allow"
        ),
    );
    let sandbox = network(&context, vec![NetRule::new(NetTarget::Any, Allow)]);
    let echo = crate::host::tcp_echo_server(1);
    run(
        &sandbox,
        dir.path(),
        &format!("python3 client.py tcp 127.0.0.1 {echo}"),
    );
}
