//! Embeds every file under `docs/site` into the module.
//!
//! Writes `$OUT_DIR/site.rs` with one `Resource` per file, sorted by URL path as
//! `StaticStore::lookup` requires. Content types come from the file extension and
//! etags from a hash of the contents, so an unchanged file keeps its etag across
//! builds. Dotfiles and names containing a space (editor and sync copies such as
//! `index 2.html`) are skipped.
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs};

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = manifest.join("../docs/site");
    let root = root.canonicalize().unwrap_or(root);
    println!("cargo:rerun-if-changed={}", root.display());

    let mut files = Vec::new();
    walk(&root, &root, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = String::new();
    writeln!(out, "/// Embedded site files, sorted by path for [`StaticStore::lookup`].").unwrap();
    writeln!(out, "static RESOURCES: [Resource; {}] = [", files.len()).unwrap();
    for (url, file) in &files {
        let body = fs::read(file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        writeln!(
            out,
            "    Resource {{ path: {url:?}, content_type: {:?}, etag: {:?}, body: include_bytes!({:?}), encodings: &[] }},",
            content_type(file),
            format!("\"{:016x}\"", fnv1a(&body)),
            file.display().to_string(),
        )
        .unwrap();
    }
    writeln!(out, "];").unwrap();

    let dest = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("site.rs");
    fs::write(&dest, out).unwrap_or_else(|e| panic!("write {}: {e}", dest.display()));
}

/// Collects `(url path, file path)` for every servable file below `dir`.
fn walk(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let entry = entry.expect("directory entry");
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') || name.contains(' ') {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type().expect("file type");
        if kind.is_dir() {
            walk(root, &path, files);
        } else if kind.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            let rel = path.strip_prefix(root).expect("below root");
            let mut url = String::new();
            for c in rel.components() {
                url.push('/');
                url.push_str(c.as_os_str().to_str().expect("utf-8 path"));
            }
            files.push((url, path));
        }
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("md") => "text/markdown; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

/// 64-bit FNV-1a, used for etags.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}
