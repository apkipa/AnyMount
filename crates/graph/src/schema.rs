//! Self-describing node/sink parameter schemas and generic per-node runtime metrics.

use std::fmt;

use anymount_core::SinkExecModel;
use serde::{Deserialize, Serialize};

/// Category of a VFS graph node in [`NodeDescriptor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeCategory {
    Source,
    Operator,
}

impl NodeCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Operator => "operator",
        }
    }
}

/// Upstream wiring / port topology accepted by a node or sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortModel {
    /// Leaf source with no upstream node inputs.
    None,
    /// Single upstream input (`input = "<node_id>"`).
    Single,
    /// Layered stack (`layers = ["<node_id>", ...]`, optional exclusive `upper = "<node_id>"`).
    Overlay,
    /// Virtual mount table (`mounts = { "/sub" = "<node_id>", ... }`).
    Combine,
    /// Mount sink root (`root = "<node_id>"`).
    Sink,
}

impl PortModel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Single => "single",
            Self::Overlay => "overlay",
            Self::Combine => "combine",
            Self::Sink => "sink",
        }
    }

    /// Human-readable TOML wiring syntax hint.
    pub fn wiring_syntax(self) -> &'static str {
        match self {
            Self::None => "(leaf source; no upstream inputs)",
            Self::Single => "input = \"<node_id>\"",
            Self::Overlay => "layers = [\"<node_id>\", ...], upper = \"<node_id>\" (optional, exclusive)",
            Self::Combine => "mounts = { \"/prefix\" = \"<node_id>\", ... }",
            Self::Sink => "root = \"<node_id>\"",
        }
    }
}

/// Semantic value type of a node/sink TOML parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamKind {
    String,
    ByteSize,
    Duration,
    Integer,
    Boolean,
    Enum,
    StringList,
    Code,
}

impl ParamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::ByteSize => "byte_size",
            Self::Duration => "duration",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Enum => "enum",
            Self::StringList => "string_list",
            Self::Code => "code",
        }
    }
}

/// Default TOML value of a parameter, serialized natively as a JSON/TOML scalar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParamDefault {
    Bool(bool),
    Int(i64),
    String(String),
}

impl fmt::Display for ParamDefault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int(n) => write!(f, "{n}"),
            Self::String(s) => write!(f, "\"{s}\""),
        }
    }
}

/// One selectable choice for an `Enum` (or suggested `StringList`) parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamOption {
    pub value: String,
    pub label: String,
}

impl ParamOption {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn default_true() -> bool {
    true
}

/// Metadata describing one TOML parameter of a node or sink kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamDescriptor {
    pub key: String,
    pub label: String,
    pub kind: ParamKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub advanced: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<ParamDefault>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ParamOption>,
}

impl ParamDescriptor {
    pub fn new(key: impl Into<String>, label: impl Into<String>, kind: ParamKind) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind,
            required: false,
            advanced: false,
            secret: false,
            default: None,
            placeholder: None,
            description: None,
            options: Vec::new(),
        }
    }

    pub fn string(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(key, label, ParamKind::String)
    }

    pub fn byte_size(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(key, label, ParamKind::ByteSize)
    }

    pub fn duration(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(key, label, ParamKind::Duration)
    }

    pub fn integer(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(key, label, ParamKind::Integer)
    }

    pub fn boolean(key: impl Into<String>, label: impl Into<String>, default: bool) -> Self {
        Self::new(key, label, ParamKind::Boolean).default_bool(default)
    }

    pub fn string_list(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(key, label, ParamKind::StringList)
    }

    pub fn code(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(key, label, ParamKind::Code)
    }

    pub fn enum_param(
        key: impl Into<String>,
        label: impl Into<String>,
        default: impl Into<String>,
        options: Vec<ParamOption>,
    ) -> Self {
        Self::new(key, label, ParamKind::Enum)
            .default_str(default)
            .options(options)
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    pub fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }

    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    pub fn default_bool(mut self, value: bool) -> Self {
        self.default = Some(ParamDefault::Bool(value));
        self
    }

    pub fn default_int(mut self, value: i64) -> Self {
        self.default = Some(ParamDefault::Int(value));
        self
    }

    pub fn default_str(mut self, value: impl Into<String>) -> Self {
        self.default = Some(ParamDefault::String(value.into()));
        self
    }

    pub fn placeholder(mut self, value: impl Into<String>) -> Self {
        self.placeholder = Some(value.into());
        self
    }

    pub fn description(mut self, value: impl Into<String>) -> Self {
        self.description = Some(value.into());
        self
    }

    pub fn options(mut self, options: Vec<ParamOption>) -> Self {
        self.options = options;
        self
    }
}

/// Self-description of one registered VFS node (`source` or `operator`) kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDescriptor {
    pub kind: String,
    pub label: String,
    pub category: NodeCategory,
    pub port_model: PortModel,
    pub description: String,
    #[serde(default)]
    pub params: Vec<ParamDescriptor>,
}

impl NodeDescriptor {
    pub fn new(
        kind: impl Into<String>,
        label: impl Into<String>,
        category: NodeCategory,
        port_model: PortModel,
        description: impl Into<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            label: label.into(),
            category,
            port_model,
            description: description.into(),
            params: Vec::new(),
        }
    }

    pub fn fallback(kind: &str) -> Self {
        Self::new(
            kind,
            kind,
            NodeCategory::Operator,
            PortModel::Single,
            "Custom registered VFS node.",
        )
    }

    pub fn params(mut self, params: Vec<ParamDescriptor>) -> Self {
        self.params = params;
        self
    }
}

/// Self-description of one registered mount Sink kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SinkDescriptor {
    pub kind: String,
    pub label: String,
    pub exec_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_only: Option<String>,
    pub description: String,
    #[serde(default)]
    pub params: Vec<ParamDescriptor>,
}

impl SinkDescriptor {
    pub fn new(
        kind: impl Into<String>,
        label: impl Into<String>,
        exec_model: SinkExecModel,
        description: impl Into<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            label: label.into(),
            exec_model: fmt_exec_model(exec_model).to_string(),
            platform_only: None,
            description: description.into(),
            params: Vec::new(),
        }
    }

    pub fn fallback(kind: &str, exec_model: SinkExecModel) -> Self {
        Self::new(kind, kind, exec_model, "Custom registered mount sink.")
    }

    pub fn platform_only(mut self, platform: impl Into<String>) -> Self {
        self.platform_only = Some(platform.into());
        self
    }

    pub fn params(mut self, params: Vec<ParamDescriptor>) -> Self {
        self.params = params;
        self
    }
}

pub fn fmt_exec_model(model: SinkExecModel) -> &'static str {
    match model {
        SinkExecModel::SyncThreadPool => "SyncThreadPool",
        SinkExecModel::AsyncEventLoop => "AsyncEventLoop",
    }
}

/// Metadata for one archive format registered under the `"unpack"` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveFormatInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub default_suffixes: Vec<String>,
    #[serde(default = "default_true")]
    pub default_enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ParamDescriptor>,
}

/// Metadata for one discovered external WASM plugin exposed by the `"wasm"` node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WasmPluginInfo {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_exts: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_ext: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ParamDescriptor>,
}

/// Complete schema snapshot of a [`crate::GraphRegistry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrySchema {
    pub nodes: Vec<NodeDescriptor>,
    pub sinks: Vec<SinkDescriptor>,
    pub archive_formats: Vec<ArchiveFormatInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wasm_plugins: Vec<WasmPluginInfo>,
}

// ---------------------------------------------------------------------------
// Generic per-node & per-sink runtime metrics
// ---------------------------------------------------------------------------

/// Display unit for a [`NodeMetric`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricUnit {
    Count,
    Bytes,
    Percent,
    Text,
    Bool,
}

/// Native scalar value of a [`NodeMetric`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MetricValue {
    Bool(bool),
    Int(u64),
    Float(f64),
    Text(String),
}

/// One structured runtime metric reported by a stateful node or running sink.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeMetric {
    pub key: String,
    pub label: String,
    pub unit: MetricUnit,
    pub value: MetricValue,
}

impl NodeMetric {
    pub fn count(key: impl Into<String>, label: impl Into<String>, value: u64) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            unit: MetricUnit::Count,
            value: MetricValue::Int(value),
        }
    }

    pub fn bytes(key: impl Into<String>, label: impl Into<String>, value: u64) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            unit: MetricUnit::Bytes,
            value: MetricValue::Int(value),
        }
    }

    pub fn percent(key: impl Into<String>, label: impl Into<String>, value: f64) -> Self {
        // Round to one decimal place for deterministic, clean display.
        let rounded = (value * 10.0).round() / 10.0;
        Self {
            key: key.into(),
            label: label.into(),
            unit: MetricUnit::Percent,
            value: MetricValue::Float(rounded),
        }
    }

    pub fn text(
        key: impl Into<String>,
        label: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            unit: MetricUnit::Text,
            value: MetricValue::Text(value.into()),
        }
    }

    pub fn bool(key: impl Into<String>, label: impl Into<String>, value: bool) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            unit: MetricUnit::Bool,
            value: MetricValue::Bool(value),
        }
    }

    /// Formats the metric value in a concise human-readable form.
    pub fn format_value(&self) -> String {
        match (&self.unit, &self.value) {
            (MetricUnit::Bytes, MetricValue::Int(b)) => format_bytes(*b),
            (MetricUnit::Percent, MetricValue::Float(p)) => format!("{p:.1}%"),
            (MetricUnit::Percent, MetricValue::Int(p)) => format!("{p}%"),
            (MetricUnit::Count, MetricValue::Int(n)) => n.to_string(),
            (MetricUnit::Bool, MetricValue::Bool(b)) => {
                if *b { "yes" } else { "no" }.to_string()
            }
            (_, MetricValue::Text(s)) => s.clone(),
            (_, MetricValue::Int(n)) => n.to_string(),
            (_, MetricValue::Float(f)) => format!("{f:.2}"),
            (_, MetricValue::Bool(b)) => b.to_string(),
        }
    }
}

/// Computes `hits / (hits + misses) * 100.0`, returning `None` when total is zero.
pub fn hit_rate_percent(hits: u64, misses: u64) -> Option<f64> {
    let total = hits.saturating_add(misses);
    if total == 0 {
        None
    } else {
        Some((hits as f64) * 100.0 / (total as f64))
    }
}

/// Formats a byte count using IEC binary units (`B`, `KiB`, `MiB`, `GiB`, `TiB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if val >= 100.0 || (val - val.round()).abs() < 0.05 {
        format!("{:.0} {}", val, UNITS[idx])
    } else {
        format!("{:.1} {}", val, UNITS[idx])
    }
}

/// Optional runtime telemetry trait implemented by shared node state hosted in
/// [`crate::StatefulRegistry`] (e.g. `MemFsState`, `BlockCachePool`, `MetaCacheState`,
/// `ArchivePool`, `OverlayState`).
pub trait NodeMetrics: Send + Sync {
    fn snapshot_metrics(&self) -> Vec<NodeMetric>;
}
