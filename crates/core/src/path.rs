use std::cmp::Ordering;
use std::fmt;
use std::sync::Arc;

use crate::error::{VfsError, VfsResult};

/// Borrowed canonical VFS path using `/` exclusively as separator.
/// `""` represents root (`/`). Non-root paths have no leading/trailing `/` (e.g. `"game/data/a.bin"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VfsPathRef<'a>(&'a str);

impl<'a> VfsPathRef<'a> {
    pub const ROOT: Self = Self("");

    /// Validates an already-canonical internal path string (no leading/trailing `/`,
    /// no empty/`.`/`..` segments, no `\0`). Literal `\` inside segments is permitted.
    pub fn from_canonical(raw: &'a str) -> VfsResult<Self> {
        if raw.is_empty() {
            return Ok(Self::ROOT);
        }
        if raw.starts_with('/') || raw.ends_with('/') {
            return Err(VfsError::invalid_path(
                "canonical VfsPathRef must not start or end with '/'",
            ));
        }
        for seg in raw.split('/') {
            validate_segment(seg)?;
        }
        Ok(Self(raw))
    }

    pub fn is_root(self) -> bool {
        self.0.is_empty()
    }

    pub fn as_str(self) -> &'a str {
        self.0
    }

    pub fn parent(self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        match self.0.rfind('/') {
            Some(idx) => Some(Self(&self.0[..idx])),
            None => Some(Self::ROOT),
        }
    }

    pub fn file_name(self) -> Option<&'a str> {
        if self.is_root() {
            return None;
        }
        match self.0.rfind('/') {
            Some(idx) => Some(&self.0[idx + 1..]),
            None => Some(self.0),
        }
    }

    pub fn segments(self) -> impl DoubleEndedIterator<Item = &'a str> + Clone {
        SegmentsIter {
            rest: if self.0.is_empty() {
                None
            } else {
                Some(self.0)
            },
        }
    }

    /// Zero-allocation iterator over proper non-root ancestors from top to bottom.
    /// For `"a/b/c"`, yields `"a"`, then `"a/b"`.
    /// For `""` or `"a"`, yields nothing.
    pub fn ancestors_top_down(self) -> impl Iterator<Item = Self> {
        AncestorsTopDown {
            full: self.0,
            pos: 0,
        }
    }

    /// Zero-allocation check whether `self` equals `prefix` or is a descendant of `prefix`.
    pub fn strip_prefix(self, prefix: VfsPathRef<'_>) -> Option<Self> {
        if prefix.is_root() {
            return Some(self);
        }
        if self.0 == prefix.0 {
            return Some(Self::ROOT);
        }
        self.0
            .strip_prefix(prefix.0)
            .and_then(|rest| rest.strip_prefix('/'))
            .map(Self)
    }

    pub fn to_owned_path(self) -> VfsPath {
        VfsPath {
            inner: Arc::from(self.0),
        }
    }

    /// Single-allocation canonical join of two already-validated canonical paths.
    pub fn join(self, rel: VfsPathRef<'_>) -> VfsPath {
        if rel.is_root() {
            return self.to_owned_path();
        }
        if self.is_root() {
            return rel.to_owned_path();
        }
        let mut s = String::with_capacity(self.0.len() + 1 + rel.0.len());
        s.push_str(self.0);
        s.push('/');
        s.push_str(rel.0);
        VfsPath {
            inner: Arc::from(s),
        }
    }
}

#[derive(Clone)]
struct SegmentsIter<'a> {
    rest: Option<&'a str>,
}

impl<'a> Iterator for SegmentsIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let s = self.rest?;
        match s.find('/') {
            Some(idx) => {
                self.rest = Some(&s[idx + 1..]);
                Some(&s[..idx])
            }
            None => {
                self.rest = None;
                Some(s)
            }
        }
    }
}

impl<'a> DoubleEndedIterator for SegmentsIter<'a> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let s = self.rest?;
        match s.rfind('/') {
            Some(idx) => {
                self.rest = Some(&s[..idx]);
                Some(&s[idx + 1..])
            }
            None => {
                self.rest = None;
                Some(s)
            }
        }
    }
}

struct AncestorsTopDown<'a> {
    full: &'a str,
    pos: usize,
}

impl<'a> Iterator for AncestorsTopDown<'a> {
    type Item = VfsPathRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let slice = self.full.get(self.pos..)?;
        let rel = slice.find('/')?;
        let slash_idx = self.pos + rel;
        self.pos = slash_idx + 1;
        Some(VfsPathRef(&self.full[..slash_idx]))
    }
}

impl Ord for VfsPathRef<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.segments().cmp(other.segments())
    }
}

impl PartialOrd for VfsPathRef<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for VfsPathRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "/{}", self.0)
    }
}

/// Owned canonical VFS path backed by `Arc<str>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VfsPath {
    inner: Arc<str>,
}

impl VfsPath {
    pub fn root() -> Self {
        Self {
            inner: Arc::from(""),
        }
    }

    /// Parses a POSIX path: splits strictly on `/`, preserving literal `\` inside file names losslessly.
    pub fn parse_posix(raw: &str) -> VfsResult<Self> {
        parse_with_pred(raw, |c| c == '/')
    }

    /// Parses a Win32 path: treats both `\` and `/` as separators.
    pub fn parse_win32(raw: &str) -> VfsResult<Self> {
        parse_with_pred(raw, |c| c == '/' || c == '\\')
    }

    pub fn join_segment(&self, segment: &str) -> VfsResult<Self> {
        validate_segment(segment)?;
        if self.inner.is_empty() {
            Ok(Self {
                inner: Arc::from(segment),
            })
        } else {
            let mut joined = String::with_capacity(self.inner.len() + 1 + segment.len());
            joined.push_str(&self.inner);
            joined.push('/');
            joined.push_str(segment);
            Ok(Self {
                inner: Arc::from(joined),
            })
        }
    }

    pub fn as_ref(&self) -> VfsPathRef<'_> {
        VfsPathRef(&self.inner)
    }

    pub fn is_root(&self) -> bool {
        self.inner.is_empty()
    }
}

impl Ord for VfsPath {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_ref().cmp(&other.as_ref())
    }
}

impl PartialOrd for VfsPath {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for VfsPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_ref())
    }
}

fn validate_segment(seg: &str) -> VfsResult<()> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err(VfsError::invalid_path("invalid path segment"));
    }
    if seg.bytes().any(|b| b == 0 || b == b'/') {
        return Err(VfsError::invalid_path(
            "path segment contains NUL or '/' separator",
        ));
    }
    Ok(())
}

fn parse_with_pred(raw: &str, is_sep: impl Fn(char) -> bool) -> VfsResult<VfsPath> {
    if raw.bytes().any(|b| b == 0) {
        return Err(VfsError::invalid_path("path contains NUL byte"));
    }
    if raw.is_empty() {
        return Ok(VfsPath::root());
    }

    let mut out = String::with_capacity(raw.len());
    for seg in raw.split(&is_sep) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(VfsError::invalid_path("path contains '..' traversal"));
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(seg);
    }
    Ok(VfsPath {
        inner: Arc::from(out),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_preserves_literal_backslash() {
        let p = VfsPath::parse_posix("/dir/file\\name.txt").unwrap();
        assert_eq!(p.as_ref().as_str(), "dir/file\\name.txt");
        assert_eq!(p.as_ref().file_name(), Some("file\\name.txt"));
        assert_eq!(p.as_ref().parent().unwrap().as_str(), "dir");
    }

    #[test]
    fn win32_splits_both_slashes() {
        let p = VfsPath::parse_win32(r"\game\data/a.bin\").unwrap();
        assert_eq!(p.as_ref().as_str(), "game/data/a.bin");
    }

    #[test]
    fn rejects_traversal_and_nul() {
        assert!(VfsPath::parse_posix("/a/../b").is_err());
        assert!(VfsPath::parse_win32(r"a\..\b").is_err());
        assert!(VfsPath::parse_posix("a/\0b").is_err());
        assert!(VfsPath::root().join_segment("a/b").is_err());
        assert!(VfsPath::root().join_segment("..").is_err());
    }

    #[test]
    fn segment_wise_ord_fixes_hyphen_slash_bug() {
        let a_sub = VfsPath::parse_posix("/a/b").unwrap();
        let a_dir = VfsPath::parse_posix("/a-dir").unwrap();
        // Raw string comparison would put "a-dir" < "a/b" because '-' (45) < '/' (47).
        assert!("a-dir" < "a/b");
        // Segment-wise Ord puts ["a", "b"] < ["a-dir"] because "a" < "a-dir".
        assert!(a_sub < a_dir);
    }

    #[test]
    fn ancestors_top_down_zero_alloc() {
        let p = VfsPath::parse_posix("/a/b/c/d.bin").unwrap();
        let anc: Vec<&str> = p.as_ref().ancestors_top_down().map(|x| x.as_str()).collect();
        assert_eq!(anc, vec!["a", "a/b", "a/b/c"]);

        let top = VfsPath::parse_posix("/a").unwrap();
        assert_eq!(top.as_ref().ancestors_top_down().count(), 0);
        assert_eq!(VfsPathRef::ROOT.ancestors_top_down().count(), 0);
    }

    #[test]
    fn strip_prefix_respects_segment_boundary() {
        let p = VfsPath::parse_posix("/game-extra/a").unwrap();
        let prefix = VfsPath::parse_posix("/game").unwrap();
        assert_eq!(p.as_ref().strip_prefix(prefix.as_ref()), None);

        let p2 = VfsPath::parse_posix("/game/a/b").unwrap();
        assert_eq!(
            p2.as_ref().strip_prefix(prefix.as_ref()).unwrap().as_str(),
            "a/b"
        );
    }
}
