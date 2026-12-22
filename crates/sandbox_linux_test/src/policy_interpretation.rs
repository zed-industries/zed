use super::*;

mod built_in_grants;
mod network_rules;
mod network_targets;
mod path_patterns;
mod permission_probes;
mod policy_updates;
mod worked_example;

mod how_rules_are_combined {
    use super::*;

    #[test]
    fn order_not_specificity_determines_the_last_matching_decision() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let project = ctx.dir_in_home();
            let path = project.join("notes.txt");
            ctx.set_rules([fs(&path).write(Allow)]);
            write(&path, "notes").unwrap();
            ctx.set_rules([
                fs(&path).read(Allow),
                fs(&project).read(Deny),
                fs(project.join("other")).read(Allow),
            ]);
            assert_denied(read(&path));
            ctx.add_rule(fs(&path).read(Ask));
            thread::scope(|scope| {
                let reader = scope.spawn(|| read(&path));
                ctx.wait_for_ask(Permission::Read, &path).allow();
                assert_eq!(reader.join().unwrap().unwrap(), b"notes");
            });
            ctx.add_rule(fs(&project).read(Allow));
            assert_eq!(read(&path).unwrap(), b"notes");
            assert_denied(write(&path, "no matching write grant"));
        });
    }
}

mod socket_terminology {
    use super::*;
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::net::SocketAddr;

    #[test]
    fn unnamed_and_abstract_unix_sockets_have_no_path() {
        in_sandbox(|| {
            let _ctx = SandboxTestContext::new([fs("/").read(Deny).write(Deny).connect(Deny)]);
            let (first, second) = UnixStream::pair().unwrap();
            assert!(first.local_addr().unwrap().is_unnamed());
            assert!(second.local_addr().unwrap().is_unnamed());
            let address = SocketAddr::from_abstract_name(b"test").unwrap();
            let listener = UnixListener::bind_addr(&address).unwrap();
            assert!(listener.local_addr().unwrap().as_pathname().is_none());
            let mut client = UnixStream::connect_addr(&address).unwrap();
            let mut server = listener.accept().unwrap().0;
            client.write_all(b"x").unwrap();
            let mut byte = [0];
            server.read_exact(&mut byte).unwrap();
            assert_eq!(byte, *b"x");
        });
    }

    #[test]
    fn loopback_and_abstract_sockets_reach_child_processes_without_network_grants() {
        let context = host::context();
        let dir = tempfile::tempdir().unwrap();
        let sandbox = context
            .create_sandbox(sandbox_linux::SandboxPolicy {
                fs: vec![
                    sandbox_linux::FsRule::new("/")
                        .unwrap()
                        .read(sandbox_linux::Access::Allow)
                        .write(sandbox_linux::Access::Deny)
                        .connect(sandbox_linux::Access::Deny),
                ],
                net: vec![sandbox_linux::NetRule::new(
                    sandbox_linux::NetTarget::Any,
                    sandbox_linux::Access::Deny,
                )],
            })
            .unwrap();
        host::run(
            &sandbox,
            dir.path(),
            r#"python3 - <<'PY'
import os, socket
for family, address in [(socket.AF_INET, ("127.0.0.1", 0)), (socket.AF_INET6, ("::1", 0)), (socket.AF_UNIX, "\0local")]:
    with socket.socket(family) as listener:
        listener.bind(address)
        listener.listen()
        listener.settimeout(5)
        pid = os.fork()
        if not pid:
            with socket.socket(family) as client:
                client.settimeout(5)
                client.connect(listener.getsockname())
                client.sendall(b"x")
            os._exit(0)
        with listener.accept()[0] as peer:
            peer.settimeout(5)
            assert peer.recv(1) == b"x"
        assert os.waitpid(pid, 0)[1] == 0
PY"#,
        );
    }
}

mod what_does_not_require_a_grant {
    use super::*;

    #[test]
    fn known_paths_and_symlink_targets_remain_visible() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let root = ctx.dir_in_home();
            let secret = root.join("secret");
            let notes = secret.join("notes.txt");
            let link = root.join("link");
            ctx.set_rules([fs(&root).write(Allow)]);
            fs::create_dir(&secret).unwrap();
            write(&notes, "secret").unwrap();
            symlink(&notes, &link).unwrap();
            symlink("missing", root.join("broken")).unwrap();
            let before = fs::metadata(&notes).unwrap();
            ctx.set_rules([fs("/").read(Deny).write(Deny).connect(Deny)]);
            assert_eq!(fs::read_link(link).unwrap(), notes);
            assert_eq!(
                fs::read_link(root.join("broken")).unwrap(),
                std::path::Path::new("missing")
            );
            let after = fs::metadata(&notes).unwrap();
            assert_eq!(after.uid(), before.uid());
            assert_eq!(after.mode(), before.mode());
            assert_eq!(after.modified().unwrap(), before.modified().unwrap());
            assert_eq!(after.len(), 6);
            assert_denied(read(notes));
        });
    }

    #[test]
    fn listing_a_parent_neither_hides_denied_names_nor_allows_recursion() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let project = ctx.dir_in_home();
            let secret = project.join("secret");
            let private = project.join("private");
            ctx.set_rules([fs(&project).write(Allow)]);
            fs::create_dir(&secret).unwrap();
            write(secret.join("notes.txt"), "notes").unwrap();
            write(&private, "").unwrap();
            ctx.set_rules([
                fs(&project).read(Allow),
                fs(&secret).read(Deny),
                fs(&private).read(Deny),
            ]);
            let entries: Vec<_> = fs::read_dir(&project)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert!(entries.contains(&secret) && entries.contains(&private));
            assert_denied(read(private));
            assert_denied(fs::read_dir(secret));
        });
    }

    #[test]
    fn granting_a_leaf_does_not_grant_enumeration_of_its_parent() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let project = ctx.dir_in_home();
            let secret = project.join("secret");
            let notes = secret.join("notes.txt");
            ctx.set_rules([fs(&project).write(Allow)]);
            fs::create_dir(&secret).unwrap();
            write(&notes, "notes").unwrap();
            ctx.set_rules([fs(&project).read(Allow), fs(&secret).read(Deny)]);
            assert_denied(read(&notes));
            ctx.add_rule(fs(&notes).read(Allow));
            assert_eq!(read(notes).unwrap(), b"notes");
            assert_denied(fs::read_dir(secret));
        });
    }

    #[test]
    fn executing_a_binary_does_not_let_an_interpreter_read_scripts() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_home();
            let shell = dir.join("shell");
            let script = dir.join("script");
            ctx.set_rules([fs("/nix/store").read(Allow), fs(&dir).write(Allow)]);
            fs::copy("/bin/sh", &shell).unwrap();
            write(&script, "exit 0\n").unwrap();
            ctx.set_rules([
                fs("/nix/store").read(Allow),
                fs(&dir).read(Deny).write(Deny).connect(Deny),
            ]);
            assert_denied(read(&shell));
            let command = || std::process::Command::new(&shell);
            assert!(command().args(["-c", "exit 0"]).status().unwrap().success());
            assert!(!command().arg(&script).status().unwrap().success());
            ctx.expect_denial(Permission::Read, &script);
            ctx.add_rule(fs(&script).read(Allow));
            assert!(command().arg(script).status().unwrap().success());
        });
    }
}

mod filesystem_rules {
    use super::*;

    #[test]
    fn enumeration_asks_for_read_on_the_directory_not_each_entry() {
        use sandbox_linux::{Access, Decision, FsRule, Handler, RequestedAccess, SandboxPolicy};
        let context = host::context();
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        fs::create_dir(&secret).unwrap();
        write(secret.join("entry"), "").unwrap();
        let (send, prompts) = std::sync::mpsc::channel();
        let handler = Handler::new(move |request, responder| {
            send.send(request.items).unwrap();
            responder.respond(Decision::allow());
        });
        let sandbox = context
            .create_sandbox(SandboxPolicy {
                fs: vec![
                    FsRule::new("/nix/store").unwrap().read(Access::Allow),
                    FsRule::new(secret.to_string_lossy())
                        .unwrap()
                        .read(Access::Ask(handler)),
                ],
                net: vec![],
            })
            .unwrap();
        host::run(
            &sandbox,
            dir.path(),
            r#"python3 -c 'import os; assert os.listdir("secret") == ["entry"]'"#,
        );
        assert_eq!(
            prompts.try_iter().collect::<Vec<_>>(),
            [vec![RequestedAccess::Fs {
                permission: Permission::Read,
                path: secret,
            }]]
        );
    }

    #[test]
    fn last_specified_mode_wins_independently() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_tmp();
            let path = dir.join("file");
            let socket = dir.join("service.sock");
            ctx.set_rules([
                fs(&dir).write(Allow).read(Deny).connect(Allow),
                fs(&path).write(Deny),
                fs(&dir).read(Allow).write(Allow),
            ]);
            let _listener = UnixListener::bind(&socket).unwrap();
            UnixStream::connect(&socket).unwrap();
            ctx.add_rule(fs("/").connect(Deny));
            assert_denied(UnixStream::connect(socket));
            write(&path, "unchanged").unwrap();
            assert_eq!(read(path).unwrap(), b"unchanged");
        });
    }

    #[test]
    fn connect_does_not_grant_bind_and_neither_needs_network_access() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_tmp();
            let path = dir.join("service.sock");
            ctx.set_rules([fs(dir.join("*.sock")).connect(Allow)]);
            assert_denied(UnixListener::bind(&path));
            assert!(!path.try_exists().unwrap());
            ctx.set_rules([fs(dir.join("*.sock")).write(Allow)]);
            let _listener = UnixListener::bind(&path).unwrap();
            assert_denied(UnixStream::connect(&path));
            ctx.set_rules([fs(dir.join("*.sock")).connect(Allow)]);
            UnixStream::connect(path).unwrap();
            ctx.add_rule(fs(&dir).read(Allow));
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        });
    }
}

mod what_each_permission_allows {
    use super::*;

    #[test]
    fn metadata_changes_by_path_require_write() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_home().join("file");
            ctx.set_rules([fs(&path).write(Allow)]);
            write(&path, "old").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            ctx.set_rules([fs(&path).read(Allow)]);
            assert_denied(fs::set_permissions(
                &path,
                fs::Permissions::from_mode(0o600),
            ));
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
            assert_denied(File::options().write(true).open(&path));
            assert_denied(
                File::options()
                    .read(true)
                    .truncate(true)
                    .write(true)
                    .open(&path),
            );
            assert_eq!(read(&path).unwrap(), b"old");
        });
    }

    #[test]
    fn removing_an_existing_file_only_requires_write() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_tmp().join("file");
            ctx.set_rules([fs(&path).write(Allow)]);
            write(&path, "old").unwrap();
            fs::remove_file(&path).unwrap();
            assert!(!path.try_exists().unwrap());
        });
    }

    #[test]
    fn rename_needs_both_paths_and_links_need_the_new_path() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_tmp();
            let old = dir.join("old");
            let new = dir.join("new");
            ctx.set_rules([fs(&old).write(Allow)]);
            write(&old, "content").unwrap();
            assert_denied(fs::rename(&old, &new));
            assert_denied(fs::hard_link(&old, &new));
            assert_denied(symlink(&old, &new));
            ctx.set_rules([fs(&new).write(Allow)]);
            assert_denied(fs::rename(&old, &new));
            symlink(&old, &new).unwrap();
            assert_denied(read(&new));
            ctx.add_rule(fs(&old).read(Allow));
            assert_eq!(read(new).unwrap(), b"content");
        });
    }

    #[test]
    fn creating_and_removing_directories_requires_write() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_home().join("new");
            assert_denied(fs::create_dir(&dir));
            ctx.set_rules([fs(&dir).write(Allow)]);
            fs::create_dir(&dir).unwrap();
            ctx.set_rules([fs(&dir).read(Allow)]);
            assert_denied(fs::remove_dir(&dir));
            ctx.add_rule(fs(&dir).write(Allow));
            fs::remove_dir(dir).unwrap();
        });
    }

    #[test]
    fn writable_tree() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let root = ctx.dir_in_home();
            ctx.set_rules([fs(&root).read(Allow).write(Allow)]);
            fs::create_dir_all(root.join("a/b/c")).unwrap();
            let file = root.join("a/file");
            write(&file, "one").unwrap();
            let renamed = root.join("a/renamed");
            fs::rename(file, &renamed).unwrap();
            let link = root.join("a/link");
            symlink("renamed", &link).unwrap();
            File::options()
                .append(true)
                .open(link)
                .unwrap()
                .write_all(b"two")
                .unwrap();
            let hard = root.join("a/hard");
            fs::hard_link(&renamed, &hard).unwrap();
            fs::remove_dir_all(root.join("a/b")).unwrap();
            assert_eq!(read(hard).unwrap(), b"onetwo");
            assert_eq!(read(renamed).unwrap(), b"onetwo");
        });
    }

    #[test]
    fn write_does_not_grant_read() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_home().join("file");
            ctx.set_rules([fs(&path).write(Allow)]);
            write(&path, "content").unwrap();
            assert_eq!(read(&path).unwrap_err().kind(), ErrorKind::PermissionDenied);
            ctx.expect_denial(Permission::Read, &path);
        });
    }

    #[test]
    fn protected_subtree_is_unchanged() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let project = ctx.dir_in_home();
            let git = project.join(".git");
            let config = git.join("config");
            ctx.set_rules([fs(&project).read(Allow).write(Allow)]);
            fs::create_dir(&git).unwrap();
            write(&config, "original").unwrap();
            ctx.add_rule(fs(&git).write(Deny));
            assert_denied(write(&config, "changed"));
            ctx.expect_denial(Permission::Write, &config);
            assert_denied(fs::remove_file(&config));
            assert_denied(fs::rename(&git, project.join("git")));
            assert_eq!(fs::metadata(&config).unwrap().len(), 8);
            assert_eq!(read(config).unwrap(), b"original");
        });
    }

    #[test]
    fn glob_denial_survives_aliases() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let project = ctx.dir_in_home();
            let file = project.join("app.env");
            let link = project.join("link");
            ctx.set_rules([fs(&project).read(Allow).write(Allow)]);
            write(&file, "private").unwrap();
            ctx.add_rule(fs("/**/*.env").read(Deny));
            symlink(&file, &link).unwrap();
            assert_denied(read(&file));
            assert_denied(read(link));
            assert_denied(fs::copy(&file, project.join("copy")));
            assert_denied(fs::rename(&file, project.join("renamed")));
            assert_denied(fs::hard_link(&file, project.join("hard")));
        });
    }

    #[test]
    fn resolved_target_determines_access() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let home = ctx.dir_in_home();
            let project = home.join("project");
            let secret = home.join("secret");
            let key = secret.join("key");
            ctx.set_rules([fs(&home).read(Allow).write(Allow)]);
            fs::create_dir(&project).unwrap();
            fs::create_dir(&secret).unwrap();
            write(&key, "private").unwrap();
            symlink(&project, home.join("alias")).unwrap();
            ctx.set_rules([
                fs(&home).read(Allow),
                fs(&project).write(Allow),
                fs(&secret).read(Deny),
            ]);
            symlink(&key, project.join("link")).unwrap();
            assert_denied(read(&key));
            ctx.expect_denial(Permission::Read, &key);
            assert_denied(read(project.join("link")));
            write(home.join("alias/new"), "content").unwrap();
            assert_eq!(read(project.join("new")).unwrap(), b"content");
            let outside = home.join("outside");
            assert_denied(write(&outside, "x"));
            assert_denied(write(project.join("../outside"), "x"));
            assert!(!outside.try_exists().unwrap());
        });
    }
}
mod asking_for_access {
    use super::*;
    mod host_decisions;

    #[test]
    fn asked_writes_wait_for_a_decision() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_home();
            ctx.set_rules([fs(&dir).read(Allow).write(Ask)]);
            thread::scope(|scope| {
                let path = dir.join("file");
                let writer = scope.spawn(move || write(path, "content"));
                let prompt = ctx.wait_for_ask(Permission::Write, &dir.join("file"));
                assert!(!writer.is_finished());
                prompt.allow();
                writer.join().unwrap().unwrap();
                assert_eq!(read(dir.join("file")).unwrap(), b"content");

                let path = dir.join("denied");
                let writer = scope.spawn(move || write(path, "content"));
                let prompt = ctx.wait_for_ask(Permission::Write, &dir.join("denied"));
                assert!(!writer.is_finished());
                prompt.deny();
                assert_denied(writer.join().unwrap());
                ctx.expect_denial(Permission::Write, &dir.join("denied"));
                assert!(!dir.join("denied").try_exists().unwrap());
            });
        });
    }

    #[test]
    fn remembered_rule_covers_later_writes() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_home();
            ctx.set_rules([fs(&dir).read(Allow).write(Ask)]);
            let first = dir.join("remember-a");
            let second = dir.join("remember-b");
            thread::scope(|scope| {
                let writer = scope.spawn(|| write(&first, "a"));
                ctx.wait_for_ask(Permission::Write, &first)
                    .remember(fs(dir.join("remember*")).write(Allow));
                writer.join().unwrap().unwrap();
            });
            write(&second, "b").unwrap();
            assert_eq!(read(first).unwrap(), b"a");
            assert_eq!(read(second).unwrap(), b"b");
        });
    }

    #[test]
    fn mkdir_only_prompts_for_new_directories() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let dir = ctx.dir_in_home();
            let new = dir.join("new");
            ctx.set_rules([fs(&dir).read(Allow).write(Ask)]);
            thread::scope(|scope| {
                let creator = scope.spawn(|| {
                    assert_eq!(
                        fs::create_dir(&dir).unwrap_err().kind(),
                        ErrorKind::AlreadyExists
                    );
                    fs::create_dir(&new)
                });
                ctx.wait_for_ask(Permission::Write, &new).allow();
                creator.join().unwrap().unwrap();
            });
        });
    }

    #[test]
    fn ask_before_reading() {
        in_sandbox(|| {
            let mut ctx = SandboxTestContext::baseline();
            let path = ctx.dir_in_tmp().join("notes.txt");
            ctx.set_rules([fs(&path).write(Allow)]);
            write(&path, "hello").expect("creating notes");
            ctx.add_rule(fs(&path).read(Ask));

            thread::scope(|scope| {
                let first = scope.spawn(|| read(&path));
                ctx.wait_for_ask(Permission::Read, &path).allow();
                let allowed = first.join().expect("reader panicked");
                assert_eq!(allowed.expect("reading after approval"), b"hello");

                let second = scope.spawn(|| read(&path));
                ctx.wait_for_ask(Permission::Read, &path).deny();
                let denied = second.join().expect("reader panicked");
                assert_eq!(denied.unwrap_err().kind(), ErrorKind::PermissionDenied);
            });
        });
    }
}
