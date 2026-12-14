use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use anymount_core::{
    BlobPlan, Capabilities, CaseSemantics, FsNode, IoCtx, MaybeAsync, Mutability, NodeKey,
    NodeMeta, VfsError, VfsErrorKind, VfsPath, VfsPathRef, VfsResult,
};

pub(crate) const DEFAULT_MAX_SEGMENT_LEN: usize = 255;
pub(crate) const MIN_SEGMENT_LEN: usize = 16;

/// Target platform filename compatibility profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum SanitizeProfile {
    /// Windows Win32 / NTFS rules: `< > : " \ | ? *`, control chars `0x00..=0x1F`,
    /// trailing `.` / ` `, and reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`,
    /// `COM1..=COM9`, `LPT1..=LPT9`).
    #[default]
    Windows,
    /// Strict POSIX rules: control chars `0x00..=0x1F` (`/` and `\0` are already forbidden by `VfsPath`).
    PosixStrict,
}

/// Sanitization encoding strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(rename_all = "snake_case"))]
pub enum SanitizeMode {
    /// Readable Unicode fullwidth lookalike substitution (`:` -> `：`, `?` -> `？`, etc.)
    /// plus deterministic extension-preserving `~<4hex>` disambiguation on collisions.
    /// Keeps clean filenames untouched and guarantees O(1) clean hits and O(1) clean negative lookups.
    #[default]
    Fullwidth,
    /// Strict mathematical `%XX` bijection (`%` -> `%25`, `:` -> `%3A`, etc.).
    /// Zero directory scans ever (pure O(1) string inversion on `lookup`/`open_read`), zero collisions.
    Percent,
}

#[derive(Debug, Clone)]
pub struct NameSanitizerConfig {
    pub profile: SanitizeProfile,
    pub mode: SanitizeMode,
    /// Disambiguate case-colliding sibling names (e.g. `Readme.md` vs `readme.md`)
    /// and present deterministic `CaseInsensitive` lookup semantics.
    pub disambiguate_case: bool,
    /// Maximum UTF-8 byte length and UTF-16 code unit count per path segment (default `255`).
    pub max_segment_len: usize,
}

impl Default for NameSanitizerConfig {
    fn default() -> Self {
        Self {
            profile: SanitizeProfile::Windows,
            mode: SanitizeMode::Fullwidth,
            disambiguate_case: false,
            max_segment_len: DEFAULT_MAX_SEGMENT_LEN,
        }
    }
}

/// Read-only filename sanitization and optional case-collision disambiguation operator.
///
/// Unifies illegal character projection (`name_sanitizer`) and case-collision disambiguation
/// (`case_fold`) into one single-pass/two-pass deterministic directory mapping operator.
#[derive(Clone)]
pub struct NameSanitizerNode {
    upstream: Arc<dyn FsNode>,
    cfg: NameSanitizerConfig,
    scope_tag: u64,
}

impl fmt::Debug for NameSanitizerNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NameSanitizerNode")
            .field("profile", &self.cfg.profile)
            .field("mode", &self.cfg.mode)
            .field("disambiguate_case", &self.cfg.disambiguate_case)
            .field("max_segment_len", &self.cfg.max_segment_len)
            .finish()
    }
}

impl NameSanitizerNode {
    pub fn new(upstream: Arc<dyn FsNode>, mut cfg: NameSanitizerConfig, scope_tag: u64) -> Self {
        cfg.max_segment_len = cfg.max_segment_len.max(MIN_SEGMENT_LEN);
        Self {
            upstream,
            cfg,
            scope_tag,
        }
    }

    fn effective_case_fold(&self) -> bool {
        self.cfg.disambiguate_case
            && self.upstream.capabilities().case_semantics == CaseSemantics::CaseSensitive
    }

    fn map_meta(&self, mut meta: NodeMeta, display_name: Option<Arc<str>>) -> NodeMeta {
        meta.key = meta.key.derive(self.scope_tag);
        if let Some(name) = display_name {
            meta.canonical_name = name;
        }
        meta
    }

    fn classify_fullwidth_path(&self, path: VfsPathRef<'_>, fold_case: bool) -> FullwidthFastPath {
        if fold_case || self.cfg.mode != SanitizeMode::Fullwidth {
            return FullwidthFastPath::NeedsResolve;
        }
        if path
            .segments()
            .any(|s| needs_fullwidth_sanitize(s, self.cfg.profile, self.cfg.max_segment_len))
        {
            return FullwidthFastPath::RejectDirty;
        }
        if path.segments().any(may_be_fullwidth_output) {
            return FullwidthFastPath::NeedsResolve;
        }
        FullwidthFastPath::DirectClean
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FullwidthFastPath {
    RejectDirty,
    DirectClean,
    NeedsResolve,
}

fn decode_percent_path(path: VfsPathRef<'_>, profile: SanitizeProfile) -> VfsResult<(VfsPath, Arc<str>)> {
    let mut orig_path = VfsPath::root();
    let mut last_disp = "";
    for seg in path.segments() {
        let Some(orig_seg) = decode_percent_canonical(seg, profile) else {
            return Err(VfsError::not_found(format!(
                "non-canonical percent-encoded path: {path}"
            )));
        };
        orig_path = orig_path.join_segment(&orig_seg)?;
        last_disp = seg;
    }
    Ok((orig_path, Arc::from(last_disp)))
}

// ---- Character & segment rules ----

fn is_illegal_char(c: char, profile: SanitizeProfile) -> bool {
    if (c as u32) <= 0x1F {
        return true;
    }
    match profile {
        SanitizeProfile::Windows => matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*'),
        SanitizeProfile::PosixStrict => false,
    }
}

fn has_illegal_trailing(s: &str, profile: SanitizeProfile) -> bool {
    match profile {
        SanitizeProfile::Windows => s.ends_with('.') || s.ends_with(' '),
        SanitizeProfile::PosixStrict => false,
    }
}

fn is_windows_reserved_name(s: &str) -> bool {
    let stem = s.split('.').next().unwrap_or(s).trim_end_matches(' ');
    let bytes = stem.as_bytes();
    match bytes.len() {
        3 => {
            stem.eq_ignore_ascii_case("CON")
                || stem.eq_ignore_ascii_case("PRN")
                || stem.eq_ignore_ascii_case("AUX")
                || stem.eq_ignore_ascii_case("NUL")
        }
        4 => {
            let prefix = &stem[..3];
            let last = bytes[3];
            (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
                && (b'1'..=b'9').contains(&last)
        }
        _ => false,
    }
}

fn fits_segment_len(s: &str, max_len: usize) -> bool {
    s.len() <= max_len && s.encode_utf16().count() <= max_len
}

fn needs_fullwidth_sanitize(s: &str, profile: SanitizeProfile, max_len: usize) -> bool {
    if !fits_segment_len(s, max_len) {
        return true;
    }
    if s.chars().any(|c| is_illegal_char(c, profile)) {
        return true;
    }
    if has_illegal_trailing(s, profile) {
        return true;
    }
    if profile == SanitizeProfile::Windows && is_windows_reserved_name(s) {
        return true;
    }
    false
}

fn map_fullwidth_char(c: char, profile: SanitizeProfile) -> char {
    if (c as u32) <= 0x1F {
        return char::from_u32(0x2400 + (c as u32)).unwrap_or('_');
    }
    if profile == SanitizeProfile::Windows {
        match c {
            '<' => '＜',
            '>' => '＞',
            ':' => '：',
            '"' => '＂',
            '\\' => '＼',
            '|' => '｜',
            '?' => '？',
            '*' => '＊',
            other => other,
        }
    } else {
        c
    }
}

fn sanitize_fullwidth_base(raw: &str, profile: SanitizeProfile) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        out.push(map_fullwidth_char(c, profile));
    }

    if profile == SanitizeProfile::Windows {
        // Guard reserved DOS device names (preserve extension, e.g. `CON.txt` -> `CON＿.txt`).
        if is_windows_reserved_name(&out) {
            if let Some(dot) = out.find('.') {
                out.insert(dot, '＿');
            } else {
                out.push('＿');
            }
        }
        // Guard trailing ASCII `.` or ` ` (replacing the last character stops Win32 stripping).
        if out.ends_with('.') {
            out.pop();
            out.push('．');
        } else if out.ends_with(' ') {
            out.pop();
            out.push('␠');
        }
    }

    out
}

/// Returns true iff `seg` contains any character or `~<4hex>` pattern that could have been
/// produced by `SanitizeMode::Fullwidth` sanitization or disambiguation.
fn may_be_fullwidth_output(seg: &str) -> bool {
    if seg.chars().any(|c| {
        matches!(
            c,
            '＜' | '＞' | '：' | '＂' | '＼' | '｜' | '？' | '＊' | '．' | '␠' | '＿'
                | '\u{2400}'..='\u{241F}'
        )
    }) {
        return true;
    }
    has_disambig_tag(seg)
}

fn has_disambig_tag(seg: &str) -> bool {
    let (stem, _) = split_stem_ext(seg);
    let bytes = stem.as_bytes();
    if bytes.len() < 5 {
        return false;
    }
    let tail = &bytes[bytes.len() - 5..];
    tail[0] == b'~' && tail[1..].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn split_stem_ext(s: &str) -> (&str, &str) {
    if let Some(dot) = s.rfind('.')
        && dot > 0
    {
        let ext = &s[dot..];
        if ext.len() <= 16 && !ext[1..].is_empty() {
            return (&s[..dot], ext);
        }
    }
    (s, "")
}

fn fit_with_suffix(stem: &str, suffix: &str, ext: &str, max_len: usize) -> String {
    let fixed_bytes = suffix.len() + ext.len();
    let fixed_u16 = suffix.encode_utf16().count() + ext.encode_utf16().count();
    let avail_bytes = max_len.saturating_sub(fixed_bytes);
    let avail_u16 = max_len.saturating_sub(fixed_u16);

    let mut cut_bytes = 0usize;
    let mut used_u16 = 0usize;
    for (idx, ch) in stem.char_indices() {
        let next_bytes = idx + ch.len_utf8();
        let next_u16 = used_u16 + ch.len_utf16();
        if next_bytes > avail_bytes || next_u16 > avail_u16 {
            break;
        }
        cut_bytes = next_bytes;
        used_u16 = next_u16;
    }

    let mut out = String::with_capacity(cut_bytes + fixed_bytes);
    out.push_str(&stem[..cut_bytes]);
    out.push_str(suffix);
    out.push_str(ext);
    out
}

fn collision_key(name: &str, fold_case: bool) -> String {
    if fold_case {
        name.to_lowercase()
    } else {
        name.to_string()
    }
}

fn disambiguate_name(
    base: &str,
    raw_orig: &str,
    profile: SanitizeProfile,
    max_len: usize,
    used_keys: &HashSet<String>,
    fold_case: bool,
) -> String {
    let (stem, ext) = split_stem_ext(base);
    let base_hash = NodeKey::ROOT_SEED.derive_bytes(raw_orig.as_bytes());

    for attempt in 0u64..65_536 {
        let h = base_hash.derive(attempt).as_u64() & 0xFFFF;
        let suffix = format!("~{h:04x}");
        let mut candidate = fit_with_suffix(stem, &suffix, ext, max_len);
        // Ensure truncation didn't accidentally expose a Windows reserved name or trailing dot/space.
        if profile == SanitizeProfile::Windows
            && (has_illegal_trailing(&candidate, profile) || is_windows_reserved_name(&candidate))
        {
            candidate = sanitize_fullwidth_base(&candidate, profile);
            if !fits_segment_len(&candidate, max_len) {
                let (cs, ce) = split_stem_ext(&candidate);
                candidate = fit_with_suffix(cs, &suffix, ce, max_len);
            }
        }
        let key = collision_key(&candidate, fold_case);
        if !used_keys.contains(&key) {
            return candidate;
        }
    }
    // Unreachable in practice; deterministic fallback.
    fit_with_suffix(stem, "~ffff", ext, max_len)
}

// ---- Strict Bijective Percent Mode ----

fn push_percent_byte(out: &mut String, b: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push('%');
    out.push(HEX[(b >> 4) as usize] as char);
    out.push(HEX[(b & 0x0F) as usize] as char);
}

fn encode_percent(raw: &str, profile: SanitizeProfile) -> String {
    let escape_first = profile == SanitizeProfile::Windows && is_windows_reserved_name(raw);
    let len = raw.len();
    let mut out = String::with_capacity(len);
    for (idx, ch) in raw.char_indices() {
        let is_last = idx + ch.len_utf8() == len;
        let must_escape = ch == '%'
            || is_illegal_char(ch, profile)
            || (idx == 0 && escape_first)
            || (is_last && profile == SanitizeProfile::Windows && (ch == '.' || ch == ' '));
        if must_escape {
            let mut buf = [0u8; 4];
            for &b in ch.encode_utf8(&mut buf).as_bytes() {
                push_percent_byte(&mut out, b);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Strictly canonical percent-decoder: returns `Some(orig)` iff `encoded` is a valid percent-encoded
/// UTF-8 string AND `encode_percent(&orig, profile) == encoded` (preventing alias duplicates).
fn decode_percent_canonical(encoded: &str, profile: SanitizeProfile) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut raw = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = from_hex_digit(bytes[i + 1])?;
            let lo = from_hex_digit(bytes[i + 2])?;
            raw.push((hi << 4) | lo);
            i += 3;
        } else {
            raw.push(bytes[i]);
            i += 1;
        }
    }
    let orig = String::from_utf8(raw).ok()?;
    if encode_percent(&orig, profile) == encoded {
        Some(orig)
    } else {
        None
    }
}

// ---- Deterministic Per-Directory Two-Pass Projection ----

struct DirProjection {
    /// Sanitized entries ready for `list()`.
    entries: Vec<NodeMeta>,
    /// Reverse lookup map: `collision_key(display_name) -> (original_name, display_name)`.
    reverse: HashMap<String, (Arc<str>, Arc<str>)>,
}

fn project_directory(
    mut upstream_entries: Vec<NodeMeta>,
    cfg: &NameSanitizerConfig,
    fold_case: bool,
    scope_tag: u64,
) -> DirProjection {
    // Sort by raw UTF-8 bytes so collision resolution is 100% deterministic regardless of upstream order.
    upstream_entries.sort_by(|a, b| a.canonical_name.as_bytes().cmp(b.canonical_name.as_bytes()));

    let mut used_keys: HashSet<String> = HashSet::with_capacity(upstream_entries.len());
    let mut reverse: HashMap<String, (Arc<str>, Arc<str>)> =
        HashMap::with_capacity(upstream_entries.len());
    let mut out_entries: Vec<NodeMeta> = Vec::with_capacity(upstream_entries.len());

    if cfg.mode == SanitizeMode::Percent && !fold_case {
        for mut meta in upstream_entries {
            let orig = Arc::clone(&meta.canonical_name);
            let disp: Arc<str> = Arc::from(encode_percent(&orig, cfg.profile));
            let key = collision_key(&disp, false);
            reverse.insert(key, (orig, Arc::clone(&disp)));
            meta.key = meta.key.derive(scope_tag);
            meta.canonical_name = disp;
            out_entries.push(meta);
        }
        return DirProjection {
            entries: out_entries,
            reverse,
        };
    }

    // Two-pass deterministic disambiguation:
    // Pass 1: clean entries keep their exact original name whenever their collision key is free.
    let mut deferred: Vec<NodeMeta> = Vec::new();
    for mut meta in upstream_entries {
        let raw = meta.canonical_name.as_ref();
        let clean = match cfg.mode {
            SanitizeMode::Fullwidth => !needs_fullwidth_sanitize(raw, cfg.profile, cfg.max_segment_len),
            SanitizeMode::Percent => {
                encode_percent(raw, cfg.profile) == raw && fits_segment_len(raw, cfg.max_segment_len)
            }
        };
        if clean {
            let ck = collision_key(raw, fold_case);
            if used_keys.insert(ck.clone()) {
                let orig = Arc::clone(&meta.canonical_name);
                reverse.insert(ck, (Arc::clone(&orig), orig));
                meta.key = meta.key.derive(scope_tag);
                out_entries.push(meta);
                continue;
            }
        }
        deferred.push(meta);
    }

    // Pass 2: sanitize dirty / colliding entries and disambiguate any collision cleanly.
    for mut meta in deferred {
        let orig = Arc::clone(&meta.canonical_name);
        let base = match cfg.mode {
            SanitizeMode::Fullwidth => sanitize_fullwidth_base(&orig, cfg.profile),
            SanitizeMode::Percent => encode_percent(&orig, cfg.profile),
        };
        let base_key = collision_key(&base, fold_case);
        let final_name = if fits_segment_len(&base, cfg.max_segment_len) && !used_keys.contains(&base_key) {
            base
        } else {
            disambiguate_name(
                &base,
                &orig,
                cfg.profile,
                cfg.max_segment_len,
                &used_keys,
                fold_case,
            )
        };
        let ck = collision_key(&final_name, fold_case);
        used_keys.insert(ck.clone());
        let disp: Arc<str> = Arc::from(final_name);
        reverse.insert(ck, (orig, Arc::clone(&disp)));
        meta.key = meta.key.derive(scope_tag);
        meta.canonical_name = disp;
        out_entries.push(meta);
    }

    // Return entries sorted by display name for clean directory listings.
    out_entries.sort_by(|a, b| a.canonical_name.as_bytes().cmp(b.canonical_name.as_bytes()));
    DirProjection {
        entries: out_entries,
        reverse,
    }
}

/// Resolves a sanitized virtual path back to `(upstream_path, final_display_name)`.
async fn resolve_upstream_path(
    node: &NameSanitizerNode,
    ctx: &IoCtx,
    path: VfsPathRef<'_>,
) -> VfsResult<(VfsPath, Arc<str>)> {
    if path.is_root() {
        return Ok((VfsPath::root(), Arc::from("")));
    }

    let fold_case = node.effective_case_fold();

    // Pure bijective Percent mode without case folding: O(1) stateless segment inversion!
    if node.cfg.mode == SanitizeMode::Percent && !fold_case {
        return decode_percent_path(path, node.cfg.profile);
    }

    // Slow/general segment-by-segment resolution using deterministic per-directory mapping.
    let mut cur_orig = VfsPath::root();
    let mut last_disp: Arc<str> = Arc::from("");

    for seg in path.segments() {
        ctx.cancel.check()?;

        // When not case-folding, clean segments with no sanitizer trigger can be probed directly in O(1)!
        if !fold_case && !may_be_fullwidth_output(seg) {
            if needs_fullwidth_sanitize(seg, node.cfg.profile, node.cfg.max_segment_len) {
                return Err(VfsError::not_found(format!(
                    "unsanitized segment not exposed by name_sanitizer: {seg}"
                )));
            }
            let next_orig = cur_orig.join_segment(seg)?;
            match node.upstream.lookup(ctx, next_orig.as_ref()).await {
                Ok(_) => {
                    cur_orig = next_orig;
                    last_disp = Arc::from(seg);
                    continue;
                }
                Err(e) if e.kind() == VfsErrorKind::NotFound => {
                    // Clean segment without any trigger marker cannot be a sanitized output -> O(1) NotFound!
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }

        let dir_entries = node.upstream.list(ctx, cur_orig.as_ref(), None).await?;
        let proj = project_directory(dir_entries, &node.cfg, fold_case, node.scope_tag);
        let key = collision_key(seg, fold_case);
        let Some((orig_seg, disp_seg)) = proj.reverse.get(&key) else {
            return Err(VfsError::not_found(format!("path not found: {path}")));
        };
        cur_orig = cur_orig.join_segment(orig_seg)?;
        last_disp = Arc::clone(disp_seg);
    }

    Ok((cur_orig, last_disp))
}

impl FsNode for NameSanitizerNode {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.upstream.capabilities();
        caps.mutability = Mutability::ReadOnly;
        if self.cfg.disambiguate_case {
            caps.case_semantics = CaseSemantics::CaseInsensitive;
        }
        caps
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if path.is_root() {
            let this = self.clone();
            return self
                .upstream
                .lookup(ctx, VfsPathRef::ROOT)
                .map(move |r| r.map(|m| this.map_meta(m, None)));
        }

        let fold_case = self.effective_case_fold();

        // Fast path 1: strict bijective Percent mode (O(1) string inverse, zero list() calls!).
        if self.cfg.mode == SanitizeMode::Percent && !fold_case {
            let (orig_path, disp) = match decode_percent_path(path, self.cfg.profile) {
                Ok(v) => v,
                Err(e) => return MaybeAsync::ready(Err(e)),
            };
            let this = self.clone();
            return self
                .upstream
                .lookup(ctx, orig_path.as_ref())
                .map(move |r| r.map(|m| this.map_meta(m, Some(disp))));
        }

        // Fast path 2: Fullwidth mode without case folding when the entire queried path is clean
        // and contains no sanitizer trigger chars -> 1 direct upstream lookup for BOTH hits and misses!
        match self.classify_fullwidth_path(path, fold_case) {
            FullwidthFastPath::RejectDirty => {
                return MaybeAsync::ready(Err(VfsError::not_found(format!(
                    "unsanitized path not exposed by name_sanitizer: {path}"
                ))));
            }
            FullwidthFastPath::DirectClean => {
                let this = self.clone();
                return self
                    .upstream
                    .lookup(ctx, path)
                    .map(move |r| r.map(|m| this.map_meta(m, None)));
            }
            FullwidthFastPath::NeedsResolve => {}
        }

        // General path: resolve dirty/trigger or case-disambiguated path segments cleanly.
        let this = self.clone();
        let ctx = ctx.clone();
        let owned_path = path.to_owned_path();
        MaybeAsync::pending(async move {
            // Even when a trigger char is present in non-case-folding mode, try direct lookup first:
            // if the original clean name literally exists in upstream (e.g. genuine Japanese `表：1.txt`),
            // Pass 1 guarantees it keeps its own name!
            if !fold_case
                && let Ok(meta) = this.upstream.lookup(&ctx, owned_path.as_ref()).await
            {
                return Ok(this.map_meta(meta, None));
            }
            let (orig_path, disp_name) =
                resolve_upstream_path(&this, &ctx, owned_path.as_ref()).await?;
            let meta = this.upstream.lookup(&ctx, orig_path.as_ref()).await?;
            Ok(this.map_meta(meta, Some(disp_name)))
        })
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }

        let this = self.clone();
        let ctx = ctx.clone();
        let owned_path = path.to_owned_path();
        MaybeAsync::pending(async move {
            let fold_case = this.effective_case_fold();
            let orig_dir = if owned_path.is_root() {
                VfsPath::root()
            } else if this.classify_fullwidth_path(owned_path.as_ref(), fold_case)
                == FullwidthFastPath::DirectClean
            {
                owned_path
            } else {
                resolve_upstream_path(&this, &ctx, owned_path.as_ref())
                    .await?
                    .0
            };

            // Must fetch full directory listing so two-pass collision resolution is deterministic.
            let raw_entries = this.upstream.list(&ctx, orig_dir.as_ref(), None).await?;
            let mut proj = project_directory(raw_entries, &this.cfg, fold_case, this.scope_tag);
            if let Some(cap) = limit {
                proj.entries.truncate(cap);
            }
            Ok(proj.entries)
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if path.is_root() {
            return MaybeAsync::ready(Err(VfsError::new(
                VfsErrorKind::IsADirectory,
                "cannot open_read root directory",
            )));
        }

        let fold_case = self.effective_case_fold();

        // Fast path 1: strict bijective Percent mode (O(1) inverse).
        if self.cfg.mode == SanitizeMode::Percent && !fold_case {
            let (orig_path, disp) = match decode_percent_path(path, self.cfg.profile) {
                Ok(v) => v,
                Err(e) => return MaybeAsync::ready(Err(e)),
            };
            let this = self.clone();
            return self
                .upstream
                .open_read(ctx, orig_path.as_ref())
                .map(move |r| r.map(|(m, out)| (this.map_meta(m, Some(disp)), out)));
        }

        // Fast path 2: clean Fullwidth path with no trigger chars -> direct O(1) open_read!
        match self.classify_fullwidth_path(path, fold_case) {
            FullwidthFastPath::RejectDirty => {
                return MaybeAsync::ready(Err(VfsError::not_found(format!(
                    "unsanitized path not exposed by name_sanitizer: {path}"
                ))));
            }
            FullwidthFastPath::DirectClean => {
                let this = self.clone();
                return self
                    .upstream
                    .open_read(ctx, path)
                    .map(move |r| r.map(|(m, out)| (this.map_meta(m, None), out)));
            }
            FullwidthFastPath::NeedsResolve => {}
        }

        let this = self.clone();
        let ctx = ctx.clone();
        let owned_path = path.to_owned_path();
        MaybeAsync::pending(async move {
            if !fold_case
                && let Ok((meta, out)) = this.upstream.open_read(&ctx, owned_path.as_ref()).await
            {
                return Ok((this.map_meta(meta, None), out));
            }
            let (orig_path, disp_name) =
                resolve_upstream_path(&this, &ctx, owned_path.as_ref()).await?;
            let (meta, out) = this.upstream.open_read(&ctx, orig_path.as_ref()).await?;
            Ok((this.map_meta(meta, Some(disp_name)), out))
        })
    }
}
