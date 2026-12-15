#![forbid(unsafe_code)]

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(any(
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use anymount_core::CancelToken;
use anymount_core::{IoCtx, VfsPath};
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
#[cfg(all(windows, feature = "dokany"))]
use anymount_sink_dokany::{DokanyConfig, DokanySink, RunningDokany};
#[cfg(all(target_os = "linux", feature = "fuse"))]
use anymount_sink_fuse::{FuseConfig, FuseSink, RunningFuse};
#[cfg(feature = "webdav")]
use anymount_sink_webdav::{RunningWebDav, WebDavConfig, WebDavSink};
use clap::{Parser, Subcommand};
use tracing::error;
#[cfg(any(
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use tracing::info;

#[derive(Debug, Parser)]
#[command(name = "anymount", about = "AnyMount Composable Graph VFS Engine")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Parse and validate a graph TOML configuration without mounting.
    Validate { config: PathBuf },
    /// Print compiled DAG topology, inferred capabilities, and per-Sink execution bindings.
    Explain { config: PathBuf },
    /// Driverless offline directory preview of a configured sink or node.
    Ls {
        config: PathBuf,
        #[arg(default_value = "/")]
        path: String,
        #[arg(long)]
        sink: Option<String>,
    },
    /// Compile and run configured sinks in the foreground until Ctrl+C.
    Run { config: PathBuf },
}

fn default_registry() -> GraphRegistry {
    let mut reg = GraphRegistry::new();
    anymount_source_memfs::register(&mut reg);
    anymount_source_local::register(&mut reg);
    anymount_ops::register(&mut reg);
    #[cfg(feature = "cache")]
    anymount_op_cache::register(&mut reg);
    #[cfg(any(feature = "zip", feature = "sevenz", feature = "rar"))]
    {
        let mut archives = anymount_archive::ArchiveRegistry::new();
        #[cfg(feature = "zip")]
        anymount_op_zip::register_format(&mut archives);
        #[cfg(feature = "sevenz")]
        anymount_op_7z::register_format(&mut archives);
        #[cfg(feature = "rar")]
        anymount_op_rar::register_format(&mut archives);
        anymount_archive::register(&mut reg, archives);
    }
    #[cfg(feature = "script")]
    anymount_op_script::register(&mut reg);
    #[cfg(feature = "webdav")]
    anymount_sink_webdav::register(&mut reg);
    #[cfg(feature = "dokany")]
    anymount_sink_dokany::register(&mut reg);
    #[cfg(feature = "fuse")]
    anymount_sink_fuse::register(&mut reg);
    reg
}

#[cfg(any(
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
async fn wait_shutdown_signal() -> &'static str {
    #[cfg(windows)]
    {
        use tokio::signal::windows;

        async fn recv_opt(sig: std::io::Result<impl FutureRecv>) {
            match sig {
                Ok(mut s) => {
                    s.recv_once().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        }

        trait FutureRecv {
            async fn recv_once(&mut self);
        }
        impl FutureRecv for windows::CtrlC {
            async fn recv_once(&mut self) {
                let _ = self.recv().await;
            }
        }
        impl FutureRecv for windows::CtrlBreak {
            async fn recv_once(&mut self) {
                let _ = self.recv().await;
            }
        }
        impl FutureRecv for windows::CtrlClose {
            async fn recv_once(&mut self) {
                let _ = self.recv().await;
            }
        }
        impl FutureRecv for windows::CtrlLogoff {
            async fn recv_once(&mut self) {
                let _ = self.recv().await;
            }
        }
        impl FutureRecv for windows::CtrlShutdown {
            async fn recv_once(&mut self) {
                let _ = self.recv().await;
            }
        }

        let c = windows::ctrl_c();
        let brk = windows::ctrl_break();
        let close = windows::ctrl_close();
        let logoff = windows::ctrl_logoff();
        let shutdown = windows::ctrl_shutdown();

        tokio::select! {
            _ = recv_opt(c) => "Ctrl+C",
            _ = recv_opt(brk) => "Ctrl+Break",
            _ = recv_opt(close) => "console close (CTRL_CLOSE_EVENT)",
            _ = recv_opt(logoff) => "user logoff (CTRL_LOGOFF_EVENT)",
            _ = recv_opt(shutdown) => "system shutdown (CTRL_SHUTDOWN_EVENT)",
        }
    }

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigterm = signal(SignalKind::terminate()).ok();
        let term_fut = async {
            if let Some(ref mut s) = sigterm {
                let _ = s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT (Ctrl+C)",
            _ = term_fut => "SIGTERM",
        }
    }

    #[cfg(not(any(windows, unix)))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl+C"
    }
}

#[cfg(any(
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
struct RunningSinks {
    #[cfg(feature = "webdav")]
    dav: Vec<RunningWebDav>,
    #[cfg(all(windows, feature = "dokany"))]
    dokany: Vec<RunningDokany>,
    #[cfg(all(target_os = "linux", feature = "fuse"))]
    fuse: Vec<RunningFuse>,
}

#[cfg(any(
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
impl RunningSinks {
    fn new() -> Self {
        Self {
            #[cfg(feature = "webdav")]
            dav: Vec::new(),
            #[cfg(all(windows, feature = "dokany"))]
            dokany: Vec::new(),
            #[cfg(all(target_os = "linux", feature = "fuse"))]
            fuse: Vec::new(),
        }
    }

    fn total_count(&self) -> usize {
        let mut n = 0usize;
        #[cfg(feature = "webdav")]
        {
            n += self.dav.len();
        }
        #[cfg(all(windows, feature = "dokany"))]
        {
            n += self.dokany.len();
        }
        #[cfg(all(target_os = "linux", feature = "fuse"))]
        {
            n += self.fuse.len();
        }
        n
    }

    fn has_persistent_sinks(&self) -> bool {
        #[cfg(feature = "webdav")]
        {
            !self.dav.is_empty()
        }
        #[cfg(not(feature = "webdav"))]
        {
            false
        }
    }

    /// Resolves once every mounted OS volume (Dokany on Windows, FUSE3 on Linux) has been
    /// externally unmounted, provided no long-lived non-mount sink (such as WebDAV) is active.
    async fn wait_external_unmount(&self) {
        if !self.has_persistent_sinks() {
            #[cfg(any(
                all(windows, feature = "dokany"),
                all(target_os = "linux", feature = "fuse")
            ))]
            {
                let mut closed_futs = Vec::new();
                #[cfg(all(windows, feature = "dokany"))]
                closed_futs.extend(self.dokany.iter().map(RunningDokany::closed));
                #[cfg(all(target_os = "linux", feature = "fuse"))]
                closed_futs.extend(self.fuse.iter().map(RunningFuse::closed));
                if !closed_futs.is_empty() {
                    for fut in closed_futs {
                        fut.await;
                    }
                    return;
                }
            }
        }
        std::future::pending::<()>().await;
    }

    /// Cancels all active sinks and tears them down cleanly, ensuring blocking OS unmount
    /// calls (`DokanCloseHandle`) always run off the Tokio async worker threads.
    async fn shutdown(self, root_cancel: &CancelToken) {
        root_cancel.cancel();
        #[cfg(all(windows, feature = "dokany"))]
        if !self.dokany.is_empty() {
            let dokany = self.dokany;
            let _ = tokio::task::spawn_blocking(move || {
                for mut drv in dokany {
                    drv.unmount();
                }
            })
            .await;
        }
        #[cfg(all(target_os = "linux", feature = "fuse"))]
        for mnt in self.fuse {
            if let Err(e) = mnt.unmount().await {
                error!(error = %e, "FUSE3 unmount reported an error");
            }
        }
        #[cfg(feature = "webdav")]
        for srv in self.dav {
            srv.shutdown().await;
        }
    }
}

fn load_graph(path: &PathBuf, factories: &GraphRegistry) -> Result<LogicalGraph, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    LogicalGraph::from_toml_str(&raw, factories).map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match run_cli(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            error!("{msg}");
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

async fn run_cli(cli: Cli) -> Result<(), String> {
    let factories = default_registry();

    match cli.command {
        Commands::Validate { config } => {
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
        Commands::Explain { config } => {
            let graph = load_graph(&config, &factories)?;
            let registry = StatefulRegistry::new();
            let report = graph
                .explain(&factories, &registry)
                .map_err(|e| e.to_string())?;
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
        Commands::Ls { config, path, sink } => {
            let graph = load_graph(&config, &factories)?;
            let registry = StatefulRegistry::new();
            let target_sink = match sink {
                Some(s) => s,
                None => graph
                    .config()
                    .sinks
                    .keys()
                    .next()
                    .cloned()
                    .ok_or_else(|| "no sinks defined in config; specify --sink".to_string())?,
            };
            let (_, root) = graph
                .compile_sink(&target_sink, &factories, &registry)
                .map_err(|e| e.to_string())?;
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
        Commands::Run { config } => {
            #[cfg(not(any(
                feature = "webdav",
                all(windows, feature = "dokany"),
                all(target_os = "linux", feature = "fuse")
            )))]
            {
                let _ = (config, &factories);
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
                let graph = load_graph(&config, &factories)?;
                let registry = StatefulRegistry::new();
                let root_cancel = CancelToken::new();
                let mut sinks = RunningSinks::new();
                #[cfg(feature = "webdav")]
                let instance_id = format!("anymount-pid-{}", std::process::id());

                let start_res: Result<(), String> = async {
                    for sink_id in graph.config().sinks.keys() {
                        let (spec, root) = graph
                            .compile_sink(sink_id, &factories, &registry)
                            .map_err(|e| e.to_string())?;
                        match spec.kind.as_str() {
                            #[cfg(feature = "webdav")]
                            "webdav" => {
                                let cfg = WebDavConfig::from_table(sink_id, &spec.params)
                                    .map_err(|e| e.to_string())?
                                    .with_instance_id(instance_id.clone());
                                let srv = WebDavSink::start(root, cfg, root_cancel.child())
                                    .await
                                    .map_err(|e| e.to_string())?;
                                info!(
                                    sink = %sink_id,
                                    addr = %srv.local_addr(),
                                    "WebDAV sink started"
                                );
                                sinks.dav.push(srv);
                            }
                            #[cfg(all(windows, feature = "dokany"))]
                            "dokany" => {
                                let cfg = DokanyConfig::from_table(sink_id, &spec.params)
                                    .map_err(|e| e.to_string())?;
                                let cancel = root_cancel.child();
                                let drv = tokio::task::spawn_blocking(move || {
                                    DokanySink::start(root, cfg, cancel)
                                })
                                .await
                                .map_err(|e| format!("Dokany mount task failed: {e}"))?
                                .map_err(|e| e.to_string())?;
                                info!(
                                    sink = %sink_id,
                                    mount_point = %drv.mount_point(),
                                    "Dokany sink mounted"
                                );
                                sinks.dokany.push(drv);
                            }
                            #[cfg(all(target_os = "linux", feature = "fuse"))]
                            "fuse" => {
                                let cfg = FuseConfig::from_table(sink_id, &spec.params)
                                    .map_err(|e| e.to_string())?;
                                let mnt = FuseSink::start(root, cfg, root_cancel.child())
                                    .await
                                    .map_err(|e| e.to_string())?;
                                info!(
                                    sink = %sink_id,
                                    mount_point = %mnt.mount_point().display(),
                                    "FUSE3 sink mounted"
                                );
                                sinks.fuse.push(mnt);
                            }
                            other => {
                                let _ = root;
                                return Err(format!(
                                    "sink '{sink_id}' uses sink kind '{other}' which is not enabled on this target"
                                ));
                            }
                        }
                    }

                    if sinks.total_count() == 0 {
                        return Err("no sinks configured to run".to_string());
                    }
                    Ok(())
                }
                .await;

                if let Err(err) = start_res {
                    if sinks.total_count() > 0 {
                        info!("Startup failed after starting earlier sinks; draining active sinks...");
                        sinks.shutdown(&root_cancel).await;
                    }
                    return Err(err);
                }

                info!("AnyMount running; press Ctrl+C to drain and stop...");
                tokio::select! {
                    reason = wait_shutdown_signal() => {
                        info!(reason, "Shutdown signal received; draining active sinks...");
                    }
                    () = sinks.wait_external_unmount() => {
                        info!("All mounted volumes unmounted externally; exiting cleanly...");
                    }
                }
                sinks.shutdown(&root_cancel).await;
                Ok(())
            }
        }
    }
}
