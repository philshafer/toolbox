//! Angel's own HTTPS: the certificate it shows on its HTTPS address,
//! and the handshake.
//!
//! With `--tls-cert`/`--tls-key` that certificate is used for every
//! connection.  Otherwise the Angel CA (the one devices install from
//! `/ca.pem`, [`crate::ca`]) makes one per name: the name the device
//! asked for (SNI) when it is one of Angel's names, else the address
//! the device connected to (no SNI is sent for an IP address).

use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::Acceptor;
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use crate::ca::Ca;

pub enum Certs {
    /// `--tls-cert`/`--tls-key`.
    Own(Arc<ServerConfig>),
    /// Made by the Angel CA, for one of Angel's names or the
    /// connection's address.
    Ca,
}

/// A real certificate chain and key, from PEM files.
pub fn load(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>, String> {
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("--tls-cert {}: {e}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!("--tls-cert {}: no certificate", cert.display()));
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("--tls-key {}: {e}", key.display()))?;
    let mut cfg = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| format!("--tls-cert: {e}"))?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Angel's names for the CA's certificates: `localhost`, the
/// machine's name (as `hostname` gives it, its first label, and that
/// with `.local`), and `extra` (`--tls-name`).
pub fn names(extra: &[String]) -> Vec<String> {
    let mut v = vec!["localhost".to_string()];
    let host = std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_default();
    if !host.is_empty() {
        let short = host.split('.').next().unwrap_or(&host).to_string();
        v.extend([host.clone(), format!("{short}.local"), short]);
    }
    v.extend(extra.iter().map(|n| n.trim_end_matches('.').to_ascii_lowercase()));
    v.sort();
    v.dedup();
    v
}

/// The name a CA certificate is made for: `sni` if it is one of
/// `names`, else the local address.
pub fn cert_name(names: &[String], sni: Option<&str>, local: IpAddr) -> String {
    match sni.map(str::to_ascii_lowercase) {
        Some(n) if names.contains(&n) => n,
        _ => local.to_string(),
    }
}

/// Read the device's hello and answer it with the certificate for
/// the name it asked for.
pub fn accept<S: Read + Write>(
    mut tcp: S,
    certs: &Certs,
    names: &[String],
    ca: Option<&Ca>,
    local: IpAddr,
) -> Result<StreamOwned<ServerConnection, S>, String> {
    let mut acc = Acceptor::default();
    let accepted = loop {
        match acc.read_tls(&mut tcp) {
            Ok(0) => return Err("closed before the TLS hello".into()),
            Ok(_) => {}
            Err(e) => return Err(e.to_string()),
        }
        match acc.accept() {
            Ok(Some(a)) => break a,
            Ok(None) => {}
            Err((e, mut alert)) => {
                let _ = alert.write_all(&mut tcp);
                return Err(e.to_string());
            }
        }
    };
    let cfg = match certs {
        Certs::Own(cfg) => Arc::clone(cfg),
        Certs::Ca => {
            let ca = ca.ok_or("no CA")?;
            ca.server_config(&cert_name(names, accepted.client_hello().server_name(), local))?
        }
    };
    let conn = accepted.into_connection(cfg).map_err(|(e, mut alert)| {
        let _ = alert.write_all(&mut tcp);
        e.to_string()
    })?;
    let mut tls = StreamOwned::new(conn, tcp);
    while tls.conn.is_handshaking() {
        // Most often the device does not trust the Angel CA yet.
        tls.conn.complete_io(&mut tls.sock).map_err(|e| e.to_string())?;
    }
    Ok(tls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choosing_names() {
        let names = names(&["Angel.LAN.".to_string()]);
        assert!(names.contains(&"localhost".to_string()));
        assert!(names.contains(&"angel.lan".to_string()));
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        assert_eq!(cert_name(&names, Some("ANGEL.lan"), ip), "angel.lan");
        assert_eq!(cert_name(&names, Some("www.bank.com"), ip), "192.168.1.5");
        assert_eq!(cert_name(&names, None, ip), "192.168.1.5");
    }
}
