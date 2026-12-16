//! `anymount-graph` factory registration for the `"wasm"` virtual transcoding operator.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anymount_core::{PathMatcherSpec, PathRule, StringOrVec};
use anymount_graph::{
    GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeMetric, NodeMetrics, NodeWiring,
    ParamDescriptor, ParamOption, PortModel, WasmPluginInfo, hit_rate_percent, scope_tag_for,
};
use serde::Deserialize;

use crate::node::{
    OutputNaming, WasmNode, WasmNodeOptions, WasmPolicy, WasmPolicyPatch, WasmProbePool,
};
use crate::plugin::{WasmPluginRegistry, load_wasm_file, resolve_home_relative_path};
use crate::runtime::{WasmModule, WasmParamKind, WasmPluginDescriptor};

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
        let module = entry
            .get_or_compile()
            .map_err(|e| GraphError::invalid_param(id, e))?;
        return Ok(Some(module));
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

fn validate_plugin_params(
    node_id: &str,
    scope: &str,
    desc: Option<&WasmPluginDescriptor>,
    raw_params: &BTreeMap<String, anymount_graph::toml::Value>,
) -> Result<BTreeMap<String, String>, GraphError> {
    if let Some(desc) = desc
        && !desc.params.is_empty()
    {
        for (k, v) in raw_params {
            let Some(spec) = desc.params.iter().find(|s| s.key == *k) else {
                let valid: Vec<&str> = desc.params.iter().map(|s| s.key.as_str()).collect();
                return Err(GraphError::invalid_param(
                    node_id,
                    format!(
                        "{scope}: unknown parameter '{k}' for WASM plugin '{}' (expected one of: {})",
                        desc.id,
                        valid.join(", ")
                    ),
                ));
            };
            match spec.kind {
                WasmParamKind::Boolean => {
                    if !matches!(v, anymount_graph::toml::Value::Boolean(_)) {
                        return Err(GraphError::invalid_param(
                            node_id,
                            format!("{scope}.params.{k}: expected boolean"),
                        ));
                    }
                }
                WasmParamKind::Integer => {
                    if !matches!(v, anymount_graph::toml::Value::Integer(_)) {
                        return Err(GraphError::invalid_param(
                            node_id,
                            format!("{scope}.params.{k}: expected integer"),
                        ));
                    }
                }
                WasmParamKind::Enum => {
                    let s = toml_value_to_param_string(v);
                    if !spec.options.is_empty() && !spec.options.iter().any(|o| o.value == s) {
                        let choices: Vec<&str> =
                            spec.options.iter().map(|o| o.value.as_str()).collect();
                        return Err(GraphError::invalid_param(
                            node_id,
                            format!(
                                "{scope}.params.{k}: invalid value '{s}' (expected one of: {})",
                                choices.join(", ")
                            ),
                        ));
                    }
                }
                WasmParamKind::String | WasmParamKind::StringList => {}
            }
        }
    }
    Ok(raw_params
        .iter()
        .map(|(k, v)| (k.clone(), toml_value_to_param_string(v)))
        .collect())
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
    let mut plugin_options: Vec<ParamOption> = Vec::new();
    let mut plugin_infos: Vec<WasmPluginInfo> = Vec::new();
    for entry in plugins.list() {
        let d = entry.descriptor();
        let ext_hint = if !d.input_exts.is_empty() && !d.output_ext.is_empty() {
            format!(" ({} -> {})", d.input_exts.join(", "), d.output_ext)
        } else {
            String::new()
        };
        plugin_options.push(ParamOption::new(
            &entry.id,
            format!("{} [{}{}]", d.name, entry.origin.as_str(), ext_hint),
        ));
        plugin_infos.push(WasmPluginInfo {
            id: entry.id.clone(),
            name: d.name.clone(),
            description: d.description.clone(),
            input_exts: d.input_exts.clone(),
            output_ext: d.output_ext.clone(),
            params: d.params.iter().map(|p| p.to_param_descriptor()).collect(),
        });
    }

    let plugins_for_parse = Arc::clone(&plugins);
    registry
        .register_wasm_plugins(plugin_infos)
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
                let base_params = validate_plugin_params(
                    id,
                    "node",
                    base_plugin.as_deref().map(WasmModule::descriptor),
                    &p.params,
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
                    let effective_desc = r_plugin
                        .as_deref()
                        .or(base_policy.plugin.as_deref())
                        .map(WasmModule::descriptor);
                    let r_params = validate_plugin_params(
                        id,
                        &format!("rules[{idx}]"),
                        effective_desc,
                        &r.params,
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
                "Sandboxed WebAssembly File->File virtual transcoder (e.g. CRIWARE .hca/.adx -> .wav).",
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
