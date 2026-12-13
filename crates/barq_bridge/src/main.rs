use anyhow::Result;
use barq_bridge::{
    AcpServer, BridgeConfig, DigestPinStore, SubprocessSupervisor, run_forge_verify,
    run_verify_ledger,
};
use barq_codegraph::{CodeGraph, CompressionLevel};
use barq_memory::{BarqMemory, DEFAULT_STATE_MAX_BYTES};
use barq_sandbox::{SandboxPolicy, probe_sandbox_support, run_sandboxed};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "barq-daemon",
    about = "Headless Barq ACP v1.0 host, MCP bridge, and Hikmah/ForgeKit supervisor"
)]
struct Cli {
    /// Repository root directory (defaults to current working directory).
    #[arg(long, global = true)]
    repo: Option<PathBuf>,

    /// Path to MCP SHA-256 pin file (defaults to <repo>/.barq/mcp-pins.json).
    #[arg(long, global = true)]
    pin_file: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the ACP v1.0 JSON-RPC 2.0 server over stdin/stdout (default).
    Serve,
    /// Verify the Hikmah hash-chained ledger.
    VerifyLedger {
        #[arg(long)]
        expect_head: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run `forge verify` and return the 4-state verdict.
    ForgeVerify {
        #[arg(long)]
        json: bool,
    },
    /// Probe managed MCP servers and pin/verify their tool-list SHA-256 digests.
    ProbeMcp {
        #[arg(long)]
        json: bool,
    },
    /// Print Barq memory, handoff, and supervisor status.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Emit bounded SessionStart memory & handoff context.
    SessionStart {
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Toggle persistent memory on or off ("off meaning off").
    MemoryControl {
        #[arg(value_parser = ["on", "off"])]
        mode: String,
    },
    /// Run unified diagnostics across sandbox, memory ledger, handoff, MCP, and codegraph.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Incrementally index repository code into .barq/codegraph.sqlite.
    CodegraphIndex {
        #[arg(long)]
        json: bool,
    },
    /// Anti-hallucination symbol existence check (`forge atlas has` semantics).
    AtlasHas {
        symbol: String,
        #[arg(long)]
        json: bool,
    },
    /// Transitive recursive CTE blast-radius impact query for a symbol.
    Impact {
        symbol: String,
        #[arg(long, default_value_t = 6)]
        depth: u32,
        #[arg(long)]
        json: bool,
    },
    /// Hybrid BM25 + dense vector + RRF code search with token-budget compression.
    CodeSearch {
        query: String,
        #[arg(long, default_value_t = 8)]
        limit: usize,
        #[arg(long, default_value_t = 1200)]
        budget: usize,
        #[arg(long)]
        json: bool,
    },
    /// Execute a command inside the fail-closed OS kernel sandbox.
    SandboxRun {
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let repo_root = match cli.repo {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    let mut config = BridgeConfig::default_for_repo(&repo_root);
    if let Some(pin_file) = cli.pin_file {
        config.pin_store_path = pin_file;
    }

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let mut server = AcpServer::new(config)?;
            server.run_stdio().await?;
        }
        Command::VerifyLedger { expect_head, json } => {
            let report = run_verify_ledger(&repo_root, expect_head.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "hikmah verify-ledger: ok={} records={} head={}",
                    report.ok,
                    report.records,
                    report
                        .head
                        .as_ref()
                        .map(|head| head.hash.as_str())
                        .unwrap_or("none")
                );
                for warning in &report.warnings {
                    println!("warning: {warning}");
                }
                for error in &report.errors {
                    eprintln!("error: {error}");
                }
            }
            if !report.ok {
                std::process::exit(1);
            }
        }
        Command::ForgeVerify { json } => {
            let report = run_forge_verify(&repo_root).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "forge verify: {:?} (exit_code={:?})",
                    report.verdict, report.exit_code
                );
                if !report.stdout.is_empty() {
                    println!("{}", report.stdout);
                }
                if !report.stderr.is_empty() {
                    eprintln!("{}", report.stderr);
                }
            }
        }
        Command::ProbeMcp { json } => {
            let mut pin_store = DigestPinStore::load(&config.pin_store_path)?;
            let mut supervisor = SubprocessSupervisor::from_config(&config);
            let probes = supervisor.probe_all(&mut pin_store).await?;
            supervisor.stop_all().await;
            if json {
                println!("{}", serde_json::to_string_pretty(&probes)?);
            } else {
                for probe in &probes {
                    println!("{}: {:?}", probe.id, probe.status);
                }
            }
        }
        Command::Status { json } => {
            let memory = BarqMemory::for_repo(&repo_root);
            let ledger = run_verify_ledger(&repo_root, None)?;
            let handoff_present = memory.state_store().read_raw()?.is_some();
            let forge_ledger = memory.read_forge_ledger_snapshot()?;
            let supervisor = SubprocessSupervisor::from_config(&config);

            let payload = serde_json::json!({
                "daemon": "barq-daemon",
                "version": env!("CARGO_PKG_VERSION"),
                "repo_root": repo_root,
                "ledger_ok": ledger.ok,
                "ledger_records": ledger.records,
                "handoff_present": handoff_present,
                "forge_ledger_files": forge_ledger.file_count,
                "forge_ledger_entries": forge_ledger.entry_count,
                "managed_servers": supervisor.statuses(),
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            }
        }
        Command::SessionStart { query, json } => {
            let memory = BarqMemory::for_repo(&repo_root);
            let context =
                memory.session_start_context(query.as_deref(), 5, DEFAULT_STATE_MAX_BYTES)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&context)?);
            } else if context.memory_enabled {
                println!("{}", context.rendered_prompt_block);
            } else {
                println!("memory_enabled=false");
            }
        }
        Command::MemoryControl { mode } => {
            let enabled = mode == "on";
            let memory = BarqMemory::for_repo(&repo_root);
            memory.set_memory_enabled(enabled)?;
            println!("memory_enabled={enabled}");
        }
        Command::Doctor { json } => {
            let sandbox = probe_sandbox_support();
            let ledger = run_verify_ledger(&repo_root, None)?;
            let memory = BarqMemory::for_repo(&repo_root);
            let memory_enabled = memory.is_memory_enabled()?;
            let handoff_present = memory.state_store().read_raw()?.is_some();
            let codegraph_db = repo_root.join(".barq").join("codegraph.sqlite");
            let supervisor = SubprocessSupervisor::from_config(&config);
            let report = serde_json::json!({
                "daemon": "barq-daemon",
                "repo_root": repo_root,
                "sandbox": sandbox,
                "ledger_ok": ledger.ok,
                "ledger_records": ledger.records,
                "memory_enabled": memory_enabled,
                "handoff_present": handoff_present,
                "codegraph_indexed": codegraph_db.is_file(),
                "managed_servers": supervisor.statuses(),
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        Command::CodegraphIndex { json } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let stats = graph.index_directory(&repo_root)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                println!(
                    "indexed={} removed={} merkle_root={}",
                    stats.files_indexed, stats.files_removed, stats.merkle_root
                );
            }
        }
        Command::AtlasHas { symbol, json } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let exists = graph.atlas_has(&symbol)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "symbol": symbol,
                        "exists": exists
                    }))?
                );
            } else {
                println!("{exists}");
            }
        }
        Command::Impact {
            symbol,
            depth,
            json,
        } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let report = graph.get_change_impact(&symbol, depth)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        Command::CodeSearch {
            query,
            limit,
            budget,
            json,
        } => {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let hits = graph.hybrid_search(&query, limit, budget, CompressionLevel::L0FullBody)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            }
        }
        Command::SandboxRun { command } => {
            let sandbox_home = repo_root.join(".barq").join("sandbox-home");
            let policy = SandboxPolicy::for_workspace(&repo_root, &sandbox_home)?;
            let program = &command[0];
            let arg_refs: Vec<&str> = command[1..].iter().map(String::as_str).collect();
            let output = run_sandboxed(&policy, program, &arg_refs).await?;
            if !output.stdout.is_empty() {
                print!("{}", output.stdout);
            }
            if !output.stderr.is_empty() {
                eprint!("{}", output.stderr);
            }
            if !output.success() {
                std::process::exit(output.exit_code.unwrap_or(1));
            }
        }
    }

    Ok(())
}
