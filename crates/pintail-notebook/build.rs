//! Builds the web app into the binary: every file of `web/dist` (the output of `npm run build`) becomes an entry of
//! `ASSETS`, written to `$OUT_DIR/assets.rs`. When `web/dist` is missing (a checkout where the web app was never
//! built, as in CI), the binary serves `src/fallback.html` instead, which says how to build it.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist = manifest.join("web").join("dist");
    let fallback = manifest.join("src").join("fallback.html");
    // a missing path would rerun this script on every build, so without web/dist watch web/, where it will appear
    let watched = if dist.is_dir() {
        dist.clone()
    } else {
        manifest.join("web")
    };
    println!("cargo::rerun-if-changed={}", watched.display());
    println!("cargo::rerun-if-changed={}", fallback.display());

    let mut files = Vec::new();
    if dist.join("index.html").is_file() {
        collect(&dist, &dist, &mut files);
    } else {
        files.push(("index.html".to_string(), fallback));
    }
    files.sort();

    let mut out = String::from("/// The files of the web app: path from its root, content type, bytes.\n");
    let _ = writeln!(out, "pub const BUILT: bool = {};", dist.join("index.html").is_file());
    out.push_str("pub static ASSETS: &[(&str, &str, &[u8])] = &[\n");
    for (path, file) in &files {
        let _ = writeln!(
            out,
            "    ({path:?}, {:?}, include_bytes!({:?})),",
            mime(path),
            file.display().to_string()
        );
    }
    out.push_str("];\n");
    let target = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("assets.rs");
    std::fs::write(target, out).expect("write assets.rs");
}

fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, files);
        } else if let Ok(relative) = path.strip_prefix(root) {
            let name = relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((name, path));
        }
    }
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}
