//! `anymount-graph` factory registration for the fused `"unpack"` operator.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{PathMatcherSpec, PathRule, StringOrVec};
use anymount_graph::{
    ArchiveFormatInfo, GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeMetric,
    NodeMetrics, NodeWiring, ParamDescriptor, ParamOption, PortModel, hit_rate_percent,
    parse_byte_size, scope_tag_for,
};
use path_charset::CharsetPolicy;
use serde::Deserialize;

use crate::{
    ArchiveFormat, ArchivePool, ArchiveRegistry, DEFAULT_DECODE_BUDGET,
    DEFAULT_DECODE_MEMORY_LIMIT, DEFAULT_SOLID_ORDER_GRACE_MS, DEFAULT_TOC_BUDGET, DetectMode,
    DuplicateEntryPolicy, FormatOptionMap, MAX_SOLID_ORDER_GRACE_MS, PasswordList, UnpackNode,
    UnpackPolicyPatch, load_password_file, resolve_password_file_path,
};

impl NodeMetrics for ArchivePool {
    fn snapshot_metrics(&self) -> Vec<NodeMetric> {
        let (toc_entries, toc_used_bytes) = self.toc_usage();
        let toc_hits = self.toc_hits();
        let toc_misses = self.toc_misses();
        let mut out = vec![
            NodeMetric::count("toc_entries", "Indexed archives", toc_entries),
            NodeMetric::bytes("toc_used_bytes", "TOC memory", toc_used_bytes),
            NodeMetric::bytes("toc_budget_bytes", "TOC budget", self.toc_budget_bytes() as u64),
            NodeMetric::count("toc_hits", "TOC hits", toc_hits),
            NodeMetric::count("toc_misses", "TOC misses", toc_misses),
        ];
        if let Some(rate) = hit_rate_percent(toc_hits, toc_misses) {
            out.push(NodeMetric::percent("toc_hit_rate", "TOC hit rate", rate));
        }

        let dec = self.decoded();
        if dec.budget_bytes() > 0 {
            let (dec_entries, dec_used_bytes) = dec.usage();
            let dec_hits = dec.hits();
            let dec_misses = dec.misses();
            out.push(NodeMetric::count("decoded_entries", "Decoded entries", dec_entries));
            out.push(NodeMetric::bytes("decoded_used_bytes", "Decode cache", dec_used_bytes));
            out.push(NodeMetric::bytes(
                "decoded_budget_bytes",
                "Decode budget",
                dec.budget_bytes() as u64,
            ));
            out.push(NodeMetric::count(
                "stream_opens",
                "Stream opens",
                dec.stream_opens(),
            ));
            let seek_hits = dec.seek_hits();
            if seek_hits > 0 {
                out.push(NodeMetric::count(
                    "seek_hits",
                    "Seek checkpoint hits",
                    seek_hits,
                ));
            }
            if let Some(rate) = hit_rate_percent(dec_hits, dec_misses) {
                out.push(NodeMetric::percent("decode_hit_rate", "Decode hit rate", rate));
            }
        }
        out
    }
}

/// Shared parameter descriptor for `duplicate_entry` used by both `"unpack"` and `"unpack_script"`.
pub fn duplicate_entry_param_descriptor() -> ParamDescriptor {
    ParamDescriptor::enum_param(
        "duplicate_entry",
        "Duplicate entries",
        "last_wins",
        vec![
            ParamOption::new("last_wins", "Last wins"),
            ParamOption::new("first_wins", "First wins"),
            ParamOption::new("error", "Fail on duplicate"),
        ],
    )
}

fn default_true() -> bool {
    true
}

fn default_encoding() -> String {
    "auto".to_string()
}

fn default_solid_order_grace_ms() -> u64 {
    DEFAULT_SOLID_ORDER_GRACE_MS
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FormatOptionScalar {
    Str(String),
    Bool(bool),
    Int(i64),
}

impl FormatOptionScalar {
    fn into_string(self) -> String {
        match self {
            Self::Str(s) => s,
            Self::Bool(b) => b.to_string(),
            Self::Int(n) => n.to_string(),
        }
    }
}

type RawFormatOptionsTable = BTreeMap<String, BTreeMap<String, FormatOptionScalar>>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnpackRuleParams {
    #[serde(default, rename = "match")]
    match_globs: StringOrVec,
    #[serde(default)]
    regex: StringOrVec,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    formats: Option<Vec<String>>,
    #[serde(default)]
    suffixes: Option<Vec<String>>,
    #[serde(default)]
    match_case: Option<bool>,
    #[serde(default)]
    recursive: Option<bool>,
    #[serde(default)]
    detect: Option<DetectMode>,
    #[serde(default)]
    duplicate_entry: Option<DuplicateEntryPolicy>,
    #[serde(default)]
    encoding: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    passwords: Option<Vec<String>>,
    #[serde(default)]
    password_file: Option<String>,
    #[serde(default)]
    format_options: RawFormatOptionsTable,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnpackParams {
    input: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    formats: Option<Vec<String>>,
    #[serde(default)]
    suffixes: Option<Vec<String>>,
    #[serde(default)]
    match_case: bool,
    #[serde(default = "default_true")]
    recursive: bool,
    #[serde(default)]
    detect: DetectMode,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    passwords: Vec<String>,
    #[serde(default)]
    password_file: Option<String>,
    #[serde(default)]
    duplicate_entry: DuplicateEntryPolicy,
    #[serde(default = "default_encoding")]
    encoding: String,
    #[serde(default)]
    toc_budget: Option<String>,
    #[serde(default)]
    decode_budget: Option<String>,
    #[serde(default)]
    memory_limit: Option<String>,
    #[serde(default = "default_solid_order_grace_ms")]
    solid_order_grace_ms: u64,
    #[serde(default)]
    format_options: RawFormatOptionsTable,
    #[serde(default)]
    rules: Vec<UnpackRuleParams>,
}

struct ParsedUnpack {
    params: UnpackParams,
    formats: Vec<Arc<dyn ArchiveFormat>>,
    encoding: CharsetPolicy,
    passwords: PasswordList,
    format_options: FormatOptionMap,
    rules: Vec<PathRule<UnpackPolicyPatch>>,
    toc_budget: usize,
    decode_budget: usize,
    memory_limit_bytes: u64,
}

fn parse_and_validate_format_options(
    node_id: &str,
    archives: &ArchiveRegistry,
    raw: RawFormatOptionsTable,
    field_prefix: &str,
) -> Result<FormatOptionMap, GraphError> {
    let mut normalized = BTreeMap::new();
    for (fmt_id, kv) in raw {
        if kv.is_empty() {
            continue;
        }
        let Some(driver) = archives.get(&fmt_id) else {
            return Err(GraphError::invalid_param(
                node_id,
                format!(
                    "{field_prefix}.{fmt_id}: unknown or disabled archive format '{fmt_id}' (registered: {})",
                    archives.format_ids().join(", ")
                ),
            ));
        };
        let str_kv: BTreeMap<String, String> = kv
            .into_iter()
            .map(|(k, v)| (k, v.into_string()))
            .collect();
        driver.validate_format_options(&str_kv).map_err(|e| {
            GraphError::invalid_param(node_id, format!("{field_prefix}.{fmt_id}: {e}"))
        })?;
        normalized.insert(driver.id().to_string(), str_kv);
    }
    Ok(FormatOptionMap::from_map(normalized))
}

fn parse_opt_size(id: &str, raw: Option<&str>, default: u64) -> Result<u64, GraphError> {
    match raw {
        Some(s) => parse_byte_size(s).map_err(|d| GraphError::invalid_param(id, d)),
        None => Ok(default),
    }
}

fn resolve_formats(
    id: &str,
    archives: &ArchiveRegistry,
    requested: &[String],
    field_name: &str,
) -> Result<Vec<Arc<dyn ArchiveFormat>>, GraphError> {
    if requested.is_empty() {
        return Err(GraphError::invalid_param(
            id,
            format!("{field_name} must not be empty"),
        ));
    }
    requested
        .iter()
        .map(|fmt_id| {
            archives.get(fmt_id).cloned().ok_or_else(|| {
                GraphError::invalid_param(
                    id,
                    format!(
                        "unknown or disabled archive format '{fmt_id}' (registered: {})",
                        archives.format_ids().join(", ")
                    ),
                )
            })
        })
        .collect()
}

fn build_password_list(
    id: &str,
    single: Option<&str>,
    pool: &[String],
    password_file: Option<&str>,
    home_dir: Option<&Path>,
) -> Result<PasswordList, GraphError> {
    let mut all: Vec<String> = Vec::new();
    if let Some(pw) = single
        && !pw.is_empty()
    {
        all.push(pw.to_string());
    }
    all.extend(pool.iter().cloned());
    if let Some(pf) = password_file {
        let trimmed = pf.trim();
        if !trimmed.is_empty() {
            let resolved = resolve_password_file_path(trimmed, home_dir);
            let (lines, _hash) =
                load_password_file(&resolved).map_err(|e| GraphError::invalid_param(id, e))?;
            all.extend(lines);
        }
    }
    Ok(PasswordList::new(all))
}

/// Register the fused `"unpack"` operator factory backed by `archives` into `registry`.
pub fn register(registry: &mut GraphRegistry, archives: ArchiveRegistry) {
    register_with_home(registry, archives, None);
}

/// Register the fused `"unpack"` operator factory with an optional `<home>` base directory for
/// resolving relative `password_file` paths deterministically (avoiding daemon CWD drift).
pub fn register_with_home(
    registry: &mut GraphRegistry,
    archives: ArchiveRegistry,
    home_dir: Option<PathBuf>,
) {
    let mut format_infos: Vec<ArchiveFormatInfo> = archives
        .all_formats()
        .into_iter()
        .map(|f| {
            let params = f
                .format_option_specs()
                .into_iter()
                .map(|spec| {
                    if spec.choices.is_empty() {
                        let p = ParamDescriptor::string(spec.key, spec.label)
                            .description(spec.description);
                        if spec.default.is_empty() {
                            p
                        } else {
                            p.default_str(spec.default)
                        }
                    } else {
                        let choices = spec
                            .choices
                            .into_iter()
                            .map(|c| ParamOption::new(c.value, c.label))
                            .collect();
                        ParamDescriptor::enum_param(spec.key, spec.label, spec.default, choices)
                            .description(spec.description)
                    }
                })
                .collect();
            ArchiveFormatInfo {
                id: f.id().to_string(),
                display_name: Some(f.display_name().to_string()),
                default_suffixes: f.default_suffixes(),
                default_enabled: f.default_enabled(),
                params,
            }
        })
        .collect();
    // Show built-in default formats (zip/7z/rar) first, then opt-in script presets alphabetically.
    format_infos.sort_by(|a, b| {
        b.default_enabled
            .cmp(&a.default_enabled)
            .then_with(|| a.id.cmp(&b.id))
    });
    let format_options: Vec<ParamOption> = format_infos
        .iter()
        .map(|f| {
            let sufs = f.default_suffixes.join(", ");
            let label = if f.default_enabled {
                if sufs.is_empty() {
                    f.id.clone()
                } else {
                    format!("{} ({sufs})", f.id)
                }
            } else {
                let title = f.display_name.as_deref().unwrap_or(&f.id);
                if sufs.is_empty() {
                    format!("{title} [preset]")
                } else {
                    format!("{title} ({sufs}) [preset]")
                }
            };
            ParamOption::new(&f.id, label)
        })
        .collect();
    let format_placeholder = format_infos
        .iter()
        .filter(|f| f.default_enabled)
        .map(|f| f.id.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    registry.register_archive_formats(format_infos);

    registry
        .register_parsed_node(
            "unpack",
            move |id, mut p: UnpackParams| {
                let formats = match &p.formats {
                    Some(requested) => resolve_formats(id, &archives, requested, "unpack.formats")?,
                    None => {
                        let defaults = archives.default_formats();
                        if defaults.is_empty() {
                            return Err(GraphError::invalid_param(
                                id,
                                "no default archive formats are registered in ArchiveRegistry",
                            ));
                        }
                        defaults
                    }
                };

                if let Some(sufs) = &p.suffixes
                    && (sufs.is_empty() || sufs.iter().any(String::is_empty))
                {
                    return Err(GraphError::invalid_param(
                        id,
                        "unpack.suffixes must contain non-empty suffix strings",
                    ));
                }

                let encoding = CharsetPolicy::parse(&p.encoding)
                    .map_err(|e| GraphError::invalid_param(id, e.to_string()))?;
                let passwords = build_password_list(
                    id,
                    p.password.as_deref(),
                    &p.passwords,
                    p.password_file.as_deref(),
                    home_dir.as_deref(),
                )?;
                let toc_budget =
                    parse_opt_size(id, p.toc_budget.as_deref(), DEFAULT_TOC_BUDGET as u64)? as usize;
                let decode_budget =
                    parse_opt_size(id, p.decode_budget.as_deref(), DEFAULT_DECODE_BUDGET as u64)?
                        as usize;
                let memory_limit_bytes =
                    parse_opt_size(id, p.memory_limit.as_deref(), DEFAULT_DECODE_MEMORY_LIMIT)?;
                if p.solid_order_grace_ms > MAX_SOLID_ORDER_GRACE_MS {
                    return Err(GraphError::invalid_param(
                        id,
                        format!(
                            "unpack.solid_order_grace_ms must be <= {MAX_SOLID_ORDER_GRACE_MS} ms"
                        ),
                    ));
                }

                let raw_format_options = std::mem::take(&mut p.format_options);
                let format_options = parse_and_validate_format_options(
                    id,
                    &archives,
                    raw_format_options,
                    "format_options",
                )?;

                let raw_rules = std::mem::take(&mut p.rules);
                let mut rules = Vec::with_capacity(raw_rules.len());
                for (idx, r) in raw_rules.into_iter().enumerate() {
                    let matcher = PathMatcherSpec::from_parts(
                        r.match_globs.into_vec(),
                        r.regex.into_vec(),
                        r.case_sensitive,
                    );
                    matcher
                        .validate()
                        .map_err(|e| GraphError::invalid_param(id, format!("rules[{idx}]: {e}")))?;

                    let r_formats = match &r.formats {
                        Some(req) => Some(Arc::from(resolve_formats(
                            id,
                            &archives,
                            req,
                            &format!("rules[{idx}].formats"),
                        )?)),
                        None => None,
                    };
                    let r_suffixes = match r.suffixes {
                        Some(sufs) => {
                            if sufs.is_empty() || sufs.iter().any(String::is_empty) {
                                return Err(GraphError::invalid_param(
                                    id,
                                    format!(
                                        "rules[{idx}].suffixes must contain non-empty suffix strings"
                                    ),
                                ));
                            }
                            Some(Arc::from(
                                sufs.into_iter().map(Arc::<str>::from).collect::<Vec<_>>(),
                            ))
                        }
                        None => None,
                    };
                    let r_encoding = match r.encoding {
                        Some(enc) => Some(
                            CharsetPolicy::parse(&enc)
                                .map_err(|e| GraphError::invalid_param(id, e.to_string()))?,
                        ),
                        None => None,
                    };
                    let has_pw_override =
                        r.password.is_some() || r.passwords.is_some() || r.password_file.is_some();
                    let r_passwords = if has_pw_override {
                        Some(build_password_list(
                            id,
                            r.password.as_deref(),
                            r.passwords.as_deref().unwrap_or(&[]),
                            r.password_file.as_deref(),
                            home_dir.as_deref(),
                        )?)
                    } else {
                        None
                    };

                    let r_format_options = if r.format_options.is_empty() {
                        None
                    } else {
                        Some(parse_and_validate_format_options(
                            id,
                            &archives,
                            r.format_options,
                            &format!("rules[{idx}].format_options"),
                        )?)
                    };

                    rules.push(PathRule {
                        matcher,
                        patch: UnpackPolicyPatch {
                            enabled: r.enabled,
                            formats: r_formats,
                            suffixes: r_suffixes,
                            match_case: r.match_case,
                            recursive: r.recursive,
                            detect_mode: r.detect,
                            duplicate_policy: r.duplicate_entry,
                            encoding: r_encoding,
                            passwords: r_passwords,
                            format_options: r_format_options,
                        },
                    });
                }

                let wiring = NodeWiring::single(&p.input);
                Ok((
                    wiring,
                    ParsedUnpack {
                        params: p,
                        formats,
                        encoding,
                        passwords,
                        format_options,
                        rules,
                        toc_budget,
                        decode_budget,
                        memory_limit_bytes,
                    },
                ))
            },
            |ctx, parsed| {
                let p = parsed.params;
                let pool = ctx.registry.get_or_init_observable(ctx.node_id, || {
                    ArchivePool::new(parsed.toc_budget, parsed.decode_budget)
                });
                let mut node = UnpackNode::new(
                    ctx.input(&p.input)?,
                    parsed.formats,
                    pool,
                    scope_tag_for(ctx.node_id),
                )
                .with_enabled(p.enabled)
                .with_match_case(p.match_case)
                .with_recursive(p.recursive)
                .with_detect_mode(p.detect)
                .with_duplicate_policy(p.duplicate_entry)
                .with_encoding(parsed.encoding)
                .with_passwords(parsed.passwords)
                .with_memory_limit_bytes(parsed.memory_limit_bytes)
                .with_solid_order_grace(Duration::from_millis(p.solid_order_grace_ms));
                if !parsed.format_options.is_empty() {
                    node = node.with_format_options(parsed.format_options);
                }
                if let Some(sufs) = p.suffixes {
                    node = node.with_suffixes(sufs);
                }
                if !parsed.rules.is_empty() {
                    node = node
                        .with_rules(parsed.rules)
                        .map_err(|e| GraphError::invalid_param(ctx.node_id, e))?;
                }
                Ok(Arc::new(node))
            },
        )
        .describe_node(
            NodeDescriptor::new(
                "unpack",
                "Archive Unpack",
                NodeCategory::Operator,
                PortModel::Single,
                "Expose ZIP, 7z, or RAR archives as virtual directories.",
            )
            .params(vec![
                ParamDescriptor::string_list("formats", "Formats")
                    .placeholder(if format_placeholder.is_empty() {
                        "zip, 7z, rar".to_string()
                    } else {
                        format_placeholder
                    })
                    .description(
                        "Leave empty for built-in formats (zip, 7z, rar). Select script presets explicitly to include them.",
                    )
                    .options(format_options),
                ParamDescriptor::boolean("recursive", "Unpack nested archives", true)
                    .description("Recursively expose archives stored inside other archives."),
                ParamDescriptor::enum_param(
                    "detect",
                    "Detection mode",
                    "suffix",
                    vec![
                        ParamOption::new("suffix", "By suffix (fast)"),
                        ParamOption::new("magic", "By file header (magic)"),
                    ],
                ),
                ParamDescriptor::string("password", "Password")
                    .secret()
                    .placeholder("${env:ARCHIVE_PASS}")
                    .description("Optional primary archive decryption password."),
                ParamDescriptor::string_list("passwords", "Password pool")
                    .advanced()
                    .placeholder("pass1, pass2")
                    .description("Candidate passwords probed on demand for encrypted 7z/RAR archives (cached per archive)."),
                ParamDescriptor::string("password_file", "Password file")
                    .advanced()
                    .placeholder("keys/passwords.txt")
                    .description("Optional newline-delimited password pool file (relative paths resolve under <home>)."),
                ParamDescriptor::boolean("enabled", "Enabled by default", true)
                    .advanced()
                    .description("Unpack by default; set false to only unpack paths matched by [[nodes.<id>.rules]]."),
                ParamDescriptor::string("encoding", "Filename encoding")
                    .default_str("auto")
                    .placeholder("auto")
                    .description("Legacy non-UTF-8 entry name decoding ('auto' or codepage name).")
                    .options(vec![
                        ParamOption::new("auto", "Auto-detect (0x5C-safe CJK & OEM)"),
                        ParamOption::new("utf-8", "UTF-8 (strict)"),
                        ParamOption::new("cp932", "CP932 / Shift-JIS (Japanese)"),
                        ParamOption::new("gbk", "GBK / GB18030 (Simplified Chinese)"),
                        ParamOption::new("big5", "Big5 / CP950 (Traditional Chinese)"),
                        ParamOption::new("cp949", "CP949 / EUC-KR (Korean)"),
                        ParamOption::new("cp1252", "CP1252 / Latin-1 (Western European)"),
                        ParamOption::new("cp1251", "CP1251 (Cyrillic)"),
                        ParamOption::new("cp437", "CP437 (DOS OEM)"),
                    ]),
                ParamDescriptor::string_list("suffixes", "Override file suffixes")
                    .advanced()
                    .placeholder(".pak, .zip")
                    .description("Override default archive filename suffixes (only used in suffix detection mode)."),
                ParamDescriptor::boolean("match_case", "Case-sensitive suffix", false)
                    .advanced(),
                duplicate_entry_param_descriptor().advanced(),
                ParamDescriptor::byte_size("toc_budget", "TOC budget")
                    .advanced()
                    .default_str("64 MiB")
                    .placeholder("64 MiB"),
                ParamDescriptor::byte_size("decode_budget", "Decode budget")
                    .advanced()
                    .default_str("128 MiB")
                    .placeholder("128 MiB"),
                ParamDescriptor::byte_size("memory_limit", "Memory limit")
                    .advanced()
                    .default_str("256 MiB")
                    .placeholder("256 MiB"),
                ParamDescriptor::integer("solid_order_grace_ms", "Solid read coalesce grace (ms)")
                    .advanced()
                    .default_int(DEFAULT_SOLID_ORDER_GRACE_MS as i64)
                    .placeholder("3")
                    .description(
                        "Coalescing window (ms) for out-of-order overlapped reads on solid 7z/RAR streams (0 disables).",
                    ),
            ]),
        );
}
