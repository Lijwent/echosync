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
mod identity;
mod pairing;
mod session;
mod tls;
mod trust;

pub use discovery::{advertise, browse, Advertisement, Discovered, SERVICE_TYPE};
pub use identity::{Fingerprint, Identity};
pub use pairing::{normalize_pin, random_pin, PIN_DIGITS};
pub use session::{
    audio_send_buffer, connect, listen, ConnectOptions, DatagramError, LinkStats, ListenOptions,
    Listener, ListenerEvent, PeerInfo, Session, MAX_PIN_FAILURES, SEND_QUEUE_TARGET,
};
pub use trust::{PeerRole, TrustStore, TrustedPeer};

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
