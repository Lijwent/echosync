//! Pinned peers (trust on first use, after PIN pairing).
//!
//! Stored as text, one peer per line: `fingerprint<TAB>role<TAB>address<TAB>name`.

use crate::{Fingerprint, NetError};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// What a pinned peer is to this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    /// A receiver this device may stream to.
    Receiver,
    /// A sender allowed to stream to this device.
    Sender,
}

impl PeerRole {
    fn as_str(self) -> &'static str {
        match self {
            PeerRole::Receiver => "receiver",
            PeerRole::Sender => "sender",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeer {
    pub fingerprint: Fingerprint,
    pub role: PeerRole,
    pub name: String,
    /// Where a receiver was last reached; a fallback when discovery finds nothing.
    pub last_addr: Option<SocketAddr>,
}

#[derive(Debug, Clone)]
pub struct TrustStore {
    path: Option<PathBuf>,
    peers: Vec<TrustedPeer>,
}

impl TrustStore {
    /// A store that is never saved (tests).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            peers: Vec::new(),
        }
    }

    /// Loads `path`; a missing file is an empty store.
    pub fn load(path: &Path) -> Result<Self, NetError> {
        let mut store = Self {
            path: Some(path.to_path_buf()),
            peers: Vec::new(),
        };
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(store),
            Err(e) => return Err(e.into()),
        };
        for (n, line) in text.lines().enumerate() {
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = || NetError::Config(format!("{}:{}: malformed line", path.display(), n + 1));
            let mut f = line.splitn(4, '\t');
            let fingerprint = f.next().ok_or_else(bad)?.parse()?;
            let role = match f.next().ok_or_else(bad)? {
                "receiver" => PeerRole::Receiver,
                "sender" => PeerRole::Sender,
                _ => return Err(bad()),
            };
            let last_addr = match f.next().ok_or_else(bad)? {
                "" | "-" => None,
                a => Some(a.parse().map_err(|_| bad())?),
            };
            let name = f.next().unwrap_or("").to_string();
            store.peers.push(TrustedPeer {
                fingerprint,
                role,
                name,
                last_addr,
            });
        }
        Ok(store)
    }

    pub fn save(&self) -> Result<(), NetError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut text =
            String::from("# EchoSync paired devices: fingerprint, role, last address, name\n");
        for p in &self.peers {
            let addr = p.last_addr.map_or("-".to_string(), |a| a.to_string());
            // Tabs and newlines would break the format.
            let name: String = p
                .name
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            text += &format!("{}\t{}\t{addr}\t{name}\n", p.fingerprint, p.role.as_str());
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Write then rename, so a crash never leaves a half-written store.
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn peers(&self) -> &[TrustedPeer] {
        &self.peers
    }

    pub fn get(&self, fp: &Fingerprint, role: PeerRole) -> Option<&TrustedPeer> {
        self.peers
            .iter()
            .find(|p| p.fingerprint == *fp && p.role == role)
    }

    pub fn is_trusted(&self, fp: &Fingerprint, role: PeerRole) -> bool {
        self.get(fp, role).is_some()
    }

    pub fn has_role(&self, role: PeerRole) -> bool {
        self.peers.iter().any(|p| p.role == role)
    }

    /// Adds a peer or refreshes its name and address.
    pub fn upsert(&mut self, peer: TrustedPeer) {
        match self
            .peers
            .iter_mut()
            .find(|p| p.fingerprint == peer.fingerprint && p.role == peer.role)
        {
            Some(p) => *p = peer,
            None => self.peers.push(peer),
        }
    }

    /// Removes peers whose name or fingerprint (full or a hex prefix) matches.
    /// Returns how many were removed.
    pub fn remove_matching(&mut self, key: &str) -> usize {
        let key_hex = key.replace('-', "").to_ascii_lowercase();
        let before = self.peers.len();
        self.peers.retain(|p| {
            let hit = p.name.eq_ignore_ascii_case(key)
                || (key_hex.len() >= 4 && p.fingerprint.to_hex().starts_with(&key_hex));
            !hit
        });
        before - self.peers.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_remove() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted.txt");
        let mut s = TrustStore::load(&path).unwrap();
        assert!(s.peers().is_empty());
        let a = TrustedPeer {
            fingerprint: Fingerprint([1; 32]),
            role: PeerRole::Receiver,
            name: "living\troom".into(),
            last_addr: Some("192.168.1.20:47000".parse().unwrap()),
        };
        let b = TrustedPeer {
            fingerprint: Fingerprint([2; 32]),
            role: PeerRole::Sender,
            name: "laptop".into(),
            last_addr: None,
        };
        s.upsert(a.clone());
        s.upsert(b.clone());
        s.save().unwrap();

        let mut l = TrustStore::load(&path).unwrap();
        assert_eq!(l.peers().len(), 2);
        assert_eq!(
            l.get(&a.fingerprint, PeerRole::Receiver).unwrap().name,
            "living room"
        );
        assert_eq!(l.get(&b.fingerprint, PeerRole::Sender), Some(&b));
        assert!(!l.is_trusted(&a.fingerprint, PeerRole::Sender));

        assert_eq!(l.remove_matching("LAPTOP"), 1);
        assert_eq!(l.remove_matching("0101-01"), 1);
        assert!(l.peers().is_empty());
    }
}
