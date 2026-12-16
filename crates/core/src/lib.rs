#![forbid(unsafe_code)]

pub mod async_util;
pub mod blob;
pub mod error;
pub mod kernel;
pub mod meta;
pub mod node;
pub mod path;
#[cfg(feature = "rules")]
pub mod rules;

pub use bytes::{Bytes, BytesMut};
pub use async_util::{
    BoxFuture, CancelToken, CancelledFuture, IoCtx, MaybeAsync, SinkExecModel,
};
pub use blob::{
    BlobExecutor, BlobPlan, BlobReader, ExtentSegment, ExtentTable, GatherRead, GatherTransform,
    LogicalRange, RangeLen, ReadIntoOut, ReadSpan, SyncBlobReader,
};
pub use error::{VfsError, VfsErrorKind, VfsResult};
pub use kernel::{InPlaceKernel, KERNEL_L1_TILE_BYTES, KernelChain, XorRepeatingKeyKernel};
pub use meta::{
    BlobFingerprint, BlobMeta, Capabilities, CaseSemantics, Mutability, NodeAttrs, NodeKey,
    NodeKind, NodeMeta, Timestamp, Timestamps, VolumeSpace, node_attrs_from_pairs,
};
pub use node::{
    BasicAttrPatch, CreateDisposition, DeleteKind, FsNode, MutableBlobHandle, WriteOffset,
};
pub use path::{VfsPath, VfsPathRef};
#[cfg(feature = "rules")]
pub use rules::{
    MergePolicy, PathMatcher, PathMatcherSpec, PathRule, PathRuleSet, ResolvedPolicy,
};
#[cfg(all(feature = "rules", feature = "serde"))]
pub use rules::StringOrVec;
