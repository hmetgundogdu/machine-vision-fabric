//! Certificates that are replaced before they end. The holder makes a new key and asks for it to
//! be signed over the connection its present certificate opens; the new pair takes the old one's
//! place only after it has been used successfully. Revoking a name, or a certificate, also
//! revokes what was renewed from it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use rcgen::{
    CertificateParams, CertificateSigningRequestParams, DnType, ExtendedKeyUsagePurpose, Issuer,
    KeyPair,
};
use rustls::ServerConfig;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use crate::access::{AccessList, ClientEntry};
use crate::pki;

/// A certificate with this many days left or fewer is renewed.
pub const DUE_DAYS: i64 = 30;

fn err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// Whether a certificate that ends at `until` (seconds since the epoch) is to be renewed.
pub fn due(until: i64) -> bool {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    until - now <= DUE_DAYS * 86_400
}

/// A new key and the request to have it signed, as PEM.
pub fn request() -> std::io::Result<(String, String)> {
    let key = KeyPair::generate().map_err(err)?;
    let csr = CertificateParams::default()
        .serialize_request(&key)
        .and_then(|r| r.pem())
        .map_err(err)?;
    Ok((key.serialize_pem(), csr))
}

/// Signs `csr` for whoever holds the client certificate `of`, which the access list of the CA
/// directory `dir` must still admit. Only the key is taken from the request: the name and the role
/// are those of `of`. Returns the certificate as PEM and its name.
pub fn sign(dir: &Path, of: &str, csr: &str) -> std::io::Result<(String, String)> {
    let asked = CertificateSigningRequestParams::from_pem(csr).map_err(err)?;
    let ca_key = KeyPair::from_pem(&std::fs::read_to_string(dir.join("ca.key"))?).map_err(err)?;
    let (from, to) = pki::validity(397);
    let issuer = Issuer::new(pki::ca_params(from, to), ca_key);
    // Held across the check and the entry, so that a revocation cannot fall between them.
    AccessList::update(&dir.join("access.json"), |list| {
        let (name, role) = list
            .admit(of)
            .map_err(|refusal| err(format!("refused: {refusal:?}")))?;
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, &name);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.not_before = from;
        params.not_after = to;
        let cert = params.signed_by(&asked.public_key, &issuer).map_err(err)?;
        // An earlier answer that never arrived is withdrawn.
        list.clients
            .retain(|c| c.renewed_from.as_deref() != Some(of));
        list.clients.push(ClientEntry {
            name: name.clone(),
            fingerprint: pki::fingerprint(cert.der()),
            role: role.as_str().to_string(),
            renewed_from: Some(of.to_string()),
        });
        Ok((cert.pem(), name))
    })
}

fn pair(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    (
        dir.join(format!("{name}.pem")),
        dir.join(format!("{name}.key")),
    )
}

/// Puts `key` and `certificate` in the place of `<name>.pem` and `<name>.key` of `dir`, after
/// `works` has succeeded with them (it is given the name they have meanwhile). The present pair
/// stays untouched when it does not.
pub fn install(
    dir: &Path,
    name: &str,
    key: &str,
    certificate: &str,
    works: impl FnOnce(&str) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let next = format!("{name}.next");
    let (next_pem, next_key) = pair(dir, &next);
    let (pem, key_file) = pair(dir, name);
    let result = pki::write(&next_key, key, true)
        .and_then(|()| pki::write(&next_pem, certificate, false))
        .and_then(|()| works(&next))
        .and_then(|()| std::fs::rename(&next_key, &key_file));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&next_pem);
        let _ = std::fs::remove_file(&next_key);
        return Err(e);
    }
    // From here `recover` finishes the job, should this process end.
    std::fs::rename(next_pem, pem)
}

/// Finishes or clears away an [`install`] that was interrupted.
pub fn recover(dir: &Path, name: &str) {
    let (next_pem, next_key) = pair(dir, &format!("{name}.next"));
    if next_pem.is_file() && !next_key.is_file() {
        // The key is in place already; the certificate that goes with it follows.
        let _ = std::fs::rename(&next_pem, pair(dir, name).0);
    } else {
        let _ = std::fs::remove_file(next_pem);
        let _ = std::fs::remove_file(next_key);
    }
}

/// The names (DNS names and addresses) a server certificate is for.
pub fn names(certificate: &Path) -> std::io::Result<Vec<String>> {
    use x509_parser::extensions::GeneralName;
    let der = CertificateDer::from_pem_file(certificate).map_err(err)?;
    let (_, parsed) = x509_parser::parse_x509_certificate(&der).map_err(err)?;
    let alternative = parsed.subject_alternative_name().map_err(err)?;
    let names = alternative.map(|a| a.value.general_names.clone());
    Ok(names
        .into_iter()
        .flatten()
        .filter_map(|n| match n {
            GeneralName::DNSName(name) => Some(name.to_string()),
            GeneralName::IPAddress(bytes) => <[u8; 4]>::try_from(bytes)
                .map(|b| std::net::IpAddr::from(b).to_string())
                .or_else(|_| {
                    <[u8; 16]>::try_from(bytes).map(|b| std::net::IpAddr::from(b).to_string())
                })
                .ok(),
            _ => None,
        })
        .collect())
}

/// Renews the server certificate of `dir` for the same names when it is due and the CA key is
/// there. `Ok(false)`: not due.
pub fn server(dir: &Path) -> std::io::Result<bool> {
    let certificate = dir.join("server.pem");
    if !due(pki::expires(&certificate)?) {
        return Ok(false);
    }
    if !dir.join("ca.key").is_file() {
        return Err(err(
            "the server certificate ends soon and the CA key is not here: renew it where the CA \
             is (`mvf agent pki renew`) and copy server.pem and server.key over",
        ));
    }
    pki::renew(dir, &names(&certificate)?)?;
    Ok(true)
}

/// The TLS of a server whose certificate files may be replaced while it runs. A pair that does
/// not load leaves the one in use.
#[derive(Debug)]
pub struct Reloading {
    dir: PathBuf,
    current: Mutex<(Option<SystemTime>, Arc<ServerConfig>)>,
}

impl Reloading {
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        Ok(Self {
            dir: dir.to_path_buf(),
            current: Mutex::new((Self::changed(dir), Self::load(dir)?)),
        })
    }

    fn changed(dir: &Path) -> Option<SystemTime> {
        std::fs::metadata(dir.join("server.pem"))
            .and_then(|m| m.modified())
            .ok()
    }

    fn load(dir: &Path) -> std::io::Result<Arc<ServerConfig>> {
        crate::tls::server(
            &dir.join("ca.pem"),
            &dir.join("server.pem"),
            &dir.join("server.key"),
        )
    }

    /// The configuration for the next connection.
    pub fn get(&self) -> Arc<ServerConfig> {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let changed = Self::changed(&self.dir);
        if changed != current.0
            && let Ok(loaded) = Self::load(&self.dir)
        {
            *current = (changed, loaded);
        }
        Arc::clone(&current.1)
    }
}

#[cfg(test)]
mod tests {
    use mvf_management::Role;

    use super::*;

    fn fingerprint_of(file: &Path) -> String {
        pki::fingerprint(&CertificateDer::from_pem_file(file).expect("certificate"))
    }

    #[test]
    fn a_renewal_keeps_the_name_and_revocation_covers_it() {
        let dir = std::env::temp_dir().join(format!("mvf-renew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        pki::init(&dir, &["localhost".into()]).expect("init");
        let (from, to) = pki::validity(10);
        let old = pki::issue(&dir, "pc-1", Some(Role::Observer), from, to).expect("issue");
        assert!(due(pki::expires(&old.cert).expect("expiry")));
        let renewed = |of: &str| {
            let (key, csr) = request().expect("request");
            sign(&dir, of, &csr).map(|(cert, name)| (key, cert, name))
        };
        // An answer that was lost is not left behind.
        renewed(&old.fingerprint).expect("first");
        let (key, cert, name) = renewed(&old.fingerprint).expect("renew");
        assert_eq!(name, "pc-1");
        let clients = dir.join("clients");
        let before = std::fs::read(&old.cert).expect("cert");
        install(&clients, "pc-1", &key, &cert, |_| Err(err("no server"))).expect_err("kept");
        assert_eq!(std::fs::read(&old.cert).expect("cert"), before);
        install(&clients, "pc-1", &key, &cert, |_| Ok(())).expect("installed");
        assert!(!due(pki::expires(&old.cert).expect("expiry")));
        crate::tls::client(&dir.join("ca.pem"), &old.cert, &old.key).expect("a pair");
        let new = fingerprint_of(&old.cert);
        let list = AccessList::load(&dir.join("access.json")).expect("list");
        assert_eq!(list.clients.len(), 2);
        assert_eq!(list.admit(&new), Ok(("pc-1".into(), Role::Observer)));

        // Revoking the old certificate revokes what came of it, and it cannot be renewed again.
        AccessList::update(&dir.join("access.json"), |list| {
            Ok(list.revoke(&old.fingerprint))
        })
        .expect("revoke");
        let list = AccessList::load(&dir.join("access.json")).expect("list");
        assert!(list.admit(&new).is_err());
        assert!(renewed(&new).is_err() && renewed(&old.fingerprint).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_interrupted_install_is_finished_and_a_server_renews_itself() {
        let dir = std::env::temp_dir().join(format!("mvf-renew-server-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        pki::init(&dir, &["localhost".into(), "127.0.0.1".into()]).expect("init");
        assert!(!server(&dir).expect("not due"));
        let tls = Reloading::new(&dir).expect("tls");
        let first = tls.get();
        pki::renew_for(&dir, &["localhost".into(), "127.0.0.1".into()], 10).expect("short");
        assert!(server(&dir).expect("due"));
        assert_eq!(
            names(&dir.join("server.pem")).expect("names"),
            ["localhost", "127.0.0.1"]
        );
        assert!(!Arc::ptr_eq(&first, &tls.get()), "the new one is used");
        let kept = tls.get();
        std::fs::write(dir.join("server.pem"), "nonsense").expect("damage");
        assert!(Arc::ptr_eq(&kept, &tls.get()), "a bad file changes nothing");

        std::fs::write(dir.join("a.next.pem"), "certificate").expect("next");
        recover(&dir, "a");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.pem")).expect("a"),
            "certificate"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
