//! Shared path matcher (`PathMatcher`) and cascading rule-override engine (`PathRuleSet<P>`).
//!
//! Operators such as `unpack`, `xor`, `unpack_script`, and `wasm` embed a [`PathRuleSet`] so
//! per-path parameters (encoding, formats, magic detection, passwords, XOR keys, transcode
//! plugin options, or `enabled = false` passthrough) vary cleanly inside a single VFS tree
//! without splitting/re-merging directories.
//!
//! ## Matching Semantics
//! - **Case sensitivity**: defaults to inheriting upstream [`CaseSemantics`] (`CaseSensitive` =>
//!   case-sensitive; `CaseInsensitive` / `Mixed` => case-insensitive), avoiding Windows NTFS
//!   `list()` vs `lookup()` divergence. Individual rules may override `case_sensitive`.
//! - **Glob normalization** (`.gitignore`-style with `literal_separator(true)`):
//!   - Bare patterns without any `/` (e.g. `*.docx`, `BGM_*.hca`) match the filename segment at any depth.
//!   - Leading `/` anchors the pattern to the VFS root (e.g. `/README.txt` matches ONLY root
//!     `/README.txt`, never `/sub/README.txt`).
//!   - Patterns containing an interior `/` (e.g. `Archives/**`, `**/Sounds/*.acb`) match the
//!     normalized root-relative path (`*` stays within a single directory; `**` crosses directories).
//!   - Trailing `/` matches the directory itself and its entire subtree (`<dir>` and `<dir>/**`,
//!     root-anchored when leading `/` or interior `/` is present, or any depth for bare `build/`).
//! - **Regex patterns**: matched against the full leading-slash VFS path (e.g. `/Sounds/VO_01.hca`).
//! - **Cascade order**: matching rules apply in declaration order over the node's base policy
//!   (later matching rules override fields set by earlier ones).

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{RegexSet, RegexSetBuilder};

use crate::{CaseSemantics, NodeKey, VfsPathRef};

const DOMAIN_PATH_MATCHER: u64 = 0x5041_5448_4D41_5443; // "PATHMATC"
const DOMAIN_RULE_MATCH: u64 = 0x5255_4C45_4D41_5443; // "RULEMATC"

/// Serde helper allowing a TOML field to accept either a single string (`match = "*.zip"`)
/// or a list of strings (`match = ["*.docx", "*.jar"]`).
#[cfg(feature = "serde")]
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

#[cfg(feature = "serde")]
impl Default for StringOrVec {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

#[cfg(feature = "serde")]
impl StringOrVec {
    pub fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::One(s) => s.trim().is_empty(),
            Self::Many(v) => v.is_empty(),
        }
    }
}

/// Declarative path-matching specification shared across AnyMount operators.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathMatcherSpec {
    pub globs: Vec<String>,
    pub regexes: Vec<String>,
    /// `None` inherits upstream [`CaseSemantics`].
    pub case_sensitive: Option<bool>,
}

impl PathMatcherSpec {
    pub fn from_globs<I, S>(globs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            globs: globs.into_iter().map(Into::into).collect(),
            regexes: Vec::new(),
            case_sensitive: None,
        }
    }

    pub fn from_parts(
        globs: Vec<String>,
        regexes: Vec<String>,
        case_sensitive: Option<bool>,
    ) -> Self {
        Self {
            globs,
            regexes,
            case_sensitive,
        }
    }

    pub fn with_regexes<I, S>(mut self, regexes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.regexes = regexes.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_case_sensitive(mut self, case_sensitive: Option<bool>) -> Self {
        self.case_sensitive = case_sensitive;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.globs.is_empty() && self.regexes.is_empty()
    }

    /// Validates that at least one pattern is present and every glob/regex compiles cleanly.
    pub fn validate(&self) -> Result<(), String> {
        PathMatcher::compile(self, false).map(|_| ())
    }

    /// Stable domain-separated hash of this matcher specification.
    pub fn fingerprint(&self) -> u64 {
        let mut key = NodeKey::ROOT_SEED.derive(DOMAIN_PATH_MATCHER);
        key = key.derive(match self.case_sensitive {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        });
        for g in &self.globs {
            key = key.derive(1).derive_bytes(g.as_bytes());
        }
        for r in &self.regexes {
            key = key.derive(2).derive_bytes(r.as_bytes());
        }
        key.as_u64()
    }
}

enum NormalizedGlob {
    Segment(String),
    Path(String),
    DirTree { dir: String, subtree: String },
}

fn normalize_glob(raw: &str) -> Result<NormalizedGlob, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("rule glob pattern must not be empty".to_string());
    }
    let anchored = trimmed.starts_with('/');
    let stripped = trimmed.trim_start_matches('/');
    if stripped.is_empty() {
        return Err(
            "rule glob pattern '/' has no segments; use '/**' to match all paths".to_string(),
        );
    }
    if stripped == "**" {
        return Ok(NormalizedGlob::Path("**".to_string()));
    }
    if let Some(without_slash) = stripped.strip_suffix('/') {
        let dir = without_slash.trim_end_matches('/');
        if dir.is_empty() {
            return Err(
                "rule glob pattern '/' has no segments; use '/**' to match all paths".to_string(),
            );
        }
        return if anchored || dir.contains('/') {
            Ok(NormalizedGlob::DirTree {
                dir: dir.to_string(),
                subtree: format!("{dir}/**"),
            })
        } else {
            Ok(NormalizedGlob::DirTree {
                dir: format!("**/{dir}"),
                subtree: format!("**/{dir}/**"),
            })
        };
    }
    if anchored || stripped.contains('/') {
        Ok(NormalizedGlob::Path(stripped.to_string()))
    } else {
        Ok(NormalizedGlob::Segment(stripped.to_string()))
    }
}

fn wrap_regex_case(raw: &str, case_sensitive: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("rule regex pattern must not be empty".to_string());
    }
    // Validate user regex standalone first so error messages stay crisp.
    regex::RegexBuilder::new(trimmed)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|e| format!("invalid rule regex '{trimmed}': {e}"))?;
    if case_sensitive {
        Ok(format!("(?-i:{trimmed})"))
    } else {
        Ok(format!("(?i:{trimmed})"))
    }
}

fn build_glob(pat: &str, case_sensitive: bool, err_ctx: &str) -> Result<globset::Glob, String> {
    GlobBuilder::new(pat)
        .case_insensitive(!case_sensitive)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|e| format!("{err_ctx}: {e}"))
}

/// Precompiled single path matcher (segment globs + path globs + full-path regexes).
#[derive(Debug, Clone)]
pub struct PathMatcher {
    seg_globs: Option<GlobSet>,
    path_globs: Option<GlobSet>,
    regexes: Option<RegexSet>,
}

impl PathMatcher {
    pub fn compile(spec: &PathMatcherSpec, default_case_sensitive: bool) -> Result<Self, String> {
        if spec.is_empty() {
            return Err("rule must specify at least one 'match' glob or 'regex' pattern".to_string());
        }
        let cs = spec.case_sensitive.unwrap_or(default_case_sensitive);
        let mut seg_builder = GlobSetBuilder::new();
        let mut path_builder = GlobSetBuilder::new();
        let mut seg_count = 0usize;
        let mut path_count = 0usize;

        for raw in &spec.globs {
            let err_ctx = format!("invalid rule glob '{raw}'");
            match normalize_glob(raw)? {
                NormalizedGlob::Segment(pat) => {
                    seg_builder.add(build_glob(&pat, cs, &err_ctx)?);
                    seg_count += 1;
                }
                NormalizedGlob::Path(pat) => {
                    path_builder.add(build_glob(&pat, cs, &err_ctx)?);
                    path_count += 1;
                }
                NormalizedGlob::DirTree { dir, subtree } => {
                    for pat in [&dir, &subtree] {
                        path_builder.add(build_glob(pat, cs, &err_ctx)?);
                        path_count += 1;
                    }
                }
            }
        }

        let regexes = if spec.regexes.is_empty() {
            None
        } else {
            let mut wrapped = Vec::with_capacity(spec.regexes.len());
            for r in &spec.regexes {
                wrapped.push(wrap_regex_case(r, cs)?);
            }
            Some(
                RegexSetBuilder::new(&wrapped)
                    .build()
                    .map_err(|e| format!("failed to compile rule regex set: {e}"))?,
            )
        };

        let seg_globs = if seg_count > 0 {
            Some(seg_builder.build().map_err(|e| e.to_string())?)
        } else {
            None
        };
        let path_globs = if path_count > 0 {
            Some(path_builder.build().map_err(|e| e.to_string())?)
        } else {
            None
        };

        Ok(Self {
            seg_globs,
            path_globs,
            regexes,
        })
    }

    pub fn is_match(&self, path: VfsPathRef<'_>) -> bool {
        if let Some(seg) = &self.seg_globs
            && let Some(name) = path.file_name()
            && seg.is_match(name)
        {
            return true;
        }
        if let Some(pg) = &self.path_globs
            && !path.is_root()
            && pg.is_match(path.as_str())
        {
            return true;
        }
        if let Some(re) = &self.regexes {
            let full = format!("/{}", path.as_str());
            if re.is_match(&full) {
                return true;
            }
        }
        false
    }
}

/// Trait implemented by operator policies that support cascading per-path overrides.
pub trait MergePolicy: Clone {
    type Patch;

    /// Merges `patch` into `self` (only fields present in `patch` overwrite `self`).
    fn apply_patch(&mut self, patch: &Self::Patch);
}

/// One declarative rule pairing a [`PathMatcherSpec`] with an operator-specific `Patch`.
#[derive(Debug, Clone)]
pub struct PathRule<Patch> {
    pub matcher: PathMatcherSpec,
    pub patch: Patch,
}

/// Result of resolving a path against a [`PathRuleSet`].
#[derive(Debug)]
pub struct ResolvedPolicy<'a, P: Clone> {
    pub policy: Cow<'a, P>,
    /// `0` when no rules matched (pure base policy); deterministic non-zero hash of matched rule
    /// indices otherwise.
    pub match_tag: u64,
}

impl<'a, P: Clone> std::ops::Deref for ResolvedPolicy<'a, P> {
    type Target = P;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.policy.as_ref()
    }
}

impl<'a, P: Clone> AsRef<P> for ResolvedPolicy<'a, P> {
    #[inline]
    fn as_ref(&self) -> &P {
        self.policy.as_ref()
    }
}

struct CompiledRules<Patch> {
    seg_globs: Option<GlobSet>,
    seg_to_rule: Vec<usize>,
    path_globs: Option<GlobSet>,
    path_to_rule: Vec<usize>,
    regexes: Option<RegexSet>,
    regex_to_rule: Vec<usize>,
    patches: Vec<Patch>,
}

/// Precompiled cascading rule engine combining all rule globs and regexes into single DFAs.
///
/// When `rules` is empty, [`Self::resolve`] is a zero-allocation `Option` check returning
/// `Cow::Borrowed(&self.base)`.
pub struct PathRuleSet<P: MergePolicy> {
    base: P,
    compiled: Option<Arc<CompiledRules<P::Patch>>>,
}

impl<P: MergePolicy> Clone for PathRuleSet<P> {
    fn clone(&self) -> Self {
        Self {
            base: self.base.clone(),
            compiled: self.compiled.clone(),
        }
    }
}

impl<P: MergePolicy + fmt::Debug> fmt::Debug for PathRuleSet<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PathRuleSet")
            .field("base", &self.base)
            .field("rule_count", &self.rule_count())
            .finish()
    }
}

impl<P: MergePolicy> PathRuleSet<P> {
    /// Creates a rule set with no override rules (zero hot-path overhead).
    pub fn base_only(base: P) -> Self {
        Self {
            base,
            compiled: None,
        }
    }

    /// Compiles `rules` using `default_case_sensitive` for rules without an explicit override.
    pub fn compile(
        base: P,
        rules: Vec<PathRule<P::Patch>>,
        default_case_sensitive: bool,
    ) -> Result<Self, String> {
        if rules.is_empty() {
            return Ok(Self::base_only(base));
        }

        let mut seg_builder = GlobSetBuilder::new();
        let mut seg_to_rule = Vec::new();
        let mut path_builder = GlobSetBuilder::new();
        let mut path_to_rule = Vec::new();
        let mut wrapped_regexes = Vec::new();
        let mut regex_to_rule = Vec::new();
        let mut patches = Vec::with_capacity(rules.len());

        for (rule_idx, rule) in rules.into_iter().enumerate() {
            if rule.matcher.is_empty() {
                return Err(format!(
                    "rule #{rule_idx} must specify at least one 'match' glob or 'regex' pattern"
                ));
            }
            let cs = rule.matcher.case_sensitive.unwrap_or(default_case_sensitive);
            for raw in &rule.matcher.globs {
                let err_ctx = format!("rule #{rule_idx} invalid glob '{raw}'");
                match normalize_glob(raw)? {
                    NormalizedGlob::Segment(pat) => {
                        seg_builder.add(build_glob(&pat, cs, &err_ctx)?);
                        seg_to_rule.push(rule_idx);
                    }
                    NormalizedGlob::Path(pat) => {
                        path_builder.add(build_glob(&pat, cs, &err_ctx)?);
                        path_to_rule.push(rule_idx);
                    }
                    NormalizedGlob::DirTree { dir, subtree } => {
                        for pat in [&dir, &subtree] {
                            path_builder.add(build_glob(pat, cs, &err_ctx)?);
                            path_to_rule.push(rule_idx);
                        }
                    }
                }
            }
            for raw_re in &rule.matcher.regexes {
                let wrapped = wrap_regex_case(raw_re, cs)
                    .map_err(|e| format!("rule #{rule_idx}: {e}"))?;
                wrapped_regexes.push(wrapped);
                regex_to_rule.push(rule_idx);
            }
            patches.push(rule.patch);
        }

        let seg_globs = if seg_to_rule.is_empty() {
            None
        } else {
            Some(seg_builder.build().map_err(|e| e.to_string())?)
        };
        let path_globs = if path_to_rule.is_empty() {
            None
        } else {
            Some(path_builder.build().map_err(|e| e.to_string())?)
        };
        let regexes = if wrapped_regexes.is_empty() {
            None
        } else {
            Some(
                RegexSetBuilder::new(&wrapped_regexes)
                    .build()
                    .map_err(|e| format!("failed to compile rules regex set: {e}"))?,
            )
        };

        Ok(Self {
            base,
            compiled: Some(Arc::new(CompiledRules {
                seg_globs,
                seg_to_rule,
                path_globs,
                path_to_rule,
                regexes,
                regex_to_rule,
                patches,
            })),
        })
    }

    /// Convenience wrapper deriving `default_case_sensitive` from upstream [`CaseSemantics`].
    ///
    /// Both `CaseInsensitive` and `Mixed` default to case-insensitive matching so Windows NTFS
    /// paths never diverge between `list()` and lowercase `lookup()`.
    pub fn compile_for_semantics(
        base: P,
        rules: Vec<PathRule<P::Patch>>,
        semantics: CaseSemantics,
    ) -> Result<Self, String> {
        let default_cs = matches!(semantics, CaseSemantics::CaseSensitive);
        Self::compile(base, rules, default_cs)
    }

    #[inline]
    pub fn base(&self) -> &P {
        &self.base
    }

    #[inline]
    pub fn base_mut(&mut self) -> &mut P {
        &mut self.base
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.compiled.is_none()
    }

    #[inline]
    pub fn rule_count(&self) -> usize {
        self.compiled.as_ref().map_or(0, |c| c.patches.len())
    }

    /// Returns `true` if any configured rule's patch satisfies `pred`.
    pub fn any_rule(&self, pred: impl Fn(&P::Patch) -> bool) -> bool {
        self.compiled
            .as_ref()
            .is_some_and(|c| c.patches.iter().any(pred))
    }

    /// Resolves the effective cascaded policy for `path`.
    pub fn resolve(&self, path: VfsPathRef<'_>) -> ResolvedPolicy<'_, P> {
        let Some(compiled) = self.compiled.as_ref() else {
            return ResolvedPolicy {
                policy: Cow::Borrowed(&self.base),
                match_tag: 0,
            };
        };

        let mut raw_hits: Vec<usize> = Vec::new();
        let mut matched_rules: Vec<usize> = Vec::new();

        if let Some(seg) = &compiled.seg_globs
            && let Some(name) = path.file_name()
        {
            seg.matches_into(name, &mut raw_hits);
            for &pat_idx in &raw_hits {
                matched_rules.push(compiled.seg_to_rule[pat_idx]);
            }
        }
        if let Some(pg) = &compiled.path_globs
            && !path.is_root()
        {
            raw_hits.clear();
            pg.matches_into(path.as_str(), &mut raw_hits);
            for &pat_idx in &raw_hits {
                matched_rules.push(compiled.path_to_rule[pat_idx]);
            }
        }
        if let Some(re) = &compiled.regexes {
            let full = format!("/{}", path.as_str());
            for pat_idx in re.matches(&full) {
                matched_rules.push(compiled.regex_to_rule[pat_idx]);
            }
        }

        if matched_rules.is_empty() {
            return ResolvedPolicy {
                policy: Cow::Borrowed(&self.base),
                match_tag: 0,
            };
        }

        matched_rules.sort_unstable();
        matched_rules.dedup();

        let mut effective = self.base.clone();
        let mut key = NodeKey::ROOT_SEED.derive(DOMAIN_RULE_MATCH);
        for &rule_idx in &matched_rules {
            effective.apply_patch(&compiled.patches[rule_idx]);
            key = key.derive((rule_idx as u64).wrapping_add(1));
        }

        ResolvedPolicy {
            policy: Cow::Owned(effective),
            match_tag: key.as_u64(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VfsPath;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TestPolicy {
        enabled: bool,
        encoding: String,
        key: Option<String>,
    }

    #[derive(Debug, Clone, Default)]
    struct TestPatch {
        enabled: Option<bool>,
        encoding: Option<String>,
        key: Option<String>,
    }

    impl MergePolicy for TestPolicy {
        type Patch = TestPatch;

        fn apply_patch(&mut self, patch: &Self::Patch) {
            if let Some(e) = patch.enabled {
                self.enabled = e;
            }
            if let Some(ref enc) = patch.encoding {
                self.encoding = enc.clone();
            }
            if let Some(ref k) = patch.key {
                self.key = Some(k.clone());
            }
        }
    }

    #[test]
    fn glob_normalization_literal_separator_and_cascade_merge() {
        let base = TestPolicy {
            enabled: true,
            encoding: "auto".to_string(),
            key: None,
        };
        let rules = vec![
            // Rule 0: directory subtree sets encoding + key
            PathRule {
                matcher: PathMatcherSpec::from_globs(["/Archives/**"]),
                patch: TestPatch {
                    encoding: Some("cp932".to_string()),
                    key: Some("K1".to_string()),
                    ..Default::default()
                },
            },
            // Rule 1: bare filename glob overrides key for VO_* at any depth
            PathRule {
                matcher: PathMatcherSpec::from_globs(["VO_*.hca"]),
                patch: TestPatch {
                    key: Some("K_VO".to_string()),
                    ..Default::default()
                },
            },
            // Rule 2: single-level wildcard must NOT cross directories
            PathRule {
                matcher: PathMatcherSpec::from_globs(["/Games/*/root.zip"]),
                patch: TestPatch {
                    encoding: Some("gbk".to_string()),
                    ..Default::default()
                },
            },
            // Rule 3: trailing slash normalizes to subtree `/**`
            PathRule {
                matcher: PathMatcherSpec::from_globs(["/RawBackups/"]),
                patch: TestPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            },
            // Rule 4: `**/*.docx` matches both root-level and nested `.docx`
            PathRule {
                matcher: PathMatcherSpec::from_globs(["**/*.docx"]),
                patch: TestPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            },
        ];

        // Case-insensitive inheritance (Windows NTFS): lowercase lookup matches `/Archives/**` and `VO_*.hca`!
        let set = PathRuleSet::compile_for_semantics(base, rules, CaseSemantics::CaseInsensitive)
            .expect("compile rules");

        // Unmatched path returns borrowed base with match_tag == 0
        let p_plain = VfsPath::parse_posix("/other/file.zip").unwrap();
        let r_plain = set.resolve(p_plain.as_ref());
        assert!(matches!(r_plain.policy, Cow::Borrowed(_)));
        assert_eq!(r_plain.match_tag, 0);

        // Cascade: Rule 0 sets encoding=cp932 + key=K1, Rule 1 overrides key=K_VO (lowercase path!)
        let p_vo = VfsPath::parse_posix("/archives/sounds/vo_01.hca").unwrap();
        let r_vo = set.resolve(p_vo.as_ref());
        assert_eq!(r_vo.as_ref().encoding, "cp932");
        assert_eq!(r_vo.as_ref().key.as_deref(), Some("K_VO"));
        assert!(r_vo.as_ref().enabled);
        assert_ne!(r_vo.match_tag, 0);

        // literal_separator(true): `/Games/A/root.zip` matches, `/Games/A/sub/root.zip` does NOT!
        let p_shallow = VfsPath::parse_posix("/Games/A/root.zip").unwrap();
        assert_eq!(set.resolve(p_shallow.as_ref()).as_ref().encoding, "gbk");
        let p_deep = VfsPath::parse_posix("/Games/A/sub/root.zip").unwrap();
        assert_eq!(set.resolve(p_deep.as_ref()).as_ref().encoding, "auto");

        // Trailing slash `/RawBackups/` disables subtree
        let p_raw = VfsPath::parse_posix("/RawBackups/sub/a.zip").unwrap();
        assert!(!set.resolve(p_raw.as_ref()).as_ref().enabled);

        // `**/*.docx` matches BOTH root-level `/doc.docx` and nested `/a/b/doc.docx`
        let p_root_docx = VfsPath::parse_posix("/doc.docx").unwrap();
        assert!(!set.resolve(p_root_docx.as_ref()).as_ref().enabled);
        let p_nest_docx = VfsPath::parse_posix("/a/b/doc.docx").unwrap();
        assert!(!set.resolve(p_nest_docx.as_ref()).as_ref().enabled);
    }

    #[test]
    fn mixed_case_sensitivity_and_regex_rules() {
        let base = TestPolicy {
            enabled: true,
            encoding: "auto".to_string(),
            key: None,
        };
        let rules = vec![
            PathRule {
                matcher: PathMatcherSpec::from_globs(["/Exact/**"]).with_case_sensitive(Some(true)),
                patch: TestPatch {
                    key: Some("EXACT".to_string()),
                    ..Default::default()
                },
            },
            PathRule {
                matcher: PathMatcherSpec::default().with_regexes([r"^/batch_\d+/.*\.7z$"]),
                patch: TestPatch {
                    key: Some("REGEX".to_string()),
                    ..Default::default()
                },
            },
        ];

        let set = PathRuleSet::compile_for_semantics(base, rules, CaseSemantics::CaseInsensitive)
            .expect("compile mixed case rules");

        // Explicit `case_sensitive = Some(true)` overrides CaseInsensitive upstream
        assert_eq!(
            set.resolve(VfsPath::parse_posix("/Exact/a.bin").unwrap().as_ref())
                .as_ref()
                .key
                .as_deref(),
            Some("EXACT")
        );
        assert_eq!(
            set.resolve(VfsPath::parse_posix("/exact/a.bin").unwrap().as_ref())
                .as_ref()
                .key
                .as_deref(),
            None
        );

        // Regex inherits CaseInsensitive upstream
        assert_eq!(
            set.resolve(VfsPath::parse_posix("/BATCH_42/test.7Z").unwrap().as_ref())
                .as_ref()
                .key
                .as_deref(),
            Some("REGEX")
        );
    }

    #[test]
    fn leading_slash_anchors_to_root_and_trailing_slash_matches_dir_and_subtree() {
        let root_only =
            PathMatcher::compile(&PathMatcherSpec::from_globs(["/README.txt"]), true).unwrap();
        assert!(root_only.is_match(VfsPath::parse_posix("/README.txt").unwrap().as_ref()));
        assert!(!root_only.is_match(VfsPath::parse_posix("/sub/README.txt").unwrap().as_ref()));

        let root_dir =
            PathMatcher::compile(&PathMatcherSpec::from_globs(["/RawBackups/"]), true).unwrap();
        assert!(root_dir.is_match(VfsPath::parse_posix("/RawBackups").unwrap().as_ref()));
        assert!(root_dir.is_match(VfsPath::parse_posix("/RawBackups/a.zip").unwrap().as_ref()));
        assert!(!root_dir.is_match(VfsPath::parse_posix("/nested/RawBackups").unwrap().as_ref()));

        let any_dir =
            PathMatcher::compile(&PathMatcherSpec::from_globs(["node_modules/"]), true).unwrap();
        assert!(any_dir.is_match(VfsPath::parse_posix("/node_modules").unwrap().as_ref()));
        assert!(any_dir.is_match(VfsPath::parse_posix("/app/node_modules").unwrap().as_ref()));
        assert!(any_dir.is_match(VfsPath::parse_posix("/app/node_modules/pkg/index.js").unwrap().as_ref()));
    }

    #[test]
    fn backslash_escape_works_consistently_on_windows_and_unix() {
        let escaped = PathMatcher::compile(
            &PathMatcherSpec::from_globs([r"\[Album A\].rar", r"a\*b.txt"]),
            false,
        )
        .unwrap();
        assert!(escaped.is_match(
            VfsPath::parse_posix("/music/[Album A].rar")
                .unwrap()
                .as_ref()
        ));
        assert!(!escaped.is_match(VfsPath::parse_posix("/music/A.rar").unwrap().as_ref()));
        assert!(escaped.is_match(VfsPath::parse_posix("/a*b.txt").unwrap().as_ref()));
        assert!(!escaped.is_match(VfsPath::parse_posix("/axxxb.txt").unwrap().as_ref()));

        // PathRuleSet must use the exact same backslash_escape(true) behavior as PathMatcher.
        let set = PathRuleSet::compile(
            TestPolicy {
                enabled: true,
                encoding: "auto".to_string(),
                key: None,
            },
            vec![PathRule {
                matcher: PathMatcherSpec::from_globs([r"/music/\[Album A\]/**"]),
                patch: TestPatch {
                    key: Some("ALBUM".into()),
                    ..Default::default()
                },
            }],
            false,
        )
        .unwrap();
        assert_eq!(
            set.resolve(
                VfsPath::parse_posix("/music/[Album A]/track01.flac")
                    .unwrap()
                    .as_ref()
            )
            .as_ref()
            .key
            .as_deref(),
            Some("ALBUM")
        );
    }
}
