//! Device identity: an Ed25519 key and a self-signed certificate, created on
//! first launch. Peers recognize each other by the certificate's SHA-256
//! fingerprint.

use crate::NetError;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

/// SHA-256 of a certificate (DER).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    pub fn of_cert(der: &[u8]) -> Self {
        let d = ring::digest::digest(&ring::digest::SHA256, der);
        Fingerprint(d.as_ref().try_into().expect("SHA-256 is 32 bytes"))
    }

    /// Full lowercase hex (64 characters).
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Short form for people: the first 8 bytes in groups of 4 hex digits.
    pub fn short(&self) -> String {
        let hex = self.to_hex();
        hex.as_bytes()[..16]
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("-")
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({})", self.short())
    }
}

impl FromStr for Fingerprint {
    type Err = NetError;
    fn from_str(s: &str) -> Result<Self, NetError> {
        let bad = || NetError::Config(format!("not a fingerprint: {s:?}"));
        if s.len() != 64 || !s.is_ascii() {
            return Err(bad());
        }
        let mut out = [0u8; 32];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
        }
        Ok(Fingerprint(out))
    }
}

/// This device's certificate and private key.
#[derive(Clone)]
pub struct Identity {
    pub cert_der: Vec<u8>,
    /// PKCS#8 private key.
    pub(crate) key_der: Vec<u8>,
    pub fingerprint: Fingerprint,
}

const CERT_FILE: &str = "identity.crt";
const KEY_FILE: &str = "identity.key";

impl Identity {
    /// A new random identity (not saved).
    pub fn generate() -> Result<Self, NetError> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)
            .map_err(|e| NetError::Config(format!("key generation failed: {e}")))?;
        let mut params = rcgen::CertificateParams::new(vec!["echosync".to_string()])
            .map_err(|e| NetError::Config(e.to_string()))?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "EchoSync device");
        let cert = params
            .self_signed(&key)
            .map_err(|e| NetError::Config(format!("certificate generation failed: {e}")))?;
        let cert_der = cert.der().to_vec();
        Ok(Self {
            fingerprint: Fingerprint::of_cert(&cert_der),
            cert_der,
            key_der: key.serialize_der(),
        })
    }

    /// Loads the identity stored in `dir`, creating and saving one on first use.
    pub fn load_or_create(dir: &Path) -> Result<Self, NetError> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        if cert_path.exists() && key_path.exists() {
            let cert_der = std::fs::read(&cert_path)?;
            let key_der = std::fs::read(&key_path)?;
            return Ok(Self {
                fingerprint: Fingerprint::of_cert(&cert_der),
                cert_der,
                key_der,
            });
        }
        let id = Self::generate()?;
        std::fs::create_dir_all(dir)?;
        write_private(&key_path, &id.key_der)?;
        std::fs::write(&cert_path, &id.cert_der)?;
        Ok(id)
    }
}

/// Writes a file only the current user can read (on Unix; on Windows the
/// per-user profile directory already restricts access).
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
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
        f.write_all(data)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_persists() {
        let dir = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create(dir.path()).unwrap();
        let b = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_ne!(a.fingerprint, Identity::generate().unwrap().fingerprint);
    }

    #[test]
    fn fingerprint_text_forms() {
        let fp = Fingerprint([0xab; 32]);
        assert_eq!(fp.short(), "abab-abab-abab-abab");
        assert_eq!(fp.to_hex().parse::<Fingerprint>().unwrap(), fp);
        assert!("abc".parse::<Fingerprint>().is_err());
    }
}
