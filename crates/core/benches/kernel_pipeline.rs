use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{InPlaceKernel, KernelChain, XorRepeatingKeyKernel};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const SIZES: &[(&str, usize)] = &[
    ("4KiB", 4 * 1024),
    ("32KiB", 32 * 1024),
    ("64KiB", 64 * 1024),
    ("256KiB", 256 * 1024),
    ("1MiB", 1024 * 1024),
    ("4MiB", 4 * 1024 * 1024),
];

const KEY_1: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];
const KEY_2: [u8; 4] = [0x13, 0x37, 0xCA, 0xFE];
const ADD_DELTA: u8 = 7;
const ROT_BITS: u32 = 3;

/// Pure AOT-vectorizable `AddByte` kernel.
#[derive(Debug)]
struct AddByteKernel(u8);

impl InPlaceKernel for AddByteKernel {
    fn apply(&self, _logical_offset: u64, buf: &mut [u8]) {
        let d = self.0;
        for b in buf.iter_mut() {
            *b = b.wrapping_add(d);
        }
    }

    fn name(&self) -> &'static str {
        "add_byte_aot"
    }
}

/// Pure AOT-vectorizable `RotateLeft` kernel.
#[derive(Debug)]
struct RotateLeftKernel(u32);

impl InPlaceKernel for RotateLeftKernel {
    fn apply(&self, _logical_offset: u64, buf: &mut [u8]) {
        let bits = self.0;
        for b in buf.iter_mut() {
            *b = b.rotate_left(bits);
        }
    }

    fn name(&self) -> &'static str {
        "rotate_left_aot"
    }
}

/// Bench-only historical reference for the removed 256-byte scalar LUT lowering (`AddByte + RotateLeft`).
#[derive(Debug)]
struct LegacyLut256Kernel([u8; 256]);

impl LegacyLut256Kernel {
    fn add_then_rot(delta: u8, rot: u32) -> Self {
        let mut lut = [0u8; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            *slot = (i as u8).wrapping_add(delta).rotate_left(rot);
        }
        Self(lut)
    }
}

impl InPlaceKernel for LegacyLut256Kernel {
    fn apply(&self, _logical_offset: u64, buf: &mut [u8]) {
        let lut = &self.0;
        for b in buf.iter_mut() {
            *b = lut[*b as usize];
        }
    }

    fn name(&self) -> &'static str {
        "legacy_lut_256"
    }
}

/// Ideal hand-fused 1-pass SIMD upper bound (theoretical ceiling of future Cranelift/Wasmtime JIT
/// fusion) for `Xor(K1) -> AddByte(7) -> RotateLeft(3) -> Xor(K2)`.
#[derive(Debug)]
struct IdealFused4OpKernel {
    k1: [u8; 4],
    k2: [u8; 4],
}

impl InPlaceKernel for IdealFused4OpKernel {
    fn apply(&self, logical_offset: u64, buf: &mut [u8]) {
        let start = (logical_offset & 3) as usize;
        let mut p1 = [0u8; 16];
        let mut p2 = [0u8; 16];
        for i in 0..16 {
            p1[i] = self.k1[(start + i) & 3];
            p2[i] = self.k2[(start + i) & 3];
        }
        let (chunks, rem) = buf.as_chunks_mut::<16>();
        for chunk in chunks {
            for i in 0..16 {
                let v = (chunk[i] ^ p1[i]).wrapping_add(ADD_DELTA);
                chunk[i] = v.rotate_left(ROT_BITS) ^ p2[i];
            }
        }
        for (i, b) in rem.iter_mut().enumerate() {
            let v = (*b ^ p1[i]).wrapping_add(ADD_DELTA);
            *b = v.rotate_left(ROT_BITS) ^ p2[i];
        }
    }

    fn name(&self) -> &'static str {
        "ideal_fused_4op"
    }
}

fn verify_bit_exact_equivalence() {
    let seed: Vec<u8> = (0..4099).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
    let offset = 13u64;

    let fused = IdealFused4OpKernel {
        k1: KEY_1,
        k2: KEY_2,
    };
    let mut out_fused = seed.clone();
    fused.apply(offset, &mut out_fused);

    let mut prod_chain = KernelChain::new();
    prod_chain.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_1.as_slice())).unwrap(),
    ));
    prod_chain.push(Arc::new(AddByteKernel(ADD_DELTA)));
    prod_chain.push(Arc::new(RotateLeftKernel(ROT_BITS)));
    prod_chain.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_2.as_slice())).unwrap(),
    ));
    let mut out_prod = seed.clone();
    prod_chain.apply(offset, &mut out_prod);

    let mut lut_chain = KernelChain::new();
    lut_chain.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_1.as_slice())).unwrap(),
    ));
    lut_chain.push(Arc::new(LegacyLut256Kernel::add_then_rot(ADD_DELTA, ROT_BITS)));
    lut_chain.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_2.as_slice())).unwrap(),
    ));
    let mut out_lut = seed;
    lut_chain.apply(offset, &mut out_lut);

    assert_eq!(out_prod, out_fused, "production KernelChain mismatch");
    assert_eq!(out_lut, out_fused, "legacy LUT mismatch");
}

fn bench_xor_x2(c: &mut Criterion) {
    let mut group = c.benchmark_group("cpu_xor_x2");
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_millis(1500));

    let combined_key: Vec<u8> = KEY_1.iter().zip(KEY_2.iter()).map(|(a, b)| a ^ b).collect();
    let single_xor = XorRepeatingKeyKernel::try_new(Arc::from(combined_key)).unwrap();

    let mut prod_2x = KernelChain::new();
    prod_2x.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_1.as_slice())).unwrap(),
    ));
    prod_2x.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_2.as_slice())).unwrap(),
    ));

    for &(label, size) in SIZES {
        group.throughput(Throughput::Bytes(size as u64));
        let mut buf: Vec<u8> = (0..size).map(|i| (i & 0xFF) as u8).collect();

        group.bench_with_input(BenchmarkId::new("single_xor_ref", label), &size, |b, _| {
            b.iter(|| {
                single_xor.apply(black_box(0), black_box(&mut buf));
            });
        });
        group.bench_with_input(
            BenchmarkId::new("prod_kernel_chain_l1_32k", label),
            &size,
            |b, _| {
                b.iter(|| {
                    prod_2x.apply(black_box(0), black_box(&mut buf));
                });
            },
        );
    }
    group.finish();
}

fn bench_obfuscation_4op(c: &mut Criterion) {
    verify_bit_exact_equivalence();

    let mut group = c.benchmark_group("cpu_4op_xor_add_rot_xor");
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_millis(1500));

    let fused = IdealFused4OpKernel {
        k1: KEY_1,
        k2: KEY_2,
    };

    let mut prod_chain = KernelChain::new();
    prod_chain.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_1.as_slice())).unwrap(),
    ));
    prod_chain.push(Arc::new(AddByteKernel(ADD_DELTA)));
    prod_chain.push(Arc::new(RotateLeftKernel(ROT_BITS)));
    prod_chain.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_2.as_slice())).unwrap(),
    ));

    let mut legacy_lut_chain = KernelChain::new();
    legacy_lut_chain.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_1.as_slice())).unwrap(),
    ));
    legacy_lut_chain.push(Arc::new(LegacyLut256Kernel::add_then_rot(
        ADD_DELTA, ROT_BITS,
    )));
    legacy_lut_chain.push(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_2.as_slice())).unwrap(),
    ));

    for &(label, size) in SIZES {
        group.throughput(Throughput::Bytes(size as u64));
        let mut buf: Vec<u8> = (0..size).map(|i| (i & 0xFF) as u8).collect();

        group.bench_with_input(
            BenchmarkId::new("ideal_jit_fused_1pass", label),
            &size,
            |b, _| {
                b.iter(|| {
                    fused.apply(black_box(0), black_box(&mut buf));
                });
            },
        );
        group.bench_with_input(
            BenchmarkId::new("prod_kernel_chain_l1_32k", label),
            &size,
            |b, _| {
                b.iter(|| {
                    prod_chain.apply(black_box(0), black_box(&mut buf));
                });
            },
        );
        group.bench_with_input(
            BenchmarkId::new("legacy_lut_256_ref", label),
            &size,
            |b, _| {
                b.iter(|| {
                    legacy_lut_chain.apply(black_box(0), black_box(&mut buf));
                });
            },
        );
    }
    group.finish();
}

criterion_group!(benches, bench_xor_x2, bench_obfuscation_4op);
criterion_main!(benches);
