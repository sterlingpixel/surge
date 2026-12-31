//! Device identity: a self-signed certificate whose hash is the device id.
//!
//! The TLS handshake proves the peer holds the private key for its certificate,
//! so `device_id_of(peer_cert)` is an unforgeable identity for pinning/trust.

use std::{fmt, path::Path, str::FromStr};

use anyhow::{Context, Result, bail};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};

/// 128-bit device id = first 16 bytes of BLAKE3(cert DER).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeviceId(pub [u8; 16]);

impl DeviceId {
    /// Short human-friendly form (first 8 hex chars).
    pub fn short(&self) -> String {
        hex::encode(&self.0[..4])
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({})", self.short())
    }
}

impl FromStr for DeviceId {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let v = hex::decode(s.trim()).context("device id must be hex")?;
        let arr: [u8; 16] = v
            .try_into()
            .map_err(|_| anyhow::anyhow!("device id must be 32 hex chars"))?;
        Ok(DeviceId(arr))
    }
}

/// Compute the device id for a DER certificate.
pub fn device_id_of(cert_der: &[u8]) -> DeviceId {
    let h = blake3::hash(cert_der);
    let mut id = [0u8; 16];
    id.copy_from_slice(&h.as_bytes()[..16]);
    DeviceId(id)
}

/// This device's certificate + key.
pub struct Identity {
    cert: CertificateDer<'static>,
    key_pkcs8: Vec<u8>,
    id: DeviceId,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self { cert: self.cert.clone(), key_pkcs8: self.key_pkcs8.clone(), id: self.id }
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity").field("id", &self.id).finish_non_exhaustive()
    }
}

const CERT_FILE: &str = "device.cert.der";
const KEY_FILE: &str = "device.key.der";

impl Identity {
    /// Generate a fresh in-memory identity (tests, guest mode).
    pub fn ephemeral() -> Result<Self> {
        let ck = rcgen::generate_simple_self_signed(vec!["surge.local".to_string()])?;
        let cert = ck.cert.der().clone();
        let key_pkcs8 = ck.signing_key.serialize_der();
        Ok(Self::from_parts(cert, key_pkcs8))
    }

    /// Load the identity stored in `dir`, creating and persisting one if absent.
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        if cert_path.exists() && key_path.exists() {
            let cert = std::fs::read(&cert_path).context("reading device cert")?;
            let key = std::fs::read(&key_path).context("reading device key")?;
            if cert.is_empty() || key.is_empty() {
                bail!("corrupt identity files in {}", dir.display());
            }
            return Ok(Self::from_parts(CertificateDer::from(cert), key));
        }
        std::fs::create_dir_all(dir)?;
        let id = Self::ephemeral()?;
        write_private(&key_path, &id.key_pkcs8)?;
        std::fs::write(&cert_path, id.cert.as_ref())?;
        Ok(id)
    }

    fn from_parts(cert: CertificateDer<'static>, key_pkcs8: Vec<u8>) -> Self {
        let id = device_id_of(cert.as_ref());
        Self { cert, key_pkcs8, id }
    }

    pub fn device_id(&self) -> DeviceId {
        self.id
    }

    pub fn cert_der(&self) -> &[u8] {
        self.cert.as_ref()
    }

    pub fn cert_chain(&self) -> Vec<CertificateDer<'static>> {
        vec![self.cert.clone()]
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8.clone()))
    }
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)?;
        Ok(())
    }
}

/// Default per-user config directory for Surge: `$SURGE_CONFIG_DIR`, else
/// the OS config dir.
/// Two instances on one machine need different dirs, or they share a device
/// id and ignore each other's announcements as their own.
pub fn default_config_dir() -> std::path::PathBuf {
    if let Some(d) = std::env::var_os("SURGE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return d.into();
    }
    dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("surge")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_persists_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create(dir.path()).unwrap();
        let b = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(a.device_id(), b.device_id());
        let c = Identity::ephemeral().unwrap();
        assert_ne!(a.device_id(), c.device_id());
    }

    #[test]
    fn device_id_parse_roundtrip() {
        let id = Identity::ephemeral().unwrap().device_id();
        let parsed: DeviceId = id.to_string().parse().unwrap();
        assert_eq!(id, parsed);
        assert!("zz".parse::<DeviceId>().is_err());
    }
}
