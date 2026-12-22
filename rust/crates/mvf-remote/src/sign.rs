//! Package signing for the runtime's signature policy (#33): where packages are built, not on the
//! edge box.
//!
//! ```text
//! mvf-remote sign keygen --dir keys                 keys/signer.pk8 (0600) and keys/signer.pub
//! mvf-remote sign package --key keys/signer.pk8 --package inspect-v2 --out inspect-v2.sig.json ./inspect-v2
//! mvf run --manage --allow-uploads --trust-signer keys/signer.pub …   (on the edge box)
//! mvf manage upload --package inspect-v2 --signature inspect-v2.sig.json ./inspect-v2
//! ```
//!
//! A signature is Ed25519 over `mvf_management::upload::signing_bytes`: the package name and every
//! file's SHA-256. The runtime verifies it with an independent implementation (ed25519-dalek).

use std::path::Path;

use mvf_management::upload::manifest_of;
use serde_json::{Value, json};

pub use mvf_management::signing::keygen;

/// Signs the package in `dir` as `package` with the PKCS#8 key at `key`: `{package, key, sig,
/// files}`.
pub fn sign(key: &Path, package: &str, dir: &Path) -> std::io::Result<Value> {
    let files = manifest_of(dir)?;
    let mut signature = mvf_management::signing::sign(key, package, &files)?;
    signature["package"] = json!(package);
    signature["files"] = Value::Object(files);
    Ok(signature)
}
