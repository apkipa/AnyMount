use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use flate2::Compression;
use flate2::write::GzEncoder;

#[cfg(windows)]
#[path = "../app/build_ico.rs"]
mod build_ico;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let svg_path = manifest_dir.join("..").join("..").join("assets").join("icon.svg");
    println!("cargo:rerun-if-changed={}", svg_path.display());
    println!("cargo:rerun-if-changed=../app/build_ico.rs");
    #[cfg(windows)]
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let ico_path = out_dir.join("icon.ico");
        build_ico::generate_ico(&svg_path, &ico_path, &[16, 20, 24, 32, 48, 256], false);
        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id(ico_path.to_str().unwrap(), "1");
        res.set_manifest(build_ico::WINDOWS_MANIFEST);
        res.set("ProductName", "AnyMount");
        res.set("FileDescription", "AnyMount Composable Graph VFS Engine");
        res.compile()
            .expect("failed to compile Windows icon resources for anymount");
    }

    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_WASM");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_WASM_WASMI");
    let has_wasmtime = env::var_os("CARGO_FEATURE_WASM").is_some();
    let has_wasmi = env::var_os("CARGO_FEATURE_WASM_WASMI").is_some();
    if has_wasmtime || has_wasmi {
        stage_official_wasm_plugins(&manifest_dir, has_wasmtime);
    }

    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_WEBUI");
    if env::var_os("CARGO_FEATURE_WEBUI").is_none() {
        return;
    }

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

/// Builds and stages official external WASM plugins (e.g. `plugins/hca-wav`) into
/// `<target>/<profile>/plugins/<id>.wasm` alongside `anymount.exe` without committing any
/// `.wasm` binaries into Git.
fn stage_official_wasm_plugins(manifest_dir: &Path, use_simd128: bool) {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let Some(profile_dir) = out_dir.ancestors().nth(3) else {
        return;
    };
    let repo_root = manifest_dir.join("..").join("..");
    let plugins_src_root = repo_root.join("plugins");
    let stage_dir = profile_dir.join("plugins");

    // Official plugin crates: (dir_name, cargo_artifact_stem, staged_plugin_id)
    const OFFICIAL_PLUGINS: &[(&str, &str, &str)] = &[
        ("hca-wav", "anymount_plugin_hca_wav", "hca_wav"),
        ("adx-wav", "anymount_plugin_adx_wav", "adx_wav"),
    ];

    for &(dir_name, artifact_stem, plugin_id) in OFFICIAL_PLUGINS {
        let plugin_dir = plugins_src_root.join(dir_name);
        let manifest_path = plugin_dir.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }

        let mut latest_src = SystemTime::UNIX_EPOCH;
        for rel in ["Cargo.toml", "Cargo.lock", "src"] {
            track_and_max_mtime(&plugin_dir.join(rel), &mut latest_src);
        }

        let variant_dir = if use_simd128 { "target-simd128" } else { "target-scalar" };
        let nested_target = plugin_dir.join("target").join(variant_dir);
        let built_wasm = nested_target
            .join("wasm32-unknown-unknown")
            .join("release")
            .join(format!("{artifact_stem}.wasm"));
        let staged_wasm = stage_dir.join(format!("{plugin_id}.wasm"));

        let built_mtime = fs::metadata(&built_wasm).and_then(|m| m.modified()).ok();
        let needs_compile = built_mtime.is_none_or(|t| t < latest_src);

        if needs_compile {
            let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let mut cmd = Command::new(cargo);
            cmd.args([
                "build",
                "--manifest-path",
                manifest_path.to_str().unwrap(),
                "--target",
                "wasm32-unknown-unknown",
                "--release",
                "--target-dir",
                nested_target.to_str().unwrap(),
            ]);
            cmd.env_remove("CARGO_ENCODED_RUSTFLAGS");
            if use_simd128 {
                cmd.env("RUSTFLAGS", "-C target-feature=+simd128,+bulk-memory");
            } else {
                cmd.env_remove("RUSTFLAGS");
            }
            match cmd.status() {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    println!(
                        "cargo:warning=failed to build official WASM plugin '{plugin_id}' (exit {status}); install target with `rustup target add wasm32-unknown-unknown`"
                    );
                    continue;
                }
                Err(e) => {
                    println!(
                        "cargo:warning=failed to invoke cargo for WASM plugin '{plugin_id}': {e}"
                    );
                    continue;
                }
            }
        }

        if !built_wasm.is_file() {
            continue;
        }

        let needs_copy = match (fs::metadata(&built_wasm), fs::metadata(&staged_wasm)) {
            (Ok(src_m), Ok(dst_m)) => {
                src_m.len() != dst_m.len()
                    || src_m.modified().ok() > dst_m.modified().ok()
            }
            (Ok(_), Err(_)) => true,
            _ => false,
        };

        if needs_copy {
            if let Err(e) = fs::create_dir_all(&stage_dir) {
                println!(
                    "cargo:warning=failed to create plugin staging dir {}: {e}",
                    stage_dir.display()
                );
                continue;
            }
            if let Err(e) = fs::copy(&built_wasm, &staged_wasm) {
                println!(
                    "cargo:warning=failed to stage WASM plugin {}: {e}",
                    staged_wasm.display()
                );
            }
        }
    }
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
