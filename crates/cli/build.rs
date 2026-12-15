use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use flate2::Compression;
use flate2::write::GzEncoder;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_WEBUI");
    if env::var_os("CARGO_FEATURE_WEBUI").is_none() {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let webui_dir = manifest_dir.join("..").join("..").join("webui");
    let dist_html = webui_dir.join("dist").join("index.html");
    let out_gz = PathBuf::from(env::var("OUT_DIR").unwrap()).join("webui_index.html.gz");

    let mut latest_src = SystemTime::UNIX_EPOCH;
    for rel in [
        "index.html",
        "package.json",
        "vite.config.ts",
        "tsconfig.json",
        "svelte.config.js",
        "src",
    ] {
        track_and_max_mtime(&webui_dir.join(rel), &mut latest_src);
    }

    let dist_mtime = fs::metadata(&dist_html).and_then(|m| m.modified()).ok();
    let needs_build = dist_mtime.is_none_or(|t| t < latest_src);

    if needs_build {
        let pnpm = if cfg!(windows) { "pnpm.cmd" } else { "pnpm" };
        let status = Command::new(pnpm)
            .args(["run", "build"])
            .current_dir(&webui_dir)
            .status()
            .unwrap_or_else(|e| {
                panic!(
                    "failed to invoke '{pnpm}' to build WebUI ({e}); install pnpm or build with --no-default-features"
                )
            });
        assert!(status.success(), "WebUI build (`{pnpm} run build`) failed");
    }

    let html = fs::read(&dist_html)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dist_html.display()));
    let mut enc = GzEncoder::new(Vec::with_capacity(html.len() / 3), Compression::best());
    enc.write_all(&html).expect("gzip encode webui html");
    let gz = enc.finish().expect("finish gzip webui html");
    fs::write(&out_gz, gz).expect("write webui_index.html.gz");
}

fn track_and_max_mtime(path: &Path, latest: &mut SystemTime) {
    if !path.exists() {
        return;
    }
    println!("cargo:rerun-if-changed={}", path.display());
    if path.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                track_and_max_mtime(&entry.path(), latest);
            }
        }
    } else if let Ok(meta) = fs::metadata(path)
        && let Ok(mtime) = meta.modified()
        && mtime > *latest
    {
        *latest = mtime;
    }
}
