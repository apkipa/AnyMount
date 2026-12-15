//! Safe Sans-I/O seekable DEFLATE / Zlib decompression primitives powered by pure-Rust `zlib-rs`
//! (via `libz-rs-sys`).
//!
//! Supports two complementary checkpoint representations for random access into large streams:
//! 1. [`Checkpoint::BlockBoundary`] (`zran`-style): captured at a DEFLATE block boundary via
//!    `Z_BLOCK` + `inflateGetDictionary`, storing only the `<= 32 KiB` LZ77 sliding window plus
//!    bit offset (`0..7` bits) and byte offsets. Pure immutable data (`Send + Sync`, zero live
//!    decoder retained), resumed via `inflateInit2_(-15)` + `inflatePrime` + `inflateSetDictionary`.
//! 2. [`Checkpoint::StateCopy`] (`inflateCopy` fallback): captured mid-block when a pathological
//!    DEFLATE stream has a giant single Huffman block with no block boundaries over a long span.
//!    Stores an immutable `z_stream` clone (~48 KiB, `Send + Sync`) and resumes via `inflateCopy`.

#![deny(unsafe_op_in_unsafe_fn)]

use std::error::Error;
use std::ffi::{CStr, c_int, c_uint};
use std::fmt;
use std::mem::{MaybeUninit, size_of};
use std::ptr::{self, NonNull};

use libz_rs_sys::{
    Z_BLOCK, Z_BUF_ERROR, Z_FINISH, Z_NO_FLUSH, Z_OK, Z_STREAM_END, Z_SYNC_FLUSH, inflate,
    inflateCopy, inflateEnd, inflateGetDictionary, inflateInit2_, inflatePrime,
    inflateSetDictionary, uInt, z_stream, zlibVersion,
};

const MAX_WINDOW_BYTES: usize = 32 * 1024;
const STATE_COPY_APPROX_BYTES: usize = 48 * 1024;
const RAW_DEFLATE_WBITS: c_int = -15;
const ZLIB_WBITS: c_int = 15;

/// Compression framing for [`SeekInflater`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    RawDeflate,
    Zlib,
}

impl Framing {
    #[inline]
    const fn window_bits(self) -> c_int {
        match self {
            Self::RawDeflate => RAW_DEFLATE_WBITS,
            Self::Zlib => ZLIB_WBITS,
        }
    }
}

/// Flush mode passed to [`SeekInflater::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flush {
    /// Full-speed decoding until input exhausted, output full, or stream end.
    None,
    /// Flush all pending output to the output buffer.
    Sync,
    /// Stop at the next DEFLATE block boundary (or header completion) in addition to normal stops.
    Block,
    /// Finish decoding the stream.
    Finish,
}

impl Flush {
    #[inline]
    const fn as_c_int(self) -> c_int {
        match self {
            Self::None => Z_NO_FLUSH,
            Self::Sync => Z_SYNC_FLUSH,
            Self::Block => Z_BLOCK,
            Self::Finish => Z_FINISH,
        }
    }
}

/// Status returned by [`SeekInflater::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    BufError,
    StreamEnd,
}

/// Outcome of a single [`SeekInflater::step`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepOutcome {
    pub status: Status,
    pub consumed: usize,
    pub produced: usize,
    /// `true` when `inflate` stopped cleanly on a DEFLATE block boundary (`data_type & 128 != 0`).
    pub block_boundary: bool,
    /// `true` when the block just completed is the final block (`data_type & 64 != 0`).
    pub is_last_block: bool,
    /// Number of unconsumed bits currently buffered in the bit reader (`data_type & 0x3F`).
    /// For a clean `zran` block boundary checkpoint, this is `0..=7`.
    pub unconsumed_bits: u8,
}

/// Error returned by [`SeekInflater`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InflateError {
    code: c_int,
    msg: Option<&'static str>,
}

impl InflateError {
    fn from_code(code: c_int, msg: Option<&'static str>) -> Self {
        Self { code, msg }
    }

    /// SAFETY: `strm.msg` must be null or point to a static NUL-terminated C string
    /// (as guaranteed by `zlib-rs` / `libz-rs-sys`).
    unsafe fn from_stream(code: c_int, strm: &z_stream) -> Self {
        let msg = if strm.msg.is_null() {
            None
        } else {
            unsafe { CStr::from_ptr(strm.msg) }.to_str().ok()
        };
        Self { code, msg }
    }

    pub fn code(&self) -> c_int {
        self.code
    }
}

impl fmt::Display for InflateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.msg {
            Some(msg) => write!(f, "inflate error ({}): {msg}", self.code),
            None => write!(f, "inflate error ({})", self.code),
        }
    }
}

impl Error for InflateError {}

/// Immutable `inflateCopy` snapshot for resuming mid-block inside pathological giant single-block
/// DEFLATE streams.
///
/// Only ever read via `inflateCopy` (which performs a read-only clone of `State` and `Window`
/// into a freshly allocated destination stream) and freed via `inflateEnd` on `Drop`.
struct ImmutableStateSnapshot {
    strm: z_stream,
}

impl fmt::Debug for ImmutableStateSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImmutableStateSnapshot").finish_non_exhaustive()
    }
}

// SAFETY: `ImmutableStateSnapshot` exclusively owns its `z_stream` allocation and never mutates
// it after construction (`clone_inflater` only passes `&self.strm` as read-only source to
// `zlib_rs::inflate::copy`, which allocates fresh destination state with a thread-safe allocator).
unsafe impl Send for ImmutableStateSnapshot {}
unsafe impl Sync for ImmutableStateSnapshot {}

impl Drop for ImmutableStateSnapshot {
    fn drop(&mut self) {
        self.strm.next_in = ptr::null_mut();
        self.strm.avail_in = 0;
        self.strm.next_out = ptr::null_mut();
        self.strm.avail_out = 0;
        // SAFETY: `self.strm` was initialized by `inflateCopy` and has not been ended yet.
        unsafe {
            let _ = inflateEnd(&mut self.strm);
        }
    }
}

impl ImmutableStateSnapshot {
    fn clone_inflater(
        &self,
        in_offset: u64,
        out_offset: u64,
        last_in_byte: u8,
    ) -> Result<SeekInflater, InflateError> {
        let mut dest = MaybeUninit::<z_stream>::uninit();
        // SAFETY: `self.strm` is a valid initialized inflate stream with `next_out` set to a
        // non-null dangling pointer and `avail_in == 0, avail_out == 0` (satisfying `zlib-rs`'s
        // `inflate::copy` precondition without dereferencing `next_out`).
        let rc = unsafe { inflateCopy(dest.as_mut_ptr(), &self.strm) };
        if rc != Z_OK {
            return Err(InflateError::from_code(rc, Some("inflateCopy failed")));
        }
        // SAFETY: `inflateCopy` returned `Z_OK`, fully initializing `dest`.
        let mut strm = unsafe { dest.assume_init() };
        strm.next_in = ptr::null_mut();
        strm.avail_in = 0;
        strm.next_out = ptr::null_mut();
        strm.avail_out = 0;
        Ok(SeekInflater {
            strm,
            total_in: in_offset,
            total_out: out_offset,
            last_in_byte,
        })
    }
}

/// Reusable, thread-safe random-access checkpoint inside a DEFLATE/Zlib stream.
#[derive(Debug)]
pub struct Checkpoint {
    in_offset: u64,
    out_offset: u64,
    kind: CheckpointKind,
}

#[derive(Debug)]
enum CheckpointKind {
    /// Lightweight `zran` block-boundary snapshot: `<= 32 KiB` sliding window + `0..=7` bit prime.
    BlockBoundary {
        bits: u8,
        prime_val: u8,
        window: Box<[u8]>,
    },
    /// Mid-block `inflateCopy` fallback for streams lacking block boundaries across long spans.
    StateCopy {
        last_in_byte: u8,
        snapshot: ImmutableStateSnapshot,
    },
}

impl Checkpoint {
    /// Compressed stream byte offset where feeding input must resume after restoring this checkpoint.
    #[inline]
    pub fn in_offset(&self) -> u64 {
        self.in_offset
    }

    /// Uncompressed stream byte offset represented by this checkpoint.
    #[inline]
    pub fn out_offset(&self) -> u64 {
        self.out_offset
    }

    /// Returns `true` if this checkpoint is a lightweight `zran` block-boundary snapshot.
    #[inline]
    pub fn is_block_boundary(&self) -> bool {
        matches!(self.kind, CheckpointKind::BlockBoundary { .. })
    }

    /// Approximate heap footprint in bytes for bounded cache weighing.
    #[inline]
    pub fn approx_bytes(&self) -> usize {
        match &self.kind {
            CheckpointKind::BlockBoundary { window, .. } => 64 + window.len(),
            CheckpointKind::StateCopy { .. } => STATE_COPY_APPROX_BYTES,
        }
    }
}

/// Pure Sans-I/O streaming DEFLATE/Zlib inflater supporting `Z_BLOCK` boundary detection,
/// `zran` checkpoint capture/restore, and `inflateCopy` mid-block fallback.
pub struct SeekInflater {
    strm: z_stream,
    total_in: u64,
    total_out: u64,
    last_in_byte: u8,
}

impl fmt::Debug for SeekInflater {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SeekInflater")
            .field("total_in", &self.total_in)
            .field("total_out", &self.total_out)
            .finish()
    }
}

// SAFETY: `SeekInflater` exclusively owns its `z_stream` heap allocation (allocated via
// `zlib-rs`'s thread-safe Rust allocator); all mutation requires `&mut self`, and input/output
// pointers are cleared immediately after every `step` call.
unsafe impl Send for SeekInflater {}
unsafe impl Sync for SeekInflater {}

impl Drop for SeekInflater {
    fn drop(&mut self) {
        self.strm.next_in = ptr::null_mut();
        self.strm.avail_in = 0;
        self.strm.next_out = ptr::null_mut();
        self.strm.avail_out = 0;
        // SAFETY: `self.strm` was initialized via `inflateInit2_` or `inflateCopy`.
        unsafe {
            let _ = inflateEnd(&mut self.strm);
        }
    }
}

impl SeekInflater {
    /// Creates a new inflater positioned at byte 0 of a raw DEFLATE or Zlib stream.
    pub fn new(framing: Framing) -> Result<Self, InflateError> {
        let mut strm = z_stream::default();
        // SAFETY: `strm` is zero-initialized with null `zalloc`/`zfree`/`opaque` (using `zlib-rs`
        // default allocator), `zlibVersion()` returns a valid static C string, and `stream_size`
        // matches `size_of::<z_stream>()`.
        let rc = unsafe {
            inflateInit2_(
                &mut strm,
                framing.window_bits(),
                zlibVersion(),
                size_of::<z_stream>() as c_int,
            )
        };
        if rc != Z_OK {
            return Err(InflateError::from_code(rc, Some("inflateInit2_ failed")));
        }
        Ok(Self {
            strm,
            total_in: 0,
            total_out: 0,
            last_in_byte: 0,
        })
    }

    /// Restores a fresh inflater positioned directly at `checkpoint.out_offset()`.
    ///
    /// Subsequent input bytes fed to [`Self::step`] must start at `checkpoint.in_offset()`.
    pub fn from_checkpoint(checkpoint: &Checkpoint) -> Result<Self, InflateError> {
        match &checkpoint.kind {
            CheckpointKind::BlockBoundary {
                bits,
                prime_val,
                window,
            } => {
                let mut inflater = Self::new(Framing::RawDeflate)?;
                inflater.total_in = checkpoint.in_offset;
                inflater.total_out = checkpoint.out_offset;
                if *bits > 0 {
                    inflater.last_in_byte = *prime_val << (8 - *bits);
                    // SAFETY: `inflater.strm` is a freshly initialized raw DEFLATE stream.
                    let rc = unsafe { inflatePrime(&mut inflater.strm, *bits as i32, *prime_val as i32) };
                    if rc != Z_OK {
                        return Err(unsafe { InflateError::from_stream(rc, &inflater.strm) });
                    }
                }
                if !window.is_empty() {
                    // SAFETY: `window` is a valid slice of `<= 32768` bytes on a raw DEFLATE stream.
                    let rc = unsafe {
                        inflateSetDictionary(
                            &mut inflater.strm,
                            window.as_ptr(),
                            window.len() as c_uint,
                        )
                    };
                    if rc != Z_OK {
                        return Err(unsafe { InflateError::from_stream(rc, &inflater.strm) });
                    }
                }
                Ok(inflater)
            }
            CheckpointKind::StateCopy {
                last_in_byte,
                snapshot,
            } => snapshot.clone_inflater(checkpoint.in_offset, checkpoint.out_offset, *last_in_byte),
        }
    }

    /// Exact 64-bit count of compressed bytes consumed so far (including checkpoint start offset).
    #[inline]
    pub fn total_in(&self) -> u64 {
        self.total_in
    }

    /// Exact 64-bit count of uncompressed bytes produced so far (including checkpoint start offset).
    #[inline]
    pub fn total_out(&self) -> u64 {
        self.total_out
    }

    /// Runs one `inflate` step from `input` into `output` with the requested `flush` mode.
    pub fn step(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: Flush,
    ) -> Result<StepOutcome, InflateError> {
        let in_len = input.len().min(uInt::MAX as usize);
        let out_len = output.len().min(uInt::MAX as usize);

        self.strm.next_in = input.as_ptr().cast_mut();
        self.strm.avail_in = in_len as uInt;
        self.strm.next_out = output.as_mut_ptr();
        self.strm.avail_out = out_len as uInt;

        let start_in = self.strm.next_in;
        let start_out = self.strm.next_out;

        // SAFETY: `self.strm` is initialized; `next_in`/`avail_in` and `next_out`/`avail_out`
        // point to valid slices for the duration of this call and are cleared immediately below.
        let rc = unsafe { inflate(&mut self.strm, flush.as_c_int()) };

        let consumed = (self.strm.next_in as usize).wrapping_sub(start_in as usize);
        let produced = (self.strm.next_out as usize).wrapping_sub(start_out as usize);
        let data_type = self.strm.data_type;

        self.strm.next_in = ptr::null_mut();
        self.strm.avail_in = 0;
        self.strm.next_out = ptr::null_mut();
        self.strm.avail_out = 0;

        self.total_in = self.total_in.saturating_add(consumed as u64);
        self.total_out = self.total_out.saturating_add(produced as u64);
        if consumed > 0 {
            self.last_in_byte = input[consumed - 1];
        }

        let status = match rc {
            Z_OK => Status::Ok,
            Z_STREAM_END => Status::StreamEnd,
            Z_BUF_ERROR => Status::BufError,
            other => {
                // SAFETY: `self.strm.msg` is null or a static string from `zlib-rs`.
                return Err(unsafe { InflateError::from_stream(other, &self.strm) });
            }
        };

        Ok(StepOutcome {
            status,
            consumed,
            produced,
            block_boundary: (data_type & 128) != 0,
            is_last_block: (data_type & 64) != 0,
            unconsumed_bits: (data_type & 0x3F) as u8,
        })
    }

    /// Captures a lightweight `zran` block-boundary checkpoint right after [`Self::step`] returned
    /// `outcome.block_boundary && !outcome.is_last_block && outcome.unconsumed_bits < 8`.
    pub fn capture_block_checkpoint(&self, unconsumed_bits: u8) -> Result<Checkpoint, InflateError> {
        if unconsumed_bits >= 8 || (unconsumed_bits > 0 && self.total_in == 0) {
            return Err(InflateError::from_code(
                libz_rs_sys::Z_STREAM_ERROR,
                Some("invalid unconsumed bit count for block checkpoint"),
            ));
        }

        let mut dict_len: c_uint = 0;
        // SAFETY: Passing null `dictionary` queries the exact current sliding-window length (`<= 32 KiB`).
        let rc = unsafe { inflateGetDictionary(&self.strm, ptr::null_mut(), &mut dict_len) };
        if rc != Z_OK {
            return Err(unsafe { InflateError::from_stream(rc, &self.strm) });
        }
        let len = dict_len as usize;
        if len > MAX_WINDOW_BYTES {
            return Err(InflateError::from_code(
                libz_rs_sys::Z_STREAM_ERROR,
                Some("inflateGetDictionary reported length exceeding 32 KiB window"),
            ));
        }
        let window = if len == 0 {
            Box::from([])
        } else {
            let mut buf = Vec::<u8>::with_capacity(len);
            let mut written: c_uint = 0;
            // SAFETY: `self.strm` is unchanged since querying `dict_len`, and `buf` has spare
            // capacity for all `len` bytes (`<= MAX_WINDOW_BYTES`).
            let rc = unsafe { inflateGetDictionary(&self.strm, buf.as_mut_ptr(), &mut written) };
            if rc != Z_OK {
                return Err(unsafe { InflateError::from_stream(rc, &self.strm) });
            }
            // SAFETY: `inflateGetDictionary` initialized `written.min(len)` contiguous bytes.
            unsafe {
                buf.set_len((written as usize).min(len));
            }
            buf.into_boxed_slice()
        };
        let prime_val = if unconsumed_bits > 0 {
            self.last_in_byte >> (8 - unconsumed_bits)
        } else {
            0
        };

        Ok(Checkpoint {
            in_offset: self.total_in,
            out_offset: self.total_out,
            kind: CheckpointKind::BlockBoundary {
                bits: unconsumed_bits,
                prime_val,
                window,
            },
        })
    }

    /// Captures a full `inflateCopy` mid-block checkpoint for streams that go a long span without
    /// hitting a DEFLATE block boundary.
    pub fn capture_state_checkpoint(&mut self) -> Result<Checkpoint, InflateError> {
        // `zlib-rs::inflate::copy` validates `!source.next_out.is_null()` (with `avail_out == 0`,
        // it never dereferences `next_out`). Keep the snapshot's `next_out` set to a non-null
        // dangling pointer so future read-only `clone_inflater` calls pass the same check.
        self.strm.next_in = ptr::null_mut();
        self.strm.avail_in = 0;
        self.strm.next_out = NonNull::<u8>::dangling().as_ptr();
        self.strm.avail_out = 0;

        let mut dest = MaybeUninit::<z_stream>::uninit();
        // SAFETY: `self.strm` is initialized; `dest` is writable uninitialized storage.
        let rc = unsafe { inflateCopy(dest.as_mut_ptr(), &self.strm) };

        self.strm.next_out = ptr::null_mut();

        if rc != Z_OK {
            return Err(unsafe { InflateError::from_stream(rc, &self.strm) });
        }
        // SAFETY: `inflateCopy` returned `Z_OK`, initializing `dest` with `next_out` dangling and
        // `avail_in == 0, avail_out == 0`.
        let copy_strm = unsafe { dest.assume_init() };
        Ok(Checkpoint {
            in_offset: self.total_in,
            out_offset: self.total_out,
            kind: CheckpointKind::StateCopy {
                last_in_byte: self.last_in_byte,
                snapshot: ImmutableStateSnapshot { strm: copy_strm },
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::{DeflateEncoder, ZlibEncoder};

    use super::*;

    fn make_patterned_data(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        for i in 0..len {
            if i % 512 < 128 {
                // Mix compressible runs with pseudo-random bytes so LZ77 back-references exercise
                // the full 32 KiB sliding window across block boundaries.
                out.push(((i / 17) ^ (i % 31)) as u8);
            } else {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                out.push((state >> 56) as u8);
            }
        }
        out
    }

    fn decompress_from_checkpoint(cp: &Checkpoint, compressed: &[u8]) -> Vec<u8> {
        let mut inf = SeekInflater::from_checkpoint(cp).expect("restore checkpoint");
        let mut in_pos = cp.in_offset() as usize;
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let inp = &compressed[in_pos..];
            let step_in = &inp[..inp.len().min(1024)];
            let flush = if step_in.is_empty() {
                Flush::Sync
            } else {
                Flush::None
            };
            let outcome = inf.step(step_in, &mut chunk, flush).expect("step");
            in_pos += outcome.consumed;
            out.extend_from_slice(&chunk[..outcome.produced]);
            if outcome.status == Status::StreamEnd
                || (outcome.status == Status::BufError
                    && outcome.consumed == 0
                    && outcome.produced == 0
                    && in_pos >= compressed.len())
            {
                break;
            }
        }
        out
    }

    #[test]
    fn zran_block_checkpoints_match_exact_raw_deflate_and_zlib() {
        let plain = make_patterned_data(600 * 1024);

        for framing in [Framing::RawDeflate, Framing::Zlib] {
            let compressed = match framing {
                Framing::RawDeflate => {
                    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                    enc.write_all(&plain).unwrap();
                    enc.finish().unwrap()
                }
                Framing::Zlib => {
                    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
                    enc.write_all(&plain).unwrap();
                    enc.finish().unwrap()
                }
            };

            let mut inf = SeekInflater::new(framing).unwrap();
            let mut in_pos = 0usize;
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            let mut checkpoints = Vec::new();
            let mut next_cp = 64 * 1024u64;

            loop {
                let want_cp = inf.total_out() >= next_cp;
                let flush = if want_cp { Flush::Block } else { Flush::None };
                let step_in = &compressed[in_pos..(in_pos + 1500).min(compressed.len())];
                let outcome = inf.step(step_in, &mut buf, flush).unwrap();
                in_pos += outcome.consumed;
                out.extend_from_slice(&buf[..outcome.produced]);

                if want_cp
                    && outcome.block_boundary
                    && !outcome.is_last_block
                    && outcome.unconsumed_bits < 8
                    && inf.total_out() >= next_cp
                {
                    let cp = inf.capture_block_checkpoint(outcome.unconsumed_bits).unwrap();
                    assert!(cp.is_block_boundary());
                    next_cp = cp.out_offset() + 64 * 1024;
                    checkpoints.push(cp);
                }

                if outcome.status == Status::StreamEnd {
                    break;
                }
            }

            assert_eq!(out, plain, "linear inflate mismatch for {framing:?}");
            assert!(
                checkpoints.len() >= 4,
                "expected multiple block checkpoints for {framing:?}, got {}",
                checkpoints.len()
            );

            // Verify every checkpoint (including non-zero bit offsets!) reproduces exact suffix.
            let mut saw_nonzero_bits = false;
            for cp in &checkpoints {
                if let CheckpointKind::BlockBoundary { bits, .. } = cp.kind
                    && bits > 0
                {
                    saw_nonzero_bits = true;
                }
                let tail = decompress_from_checkpoint(cp, &compressed);
                assert_eq!(
                    tail,
                    &plain[cp.out_offset() as usize..],
                    "checkpoint at out={} in={} failed for {framing:?}",
                    cp.out_offset(),
                    cp.in_offset()
                );
            }
            assert!(saw_nonzero_bits, "test should exercise non-byte-aligned block boundaries");
        }
    }

    /// Builds a valid single-block Fixed-Huffman raw DEFLATE stream with ZERO interior block
    /// boundaries, proving that `capture_state_checkpoint` (`inflateCopy`) handles giant single
    /// blocks seamlessly.
    fn encode_single_fixed_huffman_block(data: &[u8]) -> Vec<u8> {
        fn push_lsb(bits: &mut Vec<u8>, val: u32, count: u8) {
            for i in 0..count {
                bits.push(((val >> i) & 1) as u8);
            }
        }
        fn push_msb(bits: &mut Vec<u8>, val: u32, count: u8) {
            for i in (0..count).rev() {
                bits.push(((val >> i) & 1) as u8);
            }
        }

        let mut bits = Vec::new();
        // BFINAL = 1, BTYPE = 01 (Fixed Huffman) -> 3 LSB bits: 1, 1, 0
        push_lsb(&mut bits, 0b011, 3);
        for &b in data {
            if b <= 143 {
                // 0..=143 -> 8-bit codes 00110000..=10111111 (0x30 + b)
                push_msb(&mut bits, 0x30 + b as u32, 8);
            } else {
                // 144..=255 -> 9-bit codes 110010000..=111111111 (0x190 + (b - 144))
                push_msb(&mut bits, 0x190 + (b as u32 - 144), 9);
            }
        }
        // End-of-block symbol 256 -> 7-bit code 0000000
        push_msb(&mut bits, 0, 7);

        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for (i, bit) in bits.into_iter().enumerate() {
            bytes[i / 8] |= bit << (i % 8);
        }
        bytes
    }

    #[test]
    fn inflate_copy_fallback_handles_giant_single_block_without_boundaries() {
        let plain = make_patterned_data(256 * 1024);
        let compressed = encode_single_fixed_huffman_block(&plain);

        let mut inf = SeekInflater::new(Framing::RawDeflate).unwrap();
        let mut in_pos = 0usize;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let mut snapshots = Vec::new();
        let mut next_snap = 40 * 1024u64;

        loop {
            let step_in = &compressed[in_pos..(in_pos + 1333).min(compressed.len())];
            let outcome = inf.step(step_in, &mut buf, Flush::Block).unwrap();
            in_pos += outcome.consumed;
            out.extend_from_slice(&buf[..outcome.produced]);

            // Single final block must NOT emit any non-last block boundaries before StreamEnd.
            assert!(
                !(outcome.block_boundary && !outcome.is_last_block),
                "unexpected interior block boundary in single-block stream"
            );

            if outcome.status != Status::StreamEnd && inf.total_out() >= next_snap {
                let cp = inf.capture_state_checkpoint().unwrap();
                assert!(!cp.is_block_boundary());
                next_snap = cp.out_offset() + 60 * 1024;
                snapshots.push(cp);
            }

            if outcome.status == Status::StreamEnd {
                break;
            }
        }

        assert_eq!(out, plain);
        assert!(snapshots.len() >= 3);

        // Verify each mid-block StateCopy snapshot can be restored multiple times concurrently.
        for cp in &snapshots {
            let tail1 = decompress_from_checkpoint(cp, &compressed);
            let tail2 = decompress_from_checkpoint(cp, &compressed);
            assert_eq!(tail1, &plain[cp.out_offset() as usize..]);
            assert_eq!(tail2, &plain[cp.out_offset() as usize..]);
        }
    }
}
