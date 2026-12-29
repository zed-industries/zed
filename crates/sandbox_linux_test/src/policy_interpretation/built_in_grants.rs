use super::*;

#[test]
fn private_temp_directory_grants_cannot_be_overridden() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let dir = std::env::temp_dir();
        for name in ["default", "after-deny"] {
            let path = dir.join(name);
            write(&path, "temporary").unwrap();
            assert_eq!(read(path).unwrap(), b"temporary");
            let socket = dir.join(format!("{name}.sock"));
            let _listener = UnixListener::bind(&socket).unwrap();
            UnixStream::connect(socket).unwrap();
            ctx.set_rules([fs("/").read(Deny).write(Deny).connect(Deny)]);
        }
    });
}

#[test]
fn device_defaults_can_be_overridden() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        for path in [
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/random",
            "/dev/urandom",
            "/dev/ptmx",
        ] {
            File::options()
                .read(true)
                .write(true)
                .open(path)
                .unwrap_or_else(|error| panic!("{path}: {error}"));
            ctx.add_rule(fs(path).read(Deny).write(Deny));
            assert_denied(File::open(path));
            assert_denied(File::options().write(true).open(path));
        }
    });
}
