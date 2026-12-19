//! EchoSync transport: QUIC sessions, device identity, PIN pairing and mDNS
//! discovery (ARCHITECTURE §3, §4, §7).
//!
//! Audio travels in unreliable QUIC datagrams and control messages on one
//! reliable stream. Both ends present self-signed certificates; a peer is
//! trusted once paired with a PIN, after which its fingerprint is pinned.
//!
//! The API is synchronous, for the audio loops: a private tokio runtime runs
//! the network on a background thread, and sessions are polled without
//! blocking.

mod discovery;
pub mod firewall;
mod identity;
mod pairing;
mod session;
mod tls;
mod trust;

pub use discovery::{advertise, browse, Advertisement, Browser, Discovered, SERVICE_TYPE};
pub use identity::{Fingerprint, Identity};
pub use pairing::{normalize_pin, random_pin, PIN_DIGITS};
pub use session::{
    audio_send_buffer, connect, listen, listen_for_scans, ConnectOptions, DatagramError, LinkStats,
    ListenOptions, Listener, ListenerEvent, PeerInfo, ScanListener, ScanNotice, Session,
    INVITE_ATTEMPTS, INVITE_LIFETIME, MAX_PIN_FAILURES, SEND_QUEUE_TARGET,
};
pub use trust::{TrustStore, TrustedPeer};

use echosync_proto::RejectReason;
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;

/// Default UDP port of a receiver.
pub const DEFAULT_PORT: u16 = 47000;

#[derive(Debug)]
pub enum NetError {
    Io(std::io::Error),
    Config(String),
    /// Could not reach the peer or the connection dropped.
    Connection(String),
    Timeout,
    Protocol(String),
    /// The receiver is not paired with this device, and no PIN was given.
    PinRequired {
        fingerprint: Fingerprint,
    },
    /// The receiver refused the connection.
    Rejected(RejectReason),
    /// The receiver did not prove it knows the PIN: wrong device or a man in
    /// the middle.
    PeerFailedPairing,
    /// The receiver's certificate differs from the one expected (QR code /
    /// `echosync://` link).
    FingerprintMismatch {
        expected: Fingerprint,
        actual: Fingerprint,
    },
    Discovery(String),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::Io(e) => write!(f, "{e}"),
            NetError::Config(e) => write!(f, "{e}"),
            NetError::Connection(e) => write!(f, "connection failed: {e}"),
            NetError::Timeout => write!(f, "timed out"),
            NetError::Protocol(e) => write!(f, "protocol error: {e}"),
            NetError::PinRequired { fingerprint } => write!(
                f,
                "receiver {} is not paired with this device: a PIN is needed",
                fingerprint.short()
            ),
            NetError::Rejected(r) => write!(f, "receiver refused: {r}"),
            NetError::PeerFailedPairing => write!(
                f,
                "the receiver could not prove it knows the PIN: wrong device, or someone \
                 is intercepting the connection"
            ),
            NetError::FingerprintMismatch { expected, actual } => write!(
                f,
                "receiver identity mismatch: expected {}, got {} (possible interception)",
                expected.short(),
                actual.short()
            ),
            NetError::Discovery(e) => write!(f, "discovery: {e}"),
        }
    }
}

impl std::error::Error for NetError {}

impl From<std::io::Error> for NetError {
    fn from(e: std::io::Error) -> Self {
        NetError::Io(e)
    }
}

/// Where identity and paired devices are stored: `$ECHOSYNC_CONFIG_DIR`, else
/// `%APPDATA%\echosync` on Windows, else `$XDG_CONFIG_HOME/echosync` or
/// `~/.config/echosync`.
pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("ECHOSYNC_CONFIG_DIR") {
        return PathBuf::from(d);
    }
    #[cfg(windows)]
    if let Some(d) = std::env::var_os("APPDATA") {
        return PathBuf::from(d).join("echosync");
    }
    if let Some(d) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(d).join("echosync");
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".config").join("echosync")
}

/// File name of the trust store inside [`config_dir`].
pub const TRUST_FILE: &str = "paired.txt";

/// This machine's host name, used as the default device name.
pub fn default_device_name() -> String {
    let n = gethostname::gethostname().to_string_lossy().into_owned();
    if n.is_empty() {
        "EchoSync device".into()
    } else {
        n
    }
}

/// The address other machines on the LAN most likely reach us at: the one
/// the OS would use for an outside destination (no packet is sent).
pub fn local_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

/// `echosync://HOST:PORT?fp=HEX&pin=DIGITS`: everything a sender needs to
/// pair, in one string (and in the QR code).
pub fn pairing_link(addr: std::net::SocketAddr, fp: &Fingerprint, pin: &str) -> String {
    format!("echosync://{addr}?fp={}&pin={pin}", fp.to_hex())
}

/// A sender's invitation to pair, shown as a QR code for a receiver (the
/// phone app) to scan: the sender's fingerprint, a fresh PIN and its name.
/// Scanning it is the receiver's side of typing a PIN, in the other
/// direction: the sender then pairs with that PIN as usual (SPAKE2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invite {
    pub fingerprint: Fingerprint,
    pub pin: String,
    pub name: String,
    /// Where the sender waits for the receiver to say it scanned the code
    /// (see [`listen_for_scans`]); empty if it only checks receivers itself.
    pub addrs: Vec<std::net::SocketAddr>,
}

impl Invite {
    const PREFIX: &'static str = "echosync://pair?";

    /// `echosync://pair?fp=HEX&pin=DIGITS&name=PERCENT-ENCODED[&at=IP:PORT]…`.
    pub fn link(&self) -> String {
        let mut link = format!(
            "{}fp={}&pin={}&name={}",
            Self::PREFIX,
            self.fingerprint.to_hex(),
            self.pin,
            percent_encode(&self.name)
        );
        for a in &self.addrs {
            link += &format!("&at={}", percent_encode(&a.to_string()));
        }
        link
    }

    pub fn parse(link: &str) -> Result<Invite, NetError> {
        let bad = |why: &str| NetError::Config(format!("not an EchoSync pairing code ({why})"));
        let query = link
            .trim()
            .strip_prefix(Self::PREFIX)
            .ok_or_else(|| bad("prefix"))?;
        let (mut fp, mut pin, mut name, mut addrs) = (None, None, String::new(), Vec::new());
        for kv in query.split('&') {
            match kv.split_once('=') {
                Some(("fp", v)) => fp = Some(v.parse()?),
                Some(("pin", v)) => pin = Some(normalize_pin(v).ok_or_else(|| bad("PIN"))?),
                Some(("name", v)) => name = percent_decode(v).ok_or_else(|| bad("name"))?,
                Some(("at", v)) => {
                    let a = percent_decode(v).and_then(|a| a.parse().ok());
                    addrs.push(a.ok_or_else(|| bad("address"))?)
                }
                _ => {}
            }
        }
        Ok(Invite {
            fingerprint: fp.ok_or_else(|| bad("no fingerprint"))?,
            pin: pin.ok_or_else(|| bad("no PIN"))?,
            name,
            addrs,
        })
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

fn percent_decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

/// Whether `ip` belongs to the local network: private IPv4, loopback,
/// link-local, or IPv6 unique-local. By default receivers accept only these.
pub fn is_local_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_local_address(IpAddr::V4(v4)),
            None => {
                let s0 = v6.segments()[0];
                v6.is_loopback() || (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_link_round_trips() {
        let inv = Invite {
            fingerprint: "ab".repeat(32).parse().unwrap(),
            pin: "012345".into(),
            name: "Café PC & co".into(),
            addrs: vec![
                "192.168.1.20:53211".parse().unwrap(),
                "[fd00::1]:53211".parse().unwrap(),
            ],
        };
        let link = inv.link();
        assert!(link.starts_with("echosync://pair?fp=abab"), "{link}");
        assert!(!link.contains(' ') && !link.contains('\''), "{link}");
        assert_eq!(Invite::parse(&link).unwrap(), inv);
        assert!(Invite::parse("echosync://192.168.1.2:47000?fp=ab&pin=123456").is_err());
        assert!(Invite::parse("echosync://pair?pin=123456").is_err());
        // Addresses are optional.
        let bare = Invite {
            addrs: vec![],
            ..inv
        };
        assert_eq!(Invite::parse(&bare.link()).unwrap(), bare);
    }

    #[test]
    fn local_addresses() {
        for a in [
            "192.168.1.5",
            "10.0.0.1",
            "172.20.3.4",
            "127.0.0.1",
            "169.254.1.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.0.9",
        ] {
            assert!(is_local_address(a.parse().unwrap()), "{a}");
        }
        for a in ["8.8.8.8", "100.64.0.1", "2001:db8::1", "::ffff:1.1.1.1"] {
            assert!(!is_local_address(a.parse().unwrap()), "{a}");
        }
    }
}
