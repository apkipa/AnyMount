//! Zero-dependency SVG -> multi-resolution Windows `.ico` synthesizer shared by
//! `crates/app/build.rs` and `crates/cli/build.rs` so zero derived binary `.ico` files are checked
//! into version control.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use flate2::Compression;
use flate2::write::ZlibEncoder;

/// Shared Windows application manifest: Per-Monitor V2 High-DPI, Long-Path awareness, UTF-8
/// active code page, Windows 10/11 compatibility, and Common Controls v6 visual styles.
pub const WINDOWS_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
    </windowsSettings>
  </application>
</assembly>
"#;

#[derive(Clone, Copy)]
struct Gradient {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    c1: [f32; 3],
    c2: [f32; 3],
}

enum Paint {
    Solid([f32; 3]),
    Grad(Gradient),
}

enum Shape {
    Segment {
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        radius: f32,
        paint: Paint,
    },
    Circle {
        cx: f32,
        cy: f32,
        r: f32,
        paint: Paint,
    },
}

/// Parses `svg_path` and writes a multi-resolution Windows `.ico` file into `out_path`.
pub fn generate_ico(svg_path: &Path, out_path: &Path, sizes: &[u32], desaturate: bool) {
    let svg = fs::read_to_string(svg_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", svg_path.display()));
    let shapes = parse_svg(&svg, desaturate);
    assert!(
        !shapes.is_empty(),
        "parsed zero shapes from {}",
        svg_path.display()
    );
    let ico = build_ico(&shapes, sizes);
    fs::write(out_path, ico)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", out_path.display()));
}

fn parse_svg(svg: &str, desaturate: bool) -> Vec<Shape> {
    let mut grads: HashMap<String, Gradient> = HashMap::new();
    let mut rest = svg;
    while let Some(pos) = rest.find("<linearGradient") {
        let after = &rest[pos..];
        let end = after
            .find("</linearGradient>")
            .expect("closing </linearGradient>");
        let block = &after[..end];
        let open_end = block.find('>').expect("gradient open tag");
        let open = &block[..open_end];
        let id = attr(open, "id").expect("gradient id").to_string();
        let x1 = attr_f32(open, "x1");
        let y1 = attr_f32(open, "y1");
        let x2 = attr_f32(open, "x2");
        let y2 = attr_f32(open, "y2");

        let mut stops = Vec::new();
        let mut srest = &block[open_end + 1..];
        while let Some(sp) = srest.find("<stop") {
            let sa = &srest[sp..];
            let se = sa.find('>').expect("stop close");
            if let Some(hex) = attr(&sa[..se], "stop-color") {
                stops.push(parse_hex(hex, desaturate));
            }
            srest = &sa[se + 1..];
        }
        assert!(stops.len() >= 2, "gradient '{id}' requires 2 stops");
        grads.insert(
            id,
            Gradient {
                x1,
                y1,
                x2,
                y2,
                c1: stops[0],
                c2: stops[1],
            },
        );
        rest = &after[end + "</linearGradient>".len()..];
    }

    let default_radius = svg
        .find("<g ")
        .and_then(|p| svg[p..].find('>').map(|e| &svg[p..p + e]))
        .and_then(|g| attr(g, "stroke-width"))
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(10.5)
        * 0.5;

    let mut shapes = Vec::new();
    let mut cursor = svg;
    while let Some(lt) = cursor.find('<') {
        let tag_start = &cursor[lt..];
        let Some(gt) = tag_start.find('>') else {
            break;
        };
        let tag = &tag_start[..gt];
        if tag.starts_with("<path ") {
            let d = attr(tag, "d").expect("path d");
            let nums: Vec<f32> = d
                .replace(['M', 'L', ','], " ")
                .split_whitespace()
                .map(|t| t.parse::<f32>().expect("path coord"))
                .collect();
            assert!(nums.len() == 4, "expected 4 coordinates in path '{d}'");
            let radius = attr(tag, "stroke-width")
                .and_then(|v| v.parse::<f32>().ok())
                .map(|w| w * 0.5)
                .unwrap_or(default_radius);
            let paint = resolve_paint(attr(tag, "stroke").expect("path stroke"), &grads, desaturate);
            shapes.push(Shape::Segment {
                ax: nums[0],
                ay: nums[1],
                bx: nums[2],
                by: nums[3],
                radius,
                paint,
            });
        } else if tag.starts_with("<circle ") {
            let paint = resolve_paint(attr(tag, "fill").expect("circle fill"), &grads, desaturate);
            shapes.push(Shape::Circle {
                cx: attr_f32(tag, "cx"),
                cy: attr_f32(tag, "cy"),
                r: attr_f32(tag, "r"),
                paint,
            });
        }
        cursor = &tag_start[gt + 1..];
    }
    shapes
}

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let pos = tag.find(&needle)?;
    let val = &tag[pos + needle.len()..];
    let end = val.find('"')?;
    Some(&val[..end])
}

fn attr_f32(tag: &str, name: &str) -> f32 {
    attr(tag, name)
        .unwrap_or_else(|| panic!("missing attribute '{name}' in '{tag}'"))
        .parse::<f32>()
        .unwrap_or_else(|e| panic!("invalid float for '{name}': {e}"))
}

fn parse_hex(hex: &str, desaturate: bool) -> [f32; 3] {
    let h = hex.trim().trim_start_matches('#');
    let v = u32::from_str_radix(h, 16).unwrap_or_else(|e| panic!("invalid hex '{hex}': {e}"));
    let r = ((v >> 16) & 0xFF) as f32;
    let g = ((v >> 8) & 0xFF) as f32;
    let b = (v & 0xFF) as f32;
    if desaturate {
        // Cool muted slate monochrome for daemon-offline tray icon.
        let lum = 0.299 * r + 0.587 * g + 0.114 * b;
        let mapped = 74.0 + (lum / 255.0) * 124.0;
        [
            (mapped * 0.90).min(255.0),
            (mapped * 0.97).min(255.0),
            (mapped * 1.08).min(255.0),
        ]
    } else {
        [r, g, b]
    }
}

fn resolve_paint(spec: &str, grads: &HashMap<String, Gradient>, desaturate: bool) -> Paint {
    if let Some(rest) = spec.strip_prefix("url(#")
        && let Some(id) = rest.strip_suffix(')')
    {
        return Paint::Grad(
            *grads
                .get(id)
                .unwrap_or_else(|| panic!("unknown gradient id '{id}'")),
        );
    }
    Paint::Solid(parse_hex(spec, desaturate))
}

#[inline]
fn eval_paint(paint: &Paint, x: f32, y: f32) -> [f32; 3] {
    match paint {
        Paint::Solid(c) => *c,
        Paint::Grad(g) => {
            let dx = g.x2 - g.x1;
            let dy = g.y2 - g.y1;
            let t = (((x - g.x1) * dx + (y - g.y1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
            [
                g.c1[0] + (g.c2[0] - g.c1[0]) * t,
                g.c1[1] + (g.c2[1] - g.c1[1]) * t,
                g.c1[2] + (g.c2[2] - g.c1[2]) * t,
            ]
        }
    }
}

#[inline]
fn dist_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let c1 = vx * wx + vy * wy;
    if c1 <= 0.0 {
        return (px - ax).hypot(py - ay);
    }
    let c2 = vx * vx + vy * vy;
    if c2 <= c1 {
        return (px - bx).hypot(py - by);
    }
    let b = c1 / c2;
    (px - (ax + b * vx)).hypot(py - (ay + b * vy))
}

fn render_rgba(shapes: &[Shape], size: u32) -> Vec<u8> {
    let s = size as usize;
    let sf = size as f32;
    let aa = (64.0 / sf) * 0.5;
    let aa_edge = (aa * 0.35).max(0.01);
    let ss: u32 = if size <= 48 { 6 } else { 2 };
    let inv_ss = 1.0 / (ss as f32);
    let inv_n = 1.0 / ((ss * ss) as f32);

    let mut rgba = vec![0u8; s * s * 4];
    for py in 0..size {
        for px in 0..size {
            let (mut acc_r, mut acc_g, mut acc_b, mut acc_a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for sy in 0..ss {
                let y = ((py as f32 + (sy as f32 + 0.5) * inv_ss) / sf) * 64.0;
                for sx in 0..ss {
                    let x = ((px as f32 + (sx as f32 + 0.5) * inv_ss) / sf) * 64.0;
                    let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                    for shape in shapes {
                        let (d, paint) = match shape {
                            Shape::Segment {
                                ax,
                                ay,
                                bx,
                                by,
                                radius,
                                paint,
                            } => (dist_seg(x, y, *ax, *ay, *bx, *by) - *radius, paint),
                            Shape::Circle { cx, cy, r, paint } => {
                                ((x - *cx).hypot(y - *cy) - *r, paint)
                            }
                        };
                        if d < aa {
                            let ca = (0.5 - d / aa_edge).clamp(0.0, 1.0);
                            if ca > 0.0 {
                                let c = eval_paint(paint, x, y);
                                let out_a = ca + a * (1.0 - ca);
                                if out_a > 0.0 {
                                    r = (c[0] * ca + r * a * (1.0 - ca)) / out_a;
                                    g = (c[1] * ca + g * a * (1.0 - ca)) / out_a;
                                    b = (c[2] * ca + b * a * (1.0 - ca)) / out_a;
                                    a = out_a;
                                }
                            }
                        }
                    }
                    acc_r += r * a;
                    acc_g += g * a;
                    acc_b += b * a;
                    acc_a += a;
                }
            }
            let out_a = acc_a * inv_n;
            let idx = (py as usize * s + px as usize) * 4;
            if out_a > 1e-6 {
                rgba[idx] = ((acc_r * inv_n) / out_a).clamp(0.0, 255.0).round() as u8;
                rgba[idx + 1] = ((acc_g * inv_n) / out_a).clamp(0.0, 255.0).round() as u8;
                rgba[idx + 2] = ((acc_b * inv_n) / out_a).clamp(0.0, 255.0).round() as u8;
                rgba[idx + 3] = (out_a * 255.0).clamp(0.0, 255.0).round() as u8;
            }
        }
    }
    rgba
}

fn build_ico(shapes: &[Shape], sizes: &[u32]) -> Vec<u8> {
    let mut frames = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let rgba = render_rgba(shapes, sz);
        let data = if sz >= 256 {
            encode_png(sz, &rgba)
        } else {
            encode_bmp_frame(sz, &rgba)
        };
        frames.push((sz, data));
    }

    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // ICO
    out.extend_from_slice(&(frames.len() as u16).to_le_bytes());

    let mut offset = (6 + frames.len() * 16) as u32;
    for (sz, data) in &frames {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0); // palette
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in frames {
        out.extend_from_slice(&data);
    }
    out
}

fn encode_bmp_frame(size: u32, rgba: &[u8]) -> Vec<u8> {
    let s = size as usize;
    let mask_stride = ((s + 31) >> 5) * 4;
    let mut out = Vec::with_capacity(40 + s * s * 4 + mask_stride * s);

    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&((s * s * 4) as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&[0u8; 16]); // pels/clr fields

    let mut and_mask = vec![0u8; mask_stride * s];
    for y in 0..s {
        let src_y = s - 1 - y; // bottom-up DIB
        for x in 0..s {
            let idx = (src_y * s + x) * 4;
            out.push(rgba[idx + 2]); // B
            out.push(rgba[idx + 1]); // G
            out.push(rgba[idx]); // R
            out.push(rgba[idx + 3]); // A
            if rgba[idx + 3] < 16 {
                and_mask[y * mask_stride + (x >> 3)] |= 0x80 >> (x & 7);
            }
        }
    }
    out.extend_from_slice(&and_mask);
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in bytes {
        c ^= b as u32;
        for _ in 0..8 {
            c = if (c & 1) != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn encode_png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let s = size as usize;
    let mut raw = Vec::with_capacity(s * (s * 4 + 1));
    for y in 0..s {
        raw.push(0); // filter type 0
        raw.extend_from_slice(&rgba[y * s * 4..(y + 1) * s * 4]);
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&raw).expect("zlib encode png");
    let idat = enc.finish().expect("finish png zlib");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA

    let mut out = Vec::with_capacity(64 + idat.len());
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    push_png_chunk(&mut out, b"IHDR", &ihdr);
    push_png_chunk(&mut out, b"IDAT", &idat);
    push_png_chunk(&mut out, b"IEND", &[]);
    out
}
