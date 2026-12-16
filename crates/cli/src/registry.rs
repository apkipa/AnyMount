#[cfg(feature = "daemon")]
use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use std::future::Future;
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use std::pin::Pin;
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use anymount_core::CancelToken;
use anymount_graph::GraphRegistry;
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use anymount_graph::{LogicalGraph, StatefulRegistry};
#[cfg(all(windows, feature = "dokany"))]
use anymount_sink_dokany::{DokanyConfig, DokanySink, RunningDokany};
#[cfg(all(target_os = "linux", feature = "fuse"))]
use anymount_sink_fuse::{FuseConfig, FuseSink, RunningFuse};
#[cfg(feature = "webdav")]
use anymount_sink_webdav::{RunningWebDav, WebDavConfig, WebDavSink};
#[cfg(all(target_os = "linux", feature = "fuse"))]
use tracing::error;
#[cfg(any(
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
use tracing::info;

use std::path::Path;
#[cfg(feature = "script")]
use std::sync::Arc;
#[cfg(any(feature = "script", feature = "wasm", feature = "wasm-wasmi"))]
use tracing::warn;

#[cfg(feature = "script")]
pub type LoadedScriptPresets = Arc<anymount_op_script::ScriptPresetRegistry>;

#[cfg(test)]
pub fn default_registry() -> GraphRegistry {
    build_registry(None).0
}

pub fn registry_for_home(home: &crate::home::HomeDir) -> GraphRegistry {
    build_registry(Some(&home.root)).0
}

#[cfg(feature = "script")]
pub fn build_registry(home_dir: Option<&Path>) -> (GraphRegistry, LoadedScriptPresets) {
    let presets = match home_dir {
        Some(root) => {
            let scripts_dir = root.join("scripts");
            let (reg, errs) =
                anymount_op_script::ScriptPresetRegistry::load_with_user_dir(&scripts_dir);
            for err in errs {
                warn!(error = %err, "Skipping invalid user script preset");
            }
            reg.into_arc()
        }
        None => anymount_op_script::ScriptPresetRegistry::builtin().into_arc(),
    };
    let reg = build_registry_inner(home_dir, &presets);
    (reg, presets)
}

#[cfg(not(feature = "script"))]
pub fn build_registry(home_dir: Option<&Path>) -> (GraphRegistry, ()) {
    (build_registry_inner(home_dir), ())
}

fn build_registry_inner(
    home_dir: Option<&Path>,
    #[cfg(feature = "script")] presets: &LoadedScriptPresets,
) -> GraphRegistry {
    #[cfg(not(any(
        feature = "zip",
        feature = "sevenz",
        feature = "rar",
        feature = "script",
        feature = "unity",
        feature = "wasm",
        feature = "wasm-wasmi"
    )))]
    let _ = home_dir;
    let mut reg = GraphRegistry::new();
    anymount_source_memfs::register(&mut reg);
    anymount_source_local::register(&mut reg);
    anymount_ops::register(&mut reg);
    #[cfg(feature = "cache")]
    anymount_op_cache::register(&mut reg);
    #[cfg(any(
        feature = "zip",
        feature = "sevenz",
        feature = "rar",
        feature = "script",
        feature = "unity"
    ))]
    {
        let mut archives = anymount_archive::ArchiveRegistry::new();
        #[cfg(feature = "zip")]
        anymount_op_zip::register_format(&mut archives);
        #[cfg(feature = "sevenz")]
        anymount_op_7z::register_format(&mut archives);
        #[cfg(feature = "rar")]
        anymount_op_rar::register_format(&mut archives);
        #[cfg(feature = "script")]
        presets.register_archive_formats(&mut archives);
        #[cfg(feature = "unity")]
        anymount_op_unity::register_formats(&mut archives);
        anymount_archive::register_with_home(&mut reg, archives, home_dir.map(Path::to_path_buf));
    }
    #[cfg(feature = "script")]
    anymount_op_script::register_with_presets(&mut reg, Arc::clone(presets));
    #[cfg(any(feature = "wasm", feature = "wasm-wasmi"))]
    {
        let mut plugin_dirs = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
        {
            plugin_dirs.push(exe_dir.join("plugins"));
        }
        if let Some(root) = home_dir {
            plugin_dirs.push(root.join("plugins"));
        }
        let dir_refs: Vec<&Path> = plugin_dirs.iter().map(std::path::PathBuf::as_path).collect();
        let (preg, errs) = anymount_op_wasm::WasmPluginRegistry::load_from_dirs(dir_refs);
        for err in errs {
            warn!(error = %err, "Skipping invalid external WASM plugin");
        }
        anymount_op_wasm::register_with_plugins_and_home(
            &mut reg,
            preg.into_arc(),
            home_dir.map(Path::to_path_buf),
        );
    }
    #[cfg(feature = "webdav")]
    anymount_sink_webdav::register(&mut reg);
    #[cfg(feature = "dokany")]
    anymount_sink_dokany::register(&mut reg);
    #[cfg(feature = "fuse")]
    anymount_sink_fuse::register(&mut reg);
    reg
}

#[allow(clippy::vec_init_then_push, unused_mut)]
pub fn compiled_features() -> Vec<&'static str> {
    let mut list = Vec::new();
    #[cfg(feature = "daemon")]
    list.push("daemon");
    #[cfg(feature = "webui")]
    list.push("webui");
    #[cfg(feature = "webdav")]
    list.push("webdav");
    #[cfg(feature = "dokany")]
    list.push("dokany");
    #[cfg(feature = "fuse")]
    list.push("fuse");
    #[cfg(feature = "zip")]
    list.push("zip");
    #[cfg(feature = "sevenz")]
    list.push("sevenz");
    #[cfg(feature = "rar")]
    list.push("rar");
    #[cfg(feature = "cache")]
    list.push("cache");
    #[cfg(feature = "script")]
    list.push("script");
    #[cfg(feature = "unity")]
    list.push("unity");
    #[cfg(any(feature = "wasm", feature = "wasm-wasmi"))]
    {
        list.push("wasm");
        if anymount_op_wasm::ACTIVE_WASM_BACKEND == "wasmtime" {
            list.push("wasm-wasmtime");
        } else {
            list.push("wasm-wasmi");
        }
    }
    #[cfg(feature = "mimalloc")]
    list.push("mimalloc");
    list
}

/// A live running sink instance (Dokany drive, FUSE3 mount, or WebDAV HTTP server).
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
pub enum RunningSink {
    #[cfg(feature = "webdav")]
    WebDav(RunningWebDav),
    #[cfg(all(windows, feature = "dokany"))]
    Dokany(RunningDokany),
    #[cfg(all(target_os = "linux", feature = "fuse"))]
    Fuse(RunningFuse),
}

#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
impl std::fmt::Debug for RunningSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningSink")
            .field("endpoint", &self.endpoint())
            .finish()
    }
}

#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
impl RunningSink {
    pub fn endpoint(&self) -> String {
        match *self {
            #[cfg(feature = "webdav")]
            Self::WebDav(ref srv) => format!("http://{}", srv.local_addr()),
            #[cfg(all(windows, feature = "dokany"))]
            Self::Dokany(ref drv) => drv.mount_point().to_string(),
            #[cfg(all(target_os = "linux", feature = "fuse"))]
            Self::Fuse(ref mnt) => mnt.mount_point().display().to_string(),
        }
    }

    #[cfg(any(
        feature = "webdav",
        all(windows, feature = "dokany"),
        all(target_os = "linux", feature = "fuse")
    ))]
    pub fn is_persistent_network(&self) -> bool {
        match *self {
            #[cfg(feature = "webdav")]
            Self::WebDav(_) => true,
            #[cfg(all(windows, feature = "dokany"))]
            Self::Dokany(_) => false,
            #[cfg(all(target_os = "linux", feature = "fuse"))]
            Self::Fuse(_) => false,
        }
    }

    /// Returns a future resolving when an OS mount (Dokany/FUSE3) is unmounted externally.
    pub fn external_close_fut(&self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        match *self {
            #[cfg(feature = "webdav")]
            Self::WebDav(_) => None,
            #[cfg(all(windows, feature = "dokany"))]
            Self::Dokany(ref drv) => Some(Box::pin(drv.closed())),
            #[cfg(all(target_os = "linux", feature = "fuse"))]
            Self::Fuse(ref mnt) => Some(Box::pin(mnt.closed())),
        }
    }

    /// Snapshots live runtime metrics for this mounted sink.
    #[cfg(feature = "daemon")]
    pub fn metrics(&self) -> Vec<anymount_graph::NodeMetric> {
        use anymount_graph::NodeMetric;
        match *self {
            #[cfg(feature = "webdav")]
            Self::WebDav(ref srv) => {
                let s = srv.stats();
                vec![
                    NodeMetric::count("requests", "Requests", s.requests),
                    NodeMetric::count("errors", "Errors", s.errors),
                    NodeMetric::count("active_requests", "In flight", s.active_requests as u64),
                    NodeMetric::bool("read_only", "Read-only", s.readonly),
                ]
            }
            #[cfg(all(windows, feature = "dokany"))]
            Self::Dokany(ref drv) => {
                let mut out = vec![
                    NodeMetric::bool("read_only", "Read-only", drv.is_read_only()),
                    NodeMetric::bool("case_sensitive", "Case-sensitive", drv.is_case_sensitive()),
                    NodeMetric::text("volume_label", "Volume label", drv.volume_label()),
                ];
                let reclaimed = drv.reclaimed_handle_count();
                if reclaimed > 0 {
                    out.push(NodeMetric::count(
                        "reclaimed_handles",
                        "Reclaimed handles",
                        reclaimed as u64,
                    ));
                }
                out
            }
            #[cfg(all(target_os = "linux", feature = "fuse"))]
            Self::Fuse(ref mnt) => vec![NodeMetric::bool("read_only", "Read-only", mnt.is_read_only())],
            #[allow(unreachable_patterns)]
            _ => Vec::new(),
        }
    }

    pub async fn shutdown(self) {
        match self {
            #[cfg(feature = "webdav")]
            Self::WebDav(srv) => srv.shutdown().await,
            #[cfg(all(windows, feature = "dokany"))]
            Self::Dokany(mut drv) => {
                let _ = tokio::task::spawn_blocking(move || {
                    drv.unmount();
                })
                .await;
            }
            #[cfg(all(target_os = "linux", feature = "fuse"))]
            Self::Fuse(mnt) => {
                if let Err(e) = mnt.unmount().await {
                    error!(error = %e, "FUSE3 unmount reported an error");
                }
            }
        }
    }
}

/// Started sink along with its metadata and live handle.
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
pub struct StartedSink {
    #[cfg_attr(not(feature = "daemon"), allow(dead_code))]
    pub kind: String,
    #[cfg_attr(not(feature = "daemon"), allow(dead_code))]
    pub root_id: String,
    #[cfg_attr(not(feature = "daemon"), allow(dead_code))]
    pub endpoint: String,
    pub running: RunningSink,
}

#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
impl std::fmt::Debug for StartedSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartedSink")
            .field("kind", &self.kind)
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
#[allow(unreachable_code)]
pub async fn start_sink(
    graph: &LogicalGraph,
    sink_id: &str,
    factories: &GraphRegistry,
    registry: &StatefulRegistry,
    cancel: CancelToken,
    instance_id: &str,
) -> Result<StartedSink, String> {
    let (spec, root) = graph
        .compile_sink(sink_id, factories, registry)
        .map_err(|e| e.to_string())?;
    let root_id = spec.root.clone();
    let kind = spec.kind.clone();

    let running: RunningSink = match spec.kind.as_str() {
        #[cfg(feature = "webdav")]
        "webdav" => {
            let cfg = WebDavConfig::from_table(sink_id, &spec.params)
                .map_err(|e| e.to_string())?
                .with_instance_id(instance_id.to_string());
            let srv = WebDavSink::start(root, cfg, cancel)
                .await
                .map_err(|e| e.to_string())?;
            info!(
                sink = %sink_id,
                addr = %srv.local_addr(),
                "WebDAV sink started"
            );
            RunningSink::WebDav(srv)
        }
        #[cfg(all(windows, feature = "dokany"))]
        "dokany" => {
            let _ = instance_id;
            let cfg = DokanyConfig::from_table(sink_id, &spec.params).map_err(|e| e.to_string())?;
            let drv = tokio::task::spawn_blocking(move || DokanySink::start(root, cfg, cancel))
                .await
                .map_err(|e| format!("Dokany mount task failed: {e}"))?
                .map_err(|e| e.to_string())?;
            info!(
                sink = %sink_id,
                mount_point = %drv.mount_point(),
                "Dokany sink mounted"
            );
            RunningSink::Dokany(drv)
        }
        #[cfg(all(target_os = "linux", feature = "fuse"))]
        "fuse" => {
            let _ = instance_id;
            let cfg = FuseConfig::from_table(sink_id, &spec.params).map_err(|e| e.to_string())?;
            let mnt = FuseSink::start(root, cfg, cancel)
                .await
                .map_err(|e| e.to_string())?;
            info!(
                sink = %sink_id,
                mount_point = %mnt.mount_point().display(),
                "FUSE3 sink mounted"
            );
            RunningSink::Fuse(mnt)
        }
        other => {
            let _ = (root, cancel, instance_id);
            return Err(format!(
                "sink '{sink_id}' uses sink kind '{other}' which is not enabled on this target"
            ));
        }
    };

    let endpoint = running.endpoint();
    Ok(StartedSink {
        kind,
        root_id,
        endpoint,
        running,
    })
}

/// Deterministic canonical fingerprint of `sink_id` and its entire transitive upstream node
/// subgraph (including referenced script preset source hashes). Used by hot-reload to keep
/// unchanged sinks live with zero downtime.
#[cfg(feature = "daemon")]
pub fn sink_subgraph_fingerprint(
    graph: &LogicalGraph,
    sink_id: &str,
    home_dir: Option<&Path>,
    #[cfg(feature = "script")] presets: &LoadedScriptPresets,
) -> Option<String> {
    #[cfg(not(any(
        feature = "zip",
        feature = "sevenz",
        feature = "rar",
        feature = "script",
        feature = "unity",
        feature = "wasm",
        feature = "wasm-wasmi"
    )))]
    let _ = home_dir;
    let sink = graph.config().sinks.get(sink_id)?;
    let mut visited = BTreeSet::new();
    let mut stack = vec![sink.root.clone()];
    while let Some(id) = stack.pop() {
        if !visited.insert(id.clone()) {
            continue;
        }
        if let Some(w) = graph.wiring().get(&id) {
            for inp in &w.inputs {
                stack.push(inp.clone());
            }
        }
    }

    let mut canonical = String::new();
    canonical.push_str("sink:");
    canonical.push_str(sink_id);
    canonical.push('|');
    canonical.push_str(&sink.kind);
    canonical.push('|');
    canonical.push_str(&sink.root);
    canonical.push('|');
    canonical.push_str(&toml_table_canonical(&sink.params));

    for node_id in visited {
        if let Some(node) = graph.expanded_nodes().get(&node_id) {
            canonical.push_str("\nnode:");
            canonical.push_str(&node_id);
            canonical.push('|');
            canonical.push_str(&node.kind);
            canonical.push('|');
            canonical.push_str(&toml_table_canonical(&node.params));
            #[cfg(feature = "script")]
            {
                use std::fmt::Write as _;
                if node.kind == "unpack_script"
                    && let Some(pid) = node.params.get("preset").and_then(|v| v.as_str())
                    && let Some(pr) = presets.get(pid)
                {
                    let _ = write!(&mut canonical, "|preset_hash={:016x}", pr.script_hash);
                } else if node.kind == "unpack" {
                    let hash_fmt_list = |out: &mut String, fmts: &[anymount_graph::toml::Value]| {
                        for f in fmts {
                            if let Some(fid) = f.as_str()
                                && let Some(pr) = presets.get(fid)
                            {
                                let _ = write!(out, "|fmt_hash:{fid}={:016x}", pr.script_hash);
                            }
                        }
                    };
                    if let Some(fmts) = node.params.get("formats").and_then(|v| v.as_array()) {
                        hash_fmt_list(&mut canonical, fmts);
                    }
                    if let Some(rules) = node.params.get("rules").and_then(|v| v.as_array()) {
                        for rule in rules {
                            if let Some(fmts) = rule.get("formats").and_then(|v| v.as_array()) {
                                hash_fmt_list(&mut canonical, fmts);
                            }
                        }
                    }
                }
            }
            #[cfg(any(
                feature = "zip",
                feature = "sevenz",
                feature = "rar",
                feature = "script",
                feature = "unity"
            ))]
            if node.kind == "unpack" {
                use std::fmt::Write as _;
                let hash_pw_file = |out: &mut String, raw: &str| {
                    let resolved = anymount_archive::resolve_password_file_path(raw.trim(), home_dir);
                    if let Ok((_, hash)) = anymount_archive::load_password_file(&resolved) {
                        let _ = write!(out, "|pw_file_hash={hash:016x}");
                    }
                };
                if let Some(pf) = node.params.get("password_file").and_then(|v| v.as_str())
                    && !pf.trim().is_empty()
                {
                    hash_pw_file(&mut canonical, pf);
                }
                if let Some(rules) = node.params.get("rules").and_then(|v| v.as_array()) {
                    for rule in rules {
                        if let Some(pf) = rule.get("password_file").and_then(|v| v.as_str())
                            && !pf.trim().is_empty()
                        {
                            hash_pw_file(&mut canonical, pf);
                        }
                    }
                }
            }
            #[cfg(any(feature = "wasm", feature = "wasm-wasmi"))]
            if node.kind == "wasm" {
                use std::fmt::Write as _;
                let hash_key_file = |out: &mut String, raw: &str| {
                    let resolved = anymount_op_wasm::resolve_home_relative_path(raw.trim(), home_dir);
                    if let Ok((_, hash)) = anymount_op_wasm::load_key_file(&resolved) {
                        let _ = write!(out, "|key_file_hash={hash:016x}");
                    }
                };
                let hash_plugin_file = |out: &mut String, raw: &str| {
                    let resolved = anymount_op_wasm::resolve_home_relative_path(raw.trim(), home_dir);
                    if std::fs::metadata(&resolved)
                        .is_ok_and(|m| m.is_file() && m.len() <= 32 * 1024 * 1024)
                        && let Ok(bytes) = std::fs::read(&resolved)
                    {
                        let h = anymount_core::NodeKey::ROOT_SEED
                            .derive_bytes(&bytes)
                            .as_u64();
                        let _ = write!(out, "|plugin_file_hash={h:016x}");
                    }
                };
                let hash_user_plugin_id = |out: &mut String, pid: &str| {
                    if let Ok(valid_id) = anymount_op_wasm::validate_plugin_id(pid) {
                        let mut candidates = Vec::new();
                        if let Some(root) = home_dir {
                            candidates.push(root.join("plugins").join(format!("{valid_id}.wasm")));
                        }
                        if let Ok(exe) = std::env::current_exe()
                            && let Some(exe_dir) = exe.parent()
                        {
                            candidates.push(exe_dir.join("plugins").join(format!("{valid_id}.wasm")));
                        }
                        for candidate in candidates {
                            if std::fs::metadata(&candidate)
                                .is_ok_and(|m| m.is_file() && m.len() <= 32 * 1024 * 1024)
                                && let Ok(bytes) = std::fs::read(&candidate)
                            {
                                let h = anymount_core::NodeKey::ROOT_SEED
                                    .derive_bytes(&bytes)
                                    .as_u64();
                                let _ = write!(out, "|plugin_id_hash:{valid_id}={h:016x}");
                                break;
                            }
                        }
                    }
                };
                if let Some(pid) = node.params.get("plugin").and_then(|v| v.as_str())
                    && !pid.trim().is_empty()
                {
                    hash_user_plugin_id(&mut canonical, pid);
                }
                if let Some(kf) = node.params.get("key_file").and_then(|v| v.as_str())
                    && !kf.trim().is_empty()
                {
                    hash_key_file(&mut canonical, kf);
                }
                if let Some(pf) = node.params.get("plugin_file").and_then(|v| v.as_str())
                    && !pf.trim().is_empty()
                {
                    hash_plugin_file(&mut canonical, pf);
                }
                if let Some(rules) = node.params.get("rules").and_then(|v| v.as_array()) {
                    for rule in rules {
                        if let Some(pid) = rule.get("plugin").and_then(|v| v.as_str())
                            && !pid.trim().is_empty()
                        {
                            hash_user_plugin_id(&mut canonical, pid);
                        }
                        if let Some(kf) = rule.get("key_file").and_then(|v| v.as_str())
                            && !kf.trim().is_empty()
                        {
                            hash_key_file(&mut canonical, kf);
                        }
                        if let Some(pf) = rule.get("plugin_file").and_then(|v| v.as_str())
                            && !pf.trim().is_empty()
                        {
                            hash_plugin_file(&mut canonical, pf);
                        }
                    }
                }
            }
        }
    }
    Some(canonical)
}

#[cfg(feature = "daemon")]
fn toml_table_canonical(table: &anymount_graph::toml::Table) -> String {
    let sorted: BTreeMap<&str, &anymount_graph::toml::Value> =
        table.iter().map(|(k, v)| (k.as_str(), v)).collect();
    format!("{sorted:?}")
}

/// Waits for OS termination signals (Windows Ctrl+C/Break/Close/Logoff/Shutdown,
/// Unix SIGINT/SIGTERM). When `ignore_sighup` is true on Unix (detached daemon),
/// SIGHUP is explicitly caught and ignored so closing the parent terminal never kills the daemon.
#[cfg(any(
    feature = "daemon",
    feature = "webdav",
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
pub async fn wait_shutdown_signal(ignore_sighup: bool) -> &'static str {
    #[cfg(windows)]
    {
        let _ = ignore_sighup;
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
        macro_rules! impl_win_sig {
            ($($ty:ty),+ $(,)?) => {
                $(impl FutureRecv for $ty {
                    async fn recv_once(&mut self) { let _ = self.recv().await; }
                })+
            };
        }
        impl_win_sig!(
            windows::CtrlC,
            windows::CtrlBreak,
            windows::CtrlClose,
            windows::CtrlLogoff,
            windows::CtrlShutdown,
        );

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

        if ignore_sighup && let Ok(mut hup) = signal(SignalKind::hangup()) {
            tokio::spawn(async move {
                while hup.recv().await.is_some() {}
            });
        }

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
        let _ = ignore_sighup;
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl+C"
    }
}
