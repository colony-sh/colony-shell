//! Packs the source of this checkout into the `colony` binary, for the `graft` builtin.
//!
//! Only in a release build, or with `COLONY_CARRY_SOURCE=1`: packing takes a few seconds and
//! has to run again whenever any file of the source changes. A build that is not from a git
//! checkout, such as one from crates.io, carries nothing.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=COLONY_CARRY_SOURCE");
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let wanted = match var("COLONY_CARRY_SOURCE").as_str() {
        "" => var("PROFILE") == "release",
        set => set != "0",
    };
    let root = Path::new(&var("CARGO_MANIFEST_DIR")).join("../..");
    let archive = if wanted && root.join(colony_graft::MANIFEST).exists() {
        carried(&root, &var("CARGO_PKG_VERSION"))
    } else {
        Vec::new()
    };
    let to = Path::new(&var("OUT_DIR")).join("source.tar.gz");
    std::fs::write(&to, archive).expect("cargo makes OUT_DIR writable");
}

fn carried(root: &Path, version: &str) -> Vec<u8> {
    // What git tracks can change with no tracked file changing.
    for name in [".git/index", ".git/HEAD", colony_graft::LOCK] {
        let path = root.join(name);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    match colony_graft::pack(root, version) {
        Ok(packed) => {
            for file in &packed.files {
                println!("cargo:rerun-if-changed={}", file.display());
            }
            packed.archive
        }
        Err(why) => {
            println!("cargo:warning=this build carries no source: {why}");
            Vec::new()
        }
    }
}
