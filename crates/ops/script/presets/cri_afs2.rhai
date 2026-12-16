//! @id cri_afs2
//! @name CRIWARE AWB (AFS2)
//! @suffix .awb
//! @magic "AFS2"
//! @description Unpack CRIWARE AFS2 wave banks (.awb) into zero-copy .hca/.adx streams.

r.assert_magic("AFS2");
let version = r.u8();
let offset_size = r.u8();
let id_size = r.u8();
let _pad = r.u8();
let count = r.u32_le();

fn hex_u16(v) {
    let digits = "0123456789abcdef";
    let d3 = (v >> 12) & 0xF;
    let d2 = (v >> 8) & 0xF;
    let d1 = (v >> 4) & 0xF;
    let d0 = v & 0xF;
    "0x" + digits[d3..d3 + 1] + digits[d2..d2 + 1] + digits[d1..d1 + 1] + digits[d0..d0 + 1]
}

let subkey = 0;
let align = if version >= 2 {
    let a = r.u16_le();
    subkey = r.u16_le();
    a
} else {
    r.u32_le()
};
let entry_attrs = if subkey != 0 { #{ "cri.subkey": hex_u16(subkey) } } else { #{} };

let ids = [];
for i in 0..count {
    if id_size == 2 {
        ids.push(r.u16_le());
    } else if id_size == 4 {
        ids.push(r.u32_le());
    } else {
        throw `unsupported AFS2 id_size: ${id_size}`;
    }
}

let offsets = [];
for i in 0..(count + 1) {
    if offset_size == 2 {
        offsets.push(r.u16_le());
    } else if offset_size == 4 {
        offsets.push(r.u32_le());
    } else {
        throw `unsupported AFS2 offset_size: ${offset_size}`;
    }
}

for i in 0..count {
    let raw_start = offsets[i];
    let end = offsets[i + 1];
    if end < raw_start {
        throw `invalid AFS2 entry ${i}: end ${end} < start ${raw_start}`;
    }
    if end == raw_start {
        continue;
    }
    let start = raw_start;
    if align > 0 && (start % align) != 0 {
        start += align - (start % align);
    }
    if end < start {
        continue;
    }
    let len = end - start;

    let ext = ".bin";
    if len >= 4 {
        let h = r.bytes_at(start, 4);
        if (h[0] & 0x7F) == 0x48 && (h[1] & 0x7F) == 0x43 && (h[2] & 0x7F) == 0x41 && h[3] == 0x00 {
            ext = ".hca";
        } else if h[0] == 0x80 && h[1] == 0x00 {
            ext = ".adx";
        }
    }

    let id_str = `${ids[i]}`;
    while id_str.len() < 4 {
        id_str = "0" + id_str;
    }
    emit_slice(`${id_str}${ext}`, start, len, entry_attrs);
}
