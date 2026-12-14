use std::fmt;

/// Unified 4-platform VFS error categories mapped to NTSTATUS / errno / HTTP / nfsstat3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VfsErrorKind {
    NotFound,
    ParentNotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    DirectoryNotEmpty,
    Busy,
    DeletePending,
    ReadOnly,
    PermissionDenied,
    CrossDevice,
    InvalidPath,
    NameTooLong,
    OutOfSpace,
    CorruptArchive,
    Cancelled,
    TimedOut,
    BackendUnavailable,
    Unsupported,
    Io,
}

#[derive(Debug)]
struct VfsErrorInner {
    kind: VfsErrorKind,
    message: Box<str>,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

/// Boxed 8-byte error type preventing stack-frame bloat in `MaybeAsync<VfsResult<T>>`.
#[derive(Debug)]
pub struct VfsError(Box<VfsErrorInner>);

pub type VfsResult<T> = Result<T, VfsError>;

impl VfsError {
    pub fn new(kind: VfsErrorKind, message: impl Into<Box<str>>) -> Self {
        Self(Box::new(VfsErrorInner {
            kind,
            message: message.into(),
            source: None,
        }))
    }

    pub fn with_source(
        kind: VfsErrorKind,
        message: impl Into<Box<str>>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(VfsErrorInner {
            kind,
            message: message.into(),
            source: Some(Box::new(source)),
        }))
    }

    pub fn kind(&self) -> VfsErrorKind {
        self.0.kind
    }

    pub fn not_found(msg: impl Into<Box<str>>) -> Self {
        Self::new(VfsErrorKind::NotFound, msg)
    }

    pub fn invalid_path(msg: impl Into<Box<str>>) -> Self {
        Self::new(VfsErrorKind::InvalidPath, msg)
    }

    pub fn cancelled() -> Self {
        Self::new(VfsErrorKind::Cancelled, "operation cancelled")
    }

    pub fn read_only(msg: impl Into<Box<str>>) -> Self {
        Self::new(VfsErrorKind::ReadOnly, msg)
    }

    pub fn corrupt_archive(msg: impl Into<Box<str>>) -> Self {
        Self::new(VfsErrorKind::CorruptArchive, msg)
    }
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.0.kind, self.0.message)
    }
}

impl std::error::Error for VfsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0
            .source
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_is_pointer_sized() {
        assert_eq!(std::mem::size_of::<VfsError>(), std::mem::size_of::<usize>());
        assert_eq!(
            std::mem::size_of::<VfsResult<()>>(),
            std::mem::size_of::<usize>()
        );
    }

    #[test]
    fn error_display_formats_kind_and_message() {
        let err = VfsError::not_found("missing.pak");
        assert_eq!(err.kind(), VfsErrorKind::NotFound);
        assert!(err.to_string().contains("missing.pak"));
    }
}
