//! `anymount-graph` factory registration for the `"wasm"` virtual transcoding operator.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anymount_core::{PathMatcherSpec, PathRule, StringOrVec};
use anymount_graph::{
    GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeMetric, NodeMetrics, NodeWiring,
    ParamDescriptor, ParamOption, PortModel, hit_rate_percent, scope_tag_for,
};
use serde::Deserialize;

use crate::node::{
    OutputNaming, WasmNode, WasmNodeOptions, WasmPolicy, WasmPolicyPatch, WasmProbePool,
};
use crate::plugin::{WasmPluginRegistry, load_key_file, load_wasm_file, resolve_home_relative_path};
use crate::runtime::WasmModule;

impl NodeMetrics for WasmProbePool {
    fn snapshot_metrics(&self) -> Vec<NodeMetric> {
        let hits = self.probe_hits();
        let misses = self.probe_misses();
        let mut out = vec![
            NodeMetric::count("probe_entries", "Probed files", self.entry_count()),
            NodeMetric::count("probe_hits", "Probe hits", hits),
            NodeMetric::count("probe_misses", "Probe misses", misses),
            NodeMetric::count("read_calls", "Transcode reads", self.read_calls()),
        ];
        if let Some(rate) = hit_rate_percent(hits, misses) {
            out.push(NodeMetric::percent("probe_hit_rate", "Probe hit rate", rate));
        }
        out
    }
}

fn default_true() -> bool {
    true
}

fn toml_value_to_param_string(v: &anymount_graph::toml::Value) -> String {
    match v {
        anymount_graph::toml::Value::String(s) => s.clone(),
        anymount_graph::toml::Value::Integer(i) => i.to_string(),
        anymount_graph::toml::Value::Float(f) => f.to_string(),
        anymount_graph::toml::Value::Boolean(b) => b.to_string(),
        anymount_graph::toml::Value::Array(arr) => arr
            .iter()
            .map(toml_value_to_param_string)
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WasmRuleParams {
    #[serde(default, rename = "match")]
    match_globs: StringOrVec,
    #[serde(default)]
    regex: StringOrVec,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    plugin: Option<String>,
    #[serde(default)]
    plugin_file: Option<String>,
    #[serde(default)]
    input_exts: Option<Vec<String>>,
    #[serde(default)]
    output_ext: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    keys: Option<Vec<String>>,
    #[serde(default)]
    key_file: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, anymount_graph::toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WasmNodeParams {
    input: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    plugin: Option<String>,
    #[serde(default)]
    plugin_file: Option<String>,
    #[serde(default)]
    input_exts: Option<Vec<String>>,
    #[serde(default)]
    output_ext: Option<String>,
    #[serde(default)]
    naming: OutputNaming,
    #[serde(default)]
    keep_original: bool,
    #[serde(default)]
    match_case: bool,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    key_file: Option<String>,
    #[serde(default)]
    params: BTreeMap<String, anymount_graph::toml::Value>,
    #[serde(default)]
    rules: Vec<WasmRuleParams>,
}

struct ParsedWasmNode {
    input: String,
    base_policy: WasmPolicy,
    rules: Vec<PathRule<WasmPolicyPatch>>,
    naming: OutputNaming,
    keep_original: bool,
    match_case: bool,
}

fn resolve_plugin(
    id: &str,
    plugin_id: Option<&str>,
    plugin_file: Option<&str>,
    plugins: &WasmPluginRegistry,
    home_dir: Option<&Path>,
) -> Result<Option<Arc<WasmModule>>, GraphError> {
    if plugin_id.is_some() && plugin_file.is_some() {
        return Err(GraphError::invalid_param(
            id,
            "wasm accepts either 'plugin' or 'plugin_file', not both",
        ));
    }
    if let Some(pid) = plugin_id {
        let entry = plugins.get(pid).ok_or_else(|| {
            let ids = plugins.ids();
            let detail = if ids.is_empty() {
                format!(
                    "unknown WASM plugin '{pid}' (no plugins found in <home>/plugins; place {pid}.wasm there or set plugin_file)"
                )
            } else {
                format!(
                    "unknown WASM plugin '{pid}' (available: {})",
                    ids.join(", ")
                )
            };
            GraphError::invalid_param(id, detail)
        })?;
        return Ok(Some(Arc::clone(&entry.module)));
    }
    if let Some(pf) = plugin_file {
        let resolved = resolve_home_relative_path(pf.trim(), home_dir);
        let fallback_id = resolved
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("custom");
        let module =
            load_wasm_file(fallback_id, &resolved).map_err(|e| GraphError::invalid_param(id, e))?;
        return Ok(Some(module));
    }
    Ok(None)
}

fn build_params_map(
    id: &str,
    raw_params: &BTreeMap<String, anymount_graph::toml::Value>,
    key: Option<&str>,
    keys: &[String],
    key_file: Option<&str>,
    home_dir: Option<&Path>,
) -> Result<BTreeMap<String, String>, GraphError> {
    let mut map: BTreeMap<String, String> = raw_params
        .iter()
        .map(|(k, v)| (k.clone(), toml_value_to_param_string(v)))
        .collect();
    if let Some(k) = key
        && !k.trim().is_empty()
    {
        map.insert("key".to_string(), k.trim().to_string());
    }
    let mut key_lines: Vec<String> = Vec::new();
    if let Some(existing) = map.get("keys")
        && !existing.trim().is_empty()
    {
        key_lines.push(existing.clone());
    }
    for k in keys {
        if !k.trim().is_empty() {
            key_lines.push(k.trim().to_string());
        }
    }
    if let Some(kf) = key_file
        && !kf.trim().is_empty()
    {
        let resolved = resolve_home_relative_path(kf.trim(), home_dir);
        let (content, _hash) =
            load_key_file(&resolved).map_err(|e| GraphError::invalid_param(id, e))?;
        if !content.trim().is_empty() {
            key_lines.push(content);
        }
    }
    if !key_lines.is_empty() {
        map.insert("keys".to_string(), key_lines.join("\n"));
    }
    Ok(map)
}

/// Registers the `"wasm"` operator with an empty plugin registry (supports `plugin_file`
/// or externally populated plugins via [`register_with_plugins_and_home`]).
pub fn register(registry: &mut GraphRegistry) {
    register_with_plugins_and_home(registry, WasmPluginRegistry::new().into_arc(), None);
}

/// Registers the `"wasm"` operator with custom plugin registry and `<home>` base directory.
pub fn register_with_plugins_and_home(
    registry: &mut GraphRegistry,
    plugins: Arc<WasmPluginRegistry>,
    home_dir: Option<PathBuf>,
) {
    let plugin_options: Vec<ParamOption> = plugins
        .list()
        .into_iter()
        .map(|entry| {
            let d = entry.descriptor();
            let ext_hint = if !d.input_exts.is_empty() && !d.output_ext.is_empty() {
                format!(" ({} -> {})", d.input_exts.join(", "), d.output_ext)
            } else {
                String::new()
            };
            ParamOption::new(
                &entry.id,
                format!("{} [{}{}]", d.name, entry.origin.as_str(), ext_hint),
            )
        })
        .collect();

    let plugins_for_parse = Arc::clone(&plugins);
    registry
        .register_parsed_node(
            "wasm",
            move |id, p: WasmNodeParams| {
                let base_plugin = resolve_plugin(
                    id,
                    p.plugin.as_deref(),
                    p.plugin_file.as_deref(),
                    &plugins_for_parse,
                    home_dir.as_deref(),
                )?;
                if base_plugin.is_none() && p.rules.is_empty() {
                    return Err(GraphError::invalid_param(
                        id,
                        "wasm requires 'plugin', 'plugin_file', or at least one rule in [[nodes.<id>.rules]]",
                    ));
                }
                let base_params = build_params_map(
                    id,
                    &p.params,
                    p.key.as_deref(),
                    &p.keys,
                    p.key_file.as_deref(),
                    home_dir.as_deref(),
                )?;
                let base_policy = WasmPolicy::new(
                    p.enabled,
                    base_plugin,
                    p.input_exts,
                    p.output_ext,
                    base_params,
                );

                let mut parsed_rules = Vec::with_capacity(p.rules.len());
                for (idx, r) in p.rules.into_iter().enumerate() {
                    let matcher = PathMatcherSpec::from_parts(
                        r.match_globs.into_vec(),
                        r.regex.into_vec(),
                        r.case_sensitive,
                    );
                    matcher
                        .validate()
                        .map_err(|e| GraphError::invalid_param(id, format!("rules[{idx}]: {e}")))?;
                    let r_plugin = resolve_plugin(
                        id,
                        r.plugin.as_deref(),
                        r.plugin_file.as_deref(),
                        &plugins_for_parse,
                        home_dir.as_deref(),
                    )?;
                    let r_params = build_params_map(
                        id,
                        &r.params,
                        r.key.as_deref(),
                        r.keys.as_deref().unwrap_or(&[]),
                        r.key_file.as_deref(),
                        home_dir.as_deref(),
                    )?;
                    parsed_rules.push(PathRule {
                        matcher,
                        patch: WasmPolicyPatch {
                            enabled: r.enabled,
                            plugin: r_plugin,
                            input_exts: r.input_exts.map(|v| {
                                Arc::from(v.into_iter().map(Arc::<str>::from).collect::<Vec<_>>())
                            }),
                            output_ext: r.output_ext.map(Arc::from),
                            params: r_params,
                        },
                    });
                }

                let wiring = NodeWiring::single(&p.input);
                Ok((
                    wiring,
                    ParsedWasmNode {
                        input: p.input,
                        base_policy,
                        rules: parsed_rules,
                        naming: p.naming,
                        keep_original: p.keep_original,
                        match_case: p.match_case,
                    },
                ))
            },
            |ctx, parsed| {
                let pool = ctx
                    .registry
                    .get_or_init_observable(ctx.node_id, WasmProbePool::new);
                let node = WasmNode::try_new(
                    ctx.input(&parsed.input)?,
                    parsed.base_policy,
                    parsed.rules,
                    WasmNodeOptions {
                        naming: parsed.naming,
                        keep_original: parsed.keep_original,
                        match_case: parsed.match_case,
                    },
                    pool,
                    scope_tag_for(ctx.node_id),
                )
                .map_err(|e| GraphError::invalid_param(ctx.node_id, e))?;
                Ok(Arc::new(node))
            },
        )
        .describe_node(
            NodeDescriptor::new(
                "wasm",
                "WASM Transcode",
                NodeCategory::Operator,
                PortModel::Single,
                "Sandboxed WebAssembly File->File virtual transcoder (e.g. CRIWARE .hca -> .wav).",
            )
            .params(vec![
                ParamDescriptor::string("plugin", "WASM plugin")
                    .placeholder("hca_wav")
                    .description("Plugin ID discovered in <home>/plugins/<id>.wasm (or adjacent plugins/ directory).")
                    .options(plugin_options),
                ParamDescriptor::string("plugin_file", "External .wasm file")
                    .advanced()
                    .placeholder("plugins/custom.wasm")
                    .description("Load a standalone .wasm plugin file (mutually exclusive with plugin)."),
                ParamDescriptor::enum_param(
                    "naming",
                    "Output naming",
                    "replace",
                    vec![
                        ParamOption::new("replace", "Replace extension (.hca -> .wav)"),
                        ParamOption::new("append", "Append extension (.hca -> .hca.wav)"),
                    ],
                ),
                ParamDescriptor::boolean("keep_original", "Keep original files alongside", false)
                    .description("Expose both the original source file and transcoded output side by side."),
                ParamDescriptor::string("key", "Decryption key")
                    .secret()
                    .placeholder("0x... or ${env:HCA_KEY}")
                    .description("Optional primary key passed to the plugin (e.g. 64-bit HCA key)."),
                ParamDescriptor::string_list("keys", "Candidate key pool")
                    .advanced()
                    .placeholder("0x1234..., 0x5678...")
                    .description("Candidate keys probed on demand by plugins supporting key testing."),
                ParamDescriptor::string("key_file", "Key pool file")
                    .advanced()
                    .placeholder("keys/hca_keys.txt")
                    .description("Newline-delimited key file anchored under <home> (also supports sidecar .hcakey)."),
                ParamDescriptor::string_list("input_exts", "Override input extensions")
                    .advanced()
                    .placeholder(".hca"),
                ParamDescriptor::string("output_ext", "Override output extension")
                    .advanced()
                    .placeholder(".wav"),
                ParamDescriptor::boolean("match_case", "Case-sensitive extensions", false)
                    .advanced(),
                ParamDescriptor::boolean("enabled", "Enabled by default", true).advanced(),
            ]),
        );
}
