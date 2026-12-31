//! What a build script does to put the source, or the list of its files, into a program.

use std::path::Path;

use crate::{pack, pack_list, LOCK, MANIFEST};

/// What a program carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Embed {
    /// The whole source, to hand out.
    Source,
    /// The manifest and the lock, to judge a copy with.
    List,
}

/// Write `OUT_DIR/graft.tar.gz` for [`crate::carry`]. Call it from the build script of a
/// crate two folders below the root of the source.
///
/// Only in a release build, or with `COLONY_CARRY_SOURCE=1`: packing takes a few seconds and
/// has to run again whenever any file of the source changes. Otherwise, and in a build that
/// is not from a git checkout, the file is empty and the program carries nothing.
///
/// # Panics
/// When it does not run as a build script.
pub fn embed(what: Embed) {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=COLONY_CARRY_SOURCE");
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let wanted = match var("COLONY_CARRY_SOURCE").as_str() {
        "" => var("PROFILE") == "release",
        set => set != "0",
    };
    let root = Path::new(&var("CARGO_MANIFEST_DIR")).join("../..");
    let archive = if wanted && root.join(MANIFEST).exists() {
        archive(what, &root, &var("CARGO_PKG_VERSION"))
    } else {
        Vec::new()
    };
    let to = Path::new(&var("OUT_DIR")).join("graft.tar.gz");
    std::fs::write(&to, archive).expect("cargo makes OUT_DIR writable");
}

fn archive(what: Embed, root: &Path, version: &str) -> Vec<u8> {
    // What git tracks can change with no tracked file changing.
    for name in [".git/index", ".git/HEAD", LOCK] {
        let path = root.join(name);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let packed = match what {
        Embed::Source => pack(root, version),
        Embed::List => pack_list(root, version),
    };
    match packed {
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
