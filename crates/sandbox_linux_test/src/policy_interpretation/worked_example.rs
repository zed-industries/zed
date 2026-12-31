use super::*;

fn project_rules(project: &std::path::Path) -> [harness::Rule; 6] {
    [
        fs("/").read(Allow),
        fs(project).write(Allow),
        fs(project.join("generated")).write(Deny),
        fs(project.join("config.toml")).write(Ask),
        fs(project.join("run")).connect(Ask),
        fs(project.join("run/build.sock")).connect(Allow),
    ]
}

#[test]
fn filesystem_operations() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let notes = ctx.dir_in_home().join("notes.txt");
        let project = ctx.dir_in_tmp();
        let output = project.join("generated/output.rs");
        let config = project.join("config.toml");
        ctx.set_rules([fs(&notes).write(Allow), fs(&project).write(Allow)]);
        fs::create_dir(project.join("generated")).unwrap();
        write(&notes, "notes").unwrap();
        write(&output, "generated").unwrap();
        write(&config, "config").unwrap();
        ctx.set_rules(project_rules(&project));
        assert_eq!(read(&notes).unwrap(), b"notes");
        assert_denied(write(notes, ""));
        write(project.join("main.rs"), "main").unwrap();
        assert_eq!(read(&output).unwrap(), b"generated");
        assert_denied(write(output, ""));
        assert_eq!(read(&config).unwrap(), b"config");
        thread::scope(|scope| {
            let writer = scope.spawn(|| write(&config, "changed"));
            ctx.wait_for_ask(Permission::Write, &config).allow();
            writer.join().unwrap().unwrap();
        });
    });
}

#[test]
fn path_socket_connections() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let project = ctx.dir_in_tmp();
        ctx.set_rules(project_rules(&project));
        fs::create_dir(project.join("run")).unwrap();
        let build = project.join("run/build.sock");
        let test = project.join("run/test.sock");
        let service = project.join("service.sock");
        let _build = UnixListener::bind(&build).unwrap();
        let _test = UnixListener::bind(&test).unwrap();
        let _service = UnixListener::bind(&service).unwrap();
        UnixStream::connect(build).unwrap();
        thread::scope(|scope| {
            let client = scope.spawn(|| UnixStream::connect(&test));
            ctx.wait_for_ask(Permission::Connect, &test).allow();
            client.join().unwrap().unwrap();
        });
        assert_denied(UnixStream::connect(service));
    });
}

#[test]
fn network_connections() {
    use sandbox_linux::{Access, Decision, Handler, NetHost, NetRule, Protocol, RequestedAccess};
    let context = host::context();
    let dir = host::client_dir();
    let listener = std::net::TcpListener::bind("192.0.2.1:443").unwrap();
    let (send, prompts) = std::sync::mpsc::channel();
    let handler = Handler::new(move |request, responder| {
        send.send(request.items).unwrap();
        responder.respond(Decision::allow());
    });
    let sandbox = host::network(
        &context,
        vec![
            NetRule::parse("tcp/*.example.com:443", Access::Ask(handler)).unwrap(),
            NetRule::parse("tcp/docs.example.com:443", Access::Allow).unwrap(),
            NetRule::parse("tcp/admin.example.com:443", Access::Deny).unwrap(),
        ],
    );
    for (domain, verdict) in [
        ("docs.example.com", "allow"),
        ("admin.example.com", "deny"),
        ("api.example.com", "allow"),
        ("example.com", "deny"),
    ] {
        host::run(
            &sandbox,
            dir.path(),
            &format!("python3 client.py domain {domain} 443 {verdict}"),
        );
    }
    assert_eq!(
        prompts.try_iter().collect::<Vec<_>>(),
        [vec![RequestedAccess::Net {
            host: NetHost::Domain("api.example.com".into()),
            port: 443,
            protocol: Protocol::Tcp
        }]]
    );
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.incoming().take_while(Result::is_ok).count(), 2);
}
