//! Sandboxed Rhai engine construction and QuickBMS-inspired host API bindings.

use std::sync::Arc;

use anymount_archive::{
    FlateKind, SiblingResolver, decompress_flate_bytes, open_sibling_blocking,
    validate_sibling_name,
};
use anymount_core::{InPlaceKernel, IoCtx, XorRepeatingKeyKernel};
use path_charset::{Charset, CharsetDetector, CrossEntropyDetector};
use parking_lot::Mutex;
use rhai::{Array, Blob, Dynamic, Engine, EvalAltResult, Map};

use crate::MAX_COLD_READ_BYTES;
use crate::plan::{PlanKind, ScriptPlanSpec, TocCollector};
use crate::reader::BinaryReader;

pub(crate) type RhaiResult<T> = Result<T, Box<EvalAltResult>>;

pub(crate) fn err_rt(msg: impl Into<String>) -> Box<EvalAltResult> {
    EvalAltResult::ErrorRuntime(Dynamic::from(msg.into()), rhai::Position::NONE).into()
}

pub(crate) fn check_non_neg_u64(v: i64, label: &str) -> Result<u64, Box<EvalAltResult>> {
    if v < 0 {
        return Err(err_rt(format!("{label} must be >= 0 (got {v})")));
    }
    Ok(v as u64)
}

pub(crate) fn check_non_neg_usize(v: i64, label: &str) -> Result<usize, Box<EvalAltResult>> {
    if v < 0 {
        return Err(err_rt(format!("{label} must be >= 0 (got {v})")));
    }
    usize::try_from(v).map_err(|_| err_rt(format!("{label} out of usize range: {v}")))
}

fn decode_hex_key(raw: &str) -> Result<Vec<u8>, Box<EvalAltResult>> {
    let trimmed = raw.trim();
    let cleaned: String = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Err(err_rt("hex key must not be empty"));
    }
    hex::decode(&cleaned).map_err(|e| err_rt(format!("invalid hex '{raw}': {e}")))
}

fn decode_bytes_with_encoding(raw: &[u8], encoding: &str) -> Result<String, Box<EvalAltResult>> {
    let cp = Charset::parse(encoding).map_err(|e| err_rt(e.to_string()))?;
    Ok(cp
        .decode_strict(raw)
        .unwrap_or_else(|| cp.decode_lossy(raw)))
}

fn trim_nul_suffix(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|&b| b == 0) {
        Some(idx) => &bytes[..idx],
        None => bytes,
    }
}

fn apply_xor_blob(mut blob: Blob, key: Vec<u8>) -> Result<Blob, Box<EvalAltResult>> {
    let kernel =
        XorRepeatingKeyKernel::try_new(Arc::from(key)).map_err(|e| err_rt(e.to_string()))?;
    kernel.apply(0, &mut blob);
    Ok(blob)
}

fn u64_to_i64(v: u64, label: &str) -> Result<i64, Box<EvalAltResult>> {
    i64::try_from(v).map_err(|_| err_rt(format!("{label} value {v} exceeds i64::MAX")))
}

pub(crate) fn base_sandbox_engine(max_ops: u64) -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(max_ops);
    engine.set_max_call_levels(32);
    engine.set_max_expr_depths(32, 32);
    engine.set_max_array_size(200_000);
    engine.set_max_string_size(16 * 1024 * 1024);
    engine.set_max_map_size(100_000);
    engine.on_print(|_| {});
    engine.on_debug(|_, _, _| {});
    engine
}

macro_rules! reg_int_readers {
    ($engine:expr; $( ($name:literal, $ty:ty, $mode:ident) ),* $(,)?) => {
        $(
            $engine.register_fn($name, |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
                let mut g = r.inner.lock();
                let b = g.read_array::<{ std::mem::size_of::<$ty>() }>()?;
                let val = reg_int_readers!(@decode $ty, $mode, g.big_endian, b);
                Ok(val as i64)
            });
        )*
    };
    (@decode $ty:ty, le, $_be:expr, $b:expr) => { <$ty>::from_le_bytes($b) };
    (@decode $ty:ty, be, $_be:expr, $b:expr) => { <$ty>::from_be_bytes($b) };
    (@decode $ty:ty, cur, $be:expr, $b:expr) => {
        if $be { <$ty>::from_be_bytes($b) } else { <$ty>::from_le_bytes($b) }
    };
}

macro_rules! reg_u64_readers {
    ($engine:expr; $( ($name:literal, $mode:ident) ),* $(,)?) => {
        $(
            $engine.register_fn($name, |r: &mut BinaryReader| -> Result<i64, Box<EvalAltResult>> {
                let mut g = r.inner.lock();
                let b = g.read_array::<8>()?;
                let v = reg_int_readers!(@decode u64, $mode, g.big_endian, b);
                u64_to_i64(v, $name)
            });
        )*
    };
}

macro_rules! reg_emit {
    ($engine:expr, $collector:expr, $name:literal, |$c:ident $(, $arg:ident : $ty:ty)*| $body:expr) => {{
        let $c = Arc::clone(&$collector);
        $engine.register_fn($name, move |$($arg: $ty),*| -> Result<(), Box<EvalAltResult>> { $body });
    }};
}

fn build_sibling_with_ext(archive_stem: &str, new_ext: &str) -> Result<String, Box<EvalAltResult>> {
    let trimmed = new_ext.trim();
    if trimmed.trim_start_matches('.').is_empty() {
        return Err(err_rt("open_ext extension must not be empty"));
    }
    let candidate = if trimmed.starts_with('.') {
        format!("{archive_stem}{trimmed}")
    } else {
        format!("{archive_stem}.{trimmed}")
    };
    validate_sibling_name(&candidate).map_err(|e| err_rt(e.to_string()))?;
    Ok(candidate)
}

fn open_sibling_impl(
    name: &str,
    siblings: &Option<Arc<dyn SiblingResolver>>,
    ctx: &IoCtx,
    collector: &Arc<Mutex<TocCollector>>,
) -> RhaiResult<Dynamic> {
    let clean = validate_sibling_name(name).map_err(|e| err_rt(e.to_string()))?;
    if let Some(cached) = collector.lock().lookup_cached_sibling(clean) {
        return Ok(match cached {
            Some((plan, size, idx)) => {
                Dynamic::from(BinaryReader::from_sibling(plan, ctx.clone(), size, idx))
            }
            None => Dynamic::UNIT,
        });
    }
    let Some(resolver) = siblings else {
        return Ok(Dynamic::UNIT);
    };
    let opened = open_sibling_blocking(resolver.as_ref(), clean, ctx)
        .map_err(|e| err_rt(format!("open_sibling('{clean}') failed: {e}")))?;
    let recorded = collector.lock().record_sibling(clean, opened)?;
    Ok(match recorded {
        Some((plan, size, idx)) => {
            Dynamic::from(BinaryReader::from_sibling(plan, ctx.clone(), size, idx))
        }
        None => Dynamic::UNIT,
    })
}

pub(crate) fn build_runtime_engine(
    max_ops: u64,
    ctx: IoCtx,
    archive_stem: String,
    siblings: Option<Arc<dyn SiblingResolver>>,
    collector: Arc<Mutex<TocCollector>>,
) -> Engine {
    let mut engine = base_sandbox_engine(max_ops);

    // Cooperative cancellation inside Rhai VM loop (every 4096 operations).
    let cancel = ctx.cancel.clone();
    engine.on_progress(move |ops| {
        if ops & 4095 == 0 && cancel.is_cancelled() {
            Some(Dynamic::from("CANCELLED"))
        } else {
            None
        }
    });

    // ---- BinaryReader cursor & navigation ----
    engine.register_type_with_name::<BinaryReader>("BinaryReader");
    engine.register_fn("len", |r: &mut BinaryReader| -> i64 { r.inner.lock().len() as i64 });
    engine.register_fn("pos", |r: &mut BinaryReader| -> i64 { r.inner.lock().pos as i64 });
    engine.register_fn("remaining", |r: &mut BinaryReader| -> i64 {
        let g = r.inner.lock();
        g.len().saturating_sub(g.pos) as i64
    });
    engine.register_fn("eof", |r: &mut BinaryReader| -> bool {
        let g = r.inner.lock();
        g.pos >= g.len()
    });
    engine.register_fn("set_big_endian", |r: &mut BinaryReader, be: bool| {
        r.inner.lock().big_endian = be;
    });
    engine.register_fn("seek", |r: &mut BinaryReader, off: i64| -> Result<(), Box<EvalAltResult>> {
        let target = check_non_neg_u64(off, "seek offset")?;
        let mut g = r.inner.lock();
        if target > g.len() {
            return Err(err_rt(format!("seek {target} past EOF {}", g.len())));
        }
        g.pos = target;
        Ok(())
    });
    engine.register_fn(
        "seek_end",
        |r: &mut BinaryReader, back: i64| -> Result<(), Box<EvalAltResult>> {
            let delta = check_non_neg_u64(back, "seek_end distance")?;
            let mut g = r.inner.lock();
            let len = g.len();
            if delta > len {
                return Err(err_rt(format!("seek_end {delta} before start (len={len})")));
            }
            g.pos = len - delta;
            Ok(())
        },
    );
    engine.register_fn("skip", |r: &mut BinaryReader, delta: i64| -> Result<(), Box<EvalAltResult>> {
        let mut g = r.inner.lock();
        let next = if delta >= 0 {
            g.pos.checked_add(delta as u64).ok_or_else(|| err_rt("skip overflow"))?
        } else {
            g.pos
                .checked_sub(delta.unsigned_abs())
                .ok_or_else(|| err_rt("skip underflow before 0"))?
        };
        if next > g.len() {
            return Err(err_rt(format!("skip to {next} past EOF {}", g.len())));
        }
        g.pos = next;
        Ok(())
    });
    engine.register_fn(
        "align",
        |r: &mut BinaryReader, boundary: i64| -> Result<(), Box<EvalAltResult>> {
            let b = check_non_neg_u64(boundary, "align boundary")?;
            if b == 0 {
                return Err(err_rt("align boundary must be > 0"));
            }
            let mut g = r.inner.lock();
            let rem = g.pos % b;
            if rem != 0 {
                let next = g.pos.checked_add(b - rem).ok_or_else(|| err_rt("align overflow"))?;
                if next > g.len() {
                    return Err(err_rt(format!("align to {next} past EOF {}", g.len())));
                }
                g.pos = next;
            }
            Ok(())
        },
    );

    // ---- Integer readers ----
    reg_int_readers!(
        engine;
        ("u8", u8, le), ("i8", i8, le),
        ("u16_le", u16, le), ("u16_be", u16, be), ("u16", u16, cur),
        ("i16_le", i16, le), ("i16_be", i16, be),
        ("u32_le", u32, le), ("u32_be", u32, be), ("u32", u32, cur),
        ("i32_le", i32, le), ("i32_be", i32, be), ("i32", i32, cur),
    );
    reg_u64_readers!(engine; ("u64_le", le), ("u64_be", be), ("u64", cur));

    // ---- Companion sibling access & reader-scoped zero-copy slicing ----
    engine.register_fn(
        "slice",
        |r: &mut BinaryReader, offset: i64, len: i64| -> RhaiResult<ScriptPlanSpec> {
            Ok(ScriptPlanSpec {
                kind: r.make_slice_plan(offset, len)?,
            })
        },
    );
    {
        let sibs = siblings.clone();
        let ctx_c = ctx.clone();
        let col = Arc::clone(&collector);
        engine.register_fn("open_sibling", move |name: &str| -> RhaiResult<Dynamic> {
            open_sibling_impl(name, &sibs, &ctx_c, &col)
        });
    }
    {
        let sibs = siblings;
        let ctx_c = ctx;
        let col = Arc::clone(&collector);
        engine.register_fn("open_ext", move |ext: &str| -> RhaiResult<Dynamic> {
            let target = build_sibling_with_ext(&archive_stem, ext)?;
            open_sibling_impl(&target, &sibs, &ctx_c, &col)
        });
    }

    // ---- Bytes, magic assertions, search, & strings ----
    engine.register_fn("bytes", |r: &mut BinaryReader, n: i64| -> RhaiResult<Blob> {
        r.read_n_bytes(n)
    });
    engine.register_fn("bytes_at", |r: &mut BinaryReader, off: i64, n: i64| -> RhaiResult<Blob> {
        r.read_n_bytes_at(off, n)
    });
    engine.register_fn(
        "assert_magic",
        |r: &mut BinaryReader, expected: &str| -> RhaiResult<()> {
            let got = r.read_n_bytes(expected.len() as i64)?;
            if got.as_slice() != expected.as_bytes() {
                return Err(err_rt(format!(
                    "magic mismatch: expected {:?}, got {:?}",
                    expected,
                    String::from_utf8_lossy(&got)
                )));
            }
            Ok(())
        },
    );
    engine.register_fn(
        "assert_magic_bytes",
        |r: &mut BinaryReader, expected: Blob| -> RhaiResult<()> {
            let got = r.read_n_bytes(expected.len() as i64)?;
            if got != expected {
                return Err(err_rt(format!(
                    "magic bytes mismatch: expected {}, got {}",
                    hex::encode(&expected),
                    hex::encode(&got)
                )));
            }
            Ok(())
        },
    );
    engine.register_fn("find", |r: &mut BinaryReader, pat: &str| -> RhaiResult<i64> {
        r.inner.lock().find_pattern(pat.as_bytes())
    });
    engine.register_fn("find_bytes", |r: &mut BinaryReader, pat: Blob| -> RhaiResult<i64> {
        r.inner.lock().find_pattern(&pat)
    });
    engine.register_fn("string", |r: &mut BinaryReader, n: i64| -> RhaiResult<String> {
        let raw = r.read_n_bytes(n)?;
        Ok(String::from_utf8_lossy(trim_nul_suffix(&raw)).into_owned())
    });
    engine.register_fn(
        "string",
        |r: &mut BinaryReader, n: i64, enc: &str| -> RhaiResult<String> {
            let raw = r.read_n_bytes(n)?;
            decode_bytes_with_encoding(trim_nul_suffix(&raw), enc)
        },
    );
    engine.register_fn("cstring", |r: &mut BinaryReader| -> RhaiResult<String> {
        let raw = r.inner.lock().read_cstring_bytes()?;
        Ok(String::from_utf8_lossy(&raw).into_owned())
    });
    engine.register_fn(
        "cstring",
        |r: &mut BinaryReader, enc: &str| -> RhaiResult<String> {
            let raw = r.inner.lock().read_cstring_bytes()?;
            decode_bytes_with_encoding(&raw, enc)
        },
    );

    // ---- MEMORY_FILE, crypto/codec, & encoding detection helpers ----
    engine.register_fn("mem_reader", BinaryReader::from_memory);
    engine.register_fn("from_hex", decode_hex_key);
    engine.register_fn("to_blob", |s: &str| -> Blob { s.as_bytes().to_vec() });
    engine.register_fn("crc32", |blob: Blob| -> i64 { crc32fast::hash(&blob) as i64 });
    engine.register_fn("xor_bytes", |blob: Blob, key_hex: &str| -> RhaiResult<Blob> {
        apply_xor_blob(blob, decode_hex_key(key_hex)?)
    });
    engine.register_fn("xor_bytes_raw", apply_xor_blob);
    engine.register_fn("inflate_bytes", |blob: Blob| -> RhaiResult<Blob> {
        decompress_flate_bytes(FlateKind::RawDeflate, &blob, MAX_COLD_READ_BYTES)
            .map_err(|e| err_rt(e.to_string()))
    });
    engine.register_fn("zlib_bytes", |blob: Blob| -> RhaiResult<Blob> {
        decompress_flate_bytes(FlateKind::Zlib, &blob, MAX_COLD_READ_BYTES)
            .map_err(|e| err_rt(e.to_string()))
    });
    engine.register_fn("decode_bytes", |blob: Blob, enc: &str| -> RhaiResult<String> {
        decode_bytes_with_encoding(trim_nul_suffix(&blob), enc)
    });
    engine.register_fn("detect_encoding", |samples: Array| -> RhaiResult<String> {
        let owned: Vec<Vec<u8>> = samples
            .into_iter()
            .map(|item| {
                item.try_cast::<Blob>()
                    .ok_or_else(|| err_rt("detect_encoding expects an array of byte Blobs"))
            })
            .collect::<Result<_, _>>()?;
        let refs: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        Ok(CrossEntropyDetector.detect(&refs).canonical_name().to_string())
    });

    // ---- Composable ScriptPlanSpec builder ----
    engine.register_type_with_name::<ScriptPlanSpec>("Plan");
    engine.register_fn("plan_slice", |offset: i64, len: i64| -> RhaiResult<ScriptPlanSpec> {
        Ok(ScriptPlanSpec {
            kind: PlanKind::Slice {
                source: None,
                offset: check_non_neg_u64(offset, "slice offset")?,
                len: check_non_neg_u64(len, "slice len")?,
            },
        })
    });
    engine.register_fn("plan_sparse", |len: i64| -> RhaiResult<ScriptPlanSpec> {
        Ok(ScriptPlanSpec {
            kind: PlanKind::Sparse {
                len: check_non_neg_u64(len, "sparse len")?,
            },
        })
    });
    engine.register_fn("plan_memory", |blob: Blob| -> ScriptPlanSpec {
        ScriptPlanSpec {
            kind: PlanKind::Memory(anymount_core::Bytes::from(blob)),
        }
    });
    engine.register_fn(
        "plan_deflate",
        |off: i64, z: i64, s: i64| -> RhaiResult<ScriptPlanSpec> {
            Ok(ScriptPlanSpec {
                kind: PlanKind::flate_slice(FlateKind::RawDeflate, off, z, s)?,
            })
        },
    );
    engine.register_fn("plan_zlib", |off: i64, z: i64, s: i64| -> RhaiResult<ScriptPlanSpec> {
        Ok(ScriptPlanSpec {
            kind: PlanKind::flate_slice(FlateKind::Zlib, off, z, s)?,
        })
    });
    engine.register_fn("plan_extents", |items: Array| -> RhaiResult<ScriptPlanSpec> {
        Ok(ScriptPlanSpec {
            kind: PlanKind::from_extents_array(items, "plan_extents")?,
        })
    });
    engine.register_fn(
        "xor_hex",
        |plan: ScriptPlanSpec, key_hex: &str| -> RhaiResult<ScriptPlanSpec> {
            let key = decode_hex_key(key_hex)?;
            Ok(ScriptPlanSpec {
                kind: PlanKind::Xor {
                    inner: Box::new(plan.kind),
                    key: Arc::from(key),
                },
            })
        },
    );
    engine.register_fn(
        "xor_bytes",
        |plan: ScriptPlanSpec, key: Blob| -> RhaiResult<ScriptPlanSpec> {
            if key.is_empty() {
                return Err(err_rt("XOR key must not be empty"));
            }
            Ok(ScriptPlanSpec {
                kind: PlanKind::Xor {
                    inner: Box::new(plan.kind),
                    key: Arc::from(key),
                },
            })
        },
    );
    engine.register_fn(
        "deflate",
        |plan: ScriptPlanSpec, size: i64| -> RhaiResult<ScriptPlanSpec> {
            Ok(ScriptPlanSpec {
                kind: PlanKind::flate_wrap(FlateKind::RawDeflate, plan.kind, size)?,
            })
        },
    );
    engine.register_fn(
        "zlib",
        |plan: ScriptPlanSpec, size: i64| -> RhaiResult<ScriptPlanSpec> {
            Ok(ScriptPlanSpec {
                kind: PlanKind::flate_wrap(FlateKind::Zlib, plan.kind, size)?,
            })
        },
    );

    // ---- Entry emission functions (QuickBMS `log` / `clog` / `append` equivalents) ----
    reg_emit!(engine, collector, "emit", |c, path: &str, plan: ScriptPlanSpec| {
        c.lock().emit_file(path, plan.kind, None)
    });
    reg_emit!(engine, collector, "emit", |c, path: &str, plan: ScriptPlanSpec, attrs: Map| {
        let mut guard = c.lock();
        let attrs = guard.intern_attrs(&attrs);
        guard.emit_file(path, plan.kind, attrs)
    });
    reg_emit!(engine, collector, "emit_dir", |c, path: &str| {
        c.lock().emit_dir(path)
    });
    reg_emit!(engine, collector, "emit_slice", |c, path: &str, offset: i64, len: i64| {
        let kind = PlanKind::Slice {
            source: None,
            offset: check_non_neg_u64(offset, "offset")?,
            len: check_non_neg_u64(len, "len")?,
        };
        c.lock().emit_file(path, kind, None)
    });
    reg_emit!(engine, collector, "emit_slice", |c, path: &str, offset: i64, len: i64, attrs: Map| {
        let kind = PlanKind::Slice {
            source: None,
            offset: check_non_neg_u64(offset, "offset")?,
            len: check_non_neg_u64(len, "len")?,
        };
        let mut guard = c.lock();
        let attrs = guard.intern_attrs(&attrs);
        guard.emit_file(path, kind, attrs)
    });
    reg_emit!(engine, collector, "emit_xor_slice", |c, path: &str, offset: i64, len: i64, key_hex: &str| {
        let kind = PlanKind::Xor {
            inner: Box::new(PlanKind::Slice {
                source: None,
                offset: check_non_neg_u64(offset, "offset")?,
                len: check_non_neg_u64(len, "len")?,
            }),
            key: Arc::from(decode_hex_key(key_hex)?),
        };
        c.lock().emit_file(path, kind, None)
    });
    reg_emit!(engine, collector, "emit_deflate", |c, path: &str, off: i64, z: i64, s: i64| {
        let kind = PlanKind::flate_slice(FlateKind::RawDeflate, off, z, s)?;
        c.lock().emit_file(path, kind, None)
    });
    reg_emit!(engine, collector, "emit_zlib", |c, path: &str, off: i64, z: i64, s: i64| {
        let kind = PlanKind::flate_slice(FlateKind::Zlib, off, z, s)?;
        c.lock().emit_file(path, kind, None)
    });
    reg_emit!(engine, collector, "emit_memory", |c, path: &str, blob: Blob| {
        c.lock()
            .emit_file(path, PlanKind::Memory(anymount_core::Bytes::from(blob)), None)
    });
    reg_emit!(engine, collector, "emit_extents", |c, path: &str, items: Array| {
        let kind = PlanKind::from_extents_array(items, "emit_extents")?;
        c.lock().emit_file(path, kind, None)
    });

    engine
}
