// lang:file

#![forbid(unsafe_code)]
//! The network layer a person's `jigd`, its runners and a server share. It takes plain values: each
//! program reads its own configuration and translates it.

/// Whether `group` is a group id: 1 to 512 bytes without control characters. It is opaque: nothing reads it.
pub fn valid_group(group: &str) -> bool {
    !group.is_empty() && group.len() <= 512 && !group.chars().any(char::is_control)
}

pub mod auth;
pub mod dpop;
pub mod jwks;
pub mod jwt;
pub mod runner;
pub mod scope;
pub mod serve;

use jig_types::{msg, tr};
use std::path::Path;
use std::sync::Arc;

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio_rustls::TlsConnector;

/// Where the system keeps its root certificates, in the order they are tried.
const SYSTEM_BUNDLES: [&str; 4] = [
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
];

/// A TLS client that trusts `ca_file` when given (a private CA) and the system's roots otherwise. There is no
/// way to switch the check off.
pub fn tls_connector(ca_file: Option<&Path>) -> std::result::Result<TlsConnector, String> {
    #[cfg(windows)]
    if ca_file.is_none() {
        return connector(system_store()?);
    }
    let mut roots = rustls::RootCertStore::empty();
    let path = match ca_file {
        Some(path) => path,
        None => SYSTEM_BUNDLES
            .iter()
            .map(Path::new)
            .find(|p| p.is_file())
            .ok_or(
                msg!(
                    es: "no hay almacén de certificados del sistema: indica un archivo de CA",
                    en: "there is no system certificate store: give a CA file"
                )
                .get(),
            )?,
    };
    let mut added = 0;
    for cert in CertificateDer::pem_file_iter(path).map_err(
        |e| tr!(es: "no se pudo leer {}: {e}", en: "could not read {}: {e}", path.display()),
    )? {
        let cert = cert.map_err(|e| tr!(es: "{}: certificado ilegible: {e}", en: "{}: unreadable certificate: {e}", path.display()))?;
        // A bundle may carry a certificate rustls does not like; the rest still count.
        if roots.add(cert).is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        return Err(
            tr!(es: "{} no trae ningún certificado", en: "{} has no certificate", path.display()),
        );
    }
    connector(roots)
}

/// The roots Windows keeps in its own store; one rustls does not like is left out.
#[cfg(windows)]
fn system_store() -> std::result::Result<rustls::RootCertStore, String> {
    let mut roots = rustls::RootCertStore::empty();
    let found = jig_fs::system_roots().map_err(
        |e| tr!(es: "no se pudo leer el almacén de certificados de Windows: {e}", en: "could not read the certificate store of Windows: {e}"),
    )?;
    roots.add_parsable_certificates(found.into_iter().map(CertificateDer::from));
    if roots.is_empty() {
        return Err(
            msg!(es: "el almacén de certificados de Windows está vacío: indica un archivo de CA", en: "the certificate store of Windows is empty: give a CA file").get().into(),
        );
    }
    Ok(roots)
}

fn connector(roots: rustls::RootCertStore) -> std::result::Result<TlsConnector, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| tr!(es: "versiones de TLS: {e}", en: "TLS versions: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}
