//! @id cri_acb
//! @name CRIWARE ACB (+ companion AWB)
//! @suffix .acb
//! @magic "@UTF"
//! @description Unpack CRIWARE .acb cue sheets with real cue names from both embedded AwbFile and companion .awb files.

fn utf_type_size(t) {
    if t == 0 || t == 1 { return 1; }
    if t == 2 || t == 3 { return 2; }
    if t == 4 || t == 5 || t == 8 || t == 10 { return 4; }
    if t == 6 || t == 7 || t == 9 || t == 11 { return 8; }
    throw `unsupported @UTF column type ${t}`;
}

fn utf_read_val(rd, t, str_off, data_off, str_enc) {
    if t == 0 { return rd.u8(); }
    if t == 1 { return rd.i8(); }
    if t == 2 { return rd.u16_be(); }
    if t == 3 { return rd.i16_be(); }
    if t == 4 { return rd.u32_be(); }
    if t == 5 { return rd.i32_be(); }
    if t == 6 { return rd.u64_be(); }
    if t == 7 {
        let hi = rd.i32_be();
        let lo = rd.u32_be();
        return (hi << 32) | lo;
    }
    if t == 8 { rd.skip(4); return 0; }
    if t == 9 { rd.skip(8); return 0; }
    if t == 10 {
        let rel = rd.u32_be();
        let saved = rd.pos();
        rd.seek(str_off + rel);
        let s = if str_enc == "utf-8" { rd.cstring() } else { rd.cstring(str_enc) };
        rd.seek(saved);
        return s;
    }
    if t == 11 {
        let rel = rd.u32_be();
        let len = rd.u32_be();
        return [data_off + rel, len];
    }
    throw `unsupported @UTF column type ${t}`;
}

fn utf_zero_val(t, data_off) {
    if t == 10 { return ""; }
    if t == 11 { return [data_off, 0]; }
    0
}

fn parse_utf(rd, base_off, wanted_cols) {
    rd.seek(base_off);
    rd.assert_magic("@UTF");
    let _table_size = rd.u32_be();
    let ver_hi = rd.u16_be();
    let rows_lo = rd.u16_be();
    let rows_rel = if ver_hi == 1 { rows_lo } else { (ver_hi << 16) | rows_lo };
    let str_enc = if ver_hi == 0 { "cp932" } else { "utf-8" };
    let rows_off = base_off + 8 + rows_rel;
    let str_off = base_off + 8 + rd.u32_be();
    let data_off = base_off + 8 + rd.u32_be();
    let _tbl_name_rel = rd.u32_be();
    let num_cols = rd.u16_be();
    let row_width = rd.u16_be();
    let num_rows = rd.u32_be();

    let col_names = [];
    let col_storage = [];
    let col_type = [];
    let col_const = [];
    let col_row_off = [];
    let col_keep = [];
    let cur_row_off = 0;

    for c in 0..num_cols {
        let fl = rd.u8();
        let st = fl & 0xF0;
        let tp = fl & 0x0F;
        let name_rel = rd.u32_be();
        let saved = rd.pos();
        rd.seek(str_off + name_rel);
        let cname = if str_enc == "utf-8" { rd.cstring() } else { rd.cstring(str_enc) };
        rd.seek(saved);

        let keep = wanted_cols.len() == 0 || wanted_cols.contains(cname);
        col_names.push(cname);
        col_storage.push(st);
        col_type.push(tp);
        col_keep.push(keep);

        if st == 0x10 {
            col_const.push(utf_zero_val(tp, data_off));
            col_row_off.push(0);
        } else if st == 0x30 {
            if keep {
                col_const.push(utf_read_val(rd, tp, str_off, data_off, str_enc));
            } else {
                rd.skip(utf_type_size(tp));
                col_const.push(());
            }
            col_row_off.push(0);
        } else if st == 0x50 {
            col_const.push(());
            col_row_off.push(cur_row_off);
            cur_row_off += utf_type_size(tp);
        } else {
            col_const.push(());
            col_row_off.push(0);
        }
    }

    let rows = [];
    for row_i in 0..num_rows {
        let row_base = rows_off + row_i * row_width;
        let rec = #{};
        for c in 0..num_cols {
            if !col_keep[c] { continue; }
            let st = col_storage[c];
            if st == 0x10 || st == 0x30 {
                rec[col_names[c]] = col_const[c];
            } else if st == 0x50 {
                rd.seek(row_base + col_row_off[c]);
                rec[col_names[c]] = utf_read_val(rd, col_type[c], str_off, data_off, str_enc);
            }
        }
        rows.push(rec);
    }
    rows
}

fn hex_u16(v) {
    let digits = "0123456789abcdef";
    let d3 = (v >> 12) & 0xF;
    let d2 = (v >> 8) & 0xF;
    let d1 = (v >> 4) & 0xF;
    let d0 = v & 0xF;
    "0x" + digits[d3..d3 + 1] + digits[d2..d2 + 1] + digits[d1..d1 + 1] + digits[d0..d0 + 1]
}

fn parse_afs2_index(rd, base_off) {
    rd.seek(base_off);
    rd.assert_magic("AFS2");
    let version = rd.u8();
    let offset_size = rd.u8();
    let id_size = rd.u8();
    let _pad = rd.u8();
    let count = rd.u32_le();
    let subkey = 0;
    let align = if version >= 2 {
        let a = rd.u16_le();
        subkey = rd.u16_le();
        a
    } else {
        rd.u32_le()
    };

    let ids = [];
    for i in 0..count {
        if id_size == 2 { ids.push(rd.u16_le()); }
        else if id_size == 4 { ids.push(rd.u32_le()); }
        else { throw `unsupported AFS2 id_size: ${id_size}`; }
    }
    let offsets = [];
    for i in 0..(count + 1) {
        if offset_size == 2 { offsets.push(rd.u16_le()); }
        else if offset_size == 4 { offsets.push(rd.u32_le()); }
        else { throw `unsupported AFS2 offset_size: ${offset_size}`; }
    }

    let by_id = #{};
    let ordered = [];
    for i in 0..count {
        let start = offsets[i];
        if align > 0 && (start % align) != 0 {
            start += align - (start % align);
        }
        let end = offsets[i + 1];
        if end < start { continue; }
        let abs_start = base_off + start;
        let len = end - start;
        let entry = [ids[i], abs_start, len];
        by_id[`${ids[i]}`] = entry;
        ordered.push(entry);
    }
    let attrs = if subkey != 0 { #{ "cri.subkey": hex_u16(subkey) } } else { #{} };
    #{ by_id: by_id, ordered: ordered, subkey: subkey, attrs: attrs }
}

fn detect_audio_ext(rd, off, len) {
    if len >= 4 {
        let h = rd.bytes_at(off, 4);
        if (h[0] & 0x7F) == 0x48 && (h[1] & 0x7F) == 0x43 && (h[2] & 0x7F) == 0x41 && h[3] == 0x00 {
            return ".hca";
        }
        if h[0] == 0x80 && h[1] == 0x00 {
            return ".adx";
        }
    }
    ".bin"
}

fn pad4(n) {
    let s = `${n}`;
    while s.len() < 4 { s = "0" + s; }
    s
}

fn sanitize_cue_name(name) {
    let s = name;
    s.trim();
    s.replace("\\", "_");
    s.replace("/", "_");
    s
}

// 1. Parse root ACB @UTF table
let root_rows = parse_utf(r, 0, [
    "AwbFile", "CueNameTable", "CueTable", "WaveformTable",
    "SynthTable", "SequenceTable", "TrackTable", "TrackEventTable"
]);
if root_rows.len() == 0 {
    throw "empty ACB @UTF root table";
}
let root = root_rows[0];

// 2. Index embedded AwbFile (if present) and optional companion .awb file
let mem_awb = ();
if "AwbFile" in root && root["AwbFile"] != () {
    let span = root["AwbFile"];
    if span[1] >= 16 {
        let magic = r.bytes_at(span[0], 4);
        if magic[0] == 0x41 && magic[1] == 0x46 && magic[2] == 0x53 && magic[3] == 0x32 {
            mem_awb = parse_afs2_index(r, span[0]);
        }
    }
}

let ext_rd = open_ext(".awb");
let ext_awb = ();
if ext_rd != () && ext_rd.len() >= 16 {
    let magic = ext_rd.bytes_at(0, 4);
    if magic[0] == 0x41 && magic[1] == 0x46 && magic[2] == 0x53 && magic[3] == 0x32 {
        ext_awb = parse_afs2_index(ext_rd, 0);
    }
}

// 3. Parse sub-tables needed to map CueName -> Waveform -> (MemoryAwbId / StreamAwbId)
let cue_names = [];
if "CueNameTable" in root && root["CueNameTable"] != () && root["CueNameTable"][1] > 0 {
    cue_names = parse_utf(r, root["CueNameTable"][0], ["CueName", "CueIndex"]);
}
let cues = [];
if "CueTable" in root && root["CueTable"] != () && root["CueTable"][1] > 0 {
    cues = parse_utf(r, root["CueTable"][0], ["ReferenceType", "ReferenceIndex"]);
}
let waveforms = [];
if "WaveformTable" in root && root["WaveformTable"] != () && root["WaveformTable"][1] > 0 {
    waveforms = parse_utf(r, root["WaveformTable"][0], ["Id", "MemoryAwbId", "StreamAwbId", "Streaming"]);
}
let synths = [];
if "SynthTable" in root && root["SynthTable"] != () && root["SynthTable"][1] > 0 {
    synths = parse_utf(r, root["SynthTable"][0], ["ReferenceItems"]);
}
let seqs = [];
if "SequenceTable" in root && root["SequenceTable"] != () && root["SequenceTable"][1] > 0 {
    seqs = parse_utf(r, root["SequenceTable"][0], ["TrackIndex"]);
}
let tracks = [];
if "TrackTable" in root && root["TrackTable"] != () && root["TrackTable"][1] > 0 {
    tracks = parse_utf(r, root["TrackTable"][0], ["EventIndex"]);
}
let track_events = [];
if "TrackEventTable" in root && root["TrackEventTable"] != () && root["TrackEventTable"][1] > 0 {
    track_events = parse_utf(r, root["TrackEventTable"][0], ["Command"]);
}

fn collect_waveforms(rd, ref_type, ref_idx, synths, seqs, tracks, track_events, depth) {
    let out = [];
    if depth > 8 || ref_idx < 0 { return out; }
    if ref_type == 1 {
        out.push(ref_idx);
        return out;
    }
    if ref_type == 2 {
        if ref_idx >= synths.len() { return out; }
        let syn = synths[ref_idx];
        if !("ReferenceItems" in syn) || syn["ReferenceItems"] == () { return out; }
        let span = syn["ReferenceItems"];
        let count = span[1] / 4;
        for i in 0..count {
            rd.seek(span[0] + i * 4);
            let sub_t = rd.u16_be();
            let sub_i = rd.u16_be();
            if sub_t == 1 {
                out.push(sub_i);
            } else if sub_t == 2 || sub_t == 3 {
                let nested = collect_waveforms(rd, sub_t, sub_i, synths, seqs, tracks, track_events, depth + 1);
                for w in nested { out.push(w); }
            }
        }
        return out;
    }
    if ref_type == 3 {
        if ref_idx >= seqs.len() { return out; }
        let sq = seqs[ref_idx];
        if !("TrackIndex" in sq) || sq["TrackIndex"] == () { return out; }
        let tspan = sq["TrackIndex"];
        let tcount = tspan[1] / 2;
        for ti in 0..tcount {
            rd.seek(tspan[0] + ti * 2);
            let tidx = rd.u16_be();
            if tidx >= tracks.len() { continue; }
            let tr = tracks[tidx];
            if !("EventIndex" in tr) || tr["EventIndex"] == () { continue; }
            let eidx = tr["EventIndex"];
            if eidx < 0 || eidx >= track_events.len() { continue; }
            let ev = track_events[eidx];
            if !("Command" in ev) || ev["Command"] == () { continue; }
            let cspan = ev["Command"];
            let cpos = cspan[0];
            let cend = cspan[0] + cspan[1];
            while cpos + 3 <= cend {
                rd.seek(cpos);
                let op = rd.u16_be();
                let plen = rd.u8();
                cpos += 3;
                if cpos + plen > cend { break; }
                if op == 0 { break; }
                // Opcode 2000 (0x07D0) = NoteOn(ref_type: u16_be, ref_idx: u16_be)
                if op == 2000 && plen >= 4 {
                    rd.seek(cpos);
                    let nt = rd.u16_be();
                    let ni = rd.u16_be();
                    let nested = collect_waveforms(rd, nt, ni, synths, seqs, tracks, track_events, depth + 1);
                    for w in nested { out.push(w); }
                }
                cpos += plen;
            }
        }
        return out;
    }
    out
}

let used_mem = #{};
let used_ext = #{};
let used_paths = #{};

for cn in cue_names {
    if !("CueName" in cn) || !("CueIndex" in cn) { continue; }
    let cue_name = sanitize_cue_name(cn["CueName"]);
    let cue_idx = cn["CueIndex"];
    if cue_name.len() == 0 || cue_idx < 0 || cue_idx >= cues.len() { continue; }
    let cue = cues[cue_idx];
    if !("ReferenceType" in cue) || !("ReferenceIndex" in cue) { continue; }

    let wf_ids = collect_waveforms(
        r, cue["ReferenceType"], cue["ReferenceIndex"],
        synths, seqs, tracks, track_events, 0
    );

    // Deduplicate waveform indices within one cue while keeping order
    let uniq_wfs = [];
    let seen_wf = #{};
    for wid in wf_ids {
        let key = `${wid}`;
        if !(key in seen_wf) {
            seen_wf[key] = true;
            uniq_wfs.push(wid);
        }
    }

    let part_no = 0;
    for wid in uniq_wfs {
        if wid < 0 || wid >= waveforms.len() { continue; }
        let wf = waveforms[wid];
        let streaming = if "Streaming" in wf && wf["Streaming"] != () { wf["Streaming"] } else { 0 };
        let legacy_id = if "Id" in wf && wf["Id"] != () { wf["Id"] } else { 65535 };
        let has_mem_col = "MemoryAwbId" in wf && wf["MemoryAwbId"] != ();
        let has_str_col = "StreamAwbId" in wf && wf["StreamAwbId"] != ();
        let mem_id = if has_mem_col { wf["MemoryAwbId"] } else if streaming != 1 { legacy_id } else { 65535 };
        let str_id = if has_str_col { wf["StreamAwbId"] } else if streaming >= 1 { legacy_id } else { 65535 };

        // Streaming == 1 (external) or 2 (prefetch: full track in external .awb, header snippet in embedded AwbFile)
        let target_rd = ();
        let target_entry = ();
        let from_ext = false;

        if streaming >= 1 && ext_awb != () && str_id != 65535 {
            let sk = `${str_id}`;
            if sk in ext_awb["by_id"] {
                target_rd = ext_rd;
                target_entry = ext_awb["by_id"][sk];
                from_ext = true;
            }
        }
        if target_entry == () && streaming != 1 && mem_awb != () && mem_id != 65535 {
            let mk = `${mem_id}`;
            if mk in mem_awb["by_id"] {
                target_rd = r;
                target_entry = mem_awb["by_id"][mk];
                from_ext = false;
            }
        }
        if target_entry == () { continue; }

        let awb_id = target_entry[0];
        let off = target_entry[1];
        let len = target_entry[2];
        let ext = detect_audio_ext(target_rd, off, len);

        let base_name = if uniq_wfs.len() > 1 {
            `${cue_name}_${part_no}`
        } else {
            cue_name
        };
        part_no += 1;

        let path = `${base_name}${ext}`;
        let dup_n = 1;
        while path in used_paths {
            dup_n += 1;
            path = `${base_name}_${dup_n}${ext}`;
        }
        used_paths[path] = true;

        let target_attrs = if from_ext { ext_awb["attrs"] } else { mem_awb["attrs"] };
        emit(path, target_rd.slice(off, len), target_attrs);
        if from_ext {
            used_ext[`${awb_id}`] = true;
            // For Streaming == 2 (prefetch), mark its paired embedded prefetch snippet as consumed
            if streaming == 2 && mem_id != 65535 {
                used_mem[`${mem_id}`] = true;
            }
        } else {
            used_mem[`${awb_id}`] = true;
        }
    }
}

// 4. Emit any unreferenced AWB streams under fallback IDs so no audio is lost
if ext_awb != () {
    for entry in ext_awb["ordered"] {
        let k = `${entry[0]}`;
        if k in used_ext { continue; }
        let ext = detect_audio_ext(ext_rd, entry[1], entry[2]);
        emit(`stream_${pad4(entry[0])}${ext}`, ext_rd.slice(entry[1], entry[2]), ext_awb["attrs"]);
    }
}
if mem_awb != () {
    for entry in mem_awb["ordered"] {
        let k = `${entry[0]}`;
        if k in used_mem { continue; }
        let ext = detect_audio_ext(r, entry[1], entry[2]);
        emit(`memory_${pad4(entry[0])}${ext}`, r.slice(entry[1], entry[2]), mem_awb["attrs"]);
    }
}
