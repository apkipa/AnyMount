use std::fmt;
use std::sync::Arc;

use crate::error::{VfsError, VfsErrorKind, VfsResult};

/// L1-cache-friendly chunk size used when multiple in-place kernels run over a large buffer.
///
/// Empirically verified on Windows 11 & Linux 6.18 (`bench/KERNEL_FUSION_BENCH.md`): tiling
/// multi-kernel passes at 32 KiB keeps intermediate bytes hot in L1d and improves throughput
/// by +13%–34% on >= 64 KiB reads compared to untiled sequential passes.
pub const KERNEL_L1_TILE_BYTES: usize = 32 * 1024;

/// Level 1 byte-independent in-place kernel:
/// output `buf[i]` must depend ONLY on `buf[i]` and `logical_offset + i`.
///
/// Kernels mutate the caller's read buffer directly in-place (zero extra heap allocations and
/// zero intermediate copies). Phase alignment across `BlobPlan::subrange` is handled uniformly
/// by [`KernelChain`] via per-kernel `offset_bias`.
pub trait InPlaceKernel: Send + Sync {
    fn apply(&self, logical_offset: u64, buf: &mut [u8]);
    fn name(&self) -> &'static str;
}

/// Repeating-key XOR kernel with word-wide fast-path friendly to Rust auto-vectorization (SIMD).
#[derive(Debug, Clone)]
pub struct XorRepeatingKeyKernel {
    key: Arc<[u8]>,
}

impl XorRepeatingKeyKernel {
    pub fn try_new(key: Arc<[u8]>) -> VfsResult<Self> {
        if key.is_empty() {
            return Err(VfsError::new(
                VfsErrorKind::InvalidPath,
                "XOR repeating key must not be empty",
            ));
        }
        Ok(Self { key })
    }

    pub fn key(&self) -> &[u8] {
        &self.key
    }
}

impl InPlaceKernel for XorRepeatingKeyKernel {
    fn apply(&self, logical_offset: u64, buf: &mut [u8]) {
        let klen = self.key.len();
        if klen == 0 || buf.is_empty() {
            return;
        }
        let start = (logical_offset % (klen as u64)) as usize;

        // Fast-path for 1/2/4/8-byte keys: broadcast into u64 so rustc auto-vectorizes to SSE/AVX/NEON.
        if matches!(klen, 1 | 2 | 4 | 8) {
            let mut pattern = [0u8; 8];
            for (i, slot) in pattern.iter_mut().enumerate() {
                *slot = self.key[(start + i) % klen];
            }
            let mask = u64::from_ne_bytes(pattern);
            let (chunks, rem) = buf.as_chunks_mut::<8>();
            for chunk in chunks {
                let v = u64::from_ne_bytes(*chunk);
                *chunk = (v ^ mask).to_ne_bytes();
            }
            for (i, b) in rem.iter_mut().enumerate() {
                *b ^= pattern[i];
            }
            return;
        }

        let mut idx = start;
        for b in buf.iter_mut() {
            *b ^= self.key[idx];
            idx += 1;
            if idx == klen {
                idx = 0;
            }
        }
    }

    fn name(&self) -> &'static str {
        "xor_repeating_key"
    }
}

#[derive(Clone)]
struct BoundKernel {
    kernel: Arc<dyn InPlaceKernel>,
    offset_bias: u64,
}

impl fmt::Debug for BoundKernel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundKernel")
            .field("name", &self.kernel.name())
            .field("offset_bias", &self.offset_bias)
            .finish()
    }
}

/// Ordered chain of algorithm-agnostic in-place byte kernels with exact `offset_bias` tracking
/// and L1-cache-friendly chunk tiling for multi-kernel reads over large buffers.
///
/// Backed by `Option<Arc<[BoundKernel]>>` (16 bytes via `NonNull` niche): empty chains allocate
/// zero heap memory, and cloning a non-empty chain is an `O(1)` atomic refcount bump.
///
/// TODO(v0.3/JIT): User-authored hot-path transforms (and optional multi-kernel SIMD128 fusion)
/// will compile via Wasmtime (Cranelift) and plug directly into `InPlaceKernel` without adding
/// unsafe executable-memory management to `anymount-core`.
#[derive(Debug, Clone, Default)]
pub struct KernelChain {
    steps: Option<Arc<[BoundKernel]>>,
}

impl KernelChain {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn as_slice(&self) -> &[BoundKernel] {
        self.steps.as_deref().unwrap_or(&[])
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// Appends an in-place kernel anchored at the current plan's logical offset `0`.
    pub fn push(&mut self, kernel: Arc<dyn InPlaceKernel>) {
        let cur = self.as_slice();
        let mut next = Vec::with_capacity(cur.len() + 1);
        next.extend_from_slice(cur);
        next.push(BoundKernel {
            kernel,
            offset_bias: 0,
        });
        self.steps = Some(Arc::from(next));
    }

    /// Shifts phase by `delta` when `BlobPlan::subrange` advances `base_offset` by `delta`.
    /// Works uniformly for every `InPlaceKernel` (XOR, AES-CTR, ChaCha20, custom Wasm kernels).
    pub fn shift_bias(&self, delta: u64) -> VfsResult<Self> {
        let cur = self.as_slice();
        if delta == 0 || cur.is_empty() {
            return Ok(self.clone());
        }
        let mut out = Vec::with_capacity(cur.len());
        for step in cur {
            let next_bias = step.offset_bias.checked_add(delta).ok_or_else(|| {
                VfsError::new(VfsErrorKind::InvalidPath, "kernel offset_bias overflow")
            })?;
            out.push(BoundKernel {
                kernel: Arc::clone(&step.kernel),
                offset_bias: next_bias,
            });
        }
        Ok(Self {
            steps: Some(Arc::from(out)),
        })
    }

    /// Executes all kernels in-place on `buf`, tiling at [`KERNEL_L1_TILE_BYTES`] when multiple
    /// kernels run on a buffer larger than L1d.
    pub fn apply(&self, logical_offset: u64, buf: &mut [u8]) {
        let steps = self.as_slice();
        if buf.is_empty() || steps.is_empty() {
            return;
        }
        if steps.len() == 1 || buf.len() <= KERNEL_L1_TILE_BYTES {
            for step in steps {
                step.kernel
                    .apply(logical_offset.wrapping_add(step.offset_bias), buf);
            }
            return;
        }
        for (i, tile) in buf.chunks_mut(KERNEL_L1_TILE_BYTES).enumerate() {
            let tile_off = logical_offset.wrapping_add((i * KERNEL_L1_TILE_BYTES) as u64);
            for step in steps {
                step.kernel
                    .apply(tile_off.wrapping_add(step.offset_bias), tile);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AddByteTestKernel(u8);
    impl InPlaceKernel for AddByteTestKernel {
        fn apply(&self, _logical_offset: u64, buf: &mut [u8]) {
            for b in buf.iter_mut() {
                *b = b.wrapping_add(self.0);
            }
        }
        fn name(&self) -> &'static str {
            "add_byte_test"
        }
    }

    #[test]
    fn xor_shift_bias_matches_unfolded_across_subrange() {
        let raw: Vec<u8> = (0u8..32).collect();
        let k1: Arc<[u8]> = Arc::from(&[0xDE, 0xAD, 0xBE][..]);
        let k2: Arc<[u8]> = Arc::from(&[0x11, 0x22, 0x33, 0x44][..]);

        // Ground truth: apply k1 on raw -> slice [5..21] -> apply k2
        let mut expected = raw.clone();
        for (i, b) in expected.iter_mut().enumerate() {
            *b ^= k1[i % k1.len()];
        }
        let mut expected = expected[5..21].to_vec();
        for (j, b) in expected.iter_mut().enumerate() {
            *b ^= k2[j % k2.len()];
        }

        // Chain: k1 -> shift_bias(5) -> k2
        let mut chain = KernelChain::new();
        chain.push(Arc::new(
            XorRepeatingKeyKernel::try_new(Arc::clone(&k1)).unwrap(),
        ));
        let mut shifted = chain.shift_bias(5).unwrap();
        shifted.push(Arc::new(
            XorRepeatingKeyKernel::try_new(Arc::clone(&k2)).unwrap(),
        ));
        assert_eq!(shifted.len(), 2);

        let mut actual = raw[5..21].to_vec();
        shifted.apply(0, &mut actual);
        assert_eq!(actual, expected);

        // Partial read at logical offset 3..11
        let mut partial = raw[8..16].to_vec();
        shifted.apply(3, &mut partial);
        assert_eq!(partial, expected[3..11]);
    }

    #[test]
    fn l1_tiled_multi_kernel_matches_untiled_across_tile_boundaries() {
        let len = KERNEL_L1_TILE_BYTES * 2 + 137;
        let offset = 19u64;
        let k1: Arc<[u8]> = Arc::from(&[0xDE, 0xAD, 0xBE][..]); // non-power-of-two period!
        let k2: Arc<[u8]> = Arc::from(&[0x13, 0x37, 0xCA, 0xFE, 0x55][..]);

        let seed: Vec<u8> = (0..len).map(|i| ((i * 73 + 11) & 0xFF) as u8).collect();
        let mut expected = seed.clone();
        for (i, b) in expected.iter_mut().enumerate() {
            let pos1 = offset as usize + i + 7;
            let pos2 = offset as usize + i;
            *b = ((*b ^ k1[pos1 % k1.len()]).wrapping_add(9)) ^ k2[pos2 % k2.len()];
        }

        let mut chain = KernelChain::new();
        chain.push(Arc::new(XorRepeatingKeyKernel::try_new(k1).unwrap()));
        chain = chain.shift_bias(7).unwrap();
        chain.push(Arc::new(AddByteTestKernel(9)));
        chain.push(Arc::new(XorRepeatingKeyKernel::try_new(k2).unwrap()));

        let mut actual = seed;
        chain.apply(offset, &mut actual);
        assert_eq!(actual, expected);
    }
}
