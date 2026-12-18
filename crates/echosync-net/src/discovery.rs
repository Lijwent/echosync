//! mDNS / DNS-SD discovery: receivers advertise `_echosync._udp.local.`,
//! senders browse for it.
//!
//! TXT record: `fp` = certificate fingerprint (hex), `v` = control protocol
//! version, `name` = display name. The fingerprint lets a sender recognize a
//! paired receiver before connecting; it is not trusted on its own, since the
//! TLS handshake checks the real certificate.

use crate::{Fingerprint, NetError};
use echosync_proto::CONTROL_VERSION;
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

pub const SERVICE_TYPE: &str = "_echosync._udp.local.";

/// TTL of the advertised PTR and TXT records, in seconds.
const RECORD_TTL: u32 = 120;

fn mdns_err(e: mdns_sd::Error) -> NetError {
    NetError::Discovery(e.to_string())
}

/// A running advertisement; withdrawn when dropped.
pub struct Advertisement {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        // Sends goodbye packets so browsers forget us at once.
        if let Ok(rx) = self.daemon.unregister(&self.fullname) {
            let _ = rx.recv_timeout(Duration::from_millis(500));
        }
        let _ = self.daemon.shutdown();
    }
}

/// Keeps letters, digits and '-' (a valid DNS label).
fn dns_label(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() {
        "echosync".into()
    } else {
        s.chars().take(40).collect()
    }
}

/// Advertises a receiver called `name`, listening on `port`, on every interface.
pub fn advertise(name: &str, fp: &Fingerprint, port: u16) -> Result<Advertisement, NetError> {
    let daemon = ServiceDaemon::new().map_err(mdns_err)?;
    // Loopback addresses are useless to other machines. WSL2 also puts a
    // non-loopback address (10.255.255.254) on `lo`, so drop it by name too.
    daemon
        .disable_interface(vec![
            IfKind::LoopbackV4,
            IfKind::LoopbackV6,
            IfKind::Name("lo".into()),
        ])
        .map_err(mdns_err)?;
    let tag = &fp.to_hex()[..6];
    // Instance and host names must be unique on the network: two machines may
    // share a display name.
    let instance = format!("{name} ({tag})");
    let host = format!("{}-{tag}.local.", dns_label(name));
    let props: HashMap<String, String> = [
        ("fp".to_string(), fp.to_hex()),
        ("v".to_string(), CONTROL_VERSION.to_string()),
        ("name".to_string(), name.to_string()),
    ]
    .into();
    let mut info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, (), port, props)
        .map_err(mdns_err)?
        .enable_addr_auto();
    // A receiver that vanishes without a goodbye (killed, Wi-Fi lost) stays
    // in a browser's cache until its records expire. The default for PTR and
    // TXT is 75 minutes; the desktop app browses all the time and would list
    // it that long. Two minutes, like the SRV and address records.
    info.set_other_ttl(RECORD_TTL).map_err(mdns_err)?;
    let fullname = info.get_fullname().to_string();
    daemon.register(info).map_err(mdns_err)?;
    Ok(Advertisement { daemon, fullname })
}

/// A receiver found on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    pub name: String,
    pub fingerprint: Option<Fingerprint>,
    /// Best address first (private IPv4, then other IPv4, then IPv6).
    pub addrs: Vec<SocketAddr>,
}

fn address_rank(ip: &IpAddr) -> u8 {
    match ip {
        IpAddr::V4(v4) if v4.is_private() => 0,
        IpAddr::V4(v4) if v4.is_loopback() => 3,
        IpAddr::V4(_) => 1,
        IpAddr::V6(_) => 2,
    }
}

/// Browses for receivers for up to `timeout`. Returns early once `done`
/// returns true for one of them (e.g. a paired receiver was found).
pub fn browse(
    timeout: Duration,
    mut done: impl FnMut(&Discovered) -> bool,
) -> Result<Vec<Discovered>, NetError> {
    let mut b = Browser::start()?;
    let deadline = Instant::now() + timeout;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match b.next(left) {
            Some(d) if done(&d) => break,
            Some(_) => {}
            None => {
                if Instant::now() < deadline {
                    // The channel closed: nothing more will come.
                    break;
                }
            }
        }
    }
    Ok(b.found())
}

/// Receivers on the network, kept up to date for as long as it lives (a
/// sender waiting for its code to be scanned watches the whole time).
pub struct Browser {
    daemon: ServiceDaemon,
    rx: mdns_sd::Receiver<ServiceEvent>,
    /// By mDNS full name.
    found: Vec<(String, Discovered)>,
}

impl Browser {
    pub fn start() -> Result<Self, NetError> {
        let daemon = ServiceDaemon::new().map_err(mdns_err)?;
        let rx = daemon.browse(SERVICE_TYPE).map_err(mdns_err)?;
        Ok(Self {
            daemon,
            rx,
            found: Vec::new(),
        })
    }

    /// Waits up to `timeout` for a receiver to appear or change; returns it.
    pub fn next(&mut self, timeout: Duration) -> Option<Discovered> {
        let deadline = Instant::now() + timeout;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.rx.recv_timeout(left).ok()? {
                ServiceEvent::ServiceResolved(info) => {
                    let Some(d) = to_discovered(&info) else {
                        continue;
                    };
                    match self.found.iter_mut().find(|(n, _)| *n == info.fullname) {
                        Some((_, old)) => *old = d.clone(),
                        None => self.found.push((info.fullname.clone(), d.clone())),
                    }
                    return Some(d);
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    self.found.retain(|(n, _)| *n != fullname)
                }
                _ => {}
            }
        }
        None
    }

    /// Takes in what arrived (without waiting) and returns all receivers.
    pub fn poll(&mut self) -> Vec<Discovered> {
        while self.next(Duration::ZERO).is_some() {}
        self.found()
    }

    pub fn found(&self) -> Vec<Discovered> {
        self.found.iter().map(|(_, d)| d.clone()).collect()
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.daemon.stop_browse(SERVICE_TYPE);
        let _ = self.daemon.shutdown();
    }
}

fn to_discovered(info: &mdns_sd::ResolvedService) -> Option<Discovered> {
    let mut ips: Vec<IpAddr> = info
        .addresses
        .iter()
        .map(|a| a.to_ip_addr())
        // Link-local IPv6 needs a scope id that SocketAddr parsing loses;
        // skip it.
        .filter(|ip| !matches!(ip, IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80))
        .collect();
    ips.sort_by_key(address_rank);
    let d = Discovered {
        name: info
            .txt_properties
            .get_property_val_str("name")
            .map(str::to_string)
            .unwrap_or_else(|| info.fullname.clone()),
        fingerprint: info
            .txt_properties
            .get_property_val_str("fp")
            .and_then(|s| s.parse().ok()),
        addrs: ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, info.port))
            .collect(),
    };
    (!d.addrs.is_empty()).then_some(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(dns_label("Living Room PC"), "living-room-pc");
        assert_eq!(dns_label("!!!"), "echosync");
    }
}
