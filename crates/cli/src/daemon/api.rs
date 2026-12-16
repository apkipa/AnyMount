use std::collections::BTreeMap;

use anymount_core::{CaseSemantics, Mutability};
use anymount_graph::{
    ArchiveFormatInfo, ExplainReport, NodeDescriptor, NodeMetric, SinkDescriptor, WasmPluginInfo,
    fmt_exec_model,
};
use serde::{Deserialize, Serialize};

use crate::daemon::log_bus::LogEntry;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub version: String,
    pub platform: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub addr: String,
    pub home_dir: String,
    pub home_mode: String,
    pub webui_enabled: bool,
    pub graph_count: usize,
    pub active_sink_count: usize,
    pub features: Vec<String>,
    pub node_kinds: Vec<String>,
    pub sink_kinds: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaResponse {
    pub version: u32,
    pub platform: String,
    pub features: Vec<String>,
    pub archive_formats: Vec<ArchiveFormatInfo>,
    #[serde(default)]
    pub wasm_plugins: Vec<WasmPluginInfo>,
    pub nodes: Vec<NodeDescriptor>,
    pub sinks: Vec<SinkDescriptor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptPresetDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub suffixes: Vec<String>,
    pub magics: Vec<String>,
    pub origin: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptsResponseDto {
    pub scripts_dir: String,
    pub api_reference: String,
    pub presets: Vec<ScriptPresetDto>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaveScriptRequest {
    #[cfg_attr(not(feature = "script"), allow(dead_code))]
    pub source: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct NodePosDto {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawNodeDto {
    pub kind: String,
    #[serde(default)]
    pub params: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawSinkDto {
    pub kind: String,
    pub root: String,
    #[serde(default)]
    pub params: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubgraphParamDto {
    pub target: String,
    #[serde(default)]
    pub default: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubgraphDefDto {
    #[serde(default)]
    pub inputs: Vec<String>,
    pub output: String,
    #[serde(default)]
    pub params: BTreeMap<String, SubgraphParamDto>,
    #[serde(default)]
    pub nodes: BTreeMap<String, RawNodeDto>,
    #[serde(default)]
    pub ui: BTreeMap<String, NodePosDto>,
}

/// Raw, unexpanded graph document (preserves `${env:VAR}` placeholders verbatim for visual editing).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphDocDto {
    pub version: u32,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub subgraphs: BTreeMap<String, SubgraphDefDto>,
    #[serde(default)]
    pub nodes: BTreeMap<String, RawNodeDto>,
    #[serde(default)]
    pub sinks: BTreeMap<String, RawSinkDto>,
    #[serde(default)]
    pub ui: BTreeMap<String, NodePosDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeExplainDto {
    pub id: String,
    pub kind: String,
    pub mutability: String,
    pub case_semantics: String,
    pub inputs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SinkExplainDto {
    pub id: String,
    pub kind: String,
    pub root: String,
    pub exec_model: String,
    pub mutability: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainDto {
    pub nodes: Vec<NodeExplainDto>,
    pub sinks: Vec<SinkExplainDto>,
}

impl ExplainDto {
    pub fn from_report(report: &ExplainReport) -> Self {
        Self {
            nodes: report
                .nodes
                .iter()
                .map(|n| NodeExplainDto {
                    id: n.id.clone(),
                    kind: n.kind.clone(),
                    mutability: fmt_mutability(n.capabilities.mutability).to_string(),
                    case_semantics: fmt_case(n.capabilities.case_semantics),
                    inputs: n.inputs.clone(),
                })
                .collect(),
            sinks: report
                .sinks
                .iter()
                .map(|s| SinkExplainDto {
                    id: s.id.clone(),
                    kind: s.kind.clone(),
                    root: s.root.clone(),
                    exec_model: fmt_exec_model(s.exec_model).to_string(),
                    mutability: fmt_mutability(s.capabilities.mutability).to_string(),
                })
                .collect(),
        }
    }
}

pub(crate) fn fmt_mutability(m: Mutability) -> &'static str {
    match m {
        Mutability::ReadOnly => "ReadOnly",
        Mutability::Partial => "Partial",
        Mutability::Writable => "ReadWrite",
    }
}

pub(crate) fn fmt_case(c: CaseSemantics) -> String {
    format!("{c:?}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SinkRuntimeDto {
    pub id: String,
    pub kind: String,
    pub root: String,
    pub status: String, // "running" | "stopped" | "unmounted" | "failed"
    pub endpoint: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub metrics: Vec<NodeMetric>,
}

/// Summary of one VFS `Node` inside a `Graph` (used by Commander's VFS picker, Canvas, and CLI).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphNodeSummaryDto {
    pub id: String,
    pub kind: String,
    pub inputs: Vec<String>,
    pub is_terminal: bool,
    pub exclusive_owner: Option<String>,
    pub writable: bool,
    #[serde(default)]
    pub mutability: String,
    #[serde(default)]
    pub case_semantics: String,
    #[serde(default)]
    pub metrics: Vec<NodeMetric>,
}

/// Lightweight live metrics snapshot returned by `GET /api/v1/graphs/{name}/stats`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphStatsDto {
    pub name: String,
    pub status: String,
    pub nodes: Vec<GraphNodeSummaryDto>,
    pub sinks: Vec<SinkRuntimeDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphSummaryDto {
    pub name: String,
    pub in_home: bool,
    pub source_path: Option<String>,
    pub autostart: bool,
    pub status: String, // "running" | "partial" | "stopped" | "failed"
    pub error: Option<String>,
    pub node_count: usize,
    pub nodes: Vec<GraphNodeSummaryDto>,
    pub sinks: Vec<SinkRuntimeDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphDetailDto {
    pub summary: GraphSummaryDto,
    pub toml: String,
    pub doc: Option<GraphDocDto>,
    pub exclusive_nodes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidateRequest {
    pub toml: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidateResponse {
    pub ok: bool,
    pub autostart: bool,
    pub doc: Option<GraphDocDto>,
    pub exclusive_nodes: BTreeMap<String, String>,
    pub error: Option<String>,
    pub error_node: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderTomlRequest {
    pub doc: GraphDocDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderTomlResponse {
    pub toml: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveGraphRequest {
    #[serde(default)]
    pub toml: Option<String>,
    #[serde(default)]
    pub doc: Option<GraphDocDto>,
    #[serde(default)]
    pub start: bool,
    #[serde(default)]
    pub reload: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveLayoutRequest {
    #[serde(default)]
    pub subgraph: Option<String>,
    pub positions: BTreeMap<String, NodePosDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunGraphRequest {
    pub name: String,
    pub toml: String,
    pub source_path: Option<String>,
    #[serde(default)]
    pub save: bool,
    #[serde(default)]
    pub replace: bool,
    #[serde(default)]
    pub sinks: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StartGraphRequest {
    #[serde(default)]
    pub sinks: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StopGraphRequest {
    pub sink: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReloadGraphRequest {
    pub toml: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LsEntryDto {
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified_ms: Option<i64>,
    pub readonly: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LsResponseDto {
    pub graph: String,
    pub node: String,
    pub path: String,
    pub writable: bool,
    pub exclusive_owner: Option<String>,
    pub entries: Vec<LsEntryDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VfsMkdirRequest {
    pub node: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VfsRenameRequest {
    pub node: String,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VfsDeleteRequest {
    pub node: String,
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VfsCopyRequest {
    pub src_graph: String,
    pub src_node: String,
    pub src_paths: Vec<String>,
    pub dst_graph: String,
    pub dst_node: String,
    pub dst_dir: String,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VfsCopyResponse {
    pub files_copied: usize,
    pub dirs_created: usize,
    pub bytes_copied: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogsResponseDto {
    pub entries: Vec<LogEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorDto {
    pub error: String,
}
