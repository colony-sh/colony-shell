//! Signing a lock, with the kind of SSH key that signs commits.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::manifest::{LOCK, SIGNATURE};
use crate::pack::lock_now;
use crate::{At, Error, Result};

/// What a signature is for, so that one made for a commit cannot stand in for it.
const NAMESPACE: &str = "graft";
const MAKER: &str = "maker";

fn failed(said: impl Into<String>) -> Error {
    Error::Command {
        command: "ssh-keygen".to_string(),
        said: said.into(),
    }
}

/// Whether `key`, an SSH public key, made `signature` of `lock`. Never for an empty key.
pub(crate) fn is_signed(key: &str, lock: &[u8], signature: &[u8]) -> Result<bool> {
    let key = key.trim();
    if key.is_empty() {
        return Ok(false);
    }
    // One line, or it could name a second key.
    if key.contains(['\n', '\r']) {
        return Err(Error::Malformed("the maker's key is not one line".into()));
    }
    let dir = tempfile::tempdir().at(std::env::temp_dir())?;
    let (allowed, sig) = (dir.path().join("allowed"), dir.path().join("sig"));
    std::fs::write(&allowed, format!("{MAKER} {key}\n")).at(&allowed)?;
    std::fs::write(&sig, signature).at(&sig)?;
    let mut child = Command::new("ssh-keygen")
        .args(["-Y", "verify", "-n", NAMESPACE, "-I", MAKER, "-f"])
        .arg(&allowed)
        .arg("-s")
        .arg(&sig)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| failed(e.to_string()))?;
    if let Some(mut stdin) = child.stdin.take() {
        // It stops reading when the signature is no good, and its status says so.
        let _ = stdin.write_all(lock);
    }
    let status = child.wait().map_err(|e| failed(e.to_string()))?;
    Ok(status.success())
}

/// Write the lock of the maker's repository `root` for a release of `version`, and sign it
/// with the SSH key in the file `key`. Returns the two files it wrote.
///
/// # Errors
/// When `root` cannot be read, or the key cannot sign.
pub fn sign(root: &Path, version: &str, key: &Path) -> Result<[PathBuf; 2]> {
    let (lock, sig) = (root.join(LOCK), root.join(SIGNATURE));
    std::fs::write(&lock, lock_now(root, version)?.render()?).at(&lock)?;
    // ssh-keygen asks before it replaces a signature.
    if sig.exists() {
        std::fs::remove_file(&sig).at(&sig)?;
    }
    let status = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-n", NAMESPACE, "-f"])
        .arg(key)
        .arg(&lock)
        .status()
        .map_err(|e| failed(e.to_string()))?;
    if status.success() {
        Ok([lock, sig])
    } else {
        Err(failed(format!("could not sign with {}", key.display())))
    }
}
