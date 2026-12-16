//! CRIWARE HCA -> 16-bit PCM WAV (`smpl` loop-point aware) `anymount_wasm_v1` plugin.
//!
//! Features:
//! - Self-describing `"anymount.descriptor"` WASM Custom Section (zero-JIT discovery + UI params);
//! - Zero-blocking `anymount_probe()` (parses plaintext HCA header only, never runs crypto on `ls`);
//! - Lazy first-read key resolution with strict zero-tail HCA grammar validation (zero false positives):
//!   explicit `key` / sidecar `.hcakey` / `keys` pool -> plugin KV cache (`eff:<cookie>`,
//!   `master_keys` × `cri.subkey`) -> 0-KB pure-analytical Type 56 ciphertext-only recovery;
//! - Multi-instance shared `master_keys` caching via lock-free `kv_cas`.

mod recovery;

use std::cell::RefCell;

use cridecoder::hca::{ClHca, HcaInfo};

use crate::recovery::{
    HcaHeaderMeta, MASK56, derive_master_key_candidates, parse_hca_header_meta,
    recover_key_from_frames, validate_key_strict,
};

#[link(wasm_import_module = "anymount")]
unsafe extern "C" {
    fn source_size() -> i64;
    fn source_cookie() -> i64;
    fn read_source(offset: i64, dst_ptr: i32, dst_len: i32) -> i32;
    fn sibling_size(name_ptr: i32, name_len: i32) -> i64;
    fn read_sibling(
        name_ptr: i32,
        name_len: i32,
        offset: i64,
        dst_ptr: i32,
        dst_len: i32,
    ) -> i32;
    fn get_param(key_ptr: i32, key_len: i32, dst_ptr: i32, dst_cap: i32) -> i32;
    fn get_attr(key_ptr: i32, key_len: i32, dst_ptr: i32, dst_cap: i32) -> i32;
    fn kv_get(
        key_ptr: i32,
        key_len: i32,
        dst_ptr: i32,
        dst_cap: i32,
        ver_out_ptr: i32,
    ) -> i32;
    fn kv_cas(
        key_ptr: i32,
        key_len: i32,
        expected_ver: i64,
        val_ptr: i32,
        val_len: i32,
    ) -> i64;
}

const ABI_VERSION: i32 = 1;

const DESCRIPTOR_BYTES: &[u8] = br#"{"abi_version":1,"id":"hca_wav","name":"CRIWARE HCA -> WAV","description":"Decode CRIWARE HCA audio to random-access 16-bit PCM WAV with smpl loop points, AWB subkey support, and automatic Type 56 key recovery.","input_exts":[".hca"],"output_ext":".wav","params":[{"key":"auto_recover","label":"Auto-recover Type 56 key","kind":"boolean","default":true,"description":"Automatically recover unknown HCA Type 56 keys from ciphertext on first read and cache derived master keys across tracks."},{"key":"emit_smpl","label":"Embed WAV smpl loop","kind":"boolean","default":true,"description":"Append a standard WAV smpl chunk when the HCA track contains loop points."},{"key":"key","label":"Decryption key","kind":"string","secret":true,"placeholder":"0x... or ${env:HCA_KEY}","description":"Optional explicit 64-bit HCA decryption key (overrides auto-recovery)."},{"key":"keys","label":"Candidate key pool","kind":"string_list","advanced":true,"placeholder":"0x1234..., 0x5678...","description":"Additional candidate keys tried before ciphertext recovery (also supports sidecar .hcakey)."},{"key":"subkey","label":"Override AWB subkey","kind":"string","advanced":true,"placeholder":"0x35ef","description":"Optional 16-bit AWB subkey override when cri.subkey was not propagated from upstream."}]}"#;

#[used]
#[unsafe(link_section = "anymount.descriptor")]
static ANYMOUNT_DESCRIPTOR: [u8; DESCRIPTOR_BYTES.len()] = {
    let mut arr = [0u8; DESCRIPTOR_BYTES.len()];
    let mut i = 0;
    while i < DESCRIPTOR_BYTES.len() {
        arr[i] = DESCRIPTOR_BYTES[i];
        i += 1;
    }
    arr
};

// Probe state binary layout (16 bytes):
//   [0..4]  u32 LE: header_size
//   [4]     u8:     emit_smpl (0 or 1)
//   [5]     u8:     needs_type56_key (0 or 1)
//   [6..8]  u16 LE: effective AWB subkey (0 if none)
//   [8..16] reserved
const PROBE_STATE_LEN: usize = 16;

const KV_MASTER_KEYS: &[u8] = b"master_keys";
const MAX_CACHED_MASTER_KEYS: usize = 32;

#[unsafe(no_mangle)]
pub extern "C" fn anymount_abi_version() -> i32 {
    ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_alloc(size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    let len = size as usize;
    let mut buf = Vec::<u8>::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr as usize as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_dealloc(ptr: i32, size: i32) {
    if ptr == 0 || size <= 0 {
        return;
    }
    let len = size as usize;
    // SAFETY: Caller passes pointer and capacity originally returned by `anymount_alloc`.
    unsafe {
        let _ = Vec::from_raw_parts(ptr as usize as *mut u8, 0, len);
    }
}

fn host_source_size() -> u64 {
    let sz = unsafe { source_size() };
    sz.max(0) as u64
}

fn host_source_cookie() -> u64 {
    unsafe { source_cookie() as u64 }
}

fn host_read_source_exact(offset: u64, buf: &mut [u8]) -> Result<(), i32> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = unsafe {
            read_source(
                (offset + filled as u64) as i64,
                buf.as_mut_ptr().add(filled) as usize as i32,
                (buf.len() - filled) as i32,
            )
        };
        if n <= 0 {
            return Err(if n == 0 { -2 } else { n });
        }
        filled += n as usize;
    }
    Ok(())
}

fn host_get_param(key: &str) -> Option<String> {
    let needed = unsafe { get_param(key.as_ptr() as usize as i32, key.len() as i32, 0, 0) };
    if needed < 0 {
        return None;
    }
    let len = needed as usize;
    if len == 0 {
        return Some(String::new());
    }
    let mut buf = vec![0u8; len];
    let got = unsafe {
        get_param(
            key.as_ptr() as usize as i32,
            key.len() as i32,
            buf.as_mut_ptr() as usize as i32,
            len as i32,
        )
    };
    if got < 0 {
        return None;
    }
    buf.truncate((got as usize).min(len));
    String::from_utf8(buf).ok()
}

fn host_get_attr(key: &str) -> Option<String> {
    let needed = unsafe { get_attr(key.as_ptr() as usize as i32, key.len() as i32, 0, 0) };
    if needed < 0 {
        return None;
    }
    let len = needed as usize;
    if len == 0 {
        return Some(String::new());
    }
    let mut buf = vec![0u8; len];
    let got = unsafe {
        get_attr(
            key.as_ptr() as usize as i32,
            key.len() as i32,
            buf.as_mut_ptr() as usize as i32,
            len as i32,
        )
    };
    if got < 0 {
        return None;
    }
    buf.truncate((got as usize).min(len));
    String::from_utf8(buf).ok()
}

fn host_sibling_size(name: &str) -> Option<u64> {
    let sz = unsafe { sibling_size(name.as_ptr() as usize as i32, name.len() as i32) };
    if sz < 0 { None } else { Some(sz as u64) }
}

fn host_read_sibling_all(name: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let sz = host_sibling_size(name)? as usize;
    if sz == 0 || sz > max_bytes {
        return None;
    }
    let mut buf = vec![0u8; sz];
    let mut filled = 0usize;
    while filled < sz {
        let n = unsafe {
            read_sibling(
                name.as_ptr() as usize as i32,
                name.len() as i32,
                filled as i64,
                buf.as_mut_ptr().add(filled) as usize as i32,
                (sz - filled) as i32,
            )
        };
        if n <= 0 {
            return None;
        }
        filled += n as usize;
    }
    Some(buf)
}

fn host_kv_get(key: &[u8]) -> Option<(u64, Vec<u8>)> {
    let mut ver_bytes = [0u8; 8];
    let needed = unsafe {
        kv_get(
            key.as_ptr() as usize as i32,
            key.len() as i32,
            0,
            0,
            ver_bytes.as_mut_ptr() as usize as i32,
        )
    };
    if needed < 0 {
        return None;
    }
    let len = needed as usize;
    let mut buf = vec![0u8; len];
    let got = unsafe {
        kv_get(
            key.as_ptr() as usize as i32,
            key.len() as i32,
            if len == 0 { 0 } else { buf.as_mut_ptr() as usize as i32 },
            len as i32,
            ver_bytes.as_mut_ptr() as usize as i32,
        )
    };
    if got < 0 {
        return None;
    }
    buf.truncate((got as usize).min(len));
    Some((u64::from_le_bytes(ver_bytes), buf))
}

fn host_kv_cas(key: &[u8], expected_ver: i64, val: &[u8]) -> i64 {
    unsafe {
        kv_cas(
            key.as_ptr() as usize as i32,
            key.len() as i32,
            expected_ver,
            if val.is_empty() { 0 } else { val.as_ptr() as usize as i32 },
            val.len() as i32,
        )
    }
}

fn parse_u64_single(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if (s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        || s.bytes().any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'))
    {
        u64::from_str_radix(s, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

fn parse_u64_key(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((a, b)) = s.split_once(':') {
        let hi = parse_u64_single(a)?;
        let lo = parse_u64_single(b)?;
        return Some((hi << 32) | (lo & 0xFFFF_FFFF));
    }
    parse_u64_single(s)
}

fn combine_subkey(keycode: u64, subkey: u16) -> u64 {
    if subkey != 0 {
        let s = subkey as u64;
        keycode.wrapping_mul((s << 16) | ((!subkey).wrapping_add(2) as u64))
    } else {
        keycode
    }
}

fn parse_hcakey_bytes(bytes: &[u8], out: &mut Vec<(u64, u16)>) {
    if bytes.len() == 8
        && bytes
            .iter()
            .any(|&b| !b.is_ascii_graphic() && !b.is_ascii_whitespace())
    {
        let key = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        out.push((key, 0));
        return;
    }
    if bytes.len() == 10
        && bytes
            .iter()
            .any(|&b| !b.is_ascii_graphic() && !b.is_ascii_whitespace())
    {
        let key = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        let sub = u16::from_be_bytes(bytes[8..10].try_into().unwrap());
        out.push((key, sub));
        return;
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        for line in text.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            if let Some(k_str) = parts.next()
                && let Some(k) = parse_u64_key(k_str)
            {
                let sub = parts
                    .next()
                    .and_then(parse_u64_single)
                    .map(|v| v as u16)
                    .unwrap_or(0);
                out.push((k, sub));
            }
        }
    }
}

fn resolve_effective_subkey() -> u16 {
    if let Some(v) = host_get_param("subkey").as_deref().and_then(parse_u64_single) {
        return v as u16;
    }
    if let Some(v) = host_get_attr("cri.subkey")
        .as_deref()
        .and_then(parse_u64_single)
    {
        return v as u16;
    }
    0
}

fn collect_explicit_key_candidates(default_subkey: u16) -> Vec<(u64, u16)> {
    let mut cands: Vec<(u64, u16)> = Vec::new();

    if let Some(raw) = host_get_param("key").or_else(|| host_get_param("keycode"))
        && let Some(k) = parse_u64_key(&raw)
    {
        cands.push((k, default_subkey));
    }

    for sidecar in [".hcakey", "hcakey.txt"] {
        if let Some(bytes) = host_read_sibling_all(sidecar, 256 * 1024) {
            parse_hcakey_bytes(&bytes, &mut cands);
        }
    }
    if let Some(fname) = host_get_param("file_name") {
        let stem = match fname.rfind('.') {
            Some(i) if i > 0 => &fname[..i],
            _ => fname.as_str(),
        };
        let per_file = format!("{stem}.hcakey");
        if let Some(bytes) = host_read_sibling_all(&per_file, 64 * 1024) {
            parse_hcakey_bytes(&bytes, &mut cands);
        }
    }

    if let Some(raw_pool) = host_get_param("keys") {
        parse_hcakey_bytes(raw_pool.as_bytes(), &mut cands);
    }

    if default_subkey != 0 {
        for pair in &mut cands {
            if pair.1 == 0 {
                pair.1 = default_subkey;
            }
        }
    }

    let mut dedup = Vec::with_capacity(cands.len());
    for pair in cands {
        if !dedup.contains(&pair) {
            dedup.push(pair);
        }
    }
    dedup
}

fn parse_bool_param(name: &str, default: bool) -> bool {
    match host_get_param(name) {
        Some(v) => match v.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        None => default,
    }
}

fn eff_kv_key(cookie: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0..4].copy_from_slice(b"eff:");
    out[4..12].copy_from_slice(&cookie.to_le_bytes());
    out
}

fn kv_get_cached_effective_key(cookie: u64) -> Option<u64> {
    let key = eff_kv_key(cookie);
    let (_, val) = host_kv_get(&key)?;
    if val.len() == 8 {
        Some(u64::from_le_bytes(val.try_into().ok()?))
    } else {
        None
    }
}

fn kv_store_effective_key(cookie: u64, effective_key: u64) {
    let key = eff_kv_key(cookie);
    let _ = host_kv_cas(&key, -1, &effective_key.to_le_bytes());
}

fn kv_get_master_keys() -> Vec<u64> {
    let Some((_, val)) = host_kv_get(KV_MASTER_KEYS) else {
        return Vec::new();
    };
    val.as_chunks::<8>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
        .collect()
}

fn kv_insert_master_keys(new_keys: &[u64]) {
    if new_keys.is_empty() {
        return;
    }
    for _ in 0..8 {
        let (ver, mut keys) = match host_kv_get(KV_MASTER_KEYS) {
            Some((v, raw)) => (
                v as i64,
                raw.as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| u64::from_le_bytes(*c))
                    .collect::<Vec<_>>(),
            ),
            None => (0i64, Vec::new()),
        };
        let mut changed = false;
        for &mk in new_keys {
            let mk = mk & MASK56;
            if mk == 0 {
                continue;
            }
            if let Some(pos) = keys.iter().position(|&k| k == mk) {
                if pos != 0 {
                    keys.remove(pos);
                    keys.insert(0, mk);
                    changed = true;
                }
            } else {
                keys.insert(0, mk);
                changed = true;
            }
        }
        if !changed {
            return;
        }
        keys.truncate(MAX_CACHED_MASTER_KEYS);
        let mut encoded = Vec::with_capacity(keys.len() * 8);
        for k in &keys {
            encoded.extend_from_slice(&k.to_le_bytes());
        }
        if host_kv_cas(KV_MASTER_KEYS, ver, &encoded) > 0 {
            return;
        }
    }
}

/// Samples contiguous frame windows evenly spread across the file (minimizing host `read_source`
/// syscalls while capturing up to `max_frames` non-empty frames for validation/recovery).
fn sample_non_empty_frames(
    meta: &HcaHeaderMeta,
    src_size: u64,
    max_frames: usize,
) -> Result<Vec<Vec<u8>>, i32> {
    let fsz = meta.frame_size;
    let avail = ((src_size.saturating_sub(meta.header_size as u64)) / fsz as u64) as usize;
    if avail == 0 {
        return Ok(Vec::new());
    }
    let want = avail.min(max_frames);
    let windows = if want <= 128 { 1 } else { 8usize.min(avail) };
    let frames_per_win = want.div_ceil(windows).min(avail);
    let mut out = Vec::with_capacity(want);
    let mut chunk = Vec::new();
    for w in 0..windows {
        let start_frame = if windows == 1 {
            0
        } else {
            w * (avail.saturating_sub(frames_per_win)) / (windows - 1)
        };
        let count = frames_per_win.min(avail.saturating_sub(start_frame));
        if count == 0 {
            continue;
        }
        let byte_off = meta.header_size as u64 + start_frame as u64 * fsz as u64;
        chunk.resize(count * fsz, 0);
        host_read_source_exact(byte_off, &mut chunk)?;
        for i in 0..count {
            let f = &chunk[i * fsz..(i + 1) * fsz];
            if f.len() >= 6 && f[2..fsz - 2].iter().any(|&b| b != 0) {
                out.push(f.to_vec());
                if out.len() >= max_frames {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

/// Lazily resolves and strictly validates a Type 56 effective decryption key on first read.
fn resolve_type56_key_lazy(
    cookie: u64,
    src_size: u64,
    meta: &HcaHeaderMeta,
    subkey: u16,
) -> Result<u64, i32> {
    // 1. Fast path: per-file effective key already cached in host KV
    if let Some(cached) = kv_get_cached_effective_key(cookie) {
        return Ok(cached);
    }

    // Read a tiny validation sample (up to 16 non-empty frames) first
    let quick_frames_owned = sample_non_empty_frames(meta, src_size, 24)?;
    let quick_refs: Vec<&[u8]> = quick_frames_owned.iter().map(Vec::as_slice).collect();

    // 2. Explicit user key / sidecar `.hcakey` / `keys` pool
    let explicit = collect_explicit_key_candidates(subkey);
    if !explicit.is_empty() {
        if quick_refs.is_empty() {
            // Pure silence file: trust the first explicit key directly
            let eff = combine_subkey(explicit[0].0, explicit[0].1);
            kv_store_effective_key(cookie, eff);
            return Ok(eff);
        }
        for &(keycode, cand_sub) in &explicit {
            let eff = combine_subkey(keycode, cand_sub);
            if validate_key_strict(meta, &quick_refs, eff) {
                kv_store_effective_key(cookie, eff);
                kv_insert_master_keys(&[keycode]);
                return Ok(eff);
            }
            // Also test raw `keycode` directly in case user already pre-multiplied the subkey
            if cand_sub != 0 && validate_key_strict(meta, &quick_refs, keycode) {
                kv_store_effective_key(cookie, keycode);
                let derived = derive_master_key_candidates(keycode, cand_sub);
                kv_insert_master_keys(&derived);
                return Ok(keycode);
            }
        }
    }

    // 3. Shared cached `master_keys` × `subkey` (< 0.5 ms check)
    if !quick_refs.is_empty() {
        for mk in kv_get_master_keys() {
            let eff = combine_subkey(mk, subkey);
            if validate_key_strict(meta, &quick_refs, eff) {
                kv_store_effective_key(cookie, eff);
                return Ok(eff);
            }
            if subkey != 0 && validate_key_strict(meta, &quick_refs, mk) {
                kv_store_effective_key(cookie, mk);
                return Ok(mk);
            }
        }
    }

    // 4. 0-KB pure-analytical ciphertext-only Type 56 recovery (when `auto_recover = true`)
    if parse_bool_param("auto_recover", true) {
        let stat_owned = if meta.frame_count <= 24 {
            quick_frames_owned
        } else {
            sample_non_empty_frames(meta, src_size, 1536)?
        };
        if stat_owned.is_empty() {
            return Ok(0);
        }
        let stat_refs: Vec<&[u8]> = stat_owned.iter().map(Vec::as_slice).collect();
        if let Some(eff_key) = recover_key_from_frames(meta, &stat_refs) {
            kv_store_effective_key(cookie, eff_key);
            let derived = derive_master_key_candidates(eff_key, subkey);
            kv_insert_master_keys(&derived);
            return Ok(eff_key);
        }
    }

    // Distinct error code (-5): Type 56 key unavailable / could not be verified (never emit noise)
    Err(-5)
}

fn total_valid_samples(info: &HcaInfo) -> u64 {
    (info.block_count as u64 * info.samples_per_block as u64)
        .saturating_sub(info.encoder_delay as u64)
        .saturating_sub(info.encoder_padding as u64)
}

fn build_wav_header(info: &HcaInfo, total_pcm_bytes: u64, smpl_len: usize) -> [u8; 44] {
    let mut h = [0u8; 44];
    let riff_size = (36u64 + total_pcm_bytes + smpl_len as u64).min(u32::MAX as u64) as u32;
    let data_size = total_pcm_bytes.min(u32::MAX as u64) as u32;
    let channels = info.channel_count as u16;
    let sample_rate = info.sampling_rate;
    let block_align = channels * 2;
    let byte_rate = sample_rate.saturating_mul(block_align as u32);

    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&riff_size.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_size.to_le_bytes());
    h
}

fn build_smpl_chunk(info: &HcaInfo, emit_smpl: bool) -> Vec<u8> {
    if !emit_smpl || !info.loop_enabled {
        return Vec::new();
    }
    let spb = info.samples_per_block as u64;
    let delay = info.encoder_delay as u64;
    let start_sample = (info.loop_start_block as u64 * spb + info.loop_start_delay as u64)
        .saturating_sub(delay);
    let end_sample = (info.loop_end_block as u64 * spb
        + spb.saturating_sub(info.loop_end_padding as u64))
    .saturating_sub(delay)
    .saturating_sub(1);

    let sample_period_ns = if info.sampling_rate > 0 {
        (1_000_000_000u64 / info.sampling_rate as u64) as u32
    } else {
        0
    };

    let mut out = vec![0u8; 68];
    out[0..4].copy_from_slice(b"smpl");
    out[4..8].copy_from_slice(&60u32.to_le_bytes());
    out[16..20].copy_from_slice(&sample_period_ns.to_le_bytes());
    out[20..24].copy_from_slice(&60u32.to_le_bytes());
    out[36..40].copy_from_slice(&1u32.to_le_bytes());
    out[44..48].copy_from_slice(&0u32.to_le_bytes());
    out[48..52].copy_from_slice(&0u32.to_le_bytes());
    out[52..56].copy_from_slice(&(start_sample.min(u32::MAX as u64) as u32).to_le_bytes());
    out[56..60].copy_from_slice(&(end_sample.min(u32::MAX as u64) as u32).to_le_bytes());
    out[60..64].copy_from_slice(&0u32.to_le_bytes());
    out[64..68].copy_from_slice(&0u32.to_le_bytes());
    out
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_probe(out_meta_ptr: i32, out_meta_cap: i32) -> i64 {
    let src_size = host_source_size();
    if src_size < 16 {
        return -1;
    }
    let mut hdr8 = [0u8; 8];
    if host_read_source_exact(0, &mut hdr8).is_err() {
        return -1;
    }
    let Some(header_size) = ClHca::is_hca_file(&hdr8) else {
        return -1;
    };
    if !(10..=0x4000).contains(&header_size) || (header_size as u64) > src_size {
        return -1;
    }
    let mut full_hdr = vec![0u8; header_size];
    if host_read_source_exact(0, &mut full_hdr).is_err() {
        return -1;
    }

    let mut hca = Box::new(ClHca::new());
    if hca.decode_header(&full_hdr).is_err() {
        return -1;
    }
    let Ok(info) = hca.get_info() else {
        return -1;
    };
    let encoded_end = info.header_size as u64 + info.block_count as u64 * info.block_size as u64;
    if src_size < encoded_end || info.channel_count == 0 || info.block_size == 0 {
        return -1;
    }

    let hdr_meta = parse_hca_header_meta(&full_hdr);
    let needs_type56 = hdr_meta.as_ref().is_some_and(|m| m.ciph_type == 56);
    let subkey = if needs_type56 {
        // Touch sidecar names cheaply so probe cache invalidates if `.hcakey` is added/edited.
        let _ = host_sibling_size(".hcakey");
        let _ = host_sibling_size("hcakey.txt");
        if let Some(fname) = host_get_param("file_name") {
            let stem = match fname.rfind('.') {
                Some(i) if i > 0 => &fname[..i],
                _ => fname.as_str(),
            };
            let _ = host_sibling_size(&format!("{stem}.hcakey"));
        }
        resolve_effective_subkey()
    } else {
        0
    };

    let emit_smpl = parse_bool_param("emit_smpl", true);
    let smpl_len = if emit_smpl && info.loop_enabled { 68 } else { 0 };
    let total_samples = total_valid_samples(&info);
    let Some(total_pcm_bytes) = total_samples.checked_mul(info.channel_count as u64 * 2) else {
        return -1;
    };
    let Some(wav_len) = total_pcm_bytes.checked_add(44 + smpl_len as u64) else {
        return -1;
    };

    if out_meta_ptr != 0 && (out_meta_cap as usize) >= 4 + PROBE_STATE_LEN {
        let mut state = [0u8; 4 + PROBE_STATE_LEN];
        state[0..4].copy_from_slice(&(PROBE_STATE_LEN as u32).to_le_bytes());
        state[4..8].copy_from_slice(&(header_size as u32).to_le_bytes());
        state[8] = u8::from(emit_smpl);
        state[9] = u8::from(needs_type56);
        state[10..12].copy_from_slice(&subkey.to_le_bytes());
        // SAFETY: Host provided a valid writable buffer of at least `4 + PROBE_STATE_LEN` bytes.
        let dst = unsafe {
            std::slice::from_raw_parts_mut(out_meta_ptr as usize as *mut u8, 4 + PROBE_STATE_LEN)
        };
        dst.copy_from_slice(&state);
    }

    wav_len as i64
}

struct CachedDecoder {
    cookie: u64,
    emit_smpl: bool,
    subkey: u16,
    info: HcaInfo,
    hca: Box<ClHca>,
    wav_header: [u8; 44],
    smpl_chunk: Vec<u8>,
    total_pcm_bytes: u64,
    total_wav_bytes: u64,
    next_block: u32,
    pcm_block: Option<u32>,
    pcm_buf: Vec<i16>,
    raw_buf: Vec<u8>,
}

impl CachedDecoder {
    fn init(
        cookie: u64,
        header_size: usize,
        emit_smpl: bool,
        needs_type56: bool,
        subkey: u16,
    ) -> Result<Self, i32> {
        let src_size = host_source_size();
        let mut full_hdr = vec![0u8; header_size];
        host_read_source_exact(0, &mut full_hdr)?;

        let effective_key = if needs_type56 {
            let meta = parse_hca_header_meta(&full_hdr).ok_or(-3)?;
            resolve_type56_key_lazy(cookie, src_size, &meta, subkey)?
        } else {
            0
        };

        let mut hca = Box::new(ClHca::new());
        hca.decode_header(&full_hdr).map_err(|_| -3)?;
        if effective_key != 0 {
            hca.set_key(effective_key);
        }
        let info = hca.get_info().map_err(|_| -3)?;
        let total_samples = total_valid_samples(&info);
        let total_pcm_bytes = total_samples * info.channel_count as u64 * 2;
        let smpl_chunk = build_smpl_chunk(&info, emit_smpl);
        let wav_header = build_wav_header(&info, total_pcm_bytes, smpl_chunk.len());
        let total_wav_bytes = 44 + total_pcm_bytes + smpl_chunk.len() as u64;
        let pcm_buf = vec![0i16; info.channel_count as usize * info.samples_per_block];
        Ok(Self {
            cookie,
            emit_smpl,
            subkey,
            info,
            hca,
            wav_header,
            smpl_chunk,
            total_pcm_bytes,
            total_wav_bytes,
            next_block: u32::MAX,
            pcm_block: None,
            pcm_buf,
            raw_buf: Vec::new(),
        })
    }

    fn emit_block_pcm(
        &self,
        b: u32,
        offset: u64,
        pcm_req_start: u64,
        pcm_req_end: u64,
        dst: &mut [u8],
    ) {
        let channels = self.info.channel_count as usize;
        let bytes_per_sample_frame = (channels * 2) as u64;
        let spb = self.info.samples_per_block as u64;
        let delay = self.info.encoder_delay as u64;
        let block_raw_start = b as u64 * spb;
        let block_raw_end = block_raw_start + spb;

        let valid_raw_start = block_raw_start.max(delay);
        let valid_raw_end =
            block_raw_end.min(delay + self.total_pcm_bytes / bytes_per_sample_frame);
        if valid_raw_start >= valid_raw_end {
            return;
        }
        let valid_byte_start = (valid_raw_start - delay) * bytes_per_sample_frame;
        let valid_byte_end = (valid_raw_end - delay) * bytes_per_sample_frame;
        let copy_byte_start = valid_byte_start.max(pcm_req_start);
        let copy_byte_end = valid_byte_end.min(pcm_req_end);
        if copy_byte_start >= copy_byte_end {
            return;
        }
        // SAFETY: `self.pcm_buf` is initialized `[i16]` on strictly little-endian WASM32.
        let pcm_bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                self.pcm_buf.as_ptr().cast::<u8>(),
                self.pcm_buf.len() * 2,
            )
        };
        let src_start = ((copy_byte_start + delay * bytes_per_sample_frame)
            - block_raw_start * bytes_per_sample_frame) as usize;
        let copy_len = (copy_byte_end - copy_byte_start) as usize;
        let dst_start = (44 + copy_byte_start - offset) as usize;
        dst[dst_start..dst_start + copy_len]
            .copy_from_slice(&pcm_bytes[src_start..src_start + copy_len]);
    }

    fn read_range(&mut self, offset: u64, dst: &mut [u8]) -> Result<usize, i32> {
        if dst.is_empty() || offset >= self.total_wav_bytes {
            return Ok(0);
        }
        let end = offset
            .saturating_add(dst.len() as u64)
            .min(self.total_wav_bytes);
        let total_out = (end - offset) as usize;
        let mut written = 0usize;

        if offset < 44 {
            let h_start = offset as usize;
            let h_end = (end.min(44)) as usize;
            let n = h_end - h_start;
            dst[written..written + n].copy_from_slice(&self.wav_header[h_start..h_end]);
            written += n;
        }

        let pcm_end_abs = 44 + self.total_pcm_bytes;
        let cur_abs = offset + written as u64;
        if cur_abs < pcm_end_abs && written < total_out {
            let pcm_req_start = cur_abs - 44;
            let pcm_req_end = end.min(pcm_end_abs) - 44;
            let channels = self.info.channel_count as usize;
            let bytes_per_sample_frame = (channels * 2) as u64;
            let spb = self.info.samples_per_block as u64;
            let delay = self.info.encoder_delay as u64;
            let block_size = self.info.block_size as usize;

            let first_trimmed_sample = pcm_req_start / bytes_per_sample_frame;
            let last_trimmed_sample = (pcm_req_end - 1) / bytes_per_sample_frame;

            let first_block = ((first_trimmed_sample + delay) / spb) as u32;
            let last_block = (((last_trimmed_sample + delay) / spb) as u32)
                .min(self.info.block_count.saturating_sub(1));

            let decode_first = if self.pcm_block == Some(first_block) {
                self.emit_block_pcm(first_block, offset, pcm_req_start, pcm_req_end, dst);
                first_block.saturating_add(1)
            } else {
                first_block
            };

            if decode_first <= last_block {
                let fetch_start_block = if self.next_block == decode_first {
                    decode_first
                } else {
                    self.hca.decode_reset();
                    self.pcm_block = None;
                    let preroll = decode_first.saturating_sub(1);
                    self.next_block = preroll;
                    preroll
                };

                let num_fetch_blocks = (last_block - fetch_start_block + 1) as usize;
                let fetch_bytes = num_fetch_blocks * block_size;
                self.raw_buf.resize(fetch_bytes, 0);
                let raw_offset =
                    self.info.header_size as u64 + fetch_start_block as u64 * block_size as u64;
                host_read_source_exact(raw_offset, &mut self.raw_buf)?;

                for b in fetch_start_block..=last_block {
                    let rel = (b - fetch_start_block) as usize;
                    let block_slice = &mut self.raw_buf[rel * block_size..(rel + 1) * block_size];
                    self.hca.decode_block(block_slice).map_err(|_| -4)?;
                    self.next_block = b + 1;

                    if b < decode_first {
                        continue;
                    }

                    self.hca.read_samples_16(&mut self.pcm_buf);
                    self.pcm_block = Some(b);
                    self.emit_block_pcm(b, offset, pcm_req_start, pcm_req_end, dst);
                }
            }
            written += (pcm_req_end - pcm_req_start) as usize;
        }

        let cur_abs = offset + written as u64;
        if cur_abs >= pcm_end_abs && written < total_out && !self.smpl_chunk.is_empty() {
            let s_start = (cur_abs - pcm_end_abs) as usize;
            let s_end = (end - pcm_end_abs) as usize;
            let n = s_end.saturating_sub(s_start).min(total_out - written);
            dst[written..written + n].copy_from_slice(&self.smpl_chunk[s_start..s_start + n]);
            written += n;
        }

        Ok(written)
    }
}

thread_local! {
    static CACHED_DECODER: RefCell<Option<CachedDecoder>> = const { RefCell::new(None) };
}

#[unsafe(no_mangle)]
pub extern "C" fn anymount_read_range(
    offset: i64,
    dst_ptr: i32,
    dst_len: i32,
    state_ptr: i32,
    state_len: i32,
) -> i32 {
    if offset < 0 || dst_ptr == 0 || dst_len <= 0 {
        return 0;
    }
    if state_ptr == 0 || (state_len as usize) < PROBE_STATE_LEN {
        return -2;
    }
    // SAFETY: Host passes valid probe_state buffer of length `state_len`.
    let state =
        unsafe { std::slice::from_raw_parts(state_ptr as usize as *const u8, state_len as usize) };
    let header_size = u32::from_le_bytes(state[0..4].try_into().unwrap()) as usize;
    let emit_smpl = state[4] != 0;
    let needs_type56 = state[5] != 0;
    let subkey = u16::from_le_bytes(state[6..8].try_into().unwrap());
    let cookie = host_source_cookie();

    // SAFETY: Host provides valid writable output slice of length `dst_len`.
    let dst =
        unsafe { std::slice::from_raw_parts_mut(dst_ptr as usize as *mut u8, dst_len as usize) };

    CACHED_DECODER.with(|cell| {
        let mut guard = cell.borrow_mut();
        let need_init = match guard.as_ref() {
            Some(c) => c.cookie != cookie || c.emit_smpl != emit_smpl || c.subkey != subkey,
            None => true,
        };
        if need_init {
            match CachedDecoder::init(cookie, header_size, emit_smpl, needs_type56, subkey) {
                Ok(dec) => *guard = Some(dec),
                Err(code) => return code,
            }
        }
        match guard.as_mut().unwrap().read_range(offset as u64, dst) {
            Ok(n) => n as i32,
            Err(code) => code,
        }
    })
}
