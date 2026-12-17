//! Run each behaviour test in its own sandbox within one NixOS VM.
//!
//! Tests create their own fixtures under explicit rules. The harness
//! supplies paths but never grants access to them.

#![cfg(target_os = "linux")]

mod harness;
mod host;

use std::fs::{self, File, read, write};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::symlink;
use std::thread;

use harness::{Access::*, SandboxTestContext, fs, in_sandbox};
use sandbox_linux::Permission;

fn assert_denied<T: std::fmt::Debug>(result: std::io::Result<T>) {
    let error = result.unwrap_err();
    assert!(
        matches!(
            error.kind(),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
        ),
        "{error}"
    );
}

#[test]
fn writable_tree_and_private_temp_dir() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let temp = std::env::temp_dir().join("file");
        write(&temp, "temp").unwrap();
        assert_eq!(read(temp).unwrap(), b"temp");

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
        // Listing is currently allowed even when reading the file isn't.
        assert_eq!(
            fs::read_dir(&secret)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path(),
            key
        );
        write(home.join("alias/new"), "content").unwrap();
        assert_eq!(read(project.join("new")).unwrap(), b"content");
        let outside = home.join("outside");
        assert_denied(write(&outside, "x"));
        assert_denied(write(project.join("../outside"), "x"));
        assert!(!outside.try_exists().unwrap());
    });
}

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
fn baseline_has_no_fixture_grants() {
    in_sandbox(|| {
        let ctx = SandboxTestContext::baseline();
        for dir in [ctx.dir_in_home(), ctx.dir_in_tmp()] {
            let error = write(dir.join("notes.txt"), "hello").unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ReadOnlyFilesystem);
        }
    });
}

#[test]
fn read_capability_outlives_permission() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let path = ctx.dir_in_home().join("notes.txt");
        ctx.set_rules([fs(&path).read(Allow).write(Allow)]);
        write(&path, "hello").expect("creating notes");
        let mut file = File::open(&path).expect("opening notes");

        ctx.set_rules([fs(&path).read(Deny)]);

        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .expect("reading open file");
        assert_eq!(contents, "hello");
        assert_eq!(
            File::open(&path).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    });
}

#[test]
fn ask_before_reading() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::new([fs("/tmp").write(Allow)]);
        let path = ctx.dir_in_tmp().join("notes.txt");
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
