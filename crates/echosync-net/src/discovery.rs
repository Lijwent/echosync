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
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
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

/// Advertises a receiver called `name`, listening on `addr`, on every
/// interface. One that listens on IPv4 gives no IPv6 address: nothing would
/// answer there.
pub fn advertise(
    name: &str,
    fp: &Fingerprint,
    addr: SocketAddr,
) -> Result<Advertisement, NetError> {
    let daemon = ServiceDaemon::new().map_err(mdns_err)?;
    if addr.is_ipv4() {
        daemon.disable_interface(IfKind::IPv6).map_err(mdns_err)?;
    }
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
    let mut info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, (), addr.port(), props)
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
    /// IPv4 only, never empty, best address first (private, then others).
    pub addrs: Vec<SocketAddr>,
}

fn address_rank(ip: &Ipv4Addr) -> u8 {
    if ip.is_private() {
        0
    } else if ip.is_loopback() {
        2
    } else {
        1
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
        // Asked over IPv6, a device answers with its IPv6 addresses only.
        daemon.disable_interface(IfKind::IPv6).map_err(mdns_err)?;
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

/// `None` until an IPv4 address is known. Receivers listen on IPv4, but older
/// ones advertise their IPv6 addresses too, and those may arrive first.
fn to_discovered(info: &mdns_sd::ResolvedService) -> Option<Discovered> {
    let mut ips: Vec<Ipv4Addr> = info
        .addresses
        .iter()
        .filter_map(|a| match a.to_ip_addr() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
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
            .map(|ip| SocketAddr::new(ip.into(), info.port))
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

    fn resolved(ips: &str) -> mdns_sd::ResolvedService {
        let props: HashMap<String, String> = [("name".into(), "Living room".into())].into();
        ServiceInfo::new(SERVICE_TYPE, "x", "x.local.", ips, 47000, props)
            .unwrap()
            .as_resolved_service()
    }

    #[test]
    fn a_device_is_found_by_its_ipv4_address_only() {
        assert_eq!(to_discovered(&resolved("2001:db8::5")), None);
        assert_eq!(to_discovered(&resolved("fd00::5,fe80::5")), None);
        let d = to_discovered(&resolved("2001:db8::5,203.0.113.5,192.168.1.5")).unwrap();
        assert_eq!(d.name, "Living room");
        assert_eq!(
            d.addrs,
            [
                "192.168.1.5:47000".parse().unwrap(),
                "203.0.113.5:47000".parse().unwrap()
            ]
        );
    }
}
