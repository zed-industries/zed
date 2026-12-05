//! Zed Bridge: mounts a folder on an SSH host as a normal local folder, with no FUSE and no sshfs.
//! Runs inside the Zed executable itself (`zed --remote-mount ...`).
//!
//! A small NFSv3 server runs on 127.0.0.1 and the built-in macOS NFS client mounts it.
//! File operations are performed on the host through `ssh` (reusing a control socket when one
//! is given, so an already authenticated connection works for password logins).

use async_trait::async_trait;
use nfsserve::nfs::*;
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::*;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const ATTRIBUTE_TTL: Duration = Duration::from_secs(2);
/// File ids at or above this value are virtual files that exist only inside the mount.
const VIRTUAL_ID_BASE: u64 = 1 << 62;

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

struct Config {
    host: String,
    user: Option<String>,
    port: Option<String>,
    ssh_args: Vec<String>,
    control_path: Option<String>,
    root: String,
    mountpoint: String,
    virtual_dir: Option<String>,
}

struct Ids {
    by_path: HashMap<String, u64>,
    paths: Vec<String>,
}

struct SshFs {
    config: Config,
    ids: Mutex<Ids>,
    attributes: Mutex<HashMap<u64, (Instant, fattr3)>>,
    uid: u32,
    gid: u32,
    /// Read-only files shown at the root of the mount that do not exist on the host
    /// (for example agent instruction files), so nothing is written to the project.
    virtual_files: Vec<(String, Vec<u8>)>,
}

struct Output {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

impl SshFs {
    fn id_for(&self, relative: &str) -> u64 {
        let mut ids = self.ids.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(id) = ids.by_path.get(relative) {
            return *id;
        }
        ids.paths.push(relative.to_string());
        let id = ids.paths.len() as u64;
        ids.by_path.insert(relative.to_string(), id);
        id
    }

    fn virtual_index(&self, id: u64) -> Option<usize> {
        id.checked_sub(VIRTUAL_ID_BASE)
            .map(|index| index as usize)
            .filter(|index| *index < self.virtual_files.len())
    }

    fn virtual_attributes(&self, index: usize) -> fattr3 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_secs() as u32)
            .unwrap_or(0);
        let size = self.virtual_files[index].1.len() as u64;
        fattr3 {
            ftype: ftype3::NF3REG,
            mode: 0o444,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 0,
            fileid: VIRTUAL_ID_BASE + index as u64,
            atime: nfstime3 { seconds: now, nseconds: 0 },
            mtime: nfstime3 { seconds: now, nseconds: 0 },
            ctime: nfstime3 { seconds: now, nseconds: 0 },
        }
    }

    fn relative_path(&self, id: u64) -> Result<String, nfsstat3> {
        let ids = self.ids.lock().unwrap_or_else(|error| error.into_inner());
        id.checked_sub(1)
            .and_then(|index| ids.paths.get(index as usize))
            .cloned()
            .ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn remote_path(&self, relative: &str) -> String {
        if relative.is_empty() {
            self.config.root.clone()
        } else {
            format!("{}/{}", self.config.root, relative)
        }
    }

    fn child_relative(&self, directory: u64, name: &filename3) -> Result<String, nfsstat3> {
        let name = std::str::from_utf8(&name.0).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let parent = self.relative_path(directory)?;
        Ok(if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") })
    }

    fn invalidate(&self, id: u64) {
        self.attributes.lock().unwrap_or_else(|error| error.into_inner()).remove(&id);
    }

    async fn ssh(&self, script: &str, input: Option<&[u8]>) -> Result<Output, nfsstat3> {
        let config = &self.config;
        let mut command = Command::new("ssh");
        command.args(["-o", "BatchMode=yes", "-o", "ServerAliveInterval=15", "-o", "ConnectTimeout=15"]);
        match config.control_path.as_deref().filter(|path| std::path::Path::new(path).exists()) {
            Some(socket) => {
                command.args(["-o", "ControlMaster=no", "-o", &format!("ControlPath={socket}")]);
            }
            None => {
                let home = std::env::var("HOME").unwrap_or_default();
                command.args([
                    "-o", "ControlMaster=auto",
                    "-o", &format!("ControlPath={home}/.ssh/sshmount-%C"),
                    "-o", "ControlPersist=10m",
                ]);
            }
        }
        if let Some(port) = &config.port {
            command.args(["-p", port]);
        }
        command.args(&config.ssh_args).arg("--");
        command.arg(match &config.user {
            Some(user) => format!("{user}@{}", config.host),
            None => config.host.clone(),
        });
        command.arg(format!("sh -c {}", quote(script)));
        command
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|_| nfsstat3::NFS3ERR_IO)?;
        if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin.write_all(data).await.map_err(|_| nfsstat3::NFS3ERR_IO)?;
        }
        let output = child.wait_with_output().await.map_err(|_| nfsstat3::NFS3ERR_IO)?;
        Ok(Output {
            code: output.status.code().unwrap_or(-1),
            stdout: output.stdout,
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        })
    }

    fn status_from(output: &Output) -> nfsstat3 {
        let message = output.stderr.to_lowercase();
        if message.contains("no such file") {
            nfsstat3::NFS3ERR_NOENT
        } else if message.contains("not empty") {
            nfsstat3::NFS3ERR_NOTEMPTY
        } else if message.contains("exists") {
            nfsstat3::NFS3ERR_EXIST
        } else if message.contains("permission denied") {
            nfsstat3::NFS3ERR_ACCES
        } else if message.contains("not a directory") {
            nfsstat3::NFS3ERR_NOTDIR
        } else if message.contains("is a directory") {
            nfsstat3::NFS3ERR_ISDIR
        } else {
            nfsstat3::NFS3ERR_IO
        }
    }

    async fn run(&self, script: &str, input: Option<&[u8]>) -> Result<Output, nfsstat3> {
        let output = self.ssh(script, input).await?;
        if output.code != 0 {
            return Err(Self::status_from(&output));
        }
        Ok(output)
    }

    fn attributes_from_fields(&self, id: u64, kind: &str, mode: &str, links: &str, size: &str, atime: &str, mtime: &str, ctime: &str) -> fattr3 {
        let seconds = |value: &str| value.split('.').next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let ftype = match kind {
            "d" | "directory" => ftype3::NF3DIR,
            "l" | "symbolic link" => ftype3::NF3LNK,
            _ => ftype3::NF3REG,
        };
        let size = size.parse::<u64>().unwrap_or(0);
        fattr3 {
            ftype,
            mode: u32::from_str_radix(mode, 8).unwrap_or(0o644) & 0o7777,
            nlink: links.parse().unwrap_or(1),
            uid: self.uid,
            gid: self.gid,
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 0,
            fileid: id,
            atime: nfstime3 { seconds: seconds(atime), nseconds: 0 },
            mtime: nfstime3 { seconds: seconds(mtime), nseconds: 0 },
            ctime: nfstime3 { seconds: seconds(ctime), nseconds: 0 },
        }
    }

    async fn fresh_attributes(&self, id: u64) -> Result<fattr3, nfsstat3> {
        let relative = self.relative_path(id)?;
        let path = quote(&self.remote_path(&relative));
        let output = self
            .run(&format!("stat --printf '%F\\t%a\\t%h\\t%s\\t%X\\t%Y\\t%Z\\n' -- {path}"), None)
            .await?;
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        let fields: Vec<&str> = text.trim_end().split('\t').collect();
        if fields.len() < 7 {
            return Err(nfsstat3::NFS3ERR_IO);
        }
        let attributes =
            self.attributes_from_fields(id, fields[0], fields[1], fields[2], fields[3], fields[4], fields[5], fields[6]);
        self.attributes.lock().unwrap_or_else(|error| error.into_inner()).insert(id, (Instant::now(), attributes.clone()));
        Ok(attributes)
    }
}

#[async_trait]
impl NFSFileSystem for SshFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        1
    }

    async fn lookup(&self, directory: fileid3, name: &filename3) -> Result<fileid3, nfsstat3> {
        if name.0 == b"." {
            return Ok(directory);
        }
        if name.0 == b".." {
            let relative = self.relative_path(directory)?;
            let parent = relative.rsplit_once('/').map(|(parent, _)| parent).unwrap_or("");
            return Ok(self.id_for(parent));
        }
        let relative = self.child_relative(directory, name)?;
        let id = self.id_for(&relative);
        match self.getattr(id).await {
            Ok(_) => Ok(id),
            Err(nfsstat3::NFS3ERR_NOENT) if directory == 1 => self
                .virtual_files
                .iter()
                .position(|(virtual_name, _)| virtual_name.as_bytes() == name.0.as_slice())
                .map(|index| VIRTUAL_ID_BASE + index as u64)
                .ok_or(nfsstat3::NFS3ERR_NOENT),
            Err(error) => Err(error),
        }
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        if let Some(index) = self.virtual_index(id) {
            return Ok(self.virtual_attributes(index));
        }
        if let Some((when, attributes)) = self.attributes.lock().unwrap_or_else(|error| error.into_inner()).get(&id) {
            if when.elapsed() < ATTRIBUTE_TTL {
                return Ok(attributes.clone());
            }
        }
        self.fresh_attributes(id).await
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if self.virtual_index(id).is_some() {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let path = quote(&self.remote_path(&self.relative_path(id)?));
        let mut script = String::from("set -e; ");
        if let set_size3::size(size) = setattr.size {
            script.push_str(&format!("truncate -s {size} -- {path}; "));
        }
        if let set_mode3::mode(mode) = setattr.mode {
            script.push_str(&format!("chmod {:o} -- {path}; ", mode & 0o7777));
        }
        if let set_mtime::SET_TO_CLIENT_TIME(time) = setattr.mtime {
            script.push_str(&format!("touch -m -d @{} -- {path}; ", time.seconds));
        }
        if script.len() > "set -e; ".len() {
            self.run(&script, None).await?;
        }
        self.invalidate(id);
        self.fresh_attributes(id).await
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        if let Some(index) = self.virtual_index(id) {
            let data = &self.virtual_files[index].1;
            let start = (offset as usize).min(data.len());
            let end = (start + count as usize).min(data.len());
            return Ok((data[start..end].to_vec(), end >= data.len()));
        }
        let path = quote(&self.remote_path(&self.relative_path(id)?));
        let output = self
            .run(&format!("tail -c +{} -- {path} | head -c {count}", offset + 1), None)
            .await?;
        let end = (output.stdout.len() as u64) < count as u64;
        Ok((output.stdout, end))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        if self.virtual_index(id).is_some() {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let path = quote(&self.remote_path(&self.relative_path(id)?));
        self.run(
            &format!("dd of={path} bs=1M seek={offset} oflag=seek_bytes conv=notrunc status=none"),
            Some(data),
        )
        .await?;
        self.invalidate(id);
        self.fresh_attributes(id).await
    }

    async fn create(&self, directory: fileid3, name: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let relative = self.child_relative(directory, name)?;
        let id = self.id_for(&relative);
        let path = quote(&self.remote_path(&relative));
        self.run(&format!("touch -- {path}"), None).await?;
        self.invalidate(directory);
        self.invalidate(id);
        let attributes = self.setattr(id, attr).await?;
        Ok((id, attributes))
    }

    async fn create_exclusive(&self, directory: fileid3, name: &filename3) -> Result<fileid3, nfsstat3> {
        let relative = self.child_relative(directory, name)?;
        let id = self.id_for(&relative);
        let path = quote(&self.remote_path(&relative));
        self.run(&format!("set -C; : > {path}"), None).await?;
        self.invalidate(directory);
        self.invalidate(id);
        Ok(id)
    }

    async fn mkdir(&self, directory: fileid3, name: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let relative = self.child_relative(directory, name)?;
        let id = self.id_for(&relative);
        let path = quote(&self.remote_path(&relative));
        self.run(&format!("mkdir -- {path}"), None).await?;
        self.invalidate(directory);
        let attributes = self.fresh_attributes(id).await?;
        Ok((id, attributes))
    }

    async fn remove(&self, directory: fileid3, name: &filename3) -> Result<(), nfsstat3> {
        let relative = self.child_relative(directory, name)?;
        let path = quote(&self.remote_path(&relative));
        self.run(&format!("if [ -d {path} ] && [ ! -L {path} ]; then rmdir -- {path}; else rm -f -- {path}; fi"), None)
            .await?;
        let id = self.id_for(&relative);
        self.invalidate(id);
        self.invalidate(directory);
        Ok(())
    }

    async fn rename(&self, from_directory: fileid3, from_name: &filename3, to_directory: fileid3, to_name: &filename3) -> Result<(), nfsstat3> {
        let from = self.child_relative(from_directory, from_name)?;
        let to = self.child_relative(to_directory, to_name)?;
        let (from_path, to_path) = (quote(&self.remote_path(&from)), quote(&self.remote_path(&to)));
        self.run(&format!("mv -T -- {from_path} {to_path}"), None).await?;
        {
            let mut ids = self.ids.lock().unwrap_or_else(|error| error.into_inner());
            let moved: Vec<(usize, String)> = ids
                .paths
                .iter()
                .enumerate()
                .filter(|(_, path)| *path == &from || path.starts_with(&format!("{from}/")))
                .map(|(index, path)| (index, format!("{to}{}", &path[from.len()..])))
                .collect();
            for (index, new_path) in moved {
                let old_path = std::mem::replace(&mut ids.paths[index], new_path.clone());
                ids.by_path.remove(&old_path);
                ids.by_path.insert(new_path, index as u64 + 1);
            }
        }
        self.attributes.lock().unwrap_or_else(|error| error.into_inner()).clear();
        Ok(())
    }

    async fn readdir(&self, directory: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        let relative = self.relative_path(directory)?;
        let path = quote(&self.remote_path(&relative));
        let output = self
            .run(
                &format!(
                    "cd -- {path} && find . -mindepth 1 -maxdepth 1 -printf '%y\\t%m\\t%n\\t%s\\t%A@\\t%T@\\t%C@\\t%f\\0'"
                ),
                None,
            )
            .await?;
        let mut entries = Vec::new();
        for record in output.stdout.split(|byte| *byte == 0).filter(|record| !record.is_empty()) {
            let text = String::from_utf8_lossy(record).to_string();
            let fields: Vec<&str> = text.splitn(8, '\t').collect();
            if fields.len() < 8 {
                continue;
            }
            let child = if relative.is_empty() { fields[7].to_string() } else { format!("{relative}/{}", fields[7]) };
            let id = self.id_for(&child);
            let attributes =
                self.attributes_from_fields(id, fields[0], fields[1], fields[2], fields[3], fields[4], fields[5], fields[6]);
            self.attributes.lock().unwrap_or_else(|error| error.into_inner()).insert(id, (Instant::now(), attributes.clone()));
            entries.push(DirEntry { fileid: id, name: fields[7].as_bytes().into(), attr: attributes });
        }
        if directory == 1 {
            for (index, (name, _)) in self.virtual_files.iter().enumerate() {
                if entries.iter().any(|entry| entry.name.0.as_slice() == name.as_bytes()) {
                    continue;
                }
                entries.push(DirEntry {
                    fileid: VIRTUAL_ID_BASE + index as u64,
                    name: name.as_bytes().into(),
                    attr: self.virtual_attributes(index),
                });
            }
        }
        entries.sort_by_key(|entry| entry.fileid);
        let remaining: Vec<DirEntry> = entries.into_iter().filter(|entry| entry.fileid > start_after).collect();
        let end = remaining.len() <= max_entries;
        Ok(ReadDirResult { entries: remaining.into_iter().take(max_entries).collect(), end })
    }

    async fn symlink(&self, directory: fileid3, name: &filename3, target: &nfspath3, _attr: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let relative = self.child_relative(directory, name)?;
        let id = self.id_for(&relative);
        let target = String::from_utf8(target.0.clone()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let path = quote(&self.remote_path(&relative));
        self.run(&format!("ln -s -- {} {path}", quote(&target)), None).await?;
        self.invalidate(directory);
        let attributes = self.fresh_attributes(id).await?;
        Ok((id, attributes))
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        let path = quote(&self.remote_path(&self.relative_path(id)?));
        let output = self.run(&format!("readlink -- {path}"), None).await?;
        let mut target = output.stdout;
        if target.last() == Some(&b'\n') {
            target.pop();
        }
        Ok(target.as_slice().into())
    }
}

fn parse_arguments(arguments: &[String]) -> Option<Config> {
    let mut config = Config {
        host: String::new(),
        user: None,
        port: None,
        ssh_args: Vec::new(),
        control_path: None,
        root: String::new(),
        mountpoint: String::new(),
        virtual_dir: None,
    };
    let mut iterator = arguments.iter();
    while let Some(flag) = iterator.next() {
        let value = iterator.next()?.clone();
        match flag.as_str() {
            "--host" => config.host = value,
            "--user" => config.user = Some(value),
            "--port" => config.port = Some(value),
            "--ssh-arg" => config.ssh_args.push(value),
            "--control-path" => config.control_path = Some(value),
            "--root" => config.root = value.trim_end_matches('/').to_string(),
            "--mountpoint" => config.mountpoint = value,
            "--virtual-dir" => config.virtual_dir = Some(value),
            _ => return None,
        }
    }
    let valid = !config.host.is_empty()
        && !config.host.starts_with('-')
        && !config.user.as_deref().is_some_and(|user| user.starts_with('-'))
        && config.root.starts_with('/')
        && !config.mountpoint.is_empty();
    valid.then_some(config)
}

async fn run(arguments: Vec<String>) {
    let Some(config) = parse_arguments(&arguments) else {
        eprintln!("usage: --remote-mount --host H --root /abs/path --mountpoint DIR [--user U] [--port P] [--ssh-arg A] [--control-path S]");
        std::process::exit(2);
    };
    if let Err(error) = std::fs::create_dir_all(&config.mountpoint) {
        eprintln!("cannot create mountpoint: {error}");
        std::process::exit(1);
    }
    let (uid, gid) = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&config.mountpoint).map(|m| (m.uid(), m.gid())).unwrap_or((501, 20))
    };
    let mountpoint = config.mountpoint.clone();
    let virtual_files: Vec<(String, Vec<u8>)> = config
        .virtual_dir
        .as_deref()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .map(|entries| {
            let mut files: Vec<(String, Vec<u8>)> = entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_file())
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    std::fs::read(entry.path()).ok().map(|data| (name, data))
                })
                .collect();
            files.sort();
            files
        })
        .unwrap_or_default();
    let filesystem = SshFs {
        virtual_files,
        config,
        ids: Mutex::new(Ids { by_path: HashMap::from([(String::new(), 1)]), paths: vec![String::new()] }),
        attributes: Mutex::new(HashMap::new()),
        uid,
        gid,
    };
    let listener = match NFSTcpListener::bind("127.0.0.1:0", filesystem).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("cannot start the local file server: {error}");
            std::process::exit(1);
        }
    };
    let port = listener.get_listen_port();
    tokio::spawn(async move {
        listener.handle_forever().await.ok();
    });
    Command::new("umount").arg("-f").arg(&mountpoint).output().await.ok();
    let status = Command::new("mount_nfs")
        .args([
            "-o",
            &format!("vers=3,tcp,port={port},mountport={port},nolocks,nobrowse,soft,timeo=100,retrans=3,actimeo=2,rsize=1048576,wsize=1048576"),
            "127.0.0.1:/",
            &mountpoint,
        ])
        .status()
        .await;
    match status {
        Ok(status) if status.success() => println!("mounted at {mountpoint}"),
        other => {
            eprintln!("mount failed: {other:?}");
            std::process::exit(1);
        }
    }
    let Ok(mut terminate) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) else {
        eprintln!("cannot watch for termination");
        std::process::exit(1);
    };
    let original_parent = std::os::unix::process::parent_id();
    let parent_gone = async {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if std::os::unix::process::parent_id() != original_parent {
                break;
            }
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
        _ = parent_gone => {}
    }
    if !Command::new("umount").arg(&mountpoint).status().await.map(|status| status.success()).unwrap_or(false) {
        Command::new("umount").arg("-f").arg(&mountpoint).status().await.ok();
    }
}

pub const FLAG: &str = "--remote-mount";

/// Call first thing in `main`: if invoked as the mount server, serve until unmounted and exit.
pub fn run_if_invoked() {
    let arguments: Vec<String> = std::env::args().collect();
    if arguments.get(1).map(String::as_str) != Some(FLAG) {
        return;
    }
    match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime.block_on(run(arguments[2..].to_vec())),
        Err(error) => {
            eprintln!("cannot start the mount runtime: {error}");
            std::process::exit(1);
        }
    }
    std::process::exit(0);
}
