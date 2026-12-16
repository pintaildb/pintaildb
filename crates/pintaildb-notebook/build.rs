//! Builds the web app into the binary: every file of `web/dist` (the output of `npm run build`) becomes an entry of
//! `ASSETS`, written to `$OUT_DIR/assets.rs`. When `web/dist` is missing (a checkout where the web app was never
//! built, as in CI), the binary serves `src/fallback.html` instead, which says how to build it.
//!
//! `web/dist` isn't in git, and cargo doesn't build it: after a pull or a merge that changed the page, a build would
//! put the old page in the binary without a word. So the build warns when a file the page is built from is newer than
//! `web/dist`.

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
    let web = manifest.join("web");
    let sources = [
        "src",
        "index.html",
        "package.json",
        "package-lock.json",
        "vite.config.ts",
    ]
    .map(|p| web.join(p));
    if dist.is_dir() {
        for source in &sources {
            println!("cargo::rerun-if-changed={}", source.display());
        }
        warn_if_stale(&dist, &sources);
    }

    println!("cargo::rerun-if-env-changed=PINTAILDB_NOTEBOOK_REQUIRE_WEB");
    // a release must have the web app in it: without it the binary would only say how to build it
    if std::env::var_os("PINTAILDB_NOTEBOOK_REQUIRE_WEB").is_some_and(|v| v == "1")
        && !dist.join("index.html").is_file()
    {
        panic!(
            "PINTAILDB_NOTEBOOK_REQUIRE_WEB is set but {} has no index.html: run `npm ci && npm run build` in web/ first",
            dist.display()
        );
    }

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

/// Warns when one of `sources` changed after `dist` was built (its index.html was written).
fn warn_if_stale(dist: &Path, sources: &[PathBuf]) {
    let Some(built) = modified(&dist.join("index.html")) else {
        return;
    };
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for source in sources {
        newest_in(source, &mut newest);
    }
    if let Some((_, changed)) = newest.filter(|(time, _)| *time > built) {
        println!(
            "cargo::warning=the notebook's web page is older than its source ({} changed after web/dist was built): \
             the binary gets the old page. Run `npm run build` in crates/pintaildb-notebook/web, then build again.",
            changed.display()
        );
    }
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The newest file at or under `path`.
fn newest_in(path: &Path, newest: &mut Option<(std::time::SystemTime, PathBuf)>) {
    if path.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else { return };
        for entry in entries.flatten() {
            newest_in(&entry.path(), newest);
        }
    } else if let Some(time) = modified(path)
        && newest.as_ref().is_none_or(|(at, _)| time > *at)
    {
        *newest = Some((time, path.to_path_buf()));
    }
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
