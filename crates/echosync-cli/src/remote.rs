//! Finding, pairing with and connecting to other devices (M3): the parts of
//! the CLI that talk to people (PIN prompts, QR codes, device lists).

use crate::{flag, opt, Result};
use echosync_net::{
    browse, config_dir, connect, default_device_name, normalize_pin, random_pin, ConnectOptions,
    Discovered, Fingerprint, Identity, Invite, NetError, PeerRole, Session, TrustStore,
    DEFAULT_PORT, TRUST_FILE,
};
use echosync_proto::RejectReason;
use std::io::{IsTerminal, Write};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

/// How long a sender looks for receivers on the network.
const BROWSE_TIME: Duration = Duration::from_secs(3);

pub fn load_identity() -> Result<(Identity, TrustStore)> {
    let dir = config_dir();
    let id = Identity::load_or_create(&dir)?;
    let trust = TrustStore::load(&dir.join(TRUST_FILE))?;
    Ok((id, trust))
}

pub fn device_name(args: &[String]) -> Result<String> {
    let n: String = opt(args, "--name", String::new())?;
    Ok(if n.is_empty() {
        default_device_name()
    } else {
        n
    })
}

/// Prints the PIN, the link and its QR code.
pub fn show_pairing(pin: &str, link: Option<&str>, fp: &Fingerprint) {
    println!();
    println!("  Pairing open. On the sender, run `echosync send` and enter this PIN:");
    println!();
    println!("        {} {}", &pin[..3], &pin[3..]);
    println!();
    if let Some(link) = link {
        if let Ok(code) = qrcode::QrCode::new(link.as_bytes()) {
            use qrcode::render::unicode::Dense1x2;
            // Light modules drawn as blocks: reads correctly on dark terminals.
            let img = code
                .render::<Dense1x2>()
                .dark_color(Dense1x2::Light)
                .light_color(Dense1x2::Dark)
                .quiet_zone(true)
                .build();
            println!("{img}");
        }
        println!("  or: echosync send '{link}'");
    }
    println!("  This device: {}", fp.short());
    println!();
}

/// Where to connect, and what we know about the receiver beforehand.
#[derive(Debug, Clone)]
pub struct Target {
    pub addr: SocketAddr,
    /// Other addresses of the same receiver, tried when `addr` fails.
    pub alternates: Vec<SocketAddr>,
    pub name: String,
    pub expected: Option<Fingerprint>,
    pub pin: Option<String>,
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A target given as a bare IP is named after it.
        let addr = self.addr.to_string();
        if self.name == addr || self.name.parse() == Ok(self.addr.ip()) {
            write!(f, "{}", self.addr)
        } else {
            write!(f, "{} at {}", self.name, self.addr)
        }
    }
}

fn parse_link(link: &str) -> Result<Target> {
    let rest = link
        .strip_prefix("echosync://")
        .ok_or("not an echosync:// link")?;
    let (host, query) = rest.split_once('?').unwrap_or((rest, ""));
    let host = host.trim_end_matches('/');
    let mut t = Target {
        addr: resolve_host(host)?,
        alternates: Vec::new(),
        name: String::new(),
        expected: None,
        pin: None,
    };
    t.name = t.addr.to_string();
    for kv in query.split('&').filter(|s| !s.is_empty()) {
        match kv.split_once('=') {
            Some(("fp", v)) => t.expected = Some(v.parse()?),
            Some(("pin", v)) => t.pin = Some(normalize_pin(v).ok_or("bad PIN in link")?),
            _ => {}
        }
    }
    Ok(t)
}

/// `IP`, `IP:PORT`, `[V6]:PORT`, `HOST` or `HOST:PORT` (default port 47000).
fn resolve_host(s: &str) -> Result<SocketAddr> {
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a);
    }
    if let Ok(ip) = s.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    }
    let with_port = if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:{DEFAULT_PORT}")
    };
    let mut addrs: Vec<SocketAddr> = with_port.to_socket_addrs()?.collect();
    addrs.sort_by_key(|a| !a.is_ipv4());
    addrs
        .into_iter()
        .next()
        .ok_or_else(|| format!("{s}: no address").into())
}

fn discovered_target(d: &Discovered) -> Target {
    Target {
        addr: d.addrs[0],
        alternates: d.addrs[1..].to_vec(),
        name: d.name.clone(),
        expected: d.fingerprint,
        pin: None,
    }
}

fn is_paired(trust: &TrustStore, d: &Discovered) -> bool {
    d.fingerprint
        .is_some_and(|fp| trust.is_trusted(&fp, PeerRole::Receiver))
}

/// Turns the `send` argument (or its absence) into a connection target.
///
/// - `echosync://…` link: address, expected fingerprint and PIN.
/// - an address or a name: a receiver discovered under that name, else DNS.
/// - nothing: a paired receiver on the network, else the only receiver on
///   the network, else the last address of a paired one.
pub fn resolve_target(arg: Option<&str>, trust: &TrustStore) -> Result<Target> {
    match arg {
        Some(link) if link.starts_with("echosync://") => parse_link(link),
        Some(s) if s.parse::<SocketAddr>().is_ok() || s.parse::<IpAddr>().is_ok() => Ok(Target {
            addr: resolve_host(s)?,
            alternates: Vec::new(),
            name: s.to_string(),
            expected: None,
            pin: None,
        }),
        Some(name) => {
            println!("looking for receiver {name:?}...");
            let found = browse(BROWSE_TIME, |d| d.name.eq_ignore_ascii_case(name))?;
            // Not discovered: a paired receiver of that name may still be
            // there, just not answering (a phone with its screen off filters
            // multicast), so try where it was last seen before DNS.
            let paired = trust
                .peers()
                .iter()
                .filter(|p| p.role == PeerRole::Receiver && p.name.eq_ignore_ascii_case(name))
                .find_map(|p| p.last_addr.map(|a| (a, p)));
            match (
                found.iter().find(|d| d.name.eq_ignore_ascii_case(name)),
                paired,
            ) {
                (Some(d), _) => Ok(discovered_target(d)),
                (None, Some((addr, p))) => {
                    println!("not found on the network; trying its last address {addr}");
                    Ok(Target {
                        addr,
                        alternates: Vec::new(),
                        name: p.name.clone(),
                        expected: Some(p.fingerprint),
                        pin: None,
                    })
                }
                (None, None) => Ok(Target {
                    addr: resolve_host(name)?,
                    alternates: Vec::new(),
                    name: name.to_string(),
                    expected: None,
                    pin: None,
                }),
            }
        }
        None => {
            println!("looking for receivers on the network...");
            let found = browse(BROWSE_TIME, |d| is_paired(trust, d))?;
            if let Some(d) = found.iter().find(|d| is_paired(trust, d)) {
                return Ok(discovered_target(d));
            }
            match found.as_slice() {
                [d] => Ok(discovered_target(d)),
                [] => {
                    // Discovery can be blocked (firewall, VPN, Wi-Fi isolation):
                    // fall back to where a paired receiver was last seen.
                    let last = trust
                        .peers()
                        .iter()
                        .filter(|p| p.role == PeerRole::Receiver)
                        .find_map(|p| p.last_addr.map(|a| (a, p)));
                    match last {
                        Some((addr, p)) => {
                            println!(
                                "no receiver found; trying {} at its last address {addr}",
                                p.name
                            );
                            Ok(Target {
                                addr,
                                alternates: Vec::new(),
                                name: p.name.clone(),
                                expected: Some(p.fingerprint),
                                pin: None,
                            })
                        }
                        None => Err(
                            "no receiver found on the network; start `echosync receive` \
                                     on the other device, or give its address"
                                .into(),
                        ),
                    }
                }
                many => {
                    let names: Vec<String> = many
                        .iter()
                        .map(|d| format!("  {:?} at {}", d.name, d.addrs[0]))
                        .collect();
                    Err(format!(
                        "several receivers found; pick one with `echosync send NAME`:\n{}",
                        names.join("\n")
                    )
                    .into())
                }
            }
        }
    }
}

/// Lines typed on the terminal, read by one thread for the whole process:
/// a PIN prompt can then also give up waiting (the receiver scanned our
/// code) without leaving a second reader behind to swallow the next line.
fn stdin_lines() -> &'static std::sync::Mutex<std::sync::mpsc::Receiver<String>> {
    static LINES: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Receiver<String>>> =
        std::sync::OnceLock::new();
    LINES.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines() {
                if line.is_err() || tx.send(line.unwrap_or_default()).is_err() {
                    break;
                }
            }
        });
        std::sync::Mutex::new(rx)
    })
}

/// How long `send` waits for the receiver to scan its code without a terminal.
const SCAN_WAIT: Duration = Duration::from_secs(300);

/// What ended the wait in [`pin_or_scan`].
enum Waited {
    /// Pair with this PIN (typed, or the invite's once scanned).
    Pin(String),
    /// The receiver still trusted us (we had forgotten it): connected.
    Connected(Box<Session>),
}

/// Waits for the PIN typed on the terminal (when `interactive`) or for the
/// receiver to scan `invite`, checking with a probe once a second.
fn pin_or_scan(
    id: &Identity,
    trust: &mut TrustStore,
    target: &Target,
    opts: &ConnectOptions,
    invite: &Invite,
    interactive: bool,
) -> Result<Waited> {
    show_invite(invite);
    let probe = ConnectOptions {
        pin: None,
        probe: true,
        timeout: Duration::from_secs(2),
        ..opts.clone()
    };
    let lines = interactive.then(stdin_lines);
    let deadline = std::time::Instant::now() + SCAN_WAIT;
    loop {
        if interactive {
            print!("Enter the PIN shown on {}, or scan the code: ", target.name);
            std::io::stdout().flush()?;
        }
        // One prompt per typed line; probes run in between.
        loop {
            match lines.map(|l| l.lock().unwrap().recv_timeout(Duration::from_secs(1))) {
                Some(Ok(line)) => match normalize_pin(&line) {
                    Some(p) => return Ok(Waited::Pin(p)),
                    None => {
                        println!("a PIN has 6 digits");
                        break;
                    }
                },
                Some(Err(std::sync::mpsc::RecvTimeoutError::Disconnected)) => {
                    return Err("no PIN entered".into())
                }
                Some(Err(_)) => {}
                None => std::thread::sleep(Duration::from_secs(1)),
            }
            match connect_any(id, trust, target, &probe) {
                Err(NetError::Rejected(RejectReason::InviteReady)) => {
                    if interactive {
                        println!();
                    }
                    println!("{} scanned the code; pairing...", target.name);
                    return Ok(Waited::Pin(invite.pin.clone()));
                }
                // Not scanned yet, or a receiver that does not know invites;
                // or briefly unreachable (a phone's Wi-Fi waking up).
                Err(NetError::Rejected(RejectReason::NotPaired))
                | Err(NetError::Timeout | NetError::Connection(_)) => {}
                Ok(s) => return Ok(Waited::Connected(Box::new(s))),
                Err(e) => return Err(e.into()),
            }
            if !interactive && std::time::Instant::now() > deadline {
                return Err("the code was not scanned in time".into());
            }
        }
    }
}

/// Prints a sender's invite as a QR code for the receiver's app to scan.
fn show_invite(invite: &Invite) {
    println!();
    if let Ok(code) = qrcode::QrCode::new(invite.link().as_bytes()) {
        use qrcode::render::unicode::Dense1x2;
        let img = code
            .render::<Dense1x2>()
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .quiet_zone(true)
            .build();
        println!("{img}");
    }
    println!("  Scan this with the EchoSync app on the receiver (\"Scan a sender's code\"),");
    println!(
        "  or on a PC receiver: echosync receive --invite '{}'",
        invite.link()
    );
    println!();
}

/// Tries each address of `target` until one answers.
fn connect_any(
    id: &Identity,
    trust: &mut TrustStore,
    target: &Target,
    opts: &ConnectOptions,
) -> std::result::Result<Session, NetError> {
    let addrs = std::iter::once(target.addr).chain(target.alternates.iter().copied());
    let mut last = NetError::Timeout;
    for addr in addrs {
        match connect(id, trust, addr, opts) {
            Err(e @ (NetError::Connection(_) | NetError::Timeout)) => last = e,
            other => return other,
        }
    }
    Err(last)
}

/// Connects, asking for the PIN on the terminal when the receiver is not
/// paired yet (or the PIN was wrong), while showing a QR code the receiver
/// can scan instead. Without a terminal, waits for the scan only if
/// `wait_scan` (`--qr`).
pub fn connect_to(
    id: &Identity,
    trust: &mut TrustStore,
    target: &Target,
    our_name: &str,
    pin: Option<String>,
    send_buffer: usize,
    wait_scan: bool,
) -> Result<Session> {
    let interactive = std::io::stdin().is_terminal();
    let mut opts = ConnectOptions {
        name: our_name.to_string(),
        pin: pin.or_else(|| target.pin.clone()),
        expected: target.expected,
        probe: false,
        // Per address; a LAN handshake takes milliseconds.
        timeout: Duration::from_secs(4),
        send_buffer,
    };
    let invite = Invite {
        fingerprint: id.fingerprint,
        pin: random_pin(),
        name: our_name.to_string(),
    };
    let can_wait = interactive || wait_scan;
    loop {
        match connect_any(id, trust, target, &opts) {
            Ok(s) => return Ok(s),
            Err(NetError::PinRequired { .. })
            | Err(NetError::Rejected(RejectReason::NotPaired))
                if can_wait && opts.pin.is_none() =>
            {
                println!(
                    "{} ({}) is not paired with this device yet.",
                    target.name, target.addr
                );
                match pin_or_scan(id, trust, target, &opts, &invite, interactive)? {
                    Waited::Pin(p) => opts.pin = Some(p),
                    Waited::Connected(s) => return Ok(*s),
                }
            }
            Err(NetError::Rejected(
                r @ (RejectReason::WrongPin | RejectReason::TooManyAttempts),
            )) if interactive => {
                println!("{r}");
                match pin_or_scan(id, trust, target, &opts, &invite, interactive)? {
                    Waited::Pin(p) => opts.pin = Some(p),
                    Waited::Connected(s) => return Ok(*s),
                }
            }
            Err(e @ NetError::PinRequired { .. }) => {
                return Err(format!(
                    "{e}: pass --pin, or the link shown by `echosync receive`, or --qr to \
                     show a code for the receiver to scan"
                )
                .into())
            }
            // No QUIC answer at all: almost always a firewall on the receiver.
            Err(NetError::Timeout) => {
                return Err(format!(
                    "no answer from {target}: check that echosync is running there and that \
                     its firewall allows incoming UDP on port {} (on Windows, allow \
                     echosync.exe for the network's profile, Private or Public)",
                    target.addr.port()
                )
                .into())
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// `echosync discover`: lists receivers on the network.
pub fn discover(args: &[String]) -> Result<()> {
    let seconds: f32 = opt(args, "--seconds", 3.0)?;
    let (_, trust) = load_identity()?;
    println!("looking for receivers for {seconds} s...");
    let found = browse(Duration::from_secs_f32(seconds), |_| false)?;
    if found.is_empty() {
        println!("none found");
    }
    for d in found {
        let addrs: Vec<String> = d.addrs.iter().map(|a| a.to_string()).collect();
        println!(
            "  {:<24} {:<20} {}  {}",
            d.name,
            d.fingerprint.map_or("?".into(), |f| f.short()),
            if is_paired(&trust, &d) {
                "paired  "
            } else {
                "unpaired"
            },
            addrs.join(", ")
        );
    }
    Ok(())
}

/// `echosync devices [--forget NAME|ID]`: this device's identity and its
/// paired devices.
pub fn devices(args: &[String]) -> Result<()> {
    let (id, mut trust) = load_identity()?;
    let forget: String = opt(args, "--forget", String::new())?;
    if !forget.is_empty() {
        let n = trust.remove_matching(&forget);
        trust.save()?;
        println!("forgot {n} device(s) matching {forget:?}");
    }
    println!(
        "this device: {} ({})",
        default_device_name(),
        id.fingerprint.short()
    );
    println!("config: {}", config_dir().display());
    if flag(args, "--full") {
        println!("fingerprint: {}", id.fingerprint);
    }
    if trust.peers().is_empty() {
        println!("no paired devices");
    }
    for p in trust.peers() {
        println!(
            "  {:<8} {:<24} {}  {}",
            match p.role {
                PeerRole::Receiver => "receiver",
                PeerRole::Sender => "sender",
            },
            p.name,
            p.fingerprint.short(),
            p.last_addr.map_or(String::new(), |a| a.to_string())
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use echosync_net::pairing_link;

    #[test]
    fn links_roundtrip() {
        let fp = Fingerprint([0x5a; 32]);
        let link = pairing_link("192.168.1.20:47000".parse().unwrap(), &fp, "012345");
        let t = parse_link(&link).unwrap();
        assert_eq!(t.addr, "192.168.1.20:47000".parse().unwrap());
        assert_eq!(t.expected, Some(fp));
        assert_eq!(t.pin.as_deref(), Some("012345"));

        let t = parse_link("echosync://[fd00::2]:5000/").unwrap();
        assert_eq!(t.addr, "[fd00::2]:5000".parse().unwrap());
        assert!(t.pin.is_none());
        assert!(parse_link("echosync://10.0.0.1?pin=12").is_err());
    }

    #[test]
    fn hosts() {
        assert_eq!(resolve_host("10.0.0.1").unwrap().port(), DEFAULT_PORT);
        assert_eq!(resolve_host("10.0.0.1:5").unwrap().port(), 5);
        assert_eq!(resolve_host("localhost").unwrap().port(), DEFAULT_PORT);
    }
}
