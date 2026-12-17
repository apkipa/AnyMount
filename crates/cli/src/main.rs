#![deny(unsafe_code)]

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "daemon")]
mod daemon;
mod home;
mod registry;

#[cfg(feature = "daemon")]
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(any(
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use anymount_core::CancelToken;
use anymount_core::{IoCtx, SinkExecModel, VfsPath};
use anymount_graph::{
    GraphRegistry, LogicalGraph, NodeCategory, NodeDescriptor, ParamDescriptor, PortModel,
    SinkDescriptor, StatefulRegistry,
};
use clap::{Parser, Subcommand, ValueEnum};
use tracing::error;
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use tracing::info;

use crate::home::HomeDir;
use crate::registry::{compiled_features, registry_for_home};
#[cfg(any(
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use crate::registry::start_sink;
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use crate::registry::wait_shutdown_signal;

const AFTER_HELP: &str = "\
Examples:
  anymount run graph.toml                 Run graph in background daemon (auto-starts daemon)
  anymount run graph.toml --save          Save into <home>/graphs/ and run in daemon
  anymount run graph.toml -f              Run in foreground until Ctrl+C (systemd / debug)
  anymount ps -a                          Show daemon status, graphs, and live mount points
  anymount ps my-graph                    Inspect one graph's nodes, sinks, and live metrics
  anymount schema [kind]                  List all registered nodes/sinks or inspect parameters
  anymount reload my-graph                Hot-reload graph (unchanged sinks stay mounted)
  anymount stop my-graph --sink webdav    Unmount a single sink inside a running graph
  anymount ui                             Open the embedded WebUI in your browser
  anymount ls graph.toml / --node root    Driverless offline directory preview of any node
  anymount init graph.toml -t archive     Generate a starter TOML graph configuration

Environment:
  ANYMOUNT_HOME    Override config/data directory (default: portable <exe>/anymount-data or user config dir)
  ANYMOUNT_ADDR    Daemon control-plane address (default: 127.0.0.1:17890)
  RUST_LOG         Fine-grained tracing filter (overrides --log-level)";

#[derive(Debug, Parser)]
#[command(
    name = "anymount",
    version,
    about = "AnyMount Composable Graph VFS Engine",
    long_about = "AnyMount mounts declarative TOML virtual filesystem graphs (local directories, archives, XOR/filters, overlays, caches) across Dokany, FUSE3, and WebDAV.\n\nBy default, operational commands talk to a single local background daemon (adbd-style auto-bootstrap) with an embedded WebUI.",
    after_help = AFTER_HELP
)]
struct Cli {
    /// Override daemon HTTP/SSE control-plane address (env: ANYMOUNT_ADDR, default: 127.0.0.1:17890).
    #[arg(long, global = true)]
    addr: Option<String>,

    /// Override AnyMount home directory for graphs/*.toml and daemon logs (env: ANYMOUNT_HOME).
    #[arg(long, global = true)]
    home: Option<PathBuf>,

    /// Set log verbosity (trace, debug, info, warn, error).
    #[arg(long, global = true, default_value = "info")]
    log_level: String,

    /// Increase log verbosity (-v = debug, -vv = trace).
    #[arg(short = 'v', long = "verbose", global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Quiet mode (only errors).
    #[arg(short = 'q', long = "quiet", global = true)]
    quiet: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum InitTemplate {
    /// Minimal local directory + WebDAV graph.
    Basic,
    /// Local directory + ZIP/7z/RAR archive unpack + BlockCache + WebDAV graph.
    Archive,
    /// Read-only lower + writable MemFs overlay + multi-sink template.
    Overlay,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run a graph TOML (default: background daemon; pass -f/--foreground for foreground blocking).
    #[command(visible_alias = "up")]
    Run {
        /// Path to a graph .toml file, or the name of a graph stored in <home>/graphs/.
        config: String,

        /// Run directly in the foreground until Ctrl+C instead of delegating to the daemon.
        #[arg(short = 'f', long)]
        foreground: bool,

        /// Override graph name registered inside the daemon (defaults to file stem).
        #[arg(long)]
        name: Option<String>,

        /// Also save a managed copy into <home>/graphs/<name>.toml.
        #[arg(long)]
        save: bool,

        /// Replace / hot-reload if a graph with the same name is already running.
        #[arg(long)]
        replace: bool,

        /// Only start specific sink ID(s) from the graph (repeatable).
        #[arg(long = "sink")]
        sinks: Vec<String>,
    },

    /// Stop a running graph (or a single sink inside it) in the daemon.
    #[command(visible_alias = "down")]
    Stop {
        /// Graph name to stop (omit when using --all).
        name: Option<String>,

        /// Stop only a single sink ID inside the graph, leaving sibling sinks mounted.
        #[arg(long)]
        sink: Option<String>,

        /// Stop all running graphs in the daemon.
        #[arg(long)]
        all: bool,
    },

    /// Hot-reload a graph in the daemon (keeps unchanged sinks mounted with zero downtime).
    Reload {
        /// Graph name to reload.
        name: String,

        /// Optional new .toml file to reload from instead of the graph's existing file.
        config: Option<PathBuf>,
    },

    /// Show daemon status, active graphs, nodes, live metrics, and mounted sinks.
    #[command(visible_alias = "status")]
    Ps {
        /// Inspect a single graph in full detail (nodes, sinks, and live runtime metrics).
        name: Option<String>,

        /// Include stopped and failed graphs stored in <home>/graphs/.
        #[arg(short = 'a', long)]
        all: bool,

        /// Expand per-node and per-sink live runtime metrics for every listed graph.
        #[arg(short = 'd', long)]
        detail: bool,
    },

    /// View or stream live daemon logs.
    Logs {
        /// Stream new log events continuously (SSE) until Ctrl+C.
        #[arg(short = 'f', long)]
        follow: bool,

        /// Number of recent buffered log lines to display.
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
    },

    /// Ensure the daemon is running and open the embedded WebUI in your default browser.
    Ui {
        /// Print the WebUI URL without launching a browser.
        #[arg(long)]
        no_open: bool,
    },

    /// Explicitly start the background daemon if not already running (adbd-style).
    StartServer {
        /// Disable the embedded WebUI on the spawned daemon.
        #[arg(long)]
        no_webui: bool,
    },

    /// Gracefully unmount all sinks and stop the background daemon (adbd-style).
    KillServer,

    /// Run the daemon server directly (use --foreground for systemd / Docker / debugging).
    Daemon {
        /// Stay attached in the foreground instead of spawning a detached background process.
        #[arg(short = 'f', long)]
        foreground: bool,

        /// Disable the embedded WebUI.
        #[arg(long)]
        no_webui: bool,

        /// Internal flag set when auto-spawned detached (enables file logging and ignores SIGHUP).
        #[arg(long, hide = true)]
        detached: bool,
    },

    /// Generate a starter TOML graph file (or initialize portable <exe>/anymount-data/).
    Init {
        /// Output .toml file path (defaults to ./anymount.toml, or stdout when '-').
        output: Option<PathBuf>,

        /// Template preset to generate.
        #[arg(short = 't', long, value_enum, default_value_t = InitTemplate::Basic)]
        template: InitTemplate,

        /// Create <exe_dir>/anymount-data/graphs/ to activate Portable mode automatically.
        #[arg(long)]
        portable: bool,

        /// Overwrite output file if it already exists.
        #[arg(long)]
        force: bool,
    },

    /// Offline: parse and validate a graph TOML configuration without mounting.
    Validate {
        /// Path to the graph .toml file.
        config: PathBuf,
    },

    /// Offline: print compiled DAG topology, inferred capabilities, and per-Sink bindings.
    Explain {
        /// Path to the graph .toml file.
        config: PathBuf,

        /// Output explain report as machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Offline: driverless directory preview of a configured sink or node.
    Ls {
        /// Path to the graph .toml file.
        config: PathBuf,

        /// Virtual POSIX path to list inside the graph.
        #[arg(default_value = "/")]
        path: String,

        /// Preview through a specific sink ID (mutually exclusive with --node).
        #[arg(long, conflicts_with = "node")]
        sink: Option<String>,

        /// Preview directly through a specific node ID without requiring any sinks.
        #[arg(long, conflicts_with = "sink")]
        node: Option<String>,
    },

    /// Offline: display build version, home directory mode, and enabled plugins/features.
    Info,

    /// Offline: list registered node/sink types or inspect parameter schema for one kind.
    Schema {
        /// Specific node or sink kind to inspect (e.g. 'unpack', 'block_cache', 'webdav').
        kind: Option<String>,
    },
}

const DEFAULT_ADDR: &str = "127.0.0.1:17890";

fn effective_addr(cli: &Cli) -> String {
    if let Some(ref a) = cli.addr {
        return a.clone();
    }
    if let Ok(env_a) = std::env::var("ANYMOUNT_ADDR")
        && !env_a.trim().is_empty()
    {
        return env_a;
    }
    DEFAULT_ADDR.to_string()
}

fn effective_log_level(cli: &Cli) -> String {
    if cli.quiet {
        "error".to_string()
    } else if cli.verbose >= 2 {
        "trace".to_string()
    } else if cli.verbose == 1 {
        "debug".to_string()
    } else {
        cli.log_level.clone()
    }
}

fn load_graph(path: &Path, factories: &GraphRegistry) -> Result<LogicalGraph, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    LogicalGraph::from_toml_str(&raw, factories).map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let level = effective_log_level(&cli);

    // Daemon foreground mode installs a dual tracing subscriber (stderr + LogBus);
    // all other commands install a standard stderr subscriber.
    #[cfg(feature = "daemon")]
    let is_daemon_fg = matches!(
        cli.command,
        Commands::Daemon {
            foreground: true,
            ..
        }
    );
    #[cfg(not(feature = "daemon"))]
    let is_daemon_fg = false;

    if !is_daemon_fg {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&level));
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    match run_cli(cli, &level).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            if !is_daemon_fg {
                error!("{msg}");
            }
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[allow(unused_variables)]
async fn run_cli(cli: Cli, log_level: &str) -> Result<(), String> {
    let addr_str = effective_addr(&cli);
    let home = HomeDir::resolve(cli.home.as_deref());

    match cli.command {
        Commands::Info => {
            let factories = registry_for_home(&home);
            println!("anymount {} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS);
            println!(
                "home     : {} (mode: {})",
                home.root.display(),
                home.mode.as_str()
            );
            println!("addr     : {}", addr_str);
            println!("features : {}", compiled_features().join(", "));
            println!("nodes    : {}", factories.node_kinds().join(", "));
            println!("sinks    : {}", factories.sink_kinds().join(", "));
            let archives = factories
                .archive_formats()
                .iter()
                .map(|f| format!("{} ({})", f.id, f.default_suffixes.join(", ")))
                .collect::<Vec<_>>();
            println!(
                "archives : {}",
                if archives.is_empty() {
                    "(none)".to_string()
                } else {
                    archives.join(", ")
                }
            );
            println!("hint     : run `anymount schema [kind]` to inspect node/sink parameters.");
            Ok(())
        }
        Commands::Schema { kind } => {
            let factories = registry_for_home(&home);
            match kind {
                None => {
                    print_schema_overview(&factories);
                    Ok(())
                }
                Some(ref k) => print_kind_schema(&factories, k),
            }
        }
        Commands::Init {
            output,
            template,
            portable,
            force,
        } => {
            if portable {
                let exe = std::env::current_exe()
                    .map_err(|e| format!("failed to locate current exe: {e}"))?;
                let exe_dir = exe
                    .parent()
                    .ok_or_else(|| "cannot determine executable directory".to_string())?;
                let graphs_dir = exe_dir.join("anymount-data").join("graphs");
                std::fs::create_dir_all(&graphs_dir)
                    .map_err(|e| format!("failed to create {}: {e}", graphs_dir.display()))?;
                println!(
                    "Initialized portable mode directory: {}",
                    exe_dir.join("anymount-data").display()
                );
                if output.is_none() {
                    return Ok(());
                }
            }
            let content = render_template(template);
            let out_path = output.unwrap_or_else(|| PathBuf::from("anymount.toml"));
            if out_path.as_os_str() == "-" {
                print!("{content}");
                return Ok(());
            }
            if out_path.exists() && !force {
                return Err(format!(
                    "{} already exists (pass --force to overwrite)",
                    out_path.display()
                ));
            }
            std::fs::write(&out_path, content)
                .map_err(|e| format!("failed to write {}: {e}", out_path.display()))?;
            println!("Wrote starter graph to {}", out_path.display());
            println!("Next: anymount validate {}", out_path.display());
            Ok(())
        }
        Commands::Validate { config } => {
            let factories = registry_for_home(&home);
            let graph = load_graph(&config, &factories)?;
            let registry = StatefulRegistry::new();
            let report = graph
                .explain(&factories, &registry)
                .map_err(|e| e.to_string())?;
            println!(
                "OK: {} nodes, {} sinks validated.",
                report.nodes.len(),
                report.sinks.len()
            );
            Ok(())
        }
        Commands::Explain { config, json } => {
            let factories = registry_for_home(&home);
            let graph = load_graph(&config, &factories)?;
            let registry = StatefulRegistry::new();
            let report = graph
                .explain(&factories, &registry)
                .map_err(|e| e.to_string())?;
            if json {
                #[cfg(feature = "daemon")]
                {
                    let dto = crate::daemon::api::ExplainDto::from_report(&report);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&dto).map_err(|e| e.to_string())?
                    );
                    return Ok(());
                }
                #[cfg(not(feature = "daemon"))]
                {
                    return Err(
                        "--json requires the 'daemon' feature (serde_json) to be enabled"
                            .to_string(),
                    );
                }
            }
            println!("=== Nodes ({}) ===", report.nodes.len());
            for n in &report.nodes {
                println!(
                    "  {:<20} type={:<14} mut={:?} case={:?} inputs={:?}",
                    n.id,
                    n.kind,
                    n.capabilities.mutability,
                    n.capabilities.case_semantics,
                    n.inputs
                );
            }
            println!("=== Sinks ({}) ===", report.sinks.len());
            for s in &report.sinks {
                println!(
                    "  {:<20} type={:<10} root={:<16} model={:?} mut={:?}",
                    s.id,
                    s.kind,
                    s.root,
                    s.exec_model,
                    s.capabilities.mutability
                );
            }
            Ok(())
        }
        Commands::Ls {
            config,
            path,
            sink,
            node,
        } => {
            let factories = registry_for_home(&home);
            let graph = load_graph(&config, &factories)?;
            let registry = StatefulRegistry::new();
            let root = if let Some(node_id) = node {
                graph
                    .compile_node(&node_id, SinkExecModel::AsyncEventLoop, &factories, &registry)
                    .map_err(|e| e.to_string())?
            } else {
                let target_sink = match sink {
                    Some(s) => s,
                    None => graph
                        .config()
                        .sinks
                        .keys()
                        .next()
                        .cloned()
                        .ok_or_else(|| {
                            "no sinks defined in config; specify --node <NODE_ID> or --sink <SINK_ID>"
                                .to_string()
                        })?,
                };
                graph
                    .compile_sink(&target_sink, &factories, &registry)
                    .map_err(|e| e.to_string())?
                    .1
            };
            let vfs_path = VfsPath::parse_posix(&path).map_err(|e| e.to_string())?;
            let ctx = IoCtx::default();
            let items = root
                .list(&ctx, vfs_path.as_ref(), None)
                .await
                .map_err(|e| e.to_string())?;
            for m in items {
                let kind = if m.is_dir() {
                    "DIR ".to_string()
                } else {
                    format!("FILE ({} B)", m.blob_size().unwrap_or(0))
                };
                println!(
                    "{:<18} key={:016x}  {}",
                    kind,
                    m.key.as_u64(),
                    m.canonical_name
                );
            }
            Ok(())
        }
        Commands::Run {
            config,
            foreground: true,
            sinks,
            ..
        } => {
            let factories = registry_for_home(&home);
            let path = resolve_config_path(&config, &home);
            run_foreground(&path, &sinks, &factories).await
        }
        other => {
            #[cfg(feature = "daemon")]
            {
                run_daemon_command(other, &addr_str, &home, log_level).await
            }
            #[cfg(not(feature = "daemon"))]
            {
                if let Commands::Run { config, sinks, .. } = other {
                    let factories = registry_for_home(&home);
                    let path = resolve_config_path(&config, &home);
                    return run_foreground(&path, &sinks, &factories).await;
                }
                Err("daemon feature is disabled in this build".to_string())
            }
        }
    }
}

#[cfg(feature = "daemon")]
async fn require_daemon(addr_str: &str) -> Result<daemon::client::DaemonClient, String> {
    let addr = parse_addr(addr_str)?;
    let client = daemon::client::DaemonClient::new(addr);
    if client.health().await.is_none() {
        return Err(format!("no AnyMount daemon running on {addr}"));
    }
    Ok(client)
}

#[cfg(feature = "daemon")]
async fn run_daemon_command(
    cmd: Commands,
    addr_str: &str,
    home: &HomeDir,
    log_level: &str,
) -> Result<(), String> {
    match cmd {
        Commands::Run {
            config,
            name,
            save,
            replace,
            sinks,
            ..
        } => {
            let client = daemon::client::DaemonClient::new(parse_addr(addr_str)?);
            let health = client.ensure_running(home, log_level, false).await?;

            let candidate = PathBuf::from(&config);
            let (graph_name, raw_toml, source_path) = if candidate.is_file() {
                let abs = std::fs::canonicalize(&candidate).unwrap_or(candidate);
                let raw = std::fs::read_to_string(&abs)
                    .map_err(|e| format!("failed to read {}: {e}", abs.display()))?;
                let n = name.unwrap_or_else(|| home::derive_graph_name(&abs));
                (n, raw, Some(abs.display().to_string()))
            } else {
                let saved_path = home.graph_path(&config)?;
                if !saved_path.is_file() {
                    return Err(format!(
                        "config '{}' not found as file or in {}",
                        config,
                        home.graphs_dir().display()
                    ));
                }
                let raw = std::fs::read_to_string(&saved_path)
                    .map_err(|e| format!("failed to read {}: {e}", saved_path.display()))?;
                (
                    name.unwrap_or(config),
                    raw,
                    Some(saved_path.display().to_string()),
                )
            };

            let req = daemon::api::RunGraphRequest {
                name: graph_name,
                toml: raw_toml,
                source_path,
                save,
                replace,
                sinks,
            };
            let summary = client.run_graph(&req).await?;
            print_graph_summary(&summary);
            if health.webui_enabled {
                println!("WebUI: {}", client.base_url());
            }
            Ok(())
        }
        Commands::Stop { name, sink, all } => {
            let client = require_daemon(addr_str).await?;
            if all {
                let n = client.stop_all().await?;
                println!("Stopped {n} graph(s).");
                return Ok(());
            }
            let target = name
                .ok_or_else(|| "specify a graph <NAME> to stop, or pass --all".to_string())?;
            let summary = client.stop_graph(&target, sink).await?;
            print_graph_summary(&summary);
            Ok(())
        }
        Commands::Reload { name, config } => {
            let client = require_daemon(addr_str).await?;
            let new_toml = match config {
                Some(p) => Some(
                    std::fs::read_to_string(&p)
                        .map_err(|e| format!("failed to read {}: {e}", p.display()))?,
                ),
                None => None,
            };
            let summary = client.reload_graph(&name, new_toml).await?;
            print_graph_summary(&summary);
            Ok(())
        }
        Commands::Ps { name, all, detail } => {
            let addr = parse_addr(addr_str)?;
            let client = daemon::client::DaemonClient::new(addr);
            let Some(h) = client.health().await else {
                println!("No AnyMount daemon running on {addr}.");
                return Ok(());
            };
            println!(
                "daemon v{}  pid={}  up={}s  home={} ({})  webui={}",
                h.version,
                h.pid,
                h.uptime_secs,
                h.home_dir,
                h.home_mode,
                if h.webui_enabled {
                    format!("http://{}", h.addr)
                } else {
                    "disabled".to_string()
                }
            );
            let graphs = client.list_graphs().await?;
            if let Some(target) = name {
                let Some(g) = graphs.into_iter().find(|g| g.name == target) else {
                    return Err(format!("graph '{target}' not found in daemon"));
                };
                print_graph_detail(&g);
                return Ok(());
            }
            let shown: Vec<_> = graphs
                .into_iter()
                .filter(|g| all || g.status == "running" || g.status == "partial")
                .collect();
            if shown.is_empty() {
                println!("No active graphs. (Use `anymount ps -a` to list stopped graphs.)");
                return Ok(());
            }
            if detail {
                for g in &shown {
                    println!();
                    print_graph_detail(g);
                }
                return Ok(());
            }
            println!(
                "{:<18} {:<10} {:<10} {:<6} SINKS",
                "GRAPH", "STATUS", "AUTOSTART", "NODES"
            );
            for g in shown {
                let sinks_desc = if g.sinks.is_empty() {
                    "-".to_string()
                } else {
                    g.sinks
                        .iter()
                        .map(|s| match &s.endpoint {
                            Some(ep) => format!("{}[{}] -> {}", s.id, s.status, ep),
                            None => format!("{}[{}]", s.id, s.status),
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                println!(
                    "{:<18} {:<10} {:<10} {:<6} {}",
                    g.name,
                    g.status,
                    if g.autostart { "yes" } else { "no" },
                    g.node_count,
                    sinks_desc
                );
                if let Some(err) = g.error {
                    println!("  error: {err}");
                }
            }
            Ok(())
        }
        Commands::Logs { follow, lines } => {
            let client = require_daemon(addr_str).await?;
            for entry in client.recent_logs(lines).await? {
                println!("[{:<5}] {}: {}", entry.level, entry.target, entry.message);
            }
            if follow {
                client
                    .follow_logs(|entry| {
                        println!("[{:<5}] {}: {}", entry.level, entry.target, entry.message);
                    })
                    .await?;
            }
            Ok(())
        }
        Commands::Ui { no_open } => {
            let client = daemon::client::DaemonClient::new(parse_addr(addr_str)?);
            let h = client.ensure_running(home, log_level, false).await?;
            let url = format!("http://{}", h.addr);
            println!("AnyMount WebUI: {url}");
            if !h.webui_enabled {
                return Err("running daemon was started with --no-webui".to_string());
            }
            if !no_open {
                open_browser(&url);
            }
            Ok(())
        }
        Commands::StartServer { no_webui } => {
            let client = daemon::client::DaemonClient::new(parse_addr(addr_str)?);
            let h = client.ensure_running(home, log_level, no_webui).await?;
            println!(
                "AnyMount daemon running on http://{} (pid={}, home={} [{}])",
                h.addr, h.pid, h.home_dir, h.home_mode
            );
            Ok(())
        }
        Commands::KillServer => {
            let addr = parse_addr(addr_str)?;
            let client = daemon::client::DaemonClient::new(addr);
            if client.health().await.is_none() {
                println!("No AnyMount daemon running on {addr}.");
                return Ok(());
            }
            client.shutdown().await?;
            println!("AnyMount daemon stopped cleanly.");
            Ok(())
        }
        Commands::Daemon {
            foreground,
            no_webui,
            detached,
        } => {
            let addr = parse_addr(addr_str)?;
            if !foreground {
                let client = daemon::client::DaemonClient::new(addr);
                let h = client.ensure_running(home, log_level, no_webui).await?;
                println!(
                    "AnyMount daemon started on http://{} (pid={})",
                    h.addr, h.pid
                );
                return Ok(());
            }
            run_daemon_foreground(addr, home.clone(), log_level, !no_webui, detached).await
        }
        _ => unreachable!("handled by run_cli"),
    }
}

fn resolve_config_path(config: &str, home: &HomeDir) -> PathBuf {
    let p = PathBuf::from(config);
    if p.is_file() {
        return p;
    }
    if let Ok(saved) = home.graph_path(config)
        && saved.is_file()
    {
        return saved;
    }
    p
}

#[cfg(feature = "daemon")]
fn parse_addr(s: &str) -> Result<SocketAddr, String> {
    s.parse::<SocketAddr>().map_err(|e| {
        format!("invalid daemon address '{s}' (expected HOST:PORT like {DEFAULT_ADDR}): {e}")
    })
}

#[cfg(feature = "daemon")]
fn print_graph_summary(summary: &daemon::api::GraphSummaryDto) {
    println!("graph '{}' [{}]", summary.name, summary.status);
    for s in &summary.sinks {
        match (&s.endpoint, &s.error) {
            (Some(ep), _) => println!("  sink {:<14} {:<10} -> {}", s.id, s.status, ep),
            (None, Some(err)) => println!("  sink {:<14} {:<10} ({})", s.id, s.status, err),
            (None, None) => println!("  sink {:<14} {}", s.id, s.status),
        }
    }
}

#[cfg(feature = "daemon")]
async fn run_daemon_foreground(
    addr: SocketAddr,
    home: HomeDir,
    log_level: &str,
    webui_enabled: bool,
    detached: bool,
) -> Result<(), String> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let log_file = if detached {
        Some(home.daemon_log_path())
    } else {
        None
    };
    let log_bus = daemon::log_bus::LogBus::new(log_file);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level));

    let bus_layer = daemon::log_bus::LogBusLayer::new(std::sync::Arc::clone(&log_bus));
    if detached {
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(bus_layer)
            .try_init();
    } else {
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .with(bus_layer)
            .try_init();
    }

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("failed to bind daemon control plane on {addr}: {e}"))?;
    let bound_addr = listener.local_addr().map_err(|e| e.to_string())?;
    let (state, mut rpc_shutdown) = daemon::DaemonState::new(bound_addr, home, webui_enabled, log_bus);

    info!(
        version = env!("CARGO_PKG_VERSION"),
        pid = std::process::id(),
        addr = %bound_addr,
        home = %state.home().root.display(),
        mode = state.home().mode.as_str(),
        webui = webui_enabled,
        "AnyMount daemon starting"
    );

    let root_cancel = anymount_core::CancelToken::new();
    let to_autostart = state.load_home_graphs().await;
    let server_cancel = root_cancel.child();
    let server_state = std::sync::Arc::clone(&state);
    let server_task = tokio::spawn(async move {
        daemon::server::serve(listener, server_state, server_cancel).await;
    });
    let autostart_task = state.spawn_autostart(to_autostart, root_cancel.child());
    let watcher = state.spawn_file_watcher(root_cancel.child());

    tokio::select! {
        reason = wait_shutdown_signal(detached) => {
            info!(reason, "Shutdown signal received; draining all graphs...");
        }
        _ = &mut rpc_shutdown => {
            info!("RPC shutdown received; draining all graphs...");
        }
    }

    root_cancel.cancel();
    autostart_task.abort();
    state.shutdown_all().await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server_task).await;
    watcher.abort();
    info!("AnyMount daemon exited cleanly");
    Ok(())
}

async fn run_foreground(
    config: &Path,
    sink_filter: &[String],
    factories: &GraphRegistry,
) -> Result<(), String> {
    #[cfg(not(any(
        feature = "webdav",
        all(windows, feature = "dokany"),
        all(target_os = "linux", feature = "fuse")
    )))]
    {
        let _ = (config, sink_filter, factories);
        Err(
            "no sink features are enabled on this target (enable 'webdav', 'dokany' on Windows, or 'fuse' on Linux)"
                .to_string(),
        )
    }
    #[cfg(any(
        feature = "webdav",
        all(windows, feature = "dokany"),
        all(target_os = "linux", feature = "fuse")
    ))]
    {
        let graph = load_graph(config, factories)?;
        let registry = StatefulRegistry::new();
        let root_cancel = CancelToken::new();
        let instance_id = format!("anymount-pid-{}", std::process::id());

        let target_ids: Vec<String> = if sink_filter.is_empty() {
            graph.config().sinks.keys().cloned().collect()
        } else {
            for s in sink_filter {
                if !graph.config().sinks.contains_key(s) {
                    return Err(format!("sink '{s}' not found in {}", config.display()));
                }
            }
            sink_filter.to_vec()
        };
        if target_ids.is_empty() {
            return Err("no sinks configured to run".to_string());
        }

        let mut started = Vec::new();
        for sink_id in &target_ids {
            match start_sink(
                &graph,
                sink_id,
                factories,
                &registry,
                root_cancel.child(),
                &instance_id,
            )
            .await
            {
                Ok(s) => started.push(s),
                Err(err) => {
                    root_cancel.cancel();
                    for s in started {
                        s.running.shutdown().await;
                    }
                    return Err(err);
                }
            }
        }

        let has_persistent = started.iter().any(|s| s.running.is_persistent_network());
        let close_futs: Vec<_> = if !has_persistent {
            started
                .iter()
                .filter_map(|s| s.running.external_close_fut())
                .collect()
        } else {
            Vec::new()
        };

        info!("AnyMount running in foreground; press Ctrl+C to drain and stop...");
        tokio::select! {
            reason = wait_shutdown_signal(false) => {
                info!(reason, "Shutdown signal received; draining active sinks...");
            }
            () = async {
                if close_futs.is_empty() {
                    std::future::pending::<()>().await;
                } else {
                    for fut in close_futs {
                        fut.await;
                    }
                }
            } => {
                info!("All mounted volumes unmounted externally; exiting cleanly...");
            }
        }

        root_cancel.cancel();
        for s in started {
            s.running.shutdown().await;
        }
        Ok(())
    }
}

#[cfg(feature = "daemon")]
fn open_browser(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn render_template(template: InitTemplate) -> &'static str {
    match template {
        InitTemplate::Basic => {
            r#"version = 1
autostart = false

[nodes.src]
type = "local"
path = "."
writable = false

[sinks.webdav]
type = "webdav"
root = "src"
listen = "127.0.0.1:18080"
"#
        }
        InitTemplate::Archive => {
            r#"version = 1
autostart = false

[nodes.src]
type = "local"
path = "."
writable = false

[nodes.unpacked]
type = "unpack"
input = "src"
detect = "suffix"

[nodes.cached]
type = "block_cache"
input = "unpacked"
budget = "64MiB"
block_size = "256KiB"

[sinks.webdav]
type = "webdav"
root = "cached"
listen = "127.0.0.1:18080"
"#
        }
        InitTemplate::Overlay => {
            r#"version = 1
autostart = false

[nodes.lower]
type = "local"
path = "."
writable = false

[nodes.upper]
type = "memfs"
quota = "256MiB"

[nodes.merged]
type = "overlay"
layers = ["lower"]
upper = "upper"
whiteout = "memory"

[sinks.webdav]
type = "webdav"
root = "merged"
listen = "127.0.0.1:18080"
"#
        }
    }
}

fn print_schema_overview(factories: &GraphRegistry) {
    let schema = factories.schema();
    let sources: Vec<&NodeDescriptor> = schema
        .nodes
        .iter()
        .filter(|n| n.category == NodeCategory::Source)
        .collect();
    let operators: Vec<&NodeDescriptor> = schema
        .nodes
        .iter()
        .filter(|n| n.category == NodeCategory::Operator)
        .collect();

    println!("=== Sources ({}) ===", sources.len());
    for n in sources {
        println!(
            "  {:<16} {:<18} {}",
            n.kind, n.label, n.description
        );
    }

    println!("\n=== Operators ({}) ===", operators.len());
    for n in operators {
        println!(
            "  {:<16} {:<10} {:<18} {}",
            n.kind,
            n.port_model.as_str(),
            n.label,
            n.description
        );
    }

    println!("\n=== Sinks ({}) ===", schema.sinks.len());
    for s in &schema.sinks {
        let plat = s.platform_only.as_deref().unwrap_or("all");
        println!(
            "  {:<16} {:<10} {:<24} {}",
            s.kind, plat, s.label, s.description
        );
    }

    if !schema.archive_formats.is_empty() {
        println!("\n=== Archive Formats ({}) ===", schema.archive_formats.len());
        for f in &schema.archive_formats {
            let mode = if f.default_enabled { "default" } else { "preset (opt-in)" };
            println!(
                "  {:<16} {:<16} suffixes: {}",
                f.id,
                mode,
                f.default_suffixes.join(", ")
            );
        }
    }

    if !schema.wasm_plugins.is_empty() {
        println!("\n=== WASM Plugins ({}) ===", schema.wasm_plugins.len());
        for p in &schema.wasm_plugins {
            println!(
                "  {:<16} {:<22} {} -> {}",
                p.id,
                p.name,
                p.input_exts.join(", "),
                p.output_ext
            );
        }
    }

    println!("\nRun `anymount schema <kind>` for detailed parameter docs.");
}

fn print_kind_schema(factories: &GraphRegistry, kind: &str) -> Result<(), String> {
    if let Some(node) = factories.node_descriptor(kind) {
        print_node_descriptor(&node);
        if kind == "unpack" {
            let formats_with_opts: Vec<_> = factories
                .archive_formats()
                .iter()
                .filter(|f| !f.params.is_empty())
                .collect();
            if !formats_with_opts.is_empty() {
                println!("\n=== Format Options ([nodes.<id>.format_options.<format>]) ===");
                for f in formats_with_opts {
                    println!("  format_options.{}", f.id);
                    for p in &f.params {
                        let choices = p
                            .options
                            .iter()
                            .map(|o| o.value.as_str())
                            .collect::<Vec<_>>()
                            .join(" | ");
                        let def = p
                            .default
                            .as_ref()
                            .map(|v| format!("{v}"))
                            .unwrap_or_else(|| "optional".to_string());
                        println!(
                            "    {:<16} {:<10} default={:<8} [{}] — {}",
                            p.key,
                            format!("{:?}", p.kind).to_lowercase(),
                            def,
                            choices,
                            p.description.as_deref().unwrap_or("")
                        );
                    }
                }
            }
        }
        if kind == "wasm" {
            let plugins = factories.wasm_plugins();
            if !plugins.is_empty() {
                println!("\n=== WASM Plugins & Plugin Options ([nodes.<id>.params]) ===");
                for plug in plugins {
                    println!(
                        "  plugin={} ({}) [{} -> {}]",
                        plug.id,
                        plug.name,
                        plug.input_exts.join(", "),
                        plug.output_ext
                    );
                    if !plug.description.is_empty() {
                        println!("    {}", plug.description);
                    }
                    if !plug.params.is_empty() {
                        print_param_table(&plug.params);
                    }
                }
            }
        }
        #[cfg(feature = "script")]
        if kind == "unpack_script" {
            println!("\n=== Rhai Script API Quick Reference ===");
            println!("{}", anymount_op_script::SCRIPT_API_QUICK_REF);
        }
        return Ok(());
    }
    if let Some(sink) = factories.sink_descriptor(kind) {
        print_sink_descriptor(&sink);
        return Ok(());
    }
    let mut known: Vec<&str> = factories.node_kinds();
    known.extend(factories.sink_kinds());
    Err(format!(
        "unknown node or sink kind '{kind}' (registered: {})",
        known.join(", ")
    ))
}

fn print_node_descriptor(desc: &NodeDescriptor) {
    println!("{} ({}) — {}", desc.kind, desc.category.as_str(), desc.label);
    println!("  {}", desc.description);
    println!("  wiring : {}", desc.port_model.wiring_syntax());
    print_param_table(&desc.params);
}

fn print_sink_descriptor(desc: &SinkDescriptor) {
    let plat = desc.platform_only.as_deref().unwrap_or("all");
    println!(
        "{} (sink, {}, platform: {}) — {}",
        desc.kind, desc.exec_model, plat, desc.label
    );
    println!("  {}", desc.description);
    println!("  wiring : {}", PortModel::Sink.wiring_syntax());
    print_param_table(&desc.params);
}

fn print_param_table(params: &[ParamDescriptor]) {
    if params.is_empty() {
        println!("  params : (none)");
        return;
    }
    println!("\n  {:<20} {:<12} {:<16} DETAILS", "PARAM", "TYPE", "DEFAULT / REQ");
    for p in params {
        let req_or_def = if p.required {
            "required".to_string()
        } else if let Some(ref d) = p.default {
            d.to_string()
        } else {
            "optional".to_string()
        };
        let mut details = Vec::new();
        if p.advanced {
            details.push("[advanced]".to_string());
        }
        if p.secret {
            details.push("[secret]".to_string());
        }
        if let Some(ref d) = p.description {
            details.push(d.trim_end_matches('.').to_string());
        } else {
            details.push(p.label.clone());
        }
        if !p.options.is_empty() {
            let vals: Vec<&str> = p.options.iter().map(|o| o.value.as_str()).collect();
            details.push(format!("options: [{}]", vals.join(" | ")));
        }
        if let Some(ref ph) = p.placeholder
            && p.default.is_none()
        {
            details.push(format!("e.g. {ph}"));
        }
        println!(
            "  {:<20} {:<12} {:<16} {}",
            p.key,
            p.kind.as_str(),
            req_or_def,
            details.join("; ")
        );
    }
}

#[cfg(feature = "daemon")]
fn print_graph_detail(g: &daemon::api::GraphSummaryDto) {
    println!(
        "=== Graph '{}'  status={}  autostart={} ===",
        g.name,
        g.status,
        if g.autostart { "yes" } else { "no" }
    );
    if let Some(ref src) = g.source_path {
        println!("  source: {src}");
    }
    if let Some(ref err) = g.error {
        println!("  error : {err}");
    }
    println!("  Nodes ({}):", g.nodes.len());
    for n in &g.nodes {
        let mut tags = Vec::new();
        if !n.mutability.is_empty() {
            tags.push(n.mutability.as_str());
        }
        if !n.case_semantics.is_empty() {
            tags.push(n.case_semantics.as_str());
        }
        let inputs_str = if n.inputs.is_empty() {
            String::new()
        } else {
            format!("  inputs=[{}]", n.inputs.join(", "))
        };
        let excl_str = match &n.exclusive_owner {
            Some(owner) => format!("  exclusive_owner={owner}"),
            None => String::new(),
        };
        println!(
            "    {:<16} type={:<14} [{}]{}{}",
            n.id,
            n.kind,
            tags.join(", "),
            inputs_str,
            excl_str
        );
        if !n.metrics.is_empty() {
            println!("      metrics: {}", format_metrics_inline(&n.metrics));
        }
    }
    println!("  Sinks ({}):", g.sinks.len());
    for s in &g.sinks {
        let ep = s.endpoint.as_deref().unwrap_or("-");
        println!(
            "    {:<16} type={:<8} root={:<14} status={:<9} endpoint={}",
            s.id, s.kind, s.root, s.status, ep
        );
        if !s.metrics.is_empty() {
            println!("      metrics: {}", format_metrics_inline(&s.metrics));
        }
        if let Some(ref err) = s.error {
            println!("      error  : {err}");
        }
    }
}

#[cfg(feature = "daemon")]
fn format_metrics_inline(metrics: &[anymount_graph::NodeMetric]) -> String {
    metrics
        .iter()
        .map(|m| format!("{}={}", m.label, m.format_value()))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::default_registry;
    use anymount_core::{IoCtx, VfsPath};

    #[test]
    fn every_registered_node_and_sink_has_complete_descriptor() {
        let reg = default_registry();
        let schema = reg.schema();

        assert_eq!(schema.nodes.len(), reg.node_kinds().len());
        assert_eq!(schema.sinks.len(), reg.sink_kinds().len());

        for node in &schema.nodes {
            assert_ne!(
                node.description, "Custom registered VFS node.",
                "node '{}' is missing an explicit NodeDescriptor",
                node.kind
            );
            assert!(!node.label.is_empty());
        }
        for sink in &schema.sinks {
            assert_ne!(
                sink.description, "Custom registered mount sink.",
                "sink '{}' is missing an explicit SinkDescriptor",
                sink.kind
            );
            assert!(!sink.label.is_empty());
        }
        #[cfg(feature = "zip")]
        assert!(schema.archive_formats.iter().any(|f| f.id == "zip"));
    }

    #[tokio::test]
    async fn stateful_registry_exposes_live_node_metrics() {
        let reg = default_registry();
        let toml = r#"
version = 1

[nodes.mem]
type = "memfs"
quota = "1 MiB"

[nodes.ov]
type = "overlay"
upper = "mem"

[nodes.mc]
type = "meta_cache"
input = "ov"
ttl = "10s"

[nodes.bc]
type = "block_cache"
input = "mc"
budget = "4 MiB"
block_size = "4 KiB"
cache_passthrough = true
"#;
        let graph = LogicalGraph::from_toml_str(toml, &reg).unwrap();
        let state_reg = StatefulRegistry::new();
        let root = graph
            .compile_node("bc", SinkExecModel::AsyncEventLoop, &reg, &state_reg)
            .unwrap();

        let ctx = IoCtx::default();
        let p = VfsPath::parse_posix("/hello.txt").unwrap();
        let (_, handle) = root
            .open_mutable(
                &ctx,
                p.as_ref(),
                anymount_core::CreateDisposition::CreateNew,
                true,
            )
            .await
            .unwrap();
        handle
            .write_slice(&ctx, anymount_core::WriteOffset::At(0), b"hello metrics!")
            .await
            .unwrap();
        drop(handle);

        // Trigger meta_cache + block_cache reads (miss then hit).
        let _ = root.lookup(&ctx, p.as_ref()).await.unwrap();
        let _ = root.lookup(&ctx, p.as_ref()).await.unwrap();
        let (_, plan) = root.open_read(&ctx, p.as_ref()).await.unwrap();
        let first = anymount_core::BlobExecutor::read_owned(&plan, &ctx, 0, 14)
            .await
            .unwrap();
        let second = anymount_core::BlobExecutor::read_owned(&plan, &ctx, 0, 14)
            .await
            .unwrap();
        assert_eq!(&first[..], b"hello metrics!");
        assert_eq!(&second[..], b"hello metrics!");

        let mem_metrics = state_reg.snapshot_metrics("mem");
        assert!(mem_metrics.iter().any(|m| m.key == "used_bytes"
            && m.value == anymount_graph::MetricValue::Int(14)));
        assert!(mem_metrics.iter().any(|m| m.key == "files"
            && m.value == anymount_graph::MetricValue::Int(1)));

        let mc_metrics = state_reg.snapshot_metrics("mc");
        assert!(mc_metrics.iter().any(|m| m.key == "hits"
            && matches!(m.value, anymount_graph::MetricValue::Int(n) if n >= 1)));

        let bc_metrics = state_reg.snapshot_metrics("bc");
        assert!(bc_metrics.iter().any(|m| m.key == "hits"
            && matches!(m.value, anymount_graph::MetricValue::Int(n) if n >= 1)));
        assert!(bc_metrics.iter().any(|m| m.key == "hit_rate"));

        let ov_metrics = state_reg.snapshot_metrics("ov");
        assert!(ov_metrics.iter().any(|m| m.key == "whiteouts"));

        // Clearing metrics index before recompile drops removed/type-changed nodes while keeping state intact.
        state_reg.clear_metrics();
        assert!(state_reg.snapshot_metrics("bc").is_empty());
        let _ = graph
            .compile_node("mem", SinkExecModel::AsyncEventLoop, &reg, &state_reg)
            .unwrap();
        assert!(state_reg.snapshot_metrics("bc").is_empty());
        assert!(state_reg.snapshot_metrics("mem").iter().any(|m| m.key == "used_bytes"
            && m.value == anymount_graph::MetricValue::Int(14)));
    }
}
