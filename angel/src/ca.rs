//! Angel's certificate authority, for proxy mode: made once and kept
//! in `--ca-dir` (`angel-ca.pem`, and `angel-ca-key.pem` readable only
//! by its owner), served as `/ca.pem` for devices to install, and used
//! to mint a certificate for each listed site whose HTTPS Angel shows.
//!
//! The CA has no name constraints (decision D22): they would have to
//! name the listed sites, so every change to the list would mean a new
//! CA, installed again on every device.  The key never leaves the
//! machine Angel runs on.
//!
//! Site certificates share one key, made at startup and never
//! written, and are good for 30 days (well under the 398 days Apple
//! allows); each is made again after a week.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
    KeyPair, KeyUsagePurpose, SerialNumber,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use time::{Duration, OffsetDateTime};

const CERT_FILE: &str = "angel-ca.pem";
const KEY_FILE: &str = "angel-ca-key.pem";
const CA_NAME: &str = "Angel household CA";

/// Site certificates kept at once; past this the cache starts over.
const CACHE_MAX: usize = 1000;
/// A site certificate is made again after this long.
const REMINT: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

pub struct Ca {
    issuer: Issuer<'static, KeyPair>,
    /// `angel-ca.pem`, as served at `/ca.pem`.
    pub pem: String,
    pub path: PathBuf,
    leaf_key: KeyPair,
    serial: AtomicU32,
    configs: Mutex<HashMap<String, (Arc<ServerConfig>, Instant)>>,
}

/// The CA's own fields.  The issuer is rebuilt from these and the
/// stored key at each start: what a site certificate needs from it
/// is the name and the key identifier, which comes from the key.
fn ca_params() -> CertificateParams {
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, CA_NAME);
    dn.push(DnType::OrganizationName, "Angel");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    p
}

/// Serial numbers: a leading 1 (so the number is positive), the time
/// and a counter, unique across restarts with the same CA.
fn serial(counter: &AtomicU32) -> SerialNumber {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut v = vec![1u8];
    v.extend_from_slice(&nanos.to_be_bytes());
    v.extend_from_slice(&counter.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    SerialNumber::from(v)
}

fn write_private(path: &Path, data: &str, mode: u32) -> Result<(), String> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .and_then(|mut f| f.write_all(data.as_bytes()).and_then(|()| f.sync_all()))
        .map_err(|e| format!("{}: {e}", path.display()))
}

impl Ca {
    /// Load the CA from `dir`, making it (and `dir`) the first time.
    pub fn open(dir: &Path) -> Result<Ca, String> {
        let (cert_path, key_path) = (dir.join(CERT_FILE), dir.join(KEY_FILE));
        let (pem, key) = if key_path.exists() {
            let key_pem = fs::read_to_string(&key_path).map_err(|e| format!("{}: {e}", key_path.display()))?;
            let key = KeyPair::from_pem(&key_pem).map_err(|e| format!("{}: {e}", key_path.display()))?;
            let pem = fs::read_to_string(&cert_path).map_err(|e| format!("{}: {e}", cert_path.display()))?;
            (pem, key)
        } else {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("--ca-dir {}: {e}", dir.display()))?;
            let key = KeyPair::generate().map_err(|e| format!("CA key: {e}"))?;
            let mut p = ca_params();
            let now = OffsetDateTime::now_utc();
            p.not_before = now - Duration::days(1);
            p.not_after = now + Duration::days(3650);
            p.serial_number = Some(serial(&AtomicU32::new(0)));
            let cert = p.self_signed(&key).map_err(|e| format!("CA certificate: {e}"))?;
            // The key first: a certificate without its key is useless,
            // and the next start would make a new pair over it.
            write_private(&key_path, &key.serialize_pem(), 0o600)?;
            write_private(&cert_path, &cert.pem(), 0o644)?;
            eprintln!("angel: made a new CA in {}", dir.display());
            (cert.pem(), key)
        };
        Ok(Ca {
            issuer: Issuer::new(ca_params(), key),
            pem,
            path: cert_path,
            leaf_key: KeyPair::generate().map_err(|e| format!("site key: {e}"))?,
            serial: AtomicU32::new(0),
            configs: Mutex::new(HashMap::new()),
        })
    }

    /// A certificate for `host` signed by the CA, in DER.
    fn mint(&self, host: &str) -> Result<CertificateDer<'static>, String> {
        let mut p = CertificateParams::new(vec![host.to_string()]).map_err(|e| format!("{host}: {e}"))?;
        p.distinguished_name = DistinguishedName::new();
        p.distinguished_name.push(DnType::CommonName, host);
        p.is_ca = IsCa::ExplicitNoCa;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        p.use_authority_key_identifier_extension = true;
        let now = OffsetDateTime::now_utc();
        p.not_before = now - Duration::days(1);
        p.not_after = now + Duration::days(30);
        p.serial_number = Some(serial(&self.serial));
        let cert = p.signed_by(&self.leaf_key, &self.issuer).map_err(|e| format!("{host}: {e}"))?;
        Ok(cert.der().clone())
    }

    /// The TLS settings for serving `host`, from the cache or new.
    pub fn server_config(&self, host: &str) -> Result<Arc<ServerConfig>, String> {
        let host = host.to_ascii_lowercase();
        if let Some((cfg, made)) = self.configs.lock().unwrap().get(&host)
            && made.elapsed() < REMINT
        {
            return Ok(Arc::clone(cfg));
        }
        let der = self.mint(&host)?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.leaf_key.serialize_der()));
        let mut cfg = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .map_err(|e| format!("{host}: {e}"))?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let cfg = Arc::new(cfg);
        let mut map = self.configs.lock().unwrap();
        if map.len() >= CACHE_MAX {
            map.clear();
        }
        map.insert(host, (Arc::clone(&cfg), Instant::now()));
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_and_reload() {
        let dir = std::env::temp_dir().join(format!("angel-ca-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ca = Ca::open(&dir).unwrap();
        assert!(ca.pem.starts_with("-----BEGIN CERTIFICATE-----"));
        let mode = |p: &Path| std::os::unix::fs::PermissionsExt::mode(&fs::metadata(p).unwrap().permissions()) & 0o777;
        assert_eq!(mode(&dir.join(KEY_FILE)), 0o600);
        assert_eq!(mode(&dir), 0o700);
        let a = ca.server_config("www.example.com").unwrap();
        let b = ca.server_config("WWW.example.com").unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        ca.server_config("192.0.2.7").unwrap();
        // The second start uses the same CA.
        let again = Ca::open(&dir).unwrap();
        assert_eq!(again.pem, ca.pem);
        again.server_config("www.example.com").unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
