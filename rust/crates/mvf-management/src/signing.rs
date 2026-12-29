//! Ed25519 keys and signatures: made where packages and bundles are built, checked on the edge.
//!
//! A signature covers [`signing_bytes`]: a subject (what is signed) and every file's SHA-256.
//! Signing uses `ring`, verification an independent implementation (`ed25519-dalek`).

use std::path::Path;

use ed25519_dalek::{Signature, VerifyingKey};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Map, Value, json};

use crate::preview::{base64, unbase64};
use crate::upload::{key_id, parse_key, signing_bytes};

fn err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// Creates `dir/signer.pk8` (the private key, mode 0600) and `dir/signer.pub` (its
/// `ed25519:<hex>` id). Refuses to overwrite a key.
pub fn keygen(dir: &Path) -> std::io::Result<String> {
    let private = dir.join("signer.pk8");
    if private.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", private.display()),
        ));
    }
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(err)?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(err)?;
    let id = key_id(pair.public_key().as_ref());
    std::fs::create_dir_all(dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options.open(&private)?.write_all(pkcs8.as_ref())?;
    keep_private(&private);
    std::fs::write(dir.join("signer.pub"), format!("{id}\n"))?;
    Ok(id)
}

/// On Windows, takes away what a private key's folder would let others read: its owner, the system
/// and administrators keep it. Elsewhere the file's mode does this. Only for keys that no service
/// reads.
pub fn keep_private(file: &Path) {
    if !cfg!(windows) {
        return;
    }
    let done = std::process::Command::new("icacls")
        .arg(file)
        .args([
            "/inheritance:r",
            "/grant:r",
            "*S-1-3-4:F",
            "*S-1-5-18:F",
            "*S-1-5-32-544:F",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !done {
        eprintln!(
            "warning: {}: could not restrict who reads it; check its permissions",
            file.display()
        );
    }
}

/// `{key, sig}` of `subject` and `files` with the PKCS#8 key at `key`.
pub fn sign(key: &Path, subject: &str, files: &Map<String, Value>) -> std::io::Result<Value> {
    let pair = Ed25519KeyPair::from_pkcs8(&std::fs::read(key)?).map_err(err)?;
    let sig = pair.sign(&signing_bytes(subject, files));
    Ok(json!({
        "key": key_id(pair.public_key().as_ref()),
        "sig": base64(sig.as_ref()),
    }))
}

/// Accepts `signature` when one of `trusted` made it over exactly `subject` and `files`.
pub fn verify(
    trusted: &[String],
    signature: &Value,
    subject: &str,
    files: &Map<String, Value>,
) -> Result<String, String> {
    let (Some(key), Some(sig)) = (signature["key"].as_str(), signature["sig"].as_str()) else {
        return Err("unsigned: the signature has no {key, sig}".into());
    };
    if !trusted.iter().any(|t| t.trim() == key) {
        return Err(format!("{key} is not a trusted signer here"));
    }
    let verifying = VerifyingKey::from_bytes(&parse_key(key)?).map_err(|e| e.to_string())?;
    let bytes: [u8; 64] = unbase64(sig)
        .and_then(|b| b.try_into().ok())
        .ok_or("sig is not 64 base64-encoded bytes")?;
    verifying
        .verify_strict(
            &signing_bytes(subject, files),
            &Signature::from_bytes(&bytes),
        )
        .map_err(|_| format!("the signature by {key} does not cover these files"))?;
    Ok(key.to_string())
}
