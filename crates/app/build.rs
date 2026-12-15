#[cfg(windows)]
mod build_ico;

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.svg");
    println!("cargo:rerun-if-changed=build_ico.rs");

    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
        let svg_path = manifest_dir.join("..").join("..").join("assets").join("icon.svg");
        let online_ico = out_dir.join("icon.ico");
        let offline_ico = out_dir.join("icon-offline.ico");

        build_ico::generate_ico(&svg_path, &online_ico, &[16, 20, 24, 32, 48, 256], false);
        build_ico::generate_ico(&svg_path, &offline_ico, &[16, 20, 24, 32, 48], true);

        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id(online_ico.to_str().unwrap(), "1");
        res.set_icon_with_id(offline_ico.to_str().unwrap(), "2");
        res.set_manifest(build_ico::WINDOWS_MANIFEST);
        res.set("ProductName", "AnyMount");
        res.set("FileDescription", "AnyMount Desktop App");
        res.compile()
            .expect("failed to compile Windows icon resources for anymount-app");
    }
}
