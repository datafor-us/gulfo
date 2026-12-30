//! Packs Gulfo Explorer, if it has been built (`npm run build` in `explorer/`), into the
//! server. `GULFO_EXPLORER_DIST` names another directory to pack as it is; empty, it packs none.

#[cfg(not(feature = "explorer"))]
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
}

#[cfg(feature = "explorer")]
fn main() {
    use std::fmt::Write as _;
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::io::Write as _;
    use std::path::{Path, PathBuf};

    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).expect("readable").map(|e| e.expect("readable").path()) {
            if e.is_dir() { walk(&e, out) } else { out.push(e) }
        }
    }

    /// The page's script, that opens the server's own library. The samples are those of
    /// explorer/app/public/main.js.
    const MAIN: &str = "import { createExplorer } from './gulfo-explorer.js';\n\ncreateExplorer('#root', {\n  source: '../',\n  examples: 'https://datafor-us.github.io/gulfo-sample-data/samples.json',\n});\n";

    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it"));
    let app = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it")).join("../../explorer/app");
    let given = std::env::var_os("GULFO_EXPLORER_DIST");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=GULFO_EXPLORER_DIST");
    let dist = match &given {
        Some(d) if d.is_empty() => None,
        Some(d) => Some(PathBuf::from(d)),
        None => Some(app.join("dist")),
    };
    let there = dist.filter(|d| d.join("index.html").is_file());
    if let Some(d) = given.as_ref().filter(|d| !d.is_empty() && there.is_none()) {
        panic!("GULFO_EXPLORER_DIST: no index.html in {}", d.display());
    }
    // a path that doesn't exist would make cargo build again each time: watch where it will be
    if let Some(d) = there.as_ref().or(Some(&app)).filter(|d| d.exists()) {
        println!("cargo::rerun-if-changed={}", d.display());
    }

    let mut files = vec![];
    if let Some(d) = &there {
        walk(d, &mut files);
        files.sort();
    }
    let mut code = String::from("static FILES: &[File] = &[\n");
    for (i, f) in files.iter().enumerate() {
        let name = f.strip_prefix(there.as_ref().expect("files")).expect("inside").to_str().expect("UTF-8").replace('\\', "/");
        let mut data = std::fs::read(f).expect("readable");
        if name == "main.js" && given.is_none() {
            data = MAIN.into();
        }
        let mut h = DefaultHasher::new();
        data.hash(&mut h);
        // fonts and pictures are compressed as they are
        let zip = ["html", "js", "css", "wasm", "svg", "json", "txt"].iter().any(|x| name.ends_with(&format!(".{x}")));
        if zip {
            let mut z = flate2::write::GzEncoder::new(vec![], flate2::Compression::best());
            z.write_all(&data).expect("in memory");
            data = z.finish().expect("in memory");
        }
        let to = out.join(format!("explorer-{i}"));
        std::fs::write(&to, data).expect("writable");
        writeln!(code, "File {{ name: {name:?}, gzip: {zip}, tag: \"\\\"{:016x}\\\"\", data: include_bytes!({to:?}) }},", h.finish())
            .expect("in memory");
    }
    code.push_str("];\n");
    std::fs::write(out.join("explorer.rs"), code).expect("writable");
}
