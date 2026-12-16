use std::collections::BTreeMap;

use anymount_graph::{GRAPH_SCHEMA_VERSION, GraphError, toml};

use crate::daemon::api::{
    GraphDocDto, NodePosDto, RawNodeDto, RawSinkDto, SubgraphDefDto, SubgraphParamDto,
};

/// Converts a `toml::Value` into an equivalent `serde_json::Value` (preserving strings verbatim,
/// including `${env:VAR}` placeholders).
pub fn toml_to_json(v: &toml::Value) -> serde_json::Value {
    match v {
        toml::Value::String(s) => serde_json::Value::String(s.clone()),
        toml::Value::Integer(i) => serde_json::Value::Number((*i).into()),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        toml::Value::Boolean(b) => serde_json::Value::Bool(*b),
        toml::Value::Datetime(dt) => serde_json::Value::String(dt.to_string()),
        toml::Value::Array(arr) => serde_json::Value::Array(arr.iter().map(toml_to_json).collect()),
        toml::Value::Table(tbl) => {
            let mut out = serde_json::Map::new();
            for (k, val) in tbl {
                out.insert(k.clone(), toml_to_json(val));
            }
            serde_json::Value::Object(out)
        }
    }
}

/// Converts a `serde_json::Value` into a `toml::Value` (omitting JSON `null`s).
pub fn json_to_toml(v: &serde_json::Value) -> Result<Option<toml::Value>, String> {
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Bool(b) => Ok(Some(toml::Value::Boolean(*b))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(toml::Value::Integer(i)))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    Ok(Some(toml::Value::Integer(i)))
                } else {
                    Ok(Some(toml::Value::Float(u as f64)))
                }
            } else if let Some(f) = n.as_f64() {
                Ok(Some(toml::Value::Float(f)))
            } else {
                Err("invalid numeric value".to_string())
            }
        }
        serde_json::Value::String(s) => Ok(Some(toml::Value::String(s.clone()))),
        serde_json::Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(tv) = json_to_toml(item)? {
                    out.push(tv);
                }
            }
            Ok(Some(toml::Value::Array(out)))
        }
        serde_json::Value::Object(obj) => {
            let mut tbl = toml::Table::new();
            for (k, val) in obj {
                if let Some(tv) = json_to_toml(val)? {
                    tbl.insert(k.clone(), tv);
                }
            }
            Ok(Some(toml::Value::Table(tbl)))
        }
    }
}

fn parse_nodes_table(tbl: &toml::Table) -> Result<BTreeMap<String, RawNodeDto>, String> {
    let mut nodes = BTreeMap::new();
    for (id, val) in tbl {
        let Some(node_tbl) = val.as_table() else {
            return Err(format!("node '{id}' must be a TOML table"));
        };
        let kind = node_tbl
            .get("type")
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut params = serde_json::Map::new();
        for (k, pv) in node_tbl {
            if k == "type" {
                continue;
            }
            params.insert(k.clone(), toml_to_json(pv));
        }
        nodes.insert(id.clone(), RawNodeDto { kind, params });
    }
    Ok(nodes)
}

fn parse_ui_positions(ui_val: Option<&toml::Value>) -> BTreeMap<String, NodePosDto> {
    let mut ui = BTreeMap::new();
    if let Some(ui_tbl) = ui_val.and_then(toml::Value::as_table) {
        let pos_tbl = ui_tbl
            .get("positions")
            .and_then(toml::Value::as_table)
            .unwrap_or(ui_tbl);
        for (id, val) in pos_tbl {
            if let Some(pt) = val.as_table()
                && let (Some(x), Some(y)) = (as_f64(pt.get("x")), as_f64(pt.get("y")))
            {
                ui.insert(id.clone(), NodePosDto { x, y });
            }
        }
    }
    ui
}

/// Parses raw graph TOML into [`GraphDocDto`] WITHOUT expanding `${env:VAR}` placeholders.
pub fn parse_raw_graph_doc(raw: &str) -> Result<GraphDocDto, String> {
    let root: toml::Table =
        toml::from_str(raw).map_err(|e| format!("TOML parse error: {e}"))?;

    let version = root
        .get("version")
        .and_then(toml::Value::as_integer)
        .map(|v| v as u32)
        .unwrap_or(GRAPH_SCHEMA_VERSION);
    let autostart = root
        .get("autostart")
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);

    let mut subgraphs = BTreeMap::new();
    if let Some(sg_tbl) = root.get("subgraphs").and_then(toml::Value::as_table) {
        for (sg_id, val) in sg_tbl {
            let Some(def_tbl) = val.as_table() else {
                return Err(format!("subgraph '{sg_id}' must be a TOML table"));
            };
            let inputs = def_tbl
                .get("inputs")
                .and_then(toml::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let output = def_tbl
                .get("output")
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut params = BTreeMap::new();
            if let Some(p_tbl) = def_tbl.get("params").and_then(toml::Value::as_table) {
                for (p_name, p_val) in p_tbl {
                    if let Some(pt) = p_val.as_table() {
                        let target = pt
                            .get("target")
                            .and_then(toml::Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let default = pt.get("default").map(toml_to_json);
                        params.insert(p_name.clone(), SubgraphParamDto { target, default });
                    }
                }
            }
            let nodes = match def_tbl.get("nodes").and_then(toml::Value::as_table) {
                Some(nt) => parse_nodes_table(nt)?,
                None => BTreeMap::new(),
            };
            let ui = parse_ui_positions(def_tbl.get("ui"));
            subgraphs.insert(
                sg_id.clone(),
                SubgraphDefDto {
                    inputs,
                    output,
                    params,
                    nodes,
                    ui,
                },
            );
        }
    }

    let nodes = match root.get("nodes").and_then(toml::Value::as_table) {
        Some(nt) => parse_nodes_table(nt)?,
        None => BTreeMap::new(),
    };

    let mut sinks = BTreeMap::new();
    if let Some(sinks_tbl) = root.get("sinks").and_then(toml::Value::as_table) {
        for (id, val) in sinks_tbl {
            let Some(tbl) = val.as_table() else {
                return Err(format!("sink '{id}' must be a TOML table"));
            };
            let kind = tbl
                .get("type")
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let root_node = tbl
                .get("root")
                .and_then(toml::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut params = serde_json::Map::new();
            for (k, pv) in tbl {
                if k == "type" || k == "root" {
                    continue;
                }
                params.insert(k.clone(), toml_to_json(pv));
            }
            sinks.insert(
                id.clone(),
                RawSinkDto {
                    kind,
                    root: root_node,
                    params,
                },
            );
        }
    }

    let ui = parse_ui_positions(root.get("ui"));

    Ok(GraphDocDto {
        version,
        autostart,
        subgraphs,
        nodes,
        sinks,
        ui,
    })
}

fn as_f64(v: Option<&toml::Value>) -> Option<f64> {
    match v? {
        toml::Value::Float(f) => Some(*f),
        toml::Value::Integer(i) => Some(*i as f64),
        _ => None,
    }
}

/// Renders a [`GraphDocDto`] into clean, idiomatic TOML (preserving `${env:VAR}` strings verbatim).
pub fn render_graph_doc_to_toml(doc: &GraphDocDto) -> Result<String, String> {
    let mut out = String::new();
    out.push_str(&format!(
        "version = {}\n",
        if doc.version == 0 {
            GRAPH_SCHEMA_VERSION
        } else {
            doc.version
        }
    ));
    if doc.autostart {
        out.push_str("autostart = true\n");
    }

    for (sg_id, def) in &doc.subgraphs {
        let sg_key = format_toml_key(sg_id);
        out.push('\n');
        out.push_str(&format!("[subgraphs.{sg_key}]\n"));
        let inputs_arr = toml::Value::Array(
            def.inputs
                .iter()
                .map(|s| toml::Value::String(s.clone()))
                .collect(),
        );
        out.push_str(&format!("inputs = {}\n", inputs_arr));
        out.push_str(&format!("output = {}\n", format_toml_string(&def.output)));

        for (p_name, p_spec) in &def.params {
            out.push('\n');
            out.push_str(&format!(
                "[subgraphs.{sg_key}.params.{}]\n",
                format_toml_key(p_name)
            ));
            out.push_str(&format!(
                "target = {}\n",
                format_toml_string(&p_spec.target)
            ));
            if let Some(ref dval) = p_spec.default
                && let Some(tv) = json_to_toml(dval)?
            {
                out.push_str(&format!("default = {}\n", format_inline_toml(&tv)));
            }
        }

        for (nid, node) in &def.nodes {
            let prefix = format!("subgraphs.{sg_key}.nodes.{}", format_toml_key(nid));
            out.push('\n');
            out.push_str(&format!("[{prefix}]\n"));
            out.push_str(&format!("type = {}\n", format_toml_string(&node.kind)));
            write_params_table(&mut out, &prefix, &node.params)?;
        }

        if !def.ui.is_empty() {
            out.push_str(&format!("\n[subgraphs.{sg_key}.ui.positions]\n"));
            write_ui_positions(&mut out, &def.ui);
        }
    }

    for (id, node) in &doc.nodes {
        let prefix = format!("nodes.{}", format_toml_key(id));
        out.push('\n');
        out.push_str(&format!("[{prefix}]\n"));
        out.push_str(&format!("type = {}\n", format_toml_string(&node.kind)));
        write_params_table(&mut out, &prefix, &node.params)?;
    }

    for (id, sink) in &doc.sinks {
        let prefix = format!("sinks.{}", format_toml_key(id));
        out.push('\n');
        out.push_str(&format!("[{prefix}]\n"));
        out.push_str(&format!("type = {}\n", format_toml_string(&sink.kind)));
        out.push_str(&format!("root = {}\n", format_toml_string(&sink.root)));
        write_params_table(&mut out, &prefix, &sink.params)?;
    }

    if !doc.ui.is_empty() {
        out.push_str("\n[ui.positions]\n");
        write_ui_positions(&mut out, &doc.ui);
    }

    Ok(out)
}

fn write_ui_positions(out: &mut String, ui: &BTreeMap<String, NodePosDto>) {
    for (id, pos) in ui {
        if pos.x.is_finite() && pos.y.is_finite() {
            out.push_str(&format!(
                "{} = {{ x = {}, y = {} }}\n",
                format_toml_key(id),
                pos.x.round() as i64,
                pos.y.round() as i64
            ));
        }
    }
}

/// Updates only `[ui.positions]` (or `[subgraphs.<id>.ui.positions]`) without expanding `${env:VAR}`.
pub fn patch_toml_layout(
    raw: &str,
    subgraph: Option<&str>,
    positions: &BTreeMap<String, NodePosDto>,
) -> Result<String, String> {
    let mut doc = parse_raw_graph_doc(raw)?;
    if let Some(sg_id) = subgraph {
        let def = doc
            .subgraphs
            .get_mut(sg_id)
            .ok_or_else(|| format!("subgraph '{sg_id}' not found"))?;
        def.ui = positions.clone();
    } else {
        doc.ui = positions.clone();
    }
    render_graph_doc_to_toml(&doc)
}

fn format_inline_toml(v: &toml::Value) -> String {
    match v {
        toml::Value::Table(tbl) => {
            let pairs: Vec<String> = tbl
                .iter()
                .map(|(k, val)| format!("{} = {}", format_toml_key(k), format_inline_toml(val)))
                .collect();
            format!("{{ {} }}", pairs.join(", "))
        }
        toml::Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(format_inline_toml).collect();
            format!("[{}]", items.join(", "))
        }
        other => other.to_string(),
    }
}

fn write_params_table(
    out: &mut String,
    table_prefix: &str,
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    let mut inline_maps: Vec<(&String, &serde_json::Map<String, serde_json::Value>)> = Vec::new();
    let mut sub_tables: Vec<(&String, &serde_json::Map<String, serde_json::Value>)> = Vec::new();
    let mut table_arrays: Vec<(&String, Vec<&serde_json::Map<String, serde_json::Value>>)> =
        Vec::new();

    for (k, v) in params {
        if v.is_null() {
            continue;
        }
        if let serde_json::Value::Object(obj) = v {
            if !obj.is_empty() {
                if obj.values().any(serde_json::Value::is_object) {
                    sub_tables.push((k, obj));
                } else {
                    inline_maps.push((k, obj));
                }
            }
            continue;
        }
        if let serde_json::Value::Array(arr) = v
            && !arr.is_empty()
            && arr.iter().all(serde_json::Value::is_object)
        {
            let objs: Vec<_> = arr
                .iter()
                .filter_map(serde_json::Value::as_object)
                .collect();
            table_arrays.push((k, objs));
            continue;
        }
        if let Some(tv) = json_to_toml(v)? {
            out.push_str(&format!(
                "{} = {}\n",
                format_toml_key(k),
                format_inline_toml(&tv)
            ));
        }
    }

    for (k, obj) in inline_maps {
        let mut pairs = Vec::with_capacity(obj.len());
        for (sub_k, sub_v) in obj {
            if let Some(tv) = json_to_toml(sub_v)? {
                pairs.push(format!(
                    "{} = {}",
                    format_toml_key(sub_k),
                    format_inline_toml(&tv)
                ));
            }
        }
        out.push_str(&format!(
            "{} = {{ {} }}\n",
            format_toml_key(k),
            pairs.join(", ")
        ));
    }

    for (k, obj) in sub_tables {
        let sub_prefix = format!("{table_prefix}.{}", format_toml_key(k));
        let mut emitted_direct = false;
        for (sub_k, sub_v) in obj {
            if !sub_v.is_object()
                && let Some(tv) = json_to_toml(sub_v)?
            {
                if !emitted_direct {
                    out.push_str(&format!("\n[{sub_prefix}]\n"));
                    emitted_direct = true;
                }
                out.push_str(&format!(
                    "{} = {}\n",
                    format_toml_key(sub_k),
                    format_inline_toml(&tv)
                ));
            }
        }
        for (sub_k, sub_v) in obj {
            if let serde_json::Value::Object(child) = sub_v
                && !child.is_empty()
            {
                let child_prefix = format!("{sub_prefix}.{}", format_toml_key(sub_k));
                out.push_str(&format!("\n[{child_prefix}]\n"));
                write_params_table(out, &child_prefix, child)?;
            }
        }
    }

    for (k, objs) in table_arrays {
        let arr_prefix = format!("{table_prefix}.{}", format_toml_key(k));
        for obj in objs {
            out.push_str(&format!("\n[[{arr_prefix}]]\n"));
            write_params_table(out, &arr_prefix, obj)?;
        }
    }
    Ok(())
}

fn format_toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        key.to_string()
    } else {
        format_toml_string(key)
    }
}

fn format_toml_string(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// Extracts the primary offending node/sink identifier from a [`GraphError`] for inline Canvas highlights.
pub fn extract_error_node(err: &GraphError) -> Option<String> {
    match err {
        GraphError::UnknownNodeKind { node, .. }
        | GraphError::UnknownSubgraph { node, .. }
        | GraphError::UnknownNodeRef { from: node, .. }
        | GraphError::UnknownNode(node)
        | GraphError::RuntimeInit { node, .. } => Some(node.split('/').next().unwrap_or(node).to_string()),
        GraphError::UnknownSinkKind { sink, .. }
        | GraphError::UnknownSinkRoot { sink, .. }
        | GraphError::UnknownSink(sink) => Some(sink.clone()),
        GraphError::InvalidParam { id, .. } => Some(id.split('/').next().unwrap_or(id).to_string()),
        GraphError::ExclusiveInputViolation { input, .. } => {
            Some(input.split('/').next().unwrap_or(input).to_string())
        }
        GraphError::CycleDetected(cycle) => cycle
            .first()
            .map(|s| s.split('/').next().unwrap_or(s).to_string()),
        GraphError::SubgraphCycle(_)
        | GraphError::TomlParse(_)
        | GraphError::UnsupportedVersion(_)
        | GraphError::EnvVarMissing { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_rules_and_nested_format_options_cleanly() {
        let input = r#"
version = 1

[nodes.src]
type = "local"
path = "."

[nodes.unpacked]
type = "unpack"
input = "src"
formats = ["unityfs", "unity_assets"]
detect = "suffix"
recursive = true

[nodes.unpacked.format_options.unity_assets]
texture = "raw"

[[nodes.unpacked.rules]]
match = "*.bundle/**"
detect = "magic"

[nodes.unpacked.rules.format_options.unity_assets]
texture = "bmp"
"#;
        let doc1 = parse_raw_graph_doc(input).expect("parse initial");
        let rendered = render_graph_doc_to_toml(&doc1).expect("render");
        assert!(
            rendered.contains("[nodes.unpacked.format_options.unity_assets]"),
            "rendered:\n{rendered}"
        );
        assert!(
            rendered.contains("[[nodes.unpacked.rules]]"),
            "rendered:\n{rendered}"
        );
        let doc2 = parse_raw_graph_doc(&rendered).expect("re-parse rendered TOML");
        assert_eq!(doc1.nodes["unpacked"].params, doc2.nodes["unpacked"].params);
    }
}
