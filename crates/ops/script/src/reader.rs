//! QuickBMS-style binary cursor (`BinaryReader`) over either an archive `BlobPlanReadSeek` or
//! an in-memory `MEMORY_FILE` buffer.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use anymount_archive::{BlobPlanReadSeek, READ_AHEAD_BYTES};
use anymount_core::{BlobPlan, Bytes, IoCtx};
use parking_lot::Mutex;
use rhai::{Blob, EvalAltResult};

use crate::MAX_COLD_READ_BYTES;
use crate::plan::PlanKind;
use crate::rhai_api::{check_non_neg_u64, check_non_neg_usize, err_rt};

enum ReaderSource {
    Archive {
        reader: BlobPlanReadSeek,
        size: u64,
        /// `None` for the primary archive `r`; `Some(idx)` for an opened sibling reader.
        source: Option<usize>,
    },
    Memory(Bytes),
}

pub(crate) struct ReaderInner {
    source: ReaderSource,
    pub(crate) pos: u64,
    pub(crate) big_endian: bool,
}

impl ReaderInner {
    pub(crate) fn len(&self) -> u64 {
        match &self.source {
            ReaderSource::Archive { size, .. } => *size,
            ReaderSource::Memory(b) => b.len() as u64,
        }
    }

    pub(crate) fn read_exact_at(
        &mut self,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<(), Box<EvalAltResult>> {
        let total_len = self.len();
        let end = offset
            .checked_add(dst.len() as u64)
            .ok_or_else(|| err_rt("read offset + len overflow"))?;
        if end > total_len {
            return Err(err_rt(format!(
                "unexpected EOF: read [{offset}..{end}) beyond length {total_len}"
            )));
        }
        if dst.is_empty() {
            return Ok(());
        }

        match &mut self.source {
            ReaderSource::Memory(bytes) => {
                let s = offset as usize;
                dst.copy_from_slice(&bytes[s..s + dst.len()]);
                Ok(())
            }
            ReaderSource::Archive { reader, .. } => {
                reader
                    .seek(SeekFrom::Start(offset))
                    .map_err(|e| err_rt(format!("archive seek error at {offset}: {e}")))?;
                reader
                    .read_exact(dst)
                    .map_err(|e| err_rt(format!("archive read error at {offset}: {e}")))
            }
        }
    }

    pub(crate) fn read_exact_cursor(&mut self, dst: &mut [u8]) -> Result<(), Box<EvalAltResult>> {
        let pos = self.pos;
        self.read_exact_at(pos, dst)?;
        self.pos += dst.len() as u64;
        Ok(())
    }

    pub(crate) fn read_array<const N: usize>(&mut self) -> Result<[u8; N], Box<EvalAltResult>> {
        let mut buf = [0u8; N];
        self.read_exact_cursor(&mut buf)?;
        Ok(buf)
    }

    pub(crate) fn read_cstring_bytes(&mut self) -> Result<Vec<u8>, Box<EvalAltResult>> {
        let mut out = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        let limit = 64 * 1024;
        while self.pos < self.len() {
            self.read_exact_cursor(&mut byte)?;
            if byte[0] == 0 {
                return Ok(out);
            }
            if out.len() >= limit {
                return Err(err_rt("cstring exceeded 64 KiB safety limit without NUL"));
            }
            out.push(byte[0]);
        }
        Ok(out)
    }

    pub(crate) fn find_pattern(&mut self, needle: &[u8]) -> Result<i64, Box<EvalAltResult>> {
        if needle.is_empty() {
            return Ok(self.pos as i64);
        }
        let total = self.len();
        if needle.len() as u64 > total.saturating_sub(self.pos) {
            return Ok(-1);
        }
        let chunk_size = READ_AHEAD_BYTES.max(needle.len() * 2);
        let overlap = needle.len() - 1;
        let mut scan_off = self.pos;
        let mut buf = Vec::new();
        while scan_off < total {
            let to_read = (total - scan_off).min(chunk_size as u64) as usize;
            buf.resize(to_read, 0);
            self.read_exact_at(scan_off, &mut buf)?;
            if let Some(rel) = buf.windows(needle.len()).position(|w| w == needle) {
                return Ok((scan_off + rel as u64) as i64);
            }
            if scan_off + to_read as u64 >= total {
                break;
            }
            scan_off += (to_read - overlap) as u64;
        }
        Ok(-1)
    }
}

/// Binary stream cursor exposed to Rhai unpacker scripts (both for the archive file and for
/// QuickBMS-style `MEMORY_FILE` buffers created via `mem_reader(blob)`).
#[derive(Clone)]
pub(crate) struct BinaryReader {
    pub(crate) inner: Arc<Mutex<ReaderInner>>,
}

impl fmt::Debug for BinaryReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let g = self.inner.lock();
        f.debug_struct("BinaryReader")
            .field("pos", &g.pos)
            .field("len", &g.len())
            .field("big_endian", &g.big_endian)
            .finish()
    }
}

impl BinaryReader {
    pub(crate) fn from_archive(plan: BlobPlan, ctx: IoCtx, size: u64) -> Self {
        Self::from_blob_source(plan, ctx, size, None)
    }

    pub(crate) fn from_sibling(
        plan: BlobPlan,
        ctx: IoCtx,
        size: u64,
        sibling_idx: usize,
    ) -> Self {
        Self::from_blob_source(plan, ctx, size, Some(sibling_idx))
    }

    fn from_blob_source(
        plan: BlobPlan,
        ctx: IoCtx,
        size: u64,
        source: Option<usize>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ReaderInner {
                source: ReaderSource::Archive {
                    reader: BlobPlanReadSeek::new(plan, ctx, size),
                    size,
                    source,
                },
                pos: 0,
                big_endian: false,
            })),
        }
    }

    pub(crate) fn from_memory(bytes: Vec<u8>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ReaderInner {
                source: ReaderSource::Memory(Bytes::from(bytes)),
                pos: 0,
                big_endian: false,
            })),
        }
    }

    pub(crate) fn make_slice_plan(
        &self,
        offset: i64,
        len: i64,
    ) -> Result<PlanKind, Box<EvalAltResult>> {
        let off = check_non_neg_u64(offset, "slice offset")?;
        let n = check_non_neg_u64(len, "slice len")?;
        let g = self.inner.lock();
        let total = g.len();
        let end = off
            .checked_add(n)
            .ok_or_else(|| err_rt("slice offset + len overflow"))?;
        if end > total {
            return Err(err_rt(format!(
                "slice [{off}..{end}) exceeds reader length {total}"
            )));
        }
        match &g.source {
            ReaderSource::Archive { source, .. } => Ok(PlanKind::Slice {
                source: *source,
                offset: off,
                len: n,
            }),
            ReaderSource::Memory(bytes) => {
                let s = off as usize;
                let e = end as usize;
                Ok(PlanKind::Memory(bytes.slice(s..e)))
            }
        }
    }

    fn alloc_cold_buf(n: i64) -> Result<Vec<u8>, Box<EvalAltResult>> {
        let len = check_non_neg_usize(n, "byte count")?;
        if len > MAX_COLD_READ_BYTES {
            return Err(err_rt(format!(
                "read of {len} bytes exceeds {MAX_COLD_READ_BYTES} byte cold-path cap"
            )));
        }
        Ok(vec![0u8; len])
    }

    pub(crate) fn read_n_bytes(&self, n: i64) -> Result<Blob, Box<EvalAltResult>> {
        let mut buf = Self::alloc_cold_buf(n)?;
        self.inner.lock().read_exact_cursor(&mut buf)?;
        Ok(buf)
    }

    pub(crate) fn read_n_bytes_at(&self, offset: i64, n: i64) -> Result<Blob, Box<EvalAltResult>> {
        let off = check_non_neg_u64(offset, "offset")?;
        let mut buf = Self::alloc_cold_buf(n)?;
        self.inner.lock().read_exact_at(off, &mut buf)?;
        Ok(buf)
    }
}
