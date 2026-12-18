//! Paired devices (trust on first use, after PIN pairing).
//!
//! Pairing is mutual: each side pins the other's certificate, and from then
//! on either may stream to the other. Which way the sound goes is chosen in
//! the app, not when pairing.
//!
//! Stored as text, one device per line:
//! `fingerprint<TAB>paired<TAB>address<TAB>name`. Files from before pairing
//! was mutual have `receiver` or `sender` in the second column (and a line
//! for each when paired both ways); they load as paired devices.

use crate::{Fingerprint, NetError};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// A paired device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeer {
    pub fingerprint: Fingerprint,
    pub name: String,
    /// Where it was last reached as a receiver: a fallback when discovery
    /// finds nothing. `None` if this device never connected to it.
    pub last_addr: Option<SocketAddr>,
}

#[derive(Debug, Clone)]
pub struct TrustStore {
    path: Option<PathBuf>,
    peers: Vec<TrustedPeer>,
}

/// Held while a store's file is read, changed and written back: a sender, a
/// receiver and a pairing each have their own [`TrustStore`] on one file.
fn file_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn read(path: &Path) -> Result<Vec<TrustedPeer>, NetError> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut peers: Vec<TrustedPeer> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || NetError::Config(format!("{}:{}: malformed line", path.display(), n + 1));
        let mut f = line.splitn(4, '\t');
        let fingerprint = f.next().ok_or_else(bad)?.parse()?;
        if !matches!(f.next(), Some("paired" | "receiver" | "sender")) {
            return Err(bad());
        }
        let last_addr = match f.next().ok_or_else(bad)? {
            "" | "-" => None,
            a => Some(a.parse().map_err(|_| bad())?),
        };
        let name = f.next().unwrap_or("").to_string();
        merge(
            &mut peers,
            TrustedPeer {
                fingerprint,
                name,
                last_addr,
            },
        );
    }
    Ok(peers)
}

/// Adds a peer or refreshes its name and address (an unknown address does
/// not erase a known one).
fn merge(peers: &mut Vec<TrustedPeer>, peer: TrustedPeer) {
    match peers.iter_mut().find(|p| p.fingerprint == peer.fingerprint) {
        Some(p) => {
            p.name = peer.name;
            p.last_addr = peer.last_addr.or(p.last_addr);
        }
        None => peers.push(peer),
    }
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
        let _lock = file_lock();
        Ok(Self {
            path: Some(path.to_path_buf()),
            peers: read(path)?,
        })
    }

    /// Reads the file again: another part of the app may have paired or
    /// forgotten a device since. Keeps what it has if the file is unreadable.
    pub fn refresh(&mut self) {
        let _lock = file_lock();
        self.reread();
    }

    fn reread(&mut self) {
        if let Some(Ok(peers)) = self.path.as_deref().map(read) {
            self.peers = peers;
        }
    }

    /// Adds a paired device, or refreshes its name and address, and saves.
    pub fn pin(&mut self, peer: TrustedPeer) -> Result<(), NetError> {
        let _lock = file_lock();
        self.reread();
        merge(&mut self.peers, peer);
        self.write()
    }

    /// Forgets the devices whose name or fingerprint (full or a hex prefix)
    /// matches, and saves. Returns how many there were.
    pub fn forget(&mut self, key: &str) -> Result<usize, NetError> {
        let _lock = file_lock();
        self.reread();
        let key_hex = key.replace('-', "").to_ascii_lowercase();
        let before = self.peers.len();
        self.peers.retain(|p| {
            let hit = p.name.eq_ignore_ascii_case(key)
                || (key_hex.len() >= 4 && p.fingerprint.to_hex().starts_with(&key_hex));
            !hit
        });
        self.write()?;
        Ok(before - self.peers.len())
    }

    fn write(&self) -> Result<(), NetError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut text = String::from("# EchoSync paired devices: fingerprint, last address, name\n");
        for p in &self.peers {
            let addr = p.last_addr.map_or("-".to_string(), |a| a.to_string());
            // Tabs and newlines would break the format.
            let name: String = p
                .name
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            text += &format!("{}\tpaired\t{addr}\t{name}\n", p.fingerprint);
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

    pub fn get(&self, fp: &Fingerprint) -> Option<&TrustedPeer> {
        self.peers.iter().find(|p| p.fingerprint == *fp)
    }

    pub fn is_trusted(&self, fp: &Fingerprint) -> bool {
        self.get(fp).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(n: u8, name: &str, addr: Option<&str>) -> TrustedPeer {
        TrustedPeer {
            fingerprint: Fingerprint([n; 32]),
            name: name.into(),
            last_addr: addr.map(|a| a.parse().unwrap()),
        }
    }

    #[test]
    fn save_load_forget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted.txt");
        let mut s = TrustStore::load(&path).unwrap();
        assert!(s.peers().is_empty());
        let a = peer(1, "living\troom", Some("192.168.1.20:47000"));
        let b = peer(2, "laptop", None);
        s.pin(a.clone()).unwrap();
        s.pin(b.clone()).unwrap();
        // Paired again from the other direction: the address stays known.
        s.pin(peer(1, "living\troom", None)).unwrap();

        let mut l = TrustStore::load(&path).unwrap();
        assert_eq!(l.peers().len(), 2);
        assert_eq!(l.get(&a.fingerprint).unwrap().name, "living room");
        assert_eq!(l.get(&a.fingerprint).unwrap().last_addr, a.last_addr);
        assert_eq!(l.get(&b.fingerprint), Some(&b));

        assert_eq!(l.forget("LAPTOP").unwrap(), 1);
        assert_eq!(l.forget("0101-01").unwrap(), 1);
        assert!(l.peers().is_empty());
        assert!(TrustStore::load(&path).unwrap().peers().is_empty());
    }

    #[test]
    fn loads_files_with_a_role_per_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted.txt");
        let (a, b) = ("01".repeat(32), "02".repeat(32));
        std::fs::write(
            &path,
            format!(
                "# old\n{a}\treceiver\t192.168.1.20:47000\tLiving room\n\
                 {a}\tsender\t-\tLiving room\n{b}\tsender\t-\tLaptop\n"
            ),
        )
        .unwrap();
        let s = TrustStore::load(&path).unwrap();
        assert_eq!(
            s.peers(),
            [
                peer(1, "Living room", Some("192.168.1.20:47000")),
                peer(2, "Laptop", None)
            ]
        );
        std::fs::write(&path, format!("{a}\todd\t-\tx\n")).unwrap();
        assert!(TrustStore::load(&path).is_err());
    }

    #[test]
    fn two_stores_on_one_file_do_not_undo_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted.txt");
        let mut receiver = TrustStore::load(&path).unwrap();
        let mut sender = TrustStore::load(&path).unwrap();
        receiver.pin(peer(1, "phone", None)).unwrap();
        sender.pin(peer(2, "laptop", None)).unwrap();
        receiver.refresh();
        assert_eq!(receiver.peers().len(), 2);
        sender.forget("phone").unwrap();
        receiver.refresh();
        assert!(!receiver.is_trusted(&Fingerprint([1; 32])));
    }
}
