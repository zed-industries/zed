use super::*;
use std::time::{Duration, UNIX_EPOCH};

#[test]
fn getpid_needs_no_grant() {
    in_sandbox(|| {
        let _ctx = SandboxTestContext::baseline();
        assert_eq!(unsafe { libc::getpid() }, std::process::id() as i32);
    });
}

#[test]
fn read_capability_outlives_permission() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let path = ctx.dir_in_home().join("notes.txt");
        ctx.set_rules([fs(&path).read(Allow).write(Allow)]);
        write(&path, "hello").unwrap();
        let mut file = File::open(&path).unwrap();
        ctx.set_rules([fs(&path).read(Deny)]);
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"hello");
        assert_denied(File::open(path));
    });
}

mod references {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt as _;

    #[test]
    fn path_descriptor_tracks_the_object_but_cannot_access_contents() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_home();
            ctx.set_rules([fs(&dir).write(Allow)]);
            let path = dir.join("file");
            let moved = dir.join("moved");
            write(&path, "first").unwrap();
            let mut reference = File::options()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(&path)
                .unwrap();
            fs::rename(&path, &moved).unwrap();
            write(&path, "second").unwrap();
            let inode = reference.metadata().unwrap().ino();
            assert_eq!(inode, fs::metadata(moved).unwrap().ino());
            assert_ne!(inode, fs::metadata(path).unwrap().ino());
            assert_eq!(
                reference.read(&mut [0]).unwrap_err().raw_os_error(),
                Some(libc::EBADF)
            );
            assert_eq!(
                reference.write(b"x").unwrap_err().raw_os_error(),
                Some(libc::EBADF)
            );
        });
    }

    #[test]
    fn readonly_descriptor_uses_current_write_permission_for_timestamps() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_tmp().join("file");
            ctx.set_rules([fs(&path).read(Allow).write(Allow)]);
            write(&path, "original").unwrap();
            let file = File::open(&path).unwrap();
            ctx.set_rules([fs(&path).read(Allow)]);
            assert_denied(file.set_modified(UNIX_EPOCH));
            ctx.set_rules([fs(&path).write(Allow)]);
            file.set_modified(UNIX_EPOCH).unwrap();
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), UNIX_EPOCH);
        });
    }
}

mod acquiring_and_exercising_capabilities {
    use super::*;

    #[test]
    fn duplicate_survives_close_and_revocation() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_home().join("file");
            ctx.set_rules([fs(&path).read(Allow).write(Allow)]);
            write(&path, "before").unwrap();
            let file = File::open(&path).unwrap();
            let mut duplicate = file.try_clone().unwrap();
            drop(file);
            ctx.set_rules([]);
            let mut content = String::new();
            duplicate.read_to_string(&mut content).unwrap();
            assert_eq!(content, "before");
            assert_denied(read(path));
        });
    }

    #[test]
    fn inherited_descriptor_survives_close_and_revocation() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_home().join("file");
            ctx.set_rules([fs(&path).read(Allow).write(Allow)]);
            write(&path, "inherited").unwrap();
            let file = File::open(&path).unwrap();
            ctx.set_rules([fs("/nix/store").read(Allow)]);
            let output = std::process::Command::new("/run/current-system/sw/bin/cat")
                .stdin(file)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, b"inherited");
            assert_denied(read(path));
        });
    }

    #[test]
    fn writable_descriptors_keep_content_and_metadata_rights() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_home().join("file");
            for readable in [false, true] {
                ctx.set_rules([fs(&path).read(Allow).write(Allow)]);
                let mut file = File::options()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .read(readable)
                    .open(&path)
                    .unwrap();
                ctx.set_rules([fs(&path).read(Allow)]);
                file.write_all(b"after").unwrap();
                let time = UNIX_EPOCH + Duration::from_secs(100);
                file.set_modified(time).unwrap();
                file.set_permissions(fs::Permissions::from_mode(0o640))
                    .unwrap();
                let metadata = fs::metadata(&path).unwrap();
                assert_eq!(metadata.modified().unwrap(), time);
                assert_eq!(metadata.mode() & 0o777, 0o640);
                assert_eq!(read(&path).unwrap(), b"after");
                assert_denied(fs::set_permissions(
                    &path,
                    fs::Permissions::from_mode(0o600),
                ));
            }
        });
    }

    #[test]
    fn open_directory_keeps_enumeration_right() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_home();
            ctx.set_rules([fs(&dir).read(Allow).write(Allow)]);
            let path = dir.join("file");
            write(&path, "").unwrap();
            let mut entries = fs::read_dir(&dir).unwrap();
            ctx.set_rules([]);
            assert_eq!(entries.next().unwrap().unwrap().path(), path);
            assert_denied(fs::read_dir(dir));
        });
    }

    #[test]
    fn mkdir_does_not_authorise_later_changes() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_home().join("new");
            ctx.set_rules([fs(&path).write(Allow)]);
            fs::create_dir(&path).unwrap();
            ctx.set_rules([]);
            assert_denied(write(path.join("child"), ""));
            assert_denied(fs::remove_dir(path));
        });
    }

    #[test]
    fn path_connection_survives_revocation_until_closed() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_tmp().join("service.sock");
            ctx.set_rules([fs(&path).write(Allow).connect(Allow)]);
            let listener = UnixListener::bind(&path).unwrap();
            let mut client = UnixStream::connect(&path).unwrap();
            let mut peer = listener.accept().unwrap().0;
            ctx.set_rules([]);
            client.write_all(b"x").unwrap();
            let mut byte = [0];
            peer.read_exact(&mut byte).unwrap();
            assert_eq!(byte, *b"x");
            peer.write_all(b"y").unwrap();
            client.read_exact(&mut byte).unwrap();
            assert_eq!(byte, *b"y");
            drop(client);
            assert_eq!(peer.read(&mut byte).unwrap(), 0);
            assert_denied(UnixStream::connect(path));
        });
    }
}

mod operating_system_permissions {
    use super::*;

    #[test]
    fn sandbox_allow_cannot_override_file_mode() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_home().join("readonly");
            ctx.set_rules([fs(&path).write(Allow).read(Allow)]);
            write(&path, "old").unwrap();
            let mut open = File::open(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            assert_denied(File::open(&path));
            assert_denied(File::options().write(true).open(path));
            let mut contents = String::new();
            open.read_to_string(&mut contents).unwrap();
            assert_eq!(contents, "old");
        });
    }
}
