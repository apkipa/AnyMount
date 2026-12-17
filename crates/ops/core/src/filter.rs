use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BasicAttrPatch, BlobPlan, Capabilities, CaseSemantics, CreateDisposition, DeleteKind, FsNode,
    IoCtx, MaybeAsync, MutableBlobHandle, NodeMeta, PathMatcher, PathMatcherSpec, PathRule,
    VfsError, VfsErrorKind, VfsPathRef, VfsResult, VolumeSpace,
};

fn escape_glob_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Per-rule allow/deny action evaluated in declaration order by [`FilterNode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilterRulePatch {
    pub allow: bool,
}

/// Complete declarative configuration for [`FilterNode`].
///
/// Shares the exact same `.gitignore`-style [`PathMatcher`] syntax as other AnyMount operators:
/// - `literal_separator(true)` everywhere (`*` stays within a directory; `**` crosses directories);
/// - Leading `/` anchors to VFS root (`/README.txt` matches only root, never `/sub/README.txt`);
/// - Bare patterns without `/` match a filename segment at any depth (`*.tmp`, `Thumbs.db`);
/// - Trailing `/` matches a directory and its subtree (`/Music/` -> `Music` and `Music/**`);
/// - Regex patterns match full leading-slash canonical paths (`/dir/file.ext`);
/// - Rules apply uniformly to paths across all VFS operations (`lookup`, `list`, `open_read`,
///   `open_mutable`, `create_dir`, `delete`, `rename`, `set_basic_attrs`).
#[derive(Debug, Clone, Default)]
pub struct FilterRules {
    /// Default visibility when using ordered `rules` (`None` defaults to `true`).
    pub default_allow: Option<bool>,
    /// Ordered cascading path rules (`allow = true/false`, later matching rules win).
    pub rules: Vec<PathRule<FilterRulePatch>>,
    pub exclude_names: Vec<String>,
    pub exclude_suffixes: Vec<String>,
    pub exclude_globs: Vec<String>,
    pub include_globs: Vec<String>,
    pub exclude_regex: Vec<String>,
    pub include_regex: Vec<String>,
    pub ignore_os_junk: bool,
    /// `None` inherits upstream [`CaseSemantics`].
    pub case_sensitive: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathDecision {
    /// Path is completely hidden across every VFS operation.
    Deny,
    /// Path itself matches the filter (visible whether file or directory).
    Allow,
    /// Path is a reachable ancestor directory of an allowed pattern (visible ONLY if directory;
    /// hidden files at this path return `NotFound` across all verbs).
    DirOnly,
}

impl PathDecision {
    fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::Deny, _) | (_, Self::Deny) => Self::Deny,
            (Self::Allow, Self::Allow) => Self::Allow,
            _ => Self::DirOnly,
        }
    }
}

/// Extracts root-anchored ancestor directory prefixes from a single glob pattern so directories
/// leading to an allowed target remain traversable without exposing unrelated siblings.
fn collect_dir_prefixes_for_glob(raw: &str, prefixes: &mut Vec<String>, allow_any_dir: &mut bool) {
    if *allow_any_dir {
        return;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let anchored = trimmed.starts_with('/');
    let stripped = trimmed.trim_start_matches('/');
    if stripped.is_empty() {
        return;
    }
    if stripped == "**" {
        *allow_any_dir = true;
        return;
    }
    let body = if let Some(without_slash) = stripped.strip_suffix('/') {
        let dir = without_slash.trim_end_matches('/');
        if dir.is_empty() {
            return;
        }
        if !anchored && !dir.contains('/') {
            *allow_any_dir = true;
            return;
        }
        dir
    } else if !anchored && !stripped.contains('/') {
        *allow_any_dir = true;
        return;
    } else {
        stripped
    };

    // Split on top-level `/` outside `{...}`, `[...]`, and `\` escapes (aligned with globset).
    let mut segs: Vec<&str> = Vec::new();
    let mut seg_start = 0usize;
    let mut brace_depth = 0usize;
    let mut in_bracket = false;
    let mut bracket_first = false;
    let mut bracket_negated_allowed = false;
    let mut in_posix_class = false;
    let mut escaped = false;
    let mut hit_complex_slash = false;

    let mut iter = body.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if in_bracket {
            if in_posix_class {
                if ch == ':' && iter.peek().is_some_and(|&(_, next)| next == ']') {
                    iter.next();
                    in_posix_class = false;
                } else if ch == '/' {
                    hit_complex_slash = true;
                    break;
                }
                continue;
            }
            if bracket_negated_allowed && matches!(ch, '!' | '^') {
                bracket_negated_allowed = false;
                continue;
            }
            bracket_negated_allowed = false;
            match ch {
                '/' => {
                    hit_complex_slash = true;
                    break;
                }
                ']' if !bracket_first => {
                    in_bracket = false;
                }
                '[' if iter.peek().is_some_and(|&(_, next)| next == ':') => {
                    iter.next();
                    in_posix_class = true;
                    bracket_first = false;
                }
                _ => {
                    bracket_first = false;
                }
            }
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '[' => {
                in_bracket = true;
                bracket_first = true;
                bracket_negated_allowed = true;
            }
            '{' => brace_depth += 1,
            '}' if brace_depth > 0 => brace_depth -= 1,
            '/' => {
                if brace_depth > 0 {
                    hit_complex_slash = true;
                    break;
                }
                let seg = &body[seg_start..idx];
                if !seg.is_empty() {
                    segs.push(seg);
                }
                seg_start = idx + 1;
            }
            _ => {}
        }
    }
    if !hit_complex_slash {
        let tail = &body[seg_start..];
        if !tail.is_empty() {
            segs.push(tail);
        }
    }

    let prefix_count = if hit_complex_slash {
        segs.len()
    } else {
        segs.len().saturating_sub(1)
    };

    let mut cur = String::new();
    for seg in &segs[..prefix_count] {
        if *seg == "**" {
            if cur.is_empty() {
                *allow_any_dir = true;
            } else {
                prefixes.push(format!("{cur}/**"));
            }
            return;
        }
        cur.push('/');
        cur.push_str(seg);
        prefixes.push(cur.clone());
    }

    if hit_complex_slash {
        if cur.is_empty() {
            *allow_any_dir = true;
        } else {
            prefixes.push(format!("{cur}/**"));
        }
    }
}

fn compile_dir_prefixes(
    globs: &[String],
    regexes: &[String],
    case_sensitive: bool,
) -> Result<(Option<PathMatcher>, bool), String> {
    if !regexes.is_empty() {
        return Ok((None, true));
    }
    let mut prefixes = Vec::new();
    let mut allow_any_dir = false;
    for g in globs {
        collect_dir_prefixes_for_glob(g, &mut prefixes, &mut allow_any_dir);
        if allow_any_dir {
            return Ok((None, true));
        }
    }
    if prefixes.is_empty() {
        return Ok((None, false));
    }
    let spec = PathMatcherSpec::from_parts(prefixes, Vec::new(), Some(case_sensitive));
    let matcher = PathMatcher::compile(&spec, case_sensitive)
        .map_err(|e| format!("invalid filter directory prefix matcher: {e}"))?;
    Ok((Some(matcher), false))
}

#[derive(Debug)]
struct CompiledFilterRule {
    matcher: PathMatcher,
    allow: bool,
    dir_prefixes: Option<PathMatcher>,
    allow_any_dir: bool,
}

impl CompiledFilterRule {
    fn matches_dir_prefix(&self, path: VfsPathRef<'_>) -> bool {
        self.allow_any_dir
            || self
                .dir_prefixes
                .as_ref()
                .is_some_and(|m| m.is_match(path))
    }

    fn matches_or_ancestor(&self, path: VfsPathRef<'_>) -> bool {
        self.matcher.is_match(path)
            || path
                .ancestors_top_down()
                .any(|anc| self.matcher.is_match(anc))
    }
}

#[derive(Debug)]
struct RuleLayer {
    default_allow: bool,
    rules: Vec<CompiledFilterRule>,
}

impl RuleLayer {
    fn evaluate(&self, path: VfsPathRef<'_>) -> PathDecision {
        if path.is_root() {
            return PathDecision::Allow;
        }
        let mut decision = if self.default_allow {
            PathDecision::Allow
        } else {
            PathDecision::Deny
        };
        for rule in &self.rules {
            if rule.allow {
                if rule.matcher.is_match(path) {
                    decision = PathDecision::Allow;
                } else if decision == PathDecision::Deny && rule.matches_dir_prefix(path) {
                    decision = PathDecision::DirOnly;
                }
            } else if rule.matches_or_ancestor(path) {
                decision = PathDecision::Deny;
            }
        }
        decision
    }
}

#[derive(Debug)]
struct CompiledFilter {
    layers: Vec<RuleLayer>,
    rule_count: usize,
}

impl CompiledFilter {
    fn compile(rules: &FilterRules, default_case_sensitive: bool) -> Result<Self, String> {
        let cs = rules.case_sensitive.unwrap_or(default_case_sensitive);
        let mut rule_count = 0usize;

        let mut exclude_globs = Vec::new();
        for name in &rules.exclude_names {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            exclude_globs.push(escape_glob_literal(trimmed));
            rule_count += 1;
        }
        if rules.ignore_os_junk {
            for junk in [".DS_Store", "Thumbs.db", "desktop.ini", "._*"] {
                exclude_globs.push(junk.to_string());
                rule_count += 1;
            }
        }
        for suf in &rules.exclude_suffixes {
            let trimmed = suf.trim();
            if trimmed.is_empty() {
                continue;
            }
            exclude_globs.push(format!("*{}", escape_glob_literal(trimmed)));
            rule_count += 1;
        }
        for raw in &rules.exclude_globs {
            if raw.trim().is_empty() {
                continue;
            }
            exclude_globs.push(raw.clone());
            rule_count += 1;
        }
        let exclude_regex: Vec<String> = rules
            .exclude_regex
            .iter()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect();
        rule_count += exclude_regex.len();

        let exclude_spec = PathMatcherSpec::from_parts(exclude_globs, exclude_regex, Some(cs));
        let exclude_rule = if exclude_spec.is_empty() {
            None
        } else {
            let matcher = PathMatcher::compile(&exclude_spec, cs)
                .map_err(|e| format!("invalid filter exclude rule: {e}"))?;
            Some(CompiledFilterRule {
                matcher,
                allow: false,
                dir_prefixes: None,
                allow_any_dir: false,
            })
        };

        let include_globs: Vec<String> = rules
            .include_globs
            .iter()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect();
        let include_regex: Vec<String> = rules
            .include_regex
            .iter()
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .collect();
        rule_count += include_globs.len() + include_regex.len();

        let mut layers = Vec::with_capacity(2);
        if !include_globs.is_empty() || !include_regex.is_empty() {
            let include_spec =
                PathMatcherSpec::from_parts(include_globs.clone(), include_regex.clone(), Some(cs));
            let matcher = PathMatcher::compile(&include_spec, cs)
                .map_err(|e| format!("invalid filter include rule: {e}"))?;
            let (dir_prefixes, allow_any_dir) =
                compile_dir_prefixes(&include_globs, &include_regex, cs)?;
            layers.push(RuleLayer {
                default_allow: false,
                rules: vec![CompiledFilterRule {
                    matcher,
                    allow: true,
                    dir_prefixes,
                    allow_any_dir,
                }],
            });
        }

        if !rules.rules.is_empty() || rules.default_allow.is_some() {
            rule_count += rules.rules.len();
            let mut compiled_rules = Vec::with_capacity(rules.rules.len() + 1);
            for (idx, rule) in rules.rules.iter().enumerate() {
                let matcher = PathMatcher::compile(&rule.matcher, cs)
                    .map_err(|e| format!("invalid filter rule[{idx}]: {e}"))?;
                let rule_cs = rule.matcher.case_sensitive.unwrap_or(cs);
                let (dir_prefixes, allow_any_dir) = if rule.patch.allow {
                    compile_dir_prefixes(&rule.matcher.globs, &rule.matcher.regexes, rule_cs)?
                } else {
                    (None, false)
                };
                compiled_rules.push(CompiledFilterRule {
                    matcher,
                    allow: rule.patch.allow,
                    dir_prefixes,
                    allow_any_dir,
                });
            }
            layers.push(RuleLayer {
                default_allow: rules.default_allow.unwrap_or(true),
                rules: compiled_rules,
            });
        }

        if let Some(ex) = exclude_rule {
            if let Some(last) = layers.last_mut() {
                last.rules.push(ex);
            } else {
                layers.push(RuleLayer {
                    default_allow: true,
                    rules: vec![ex],
                });
            }
        }

        Ok(Self { layers, rule_count })
    }

    fn classify(&self, path: VfsPathRef<'_>) -> PathDecision {
        if path.is_root() || self.layers.is_empty() {
            return PathDecision::Allow;
        }
        let mut decision = PathDecision::Allow;
        for layer in &self.layers {
            decision = decision.intersect(layer.evaluate(path));
            if decision == PathDecision::Deny {
                return PathDecision::Deny;
            }
        }
        decision
    }
}

/// Declarative path filter operator powered by [`PathMatcher`] / [`PathRule`].
/// Never pushes `limit` to upstream so filtered-out items never cause false-empty results.
#[derive(Clone)]
pub struct FilterNode {
    upstream: Arc<dyn FsNode>,
    compiled: Arc<CompiledFilter>,
}

impl fmt::Debug for FilterNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilterNode")
            .field("rule_count", &self.compiled.rule_count)
            .finish()
    }
}

impl FilterNode {
    pub fn new(
        upstream: Arc<dyn FsNode>,
        exclude_names: Vec<String>,
        exclude_suffixes: Vec<String>,
        ignore_os_junk: bool,
        case_sensitive: bool,
    ) -> Self {
        Self::try_from_rules(
            upstream,
            FilterRules {
                exclude_names,
                exclude_suffixes,
                ignore_os_junk,
                case_sensitive: Some(case_sensitive),
                ..Default::default()
            },
        )
        .expect("escaped literal filter rules always compile")
    }

    pub fn validate_rules(rules: &FilterRules) -> Result<(), String> {
        CompiledFilter::compile(rules, false).map(|_| ())
    }

    pub fn try_from_rules(upstream: Arc<dyn FsNode>, rules: FilterRules) -> Result<Self, String> {
        let default_cs = matches!(
            upstream.capabilities().case_semantics,
            CaseSemantics::CaseSensitive
        );
        let compiled = CompiledFilter::compile(&rules, default_cs)?;
        Ok(Self {
            upstream,
            compiled: Arc::new(compiled),
        })
    }

    fn classify(&self, path: VfsPathRef<'_>) -> PathDecision {
        self.compiled.classify(path)
    }

    /// Runs `on_dir` only after confirming `path` is an existing directory in `upstream`.
    /// Hidden files at a `DirOnly` path return `NotFound` without invoking `on_dir`.
    fn require_visible_dir<T, F>(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        on_dir: F,
    ) -> MaybeAsync<VfsResult<T>>
    where
        T: Send + 'static,
        F: FnOnce(Arc<dyn FsNode>, IoCtx, anymount_core::VfsPath) -> MaybeAsync<VfsResult<T>>
            + Send
            + 'static,
    {
        let upstream = Arc::clone(&self.upstream);
        let ctx_owned = ctx.clone();
        let path_owned = path.to_owned_path();
        self.upstream.lookup(ctx, path).and_then(move |res| match res {
            Ok(meta) if meta.is_dir() => on_dir(upstream, ctx_owned, path_owned),
            Ok(_) => MaybeAsync::ready(Err(VfsError::not_found(format!(
                "filtered out: {path_owned}"
            )))),
            Err(e) => MaybeAsync::ready(Err(e)),
        })
    }
}

impl FsNode for FilterNode {
    fn capabilities(&self) -> Capabilities {
        self.upstream.capabilities()
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        match self.classify(path) {
            PathDecision::Deny => {
                MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))))
            }
            PathDecision::Allow => self.upstream.lookup(ctx, path),
            PathDecision::DirOnly => {
                let path_owned = path.to_owned_path();
                self.upstream.lookup(ctx, path).map(move |res| match res {
                    Ok(meta) if meta.is_dir() => Ok(meta),
                    Ok(_) => Err(VfsError::not_found(format!("filtered out: {path_owned}"))),
                    Err(e) => Err(e),
                })
            }
        }
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        let decision = self.classify(path);
        if decision == PathDecision::Deny {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        let cap = limit.unwrap_or(usize::MAX);
        let this = self.clone();
        let parent = path.to_owned_path();
        // Never push `limit` past filter!
        self.upstream.list(ctx, path, None).map(move |res| match res {
            Ok(v) => Ok(v
                .into_iter()
                .filter(|m| {
                    parent
                        .join_segment(&m.canonical_name)
                        .ok()
                        .is_some_and(|cp| match this.classify(cp.as_ref()) {
                            PathDecision::Allow => true,
                            PathDecision::DirOnly => m.is_dir(),
                            PathDecision::Deny => false,
                        })
                })
                .take(cap)
                .collect()),
            Err(e) if decision == PathDecision::DirOnly && e.kind() == VfsErrorKind::NotADirectory => {
                Err(VfsError::not_found(format!("filtered out: {parent}")))
            }
            Err(e) => Err(e),
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        match self.classify(path) {
            PathDecision::Deny => {
                MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))))
            }
            PathDecision::Allow => self.upstream.open_read(ctx, path),
            PathDecision::DirOnly => {
                let path_owned = path.to_owned_path();
                self.upstream.lookup(ctx, path).map(move |res| match res {
                    Ok(meta) if meta.is_dir() => Err(VfsError::new(
                        VfsErrorKind::IsADirectory,
                        format!("path is a directory: {path_owned}"),
                    )),
                    Ok(_) => Err(VfsError::not_found(format!("filtered out: {path_owned}"))),
                    Err(e) => Err(e),
                })
            }
        }
    }

    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        self.upstream.volume_space_hint(ctx)
    }

    fn open_mutable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        disposition: CreateDisposition,
        read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
        match self.classify(path) {
            PathDecision::Deny => {
                MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))))
            }
            PathDecision::Allow => {
                self.upstream
                    .open_mutable(ctx, path, disposition, read_access)
            }
            PathDecision::DirOnly => {
                let path_owned = path.to_owned_path();
                self.upstream.lookup(ctx, path).map(move |res| match res {
                    Ok(meta) if meta.is_dir() => Err(VfsError::new(
                        VfsErrorKind::IsADirectory,
                        format!("path is a directory: {path_owned}"),
                    )),
                    Ok(_) => Err(VfsError::not_found(format!("filtered out: {path_owned}"))),
                    Err(e) if e.kind() == VfsErrorKind::NotFound => {
                        Err(VfsError::not_found(format!("filtered out: {path_owned}")))
                    }
                    Err(e) => Err(e),
                })
            }
        }
    }

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if self.classify(path) == PathDecision::Deny {
            return MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))));
        }
        self.upstream.create_dir(ctx, path)
    }

    fn check_deletable(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        match self.classify(path) {
            PathDecision::Deny => {
                MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))))
            }
            PathDecision::Allow => self.upstream.check_deletable(ctx, path, kind),
            PathDecision::DirOnly => self.require_visible_dir(ctx, path, move |up, c, p| {
                up.check_deletable(&c, p.as_ref(), kind)
            }),
        }
    }

    fn delete(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        kind: DeleteKind,
    ) -> MaybeAsync<VfsResult<()>> {
        match self.classify(path) {
            PathDecision::Deny => {
                MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))))
            }
            PathDecision::Allow => self.upstream.delete(ctx, path, kind),
            PathDecision::DirOnly => self.require_visible_dir(ctx, path, move |up, c, p| {
                up.delete(&c, p.as_ref(), kind)
            }),
        }
    }

    fn rename(
        &self,
        ctx: &IoCtx,
        from: VfsPathRef<'_>,
        to: VfsPathRef<'_>,
        replace_if_exists: bool,
    ) -> MaybeAsync<VfsResult<()>> {
        let from_dec = self.classify(from);
        let to_dec = self.classify(to);
        if from_dec == PathDecision::Deny || to_dec == PathDecision::Deny {
            return MaybeAsync::ready(Err(VfsError::not_found(format!(
                "filtered out: {from} -> {to}"
            ))));
        }
        if from_dec == PathDecision::Allow && to_dec == PathDecision::Allow {
            return self.upstream.rename(ctx, from, to, replace_if_exists);
        }
        let to_owned = to.to_owned_path();
        self.require_visible_dir(ctx, from, move |up, c, from_owned| {
            up.rename(&c, from_owned.as_ref(), to_owned.as_ref(), replace_if_exists)
        })
    }

    fn set_basic_attrs(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        patch: BasicAttrPatch,
    ) -> MaybeAsync<VfsResult<()>> {
        match self.classify(path) {
            PathDecision::Deny => {
                MaybeAsync::ready(Err(VfsError::not_found(format!("filtered out: {path}"))))
            }
            PathDecision::Allow => self.upstream.set_basic_attrs(ctx, path, patch),
            PathDecision::DirOnly => self.require_visible_dir(ctx, path, move |up, c, p| {
                up.set_basic_attrs(&c, p.as_ref(), patch)
            }),
        }
    }
}
