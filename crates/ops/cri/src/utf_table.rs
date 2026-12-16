//! Clean-room parser for CRIWARE `@UTF` binary metadata tables embedded in `.usm` headers.

use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub(crate) enum UtfValue {
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U32(u32),
    I32(i32),
    U64(u64),
    I64(i64),
    String(String),
    Skipped,
}

impl UtfValue {
    pub(crate) fn as_u32(&self) -> Option<u32> {
        match *self {
            Self::U8(v) => Some(u32::from(v)),
            Self::I8(v) => u32::try_from(v).ok(),
            Self::U16(v) => Some(u32::from(v)),
            Self::I16(v) => u32::try_from(v).ok(),
            Self::U32(v) => Some(v),
            Self::I32(v) => u32::try_from(v).ok(),
            Self::U64(v) => u32::try_from(v).ok(),
            Self::I64(v) => u32::try_from(v).ok(),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct UtfTable {
    pub(crate) rows: Vec<BTreeMap<String, UtfValue>>,
}

impl UtfTable {
    pub(crate) fn first_u32(&self, key: &str) -> Option<u32> {
        self.rows.first()?.get(key)?.as_u32()
    }

    #[allow(dead_code)]
    pub(crate) fn first_str(&self, key: &str) -> Option<&str> {
        self.rows.first()?.get(key)?.as_str()
    }
}

/// Parses a CRI `@UTF` metadata packet (handling optional standard CRI XOR obfuscation).
pub(crate) fn parse_utf_table(raw: &[u8]) -> Option<UtfTable> {
    if raw.len() < 32 {
        return None;
    }
    let owned: Vec<u8>;
    let buf: &[u8] = if &raw[0..4] == b"@UTF" {
        raw
    } else if raw[0] == 0x1F && raw[1] == 0x9E {
        // Standard CRI obfuscated @UTF table (xor_seed=0x655f, xor_mult=0x4115).
        owned = decrypt_utf(raw);
        if owned.len() < 32 || &owned[0..4] != b"@UTF" {
            return None;
        }
        &owned
    } else {
        return None;
    };

    let table_size = read_be_u32(buf, 4)? as usize;
    let body_end = 8usize.checked_add(table_size)?.min(buf.len());
    let body = &buf[8..body_end];
    if body.len() < 24 {
        return None;
    }

    // Header inside `body` (offsets relative to byte 8 of `@UTF`):
    // [0..2]  version (usually 0 or 1)
    // [2..4]  rows_offset (relative to body start? Actually in @UTF:
    //         bytes 8..12 = rows_offset (u32 BE) OR [8..10]=version, [10..12]=rows_offset
    //         Wait: standard @UTF layout has u32 BE rows_offset at body[0..4] when version==0!)
    // Specifically:
    //   body[0..4]:  rows_offset (u32 BE, or high 16 bits = version, low 16 bits = rows_offset when tiny)
    //   body[4..8]:  strings_offset (u32 BE)
    //   body[8..12]: data_offset (u32 BE)
    //   body[12..16]: table_name_offset (u32 BE)
    //   body[16..18]: column_count (u16 BE)
    //   body[18..20]: row_stride (u16 BE)
    //   body[20..24]: row_count (u32 BE)
    let rows_offset = read_be_u32(body, 0)? as usize;
    let strings_offset = read_be_u32(body, 4)? as usize;
    let data_offset = read_be_u32(body, 8)? as usize;
    let column_count = read_be_u16(body, 16)? as usize;
    let row_stride = read_be_u16(body, 18)? as usize;
    let row_count = read_be_u32(body, 20)? as usize;

    if column_count > 256 || row_count > 4096 {
        return None;
    }
    if strings_offset > body.len() || data_offset > body.len() || rows_offset > body.len() {
        return None;
    }

    struct ColSpec {
        name: String,
        storage: u8,
        val_type: u8,
        constant: Option<UtfValue>,
    }

    let mut cols = Vec::with_capacity(column_count);
    let mut pos = 24usize;
    for _ in 0..column_count {
        let flags = *body.get(pos)?;
        pos += 1;
        let storage = flags & 0xF0;
        let val_type = flags & 0x0F;
        let name = if (storage & 0x10) != 0 {
            let name_off = read_be_u32(body, pos)? as usize;
            pos += 4;
            read_cstr(body, strings_offset.checked_add(name_off)?)?
        } else {
            String::new()
        };
        let constant = if (storage & 0x20) != 0 {
            let (val, used) = read_typed_value(body, pos, val_type, strings_offset, data_offset)?;
            pos += used;
            Some(val)
        } else {
            None
        };
        cols.push(ColSpec {
            name,
            storage,
            val_type,
            constant,
        });
    }

    let mut rows = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let row_start = rows_offset.checked_add(r.checked_mul(row_stride)?)?;
        if row_start > body.len() {
            break;
        }
        let mut rpos = row_start;
        let mut map = BTreeMap::new();
        for col in &cols {
            let val = if let Some(ref c) = col.constant {
                Some(c.clone())
            } else if (col.storage & 0x40) != 0 {
                let (v, used) =
                    read_typed_value(body, rpos, col.val_type, strings_offset, data_offset)?;
                rpos += used;
                Some(v)
            } else {
                None
            };
            if let Some(v) = val
                && !col.name.is_empty()
            {
                map.insert(col.name.clone(), v);
            }
        }
        rows.push(map);
    }

    Some(UtfTable { rows })
}

fn decrypt_utf(raw: &[u8]) -> Vec<u8> {
    let mut out = raw.to_vec();
    let mut m: u32 = 0x655F;
    for b in &mut out {
        *b ^= (m & 0xFF) as u8;
        m = m.wrapping_mul(0x4115);
    }
    out
}

fn read_be_u16(buf: &[u8], off: usize) -> Option<u16> {
    let s: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(s))
}

fn read_be_u32(buf: &[u8], off: usize) -> Option<u32> {
    let s: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(s))
}

fn read_be_u64(buf: &[u8], off: usize) -> Option<u64> {
    let s: [u8; 8] = buf.get(off..off + 8)?.try_into().ok()?;
    Some(u64::from_be_bytes(s))
}

fn read_cstr(buf: &[u8], start: usize) -> Option<String> {
    let slice = buf.get(start..)?;
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    Some(String::from_utf8_lossy(&slice[..end]).into_owned())
}

fn read_typed_value(
    body: &[u8],
    pos: usize,
    val_type: u8,
    strings_offset: usize,
    data_offset: usize,
) -> Option<(UtfValue, usize)> {
    match val_type {
        0 => Some((UtfValue::U8(*body.get(pos)?), 1)),
        1 => Some((UtfValue::I8(*body.get(pos)? as i8), 1)),
        2 => Some((UtfValue::U16(read_be_u16(body, pos)?), 2)),
        3 => Some((UtfValue::I16(read_be_u16(body, pos)? as i16), 2)),
        4 => Some((UtfValue::U32(read_be_u32(body, pos)?), 4)),
        5 => Some((UtfValue::I32(read_be_u32(body, pos)? as i32), 4)),
        6 => Some((UtfValue::U64(read_be_u64(body, pos)?), 8)),
        7 => Some((UtfValue::I64(read_be_u64(body, pos)? as i64), 8)),
        8 => {
            let _ = read_be_u32(body, pos)?;
            Some((UtfValue::Skipped, 4))
        }
        10 => {
            let off = read_be_u32(body, pos)? as usize;
            let s = read_cstr(body, strings_offset.checked_add(off)?)?;
            Some((UtfValue::String(s), 4))
        }
        11 => {
            let off = read_be_u32(body, pos)? as usize;
            let len = read_be_u32(body, pos + 4)? as usize;
            let end = data_offset.checked_add(off)?.checked_add(len)?;
            if end > body.len() {
                return None;
            }
            Some((UtfValue::Skipped, 8))
        }
        _ => None,
    }
}
