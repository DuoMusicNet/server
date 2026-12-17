//! A stable identifier for the inputs to this build, independent of the
//! checkout location. The distribution also records the final binary hash.
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("source directory") {
        let entry = entry.expect("directory entry");
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let kind = entry.file_type().expect("source file type");
        if kind.is_dir() {
            collect(&entry.path(), files);
        } else if kind.is_file() {
            files.push(entry.path());
        }
    }
}

fn main() {
    let mut files: Vec<PathBuf> = [
        "Cargo.lock",
        "Cargo.toml",
        "build.rs",
        "protocol/Cargo.toml",
        "../docs/openapi.json",
        "../docs/module-openapi.json",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    for path in &files {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rerun-if-changed=src");
    collect(Path::new("src"), &mut files);
    println!("cargo:rerun-if-changed=protocol/src");
    collect(Path::new("protocol/src"), &mut files);
    files.sort();
    let mut hash = Sha256::new();
    for key in ["PROFILE", "TARGET"] {
        hash.update(env::var(key).unwrap_or_default());
        hash.update([0]);
    }
    for path in files {
        hash.update(path.to_str().expect("UTF-8 source path").as_bytes());
        hash.update([0]);
        hash.update(Sha256::digest(fs::read(path).expect("read source")));
    }
    println!("cargo:rustc-env=DOUBLEMUSIC_BUILD_ID={:x}", hash.finalize());
}
