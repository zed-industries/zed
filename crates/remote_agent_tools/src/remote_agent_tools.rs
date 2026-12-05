//! Zed Bridge: a stdio MCP server that runs inside the Zed executable itself
//! (`zed --remote-agent-tools --host H --root R ...`). A local agent (with its own local
//! tools disabled) uses these tools to read, edit and run commands on an SSH host.
//! File tools (Read, Write, Edit, Glob, Grep, LS) are confined to the project root, resolved on
//! the remote (symlink-safe). Bash is not a sandbox: only its starting directory is checked, and
//! the command runs with the full permissions of the SSH user, like a terminal.

use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::process::{Command, Stdio};

pub const FLAG: &str = "--remote-agent-tools";

/// Upper bound on output held in memory per command; a file read of up to 5 MB must still fit.
const MAX_OUTPUT_BYTES: u64 = 6_000_000;

/// Call first thing in `main`: if invoked as the tool server, serve and exit.
pub fn run_if_invoked() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(FLAG) {
        run(&args[2..]);
        std::process::exit(0);
    }
}

fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

struct Server {
    host: String,
    user: Option<String>,
    port: Option<String>,
    ssh_args: Vec<String>,
    root: String,
    mirror: Option<String>,
    control_path: Option<String>,
}

struct Out {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run(args: &[String]) {
    let mut s = Server {
        host: String::new(),
        user: None,
        port: None,
        ssh_args: Vec::new(),
        root: String::new(),
        mirror: None,
        control_path: None,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let v = it.next().cloned();
        match a.as_str() {
            "--host" => s.host = v.unwrap_or_default(),
            "--user" => s.user = v,
            "--port" => s.port = v,
            "--root" => s.root = v.unwrap_or_default().trim_end_matches('/').to_string(),
            "--mirror" => s.mirror = v,
            "--control-path" => s.control_path = v,
            "--ssh-arg" => s.ssh_args.extend(v),
            _ => {}
        }
    }
    let starts_with_dash = |value: &str| value.starts_with('-');
    if s.host.is_empty()
        || starts_with_dash(&s.host)
        || s.user.as_deref().is_some_and(starts_with_dash)
        || !s.root.starts_with('/')
    {
        eprintln!("usage: --remote-agent-tools --host H --root /abs/path [--user U] [--port P] [--mirror M]");
        return;
    }
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = req.get("id").cloned() else {
            continue; // notification
        };
        let result: Result<Value, Value> = match req["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "zed-bridge-remote", "version": "0.1.0"}
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            "tools/call" => {
                let name = req["params"]["name"].as_str().unwrap_or("");
                Ok(match s.call(name, &req["params"]["arguments"]) {
                    Ok(t) => json!({"content": [{"type": "text", "text": t}]}),
                    Err(e) => {
                        json!({"content": [{"type": "text", "text": format!("Error: {e}")}], "isError": true})
                    }
                })
            }
            _ => Err(json!({"code": -32601, "message": "method not found"})),
        };
        let msg = match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e}),
        };
        if writeln!(stdout, "{msg}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}

fn tool(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({"name": name, "description": desc,
           "inputSchema": {"type": "object", "properties": props, "required": required}})
}

fn tools() -> Vec<Value> {
    vec![
        tool("Bash", "Run a shell command on the remote server, starting in the project directory. It runs with the full permissions of the SSH user and is not restricted to the project. Returns combined stdout/stderr and exit code.",
            json!({"command": {"type": "string"}, "timeout": {"type": "number", "description": "seconds, default 120"}, "cwd": {"type": "string", "description": "optional directory inside the project"}}), &["command"]),
        tool("Read", "Read a text file on the remote server. Returns numbered lines.",
            json!({"file_path": {"type": "string"}, "offset": {"type": "number", "description": "1-based start line"}, "limit": {"type": "number"}}), &["file_path"]),
        tool("Write", "Create or overwrite a file on the remote server (the previous version is backed up).",
            json!({"file_path": {"type": "string"}, "content": {"type": "string"}}), &["file_path", "content"]),
        tool("Edit", "Replace text in a remote file. old_string must match exactly once unless replace_all is true.",
            json!({"file_path": {"type": "string"}, "old_string": {"type": "string"}, "new_string": {"type": "string"}, "replace_all": {"type": "boolean"}}), &["file_path", "old_string", "new_string"]),
        tool("Glob", "Find files on the remote server by glob pattern (e.g. **/*.rs).",
            json!({"pattern": {"type": "string"}, "path": {"type": "string"}}), &["pattern"]),
        tool("Grep", "Search file contents on the remote server with a regex.",
            json!({"pattern": {"type": "string"}, "path": {"type": "string"}, "glob": {"type": "string"}, "case_insensitive": {"type": "boolean"}}), &["pattern"]),
        tool("LS", "List a directory on the remote server.",
            json!({"path": {"type": "string"}}), &[]),
    ]
}

impl Server {
    fn ssh(&self, script: &str) -> Command {
        let mut c = Command::new("ssh");
        let home = std::env::var("HOME").unwrap_or_default();
        c.args(["-o", "BatchMode=yes", "-o", "ServerAliveInterval=15", "-o", "ConnectTimeout=15"]);
        // The socket disappears when Zed reconnects; fall back to our own key-based connection.
        let live_socket = self
            .control_path
            .as_ref()
            .filter(|socket| std::path::Path::new(socket.as_str()).exists());
        match live_socket {
            // Zed's own authenticated connection: never start a new master or authenticate.
            Some(socket) => {
                c.args(["-o", "ControlMaster=no", "-o", &format!("ControlPath={socket}")]);
            }
            None => {
                c.args([
                    "-o", "ControlMaster=auto",
                    "-o", &format!("ControlPath={home}/.ssh/zbridge-%C"),
                    "-o", "ControlPersist=10m",
                ]);
            }
        }
        if let Some(p) = &self.port {
            c.args(["-p", p]);
        }
        c.args(&self.ssh_args);
        c.arg("--");
        c.arg(match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        });
        c.arg(format!("sh -c {}", sq(script)));
        c
    }

    fn run(&self, script: &str, input: Option<&[u8]>) -> Result<Out, String> {
        let mut c = self.ssh(script);
        c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("cannot run ssh: {e}"))?;
        if let (Some(data), Some(mut si)) = (input, child.stdin.take()) {
            let _ = si.write_all(data);
        }
        let stderr_pipe = child.stderr.take();
        let stderr_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(pipe) = stderr_pipe {
                pipe.take(MAX_OUTPUT_BYTES).read_to_end(&mut buffer).ok();
            }
            buffer
        });
        let mut stdout = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            pipe.take(MAX_OUTPUT_BYTES + 1)
                .read_to_end(&mut stdout)
                .map_err(|e| e.to_string())?;
        }
        let truncated = stdout.len() as u64 > MAX_OUTPUT_BYTES;
        if truncated {
            stdout.truncate(MAX_OUTPUT_BYTES as usize);
            stdout.extend_from_slice(b"\n[output truncated]");
            child.kill().ok();
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let stderr = stderr_reader.join().unwrap_or_default();
        Ok(Out { code: status.code().unwrap_or(-1), stdout, stderr })
    }

    /// Resolve symlinks remotely and refuse anything outside the project root.
    fn guard(&self, path: &str) -> String {
        format!(
            "r=$(realpath -m -- {root}); p=$(realpath -m -- {path}); \
             case \"$p\" in \"$r\"|\"$r\"/*) ;; *) echo 'path outside project root' >&2; exit 99;; esac; ",
            root = sq(&self.root),
            path = sq(path)
        )
    }

    /// Accept remote paths, project-relative paths, or the local stand-in (mirror) path.
    fn path(&self, p: &str) -> String {
        if let Some(rest) = self.mirror.as_deref().and_then(|m| p.strip_prefix(m)) {
            return format!("{}{}", self.root, rest);
        }
        if p.starts_with('/') { p.to_string() } else { format!("{}/{}", self.root, p) }
    }

    fn sh(&self, script: String) -> Result<String, String> {
        let o = self.run(&script, None)?;
        let mut s = String::from_utf8_lossy(&o.stdout).to_string();
        let e = String::from_utf8_lossy(&o.stderr);
        if !e.trim().is_empty() {
            s.push_str(&e);
        }
        if o.code != 0 {
            s.push_str(&format!("\n[exit code {}]", o.code));
        }
        if o.code == 255 && e.contains("Permission denied") {
            s.push_str(
                "\nThe SSH connection needs a password or passphrase that this tool cannot enter. \
                 Reconnect the project in Zed so it can reuse Zed's own connection.",
            );
        }
        Ok(s)
    }

    fn read(&self, path: &str) -> Result<String, String> {
        Ok(String::from_utf8_lossy(&self.read_bytes(path)?).to_string())
    }

    fn read_bytes(&self, path: &str) -> Result<Vec<u8>, String> {
        let script = format!(
            "{}[ -f \"$p\" ] || {{ echo 'not a file' >&2; exit 98; }}; head -c 5000001 -- \"$p\"",
            self.guard(path)
        );
        let o = self.run(&script, None)?;
        if o.code != 0 {
            return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
        }
        if o.stdout.len() > 5_000_000 {
            return Err("file larger than 5 MB".into());
        }
        Ok(o.stdout)
    }

    /// Atomic write; the previous version is backed up (owner-only, pruned after 7 days) under
    /// ~/.zed-bridge-backups on the host.
    fn write(&self, path: &str, data: &[u8]) -> Result<(), String> {
        let script = format!(
            "set -e; {guard}mkdir -p -- \"$(dirname -- \"$p\")\"; \
             if [ -e \"$p\" ]; then \
               (umask 077; b=\"$HOME/.zed-bridge-backups/$(date +%Y%m%d-%H%M%S)$p\"; \
                mkdir -p -- \"$(dirname -- \"$b\")\"; cp -p -- \"$p\" \"$b\"; \
                find \"$HOME/.zed-bridge-backups\" -type f -mtime +7 -delete 2>/dev/null || true); \
             fi; \
             t=$(mktemp -- \"$p.zbridge-XXXXXX\"); trap 'rm -f -- \"$t\"' EXIT; \
             cat > \"$t\"; \
             if [ -e \"$p\" ]; then chmod --reference=\"$p\" -- \"$t\" 2>/dev/null || chmod \"$(stat -f %Lp \"$p\")\" \"$t\" 2>/dev/null || true; else chmod 644 -- \"$t\"; fi; \
             mv -f -- \"$t\" \"$p\"; trap - EXIT",
            guard = self.guard(path)
        );
        let o = self.run(&script, Some(data))?;
        if o.code != 0 {
            return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
        }
        Ok(())
    }

    fn call(&self, name: &str, a: &Value) -> Result<String, String> {
        let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
        let dir_arg = |k: &str| if a[k].is_string() { self.path(&s(k)) } else { self.root.clone() };
        match name {
            "Bash" => {
                let t = a["timeout"].as_u64().unwrap_or(120).min(1800);
                let cmd = match &self.mirror {
                    Some(m) => s("command").replace(m.as_str(), &self.root),
                    None => s("command"),
                };
                self.sh(format!(
                    "{}cd \"$p\" && timeout {t} sh -c {} 2>&1",
                    self.guard(&dir_arg("cwd")),
                    sq(&cmd)
                ))
            }
            "Read" => {
                let text = self.read(&self.path(&s("file_path")))?;
                let off = a["offset"].as_u64().unwrap_or(1).max(1) as usize;
                let lim = a["limit"].as_u64().map(|x| x as usize).unwrap_or(2000);
                Ok(text
                    .lines()
                    .enumerate()
                    .skip(off - 1)
                    .take(lim)
                    .map(|(i, l)| format!("{:>6}\t{l}", i + 1))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            "Write" => {
                let p = self.path(&s("file_path"));
                let c = s("content");
                self.write(&p, c.as_bytes())?;
                Ok(format!("Wrote {} bytes to {p}", c.len()))
            }
            "Edit" => {
                let p = self.path(&s("file_path"));
                let text = String::from_utf8(self.read_bytes(&p)?)
                    .map_err(|_| "file is not valid UTF-8; refusing to edit it".to_string())?;
                let (old, new) = (s("old_string"), s("new_string"));
                let n = text.matches(&old).count();
                if old.is_empty() || n == 0 {
                    return Err("old_string not found".into());
                }
                if n > 1 && !a["replace_all"].as_bool().unwrap_or(false) {
                    return Err(format!("old_string matches {n} times; add context or set replace_all"));
                }
                self.write(&p, text.replace(&old, &new).as_bytes())?;
                Ok(format!("Edited {p} ({n} replacement{})", if n == 1 { "" } else { "s" }))
            }
            "Glob" => {
                let pat = s("pattern");
                self.sh(format!(
                    "{}cd \"$p\" && if command -v rg >/dev/null; then rg --files -g {} | head -500; \
                     else find . -type f -path {} -not -path '*/.git/*' | head -500; fi",
                    self.guard(&dir_arg("path")),
                    sq(&pat),
                    sq(&format!("*{}", pat.trim_start_matches("**/")))
                ))
            }
            "Grep" => {
                let ci = if a["case_insensitive"].as_bool().unwrap_or(false) { "-i" } else { "" };
                let (g, gg) = if a["glob"].is_string() {
                    (format!("-g {}", sq(&s("glob"))), format!("--include={}", sq(&s("glob"))))
                } else {
                    (String::new(), String::new())
                };
                self.sh(format!(
                    "{}cd \"$p\" && if command -v rg >/dev/null; then rg -n {ci} {g} -e {pat} . | head -300; \
                     else grep -rnE {ci} {gg} --exclude-dir=.git -e {pat} . | head -300; fi",
                    self.guard(&dir_arg("path")),
                    pat = sq(&s("pattern"))
                ))
            }
            "LS" => self.sh(format!("{}ls -la -- \"$p\"", self.guard(&dir_arg("path")))),
            _ => Err(format!("unknown tool {name}")),
        }
    }
}
