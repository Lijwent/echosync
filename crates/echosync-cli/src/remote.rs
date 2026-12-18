//! Finding, pairing with and connecting to other devices (M3): the parts of
//! the CLI that talk to people (PIN prompts, QR codes, device lists).

use crate::{flag, opt, Result};
use echosync_net::{
    browse, config_dir, connect, default_device_name, listen_for_scans, local_ip, normalize_pin,
    random_pin, Browser, ConnectOptions, Discovered, Fingerprint, Identity, Invite, NetError,
    PeerRole, ScanListener, ScanNotice, Session, TrustStore, DEFAULT_PORT, TRUST_FILE,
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
/// - nothing: a paired receiver on the network, else the last address of a
///   paired one. Otherwise, with `by_code` (a terminal, or `--qr`), pair by
///   showing our code ([`pair_by_code`]); without, the only receiver on the
///   network.
pub fn resolve_target(arg: Option<&str>, trust: &TrustStore, by_code: bool) -> Result<Resolved> {
    let target = match arg {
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
                return Ok(Resolved::Target(discovered_target(d)));
            }
            let has_last = trust
                .peers()
                .iter()
                .any(|p| p.role == PeerRole::Receiver && p.last_addr.is_some());
            if by_code && !(found.is_empty() && has_last) {
                return Ok(Resolved::ByCode);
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
    };
    target.map(Resolved::Target)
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

/// What `send` connects to.
pub enum Resolved {
    Target(Target),
    /// No receiver to pick: show our code and pair with whichever receiver
    /// scans it ([`pair_by_code`]).
    ByCode,
}

/// How long `send` waits for its code to be scanned without a terminal.
const SCAN_WAIT: Duration = Duration::from_secs(600);

/// How long one code is shown before it is replaced by a new one (a new
/// PIN): a photo of the code stops being useful after this, plus one more
/// period during which the previous code is still accepted.
const CODE_LIFETIME: Duration = Duration::from_secs(300);

/// How often receivers are checked while the code is shown. A receiver that
/// scans the code normally reports it at once (to the address in the code);
/// checking is the fallback for when it cannot reach us (a firewall, another
/// subnet), so it need not be frequent.
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// The code `send` shows for a receiver to scan: its fingerprint, a PIN, its
/// name, and where it waits for the receiver's report ([`ScanListener`]).
/// The PIN changes every [`CODE_LIFETIME`]; the previous one still pairs for
/// one more period, in case it was scanned just before.
struct PairingCode {
    fingerprint: Fingerprint,
    name: String,
    current: String,
    previous: Option<String>,
    shown: std::time::Instant,
    /// `None` if it could not be opened: receivers are then only checked.
    scans: Option<ScanListener>,
    addrs: Vec<SocketAddr>,
}

impl PairingCode {
    fn new(id: &Identity, name: &str) -> Self {
        let scans = match listen_for_scans(id) {
            Ok(s) => Some(s),
            Err(e) => {
                println!("note: receivers cannot report a scan directly ({e})");
                None
            }
        };
        let addrs = match (&scans, local_ip()) {
            (Some(s), Some(ip)) => vec![SocketAddr::new(ip, s.local_addr().port())],
            _ => Vec::new(),
        };
        Self {
            fingerprint: id.fingerprint,
            name: name.to_string(),
            current: random_pin(),
            previous: None,
            shown: std::time::Instant::now(),
            scans,
            addrs,
        }
    }

    fn invite(&self) -> Invite {
        Invite {
            fingerprint: self.fingerprint,
            pin: self.current.clone(),
            name: self.name.clone(),
            addrs: self.addrs.clone(),
        }
    }

    /// Prints the code as a QR code and as a link.
    fn show(&self) {
        let link = self.invite().link();
        println!();
        if let Ok(code) = qrcode::QrCode::new(link.as_bytes()) {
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
        println!("  or on a PC receiver: echosync receive --invite '{link}'");
        println!(
            "  The code changes every {} minutes.",
            CODE_LIFETIME.as_secs() / 60
        );
        println!();
    }

    /// Replaces the code once it has been shown for [`CODE_LIFETIME`];
    /// returns whether it did.
    fn refresh_if_due(&mut self) -> bool {
        if self.shown.elapsed() < CODE_LIFETIME {
            return false;
        }
        self.previous = Some(std::mem::replace(&mut self.current, random_pin()));
        self.shown = std::time::Instant::now();
        println!("\nNew code (the previous one still works for a few minutes):");
        self.show();
        true
    }

    /// The PINs a receiver may hold: current first.
    fn pins(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.current).chain(self.previous.as_ref())
    }

    /// A receiver that reported scanning the code, if one did.
    fn report(&self) -> Option<ScanNotice> {
        self.scans.as_ref()?.try_notice()
    }
}

/// What a check ([`ConnectOptions::probe`]) learned about a receiver.
enum Probe {
    /// It scanned our code: pair now.
    Scanned,
    /// Not yet (or it does not know codes), or it did not answer.
    NotYet,
    /// It still trusted us although we had forgotten it: connected.
    Connected(Box<Session>),
}

/// Checks a receiver, from the code's endpoint when there is one: that
/// contact is what lets the receiver's report back in through a stateful
/// firewall on this machine.
fn probe(
    id: &Identity,
    trust: &mut TrustStore,
    target: &Target,
    opts: &ConnectOptions,
    code: &PairingCode,
) -> Result<Probe> {
    let probe = ConnectOptions {
        pin: None,
        probe: true,
        timeout: Duration::from_secs(2),
        ..opts.clone()
    };
    match connect_any(id, trust, target, &probe, code.scans.as_ref()) {
        Err(NetError::Rejected(RejectReason::InviteReady)) => Ok(Probe::Scanned),
        Ok(s) => Ok(Probe::Connected(Box::new(s))),
        // Not scanned yet; a receiver that does not know codes; briefly
        // unreachable (a phone's Wi-Fi waking up); not the receiver its mDNS
        // record claimed.
        Err(NetError::Rejected(RejectReason::NotPaired))
        | Err(NetError::Timeout | NetError::Connection(_))
        | Err(NetError::FingerprintMismatch { .. }) => Ok(Probe::NotYet),
        Err(e) => Err(e.into()),
    }
}

/// Pairs with a receiver that scanned our code: the current PIN, then the
/// previous one.
fn pair_scanned(
    id: &Identity,
    trust: &mut TrustStore,
    target: &Target,
    opts: &ConnectOptions,
    code: &PairingCode,
) -> std::result::Result<Session, NetError> {
    let mut last = NetError::Rejected(RejectReason::WrongPin);
    for pin in code.pins() {
        let o = ConnectOptions {
            pin: Some(pin.clone()),
            expected: target.expected,
            ..opts.clone()
        };
        match connect_any(id, trust, target, &o, None) {
            Err(e @ NetError::Rejected(RejectReason::WrongPin)) => last = e,
            other => return other,
        }
    }
    Err(last)
}

/// Asks on the terminal (or, without one, accepts and says so).
fn confirm(question: &str, interactive: bool) -> Result<bool> {
    if !interactive {
        println!("{question} yes (--qr)");
        return Ok(true);
    }
    print!("{question} [Y/n] ");
    std::io::stdout().flush()?;
    let answer = stdin_lines()
        .lock()
        .unwrap()
        .recv()
        .map_err(|_| "no answer")?;
    Ok(!answer.trim().to_ascii_lowercase().starts_with('n'))
}

/// A receiver scanned the code (it said so, or a check found out): asks the
/// user, then pairs. `None` if turned down (added to `declined`) or failed.
fn scanned_by(
    id: &Identity,
    trust: &mut TrustStore,
    target: Target,
    opts: &ConnectOptions,
    code: &PairingCode,
    interactive: bool,
    declined: &mut Vec<Fingerprint>,
) -> Result<Option<(Target, Session)>> {
    let Some(fp) = target.expected else {
        return Ok(None);
    };
    let question = format!(
        "\n{} ({}) scanned this device's code. Pair with it?",
        target.name,
        fp.short()
    );
    if !confirm(&question, interactive)? {
        println!("Not paired; still waiting for a scan.");
        // Until the code changes: it still holds this one.
        declined.push(fp);
        return Ok(None);
    }
    match pair_scanned(id, trust, &target, opts, code) {
        Ok(s) => Ok(Some((target, s))),
        Err(e) => {
            println!("pairing with {} failed: {e}", target.name);
            Ok(None)
        }
    }
}

/// Where a receiver that reported a scan listens.
fn reported_target(n: &ScanNotice) -> Target {
    Target {
        addr: n.addr,
        alternates: Vec::new(),
        name: n.name.clone(),
        expected: Some(n.fingerprint),
        pin: None,
    }
}

/// `send` with no receiver to pick: shows our code right away and pairs
/// with the receiver that scans it, after confirmation. The receiver
/// normally reports the scan itself, to the address in the code. As a
/// fallback, receivers on the network are checked every [`CHECK_INTERVAL`]
/// (which costs them no PIN attempt); a paired one that appears is connected
/// to directly. On a terminal, a PIN typed in pairs with the receiver
/// showing it, when there is only one.
pub fn pair_by_code(
    id: &Identity,
    trust: &mut TrustStore,
    our_name: &str,
    send_buffer: usize,
    interactive: bool,
) -> Result<(Target, Session)> {
    let opts = ConnectOptions {
        name: our_name.to_string(),
        pin: None,
        expected: None,
        probe: false,
        timeout: Duration::from_secs(4),
        send_buffer,
    };
    let mut code = PairingCode::new(id, our_name);
    println!("No paired receiver here yet: pair one by scanning this device's code.");
    code.show();
    if interactive {
        println!("  Or type the PIN a receiver shows. Waiting...");
    } else {
        println!("  Waiting...");
    }
    let mut browser = Browser::start()?;
    let mut declined: Vec<Fingerprint> = Vec::new();
    let started = std::time::Instant::now();
    let mut last_check = std::time::Instant::now() - CHECK_INTERVAL;
    loop {
        if code.refresh_if_due() {
            // A receiver turned down holds an old code: ask again if it
            // scans the new one.
            declined.clear();
        }
        if !interactive && started.elapsed() > SCAN_WAIT {
            return Err("no receiver scanned the code in time".into());
        }
        // Wait for news from the network; reports are looked at between.
        browser.next(Duration::from_millis(100));
        if interactive {
            let typed = stdin_lines().lock().unwrap().try_recv();
            if let Ok(line) = typed {
                if let Some(r) = typed_pin(id, trust, &opts, &browser.poll(), &line)? {
                    return Ok(r);
                }
            }
        }
        while let Some(n) = code.report() {
            if declined.contains(&n.fingerprint) {
                continue;
            }
            let target = reported_target(&n);
            if trust.is_trusted(&n.fingerprint, PeerRole::Receiver) {
                if let Ok(s) = connect_any(id, trust, &target, &opts, None) {
                    return Ok((target, s));
                }
                continue;
            }
            if let Some(r) =
                scanned_by(id, trust, target, &opts, &code, interactive, &mut declined)?
            {
                return Ok(r);
            }
        }
        if last_check.elapsed() < CHECK_INTERVAL {
            continue;
        }
        last_check = std::time::Instant::now();
        for d in browser.poll() {
            let Some(fp) = d.fingerprint else { continue };
            if declined.contains(&fp) {
                continue;
            }
            let mut target = discovered_target(&d);
            if is_paired(trust, &d) {
                // A paired receiver came online: no pairing needed.
                if let Ok(s) = connect_any(id, trust, &target, &opts, None) {
                    println!("found {}, paired before", target.name);
                    return Ok((target, s));
                }
                continue;
            }
            match probe(id, trust, &target, &opts, &code)? {
                Probe::NotYet => {}
                Probe::Connected(s) => return Ok((target, *s)),
                Probe::Scanned => {
                    target.expected = Some(fp);
                    if let Some(r) =
                        scanned_by(id, trust, target, &opts, &code, interactive, &mut declined)?
                    {
                        return Ok(r);
                    }
                }
            }
        }
    }
}

/// A line typed while [`pair_by_code`] waits: a PIN pairs with the only
/// unpaired receiver around.
fn typed_pin(
    id: &Identity,
    trust: &mut TrustStore,
    opts: &ConnectOptions,
    found: &[Discovered],
    line: &str,
) -> Result<Option<(Target, Session)>> {
    let Some(pin) = normalize_pin(line) else {
        if !line.trim().is_empty() {
            println!("a PIN has 6 digits");
        }
        return Ok(None);
    };
    let unpaired: Vec<&Discovered> = found.iter().filter(|d| !is_paired(trust, d)).collect();
    let [d] = unpaired.as_slice() else {
        println!(
            "{} receivers found: pair by scanning the code, or run `echosync send NAME`",
            if unpaired.is_empty() { "no" } else { "several" }
        );
        return Ok(None);
    };
    let target = discovered_target(d);
    let o = ConnectOptions {
        pin: Some(pin),
        expected: d.fingerprint,
        ..opts.clone()
    };
    match connect_any(id, trust, &target, &o, None) {
        Ok(s) => Ok(Some((target, s))),
        Err(e) => {
            println!("{e}");
            Ok(None)
        }
    }
}

/// What ended the wait in [`pin_or_scan`].
enum Waited {
    /// Pair with this typed PIN.
    Pin(String),
    /// Paired by our code, or the receiver still trusted us: connected.
    Connected(Box<Session>),
}

/// For a chosen receiver that is not paired: waits for the PIN typed on the
/// terminal (when `interactive`) or for that receiver to scan our code (it
/// reports the scan, or a check every [`CHECK_INTERVAL`] finds out).
fn pin_or_scan(
    id: &Identity,
    trust: &mut TrustStore,
    target: &Target,
    opts: &ConnectOptions,
    code: &mut PairingCode,
    interactive: bool,
) -> Result<Waited> {
    code.show();
    let lines = interactive.then(stdin_lines);
    let started = std::time::Instant::now();
    let mut last_check = std::time::Instant::now() - CHECK_INTERVAL;
    let is_target = |n: &ScanNotice| {
        target.expected == Some(n.fingerprint)
            || std::iter::once(&target.addr)
                .chain(&target.alternates)
                .any(|a| a.ip() == n.addr.ip())
    };
    loop {
        if interactive {
            print!("Enter the PIN shown on {}, or scan the code: ", target.name);
            std::io::stdout().flush()?;
        }
        // One prompt per typed line; checks run in between.
        loop {
            let tick = Duration::from_millis(200);
            match lines.map(|l| l.lock().unwrap().recv_timeout(tick)) {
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
                None => std::thread::sleep(tick),
            }
            code.refresh_if_due();
            // The receiver the user picked: no need to confirm.
            let mut scanned = None;
            while let Some(n) = code.report() {
                if is_target(&n) {
                    scanned = Some(reported_target(&n));
                }
            }
            if scanned.is_none() && last_check.elapsed() >= CHECK_INTERVAL {
                last_check = std::time::Instant::now();
                match probe(id, trust, target, opts, code)? {
                    Probe::NotYet => {}
                    Probe::Connected(s) => return Ok(Waited::Connected(s)),
                    Probe::Scanned => scanned = Some(target.clone()),
                }
            }
            if let Some(t) = scanned {
                if interactive {
                    println!();
                }
                println!("{} scanned the code; pairing...", target.name);
                let s = pair_scanned(id, trust, &t, opts, code)?;
                return Ok(Waited::Connected(Box::new(s)));
            }
            if !interactive && started.elapsed() > SCAN_WAIT {
                return Err("the code was not scanned in time".into());
            }
        }
    }
}

/// Tries each address of `target` until one answers; from `via`'s endpoint
/// when given (IPv4 only), else from a fresh one.
fn connect_any(
    id: &Identity,
    trust: &mut TrustStore,
    target: &Target,
    opts: &ConnectOptions,
    via: Option<&ScanListener>,
) -> std::result::Result<Session, NetError> {
    let addrs = std::iter::once(target.addr).chain(target.alternates.iter().copied());
    let mut last = NetError::Timeout;
    for addr in addrs {
        let r = match via {
            Some(v) if addr.is_ipv4() => v.connect(id, trust, addr, opts),
            _ => connect(id, trust, addr, opts),
        };
        match r {
            Err(e @ (NetError::Connection(_) | NetError::Timeout)) => last = e,
            other => return other,
        }
    }
    Err(last)
}

/// Connects, asking for the PIN on the terminal when the receiver is not
/// paired yet (or the PIN was wrong), while showing our code for the
/// receiver to scan instead. Without a terminal, waits for the scan only if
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
    // Opened (with its endpoint) only if the receiver turns out unpaired.
    let mut code: Option<PairingCode> = None;
    let can_wait = interactive || wait_scan;
    loop {
        match connect_any(id, trust, target, &opts, None) {
            Ok(s) => return Ok(s),
            Err(NetError::PinRequired { .. })
            | Err(NetError::Rejected(RejectReason::NotPaired))
                if can_wait && opts.pin.is_none() =>
            {
                println!(
                    "{} ({}) is not paired with this device yet.",
                    target.name, target.addr
                );
                let code = code.get_or_insert_with(|| PairingCode::new(id, our_name));
                match pin_or_scan(id, trust, target, &opts, code, interactive)? {
                    Waited::Pin(p) => opts.pin = Some(p),
                    Waited::Connected(s) => return Ok(*s),
                }
            }
            Err(NetError::Rejected(
                r @ (RejectReason::WrongPin | RejectReason::TooManyAttempts),
            )) if interactive => {
                println!("{r}");
                opts.pin = None;
                let code = code.get_or_insert_with(|| PairingCode::new(id, our_name));
                match pin_or_scan(id, trust, target, &opts, code, interactive)? {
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
    fn code_refresh_keeps_the_previous_pin() {
        let id = Identity::generate().unwrap();
        let mut code = PairingCode::new(&id, "PC");
        let first = code.current.clone();
        assert!(!code.refresh_if_due());
        assert_eq!(code.pins().collect::<Vec<_>>(), [&first]);

        code.shown -= CODE_LIFETIME;
        assert!(code.refresh_if_due());
        let second = code.current.clone();
        // Current first; the scanned-just-before one still accepted.
        assert_eq!(code.pins().collect::<Vec<_>>(), [&second, &first]);
        assert_eq!(code.invite().pin, second);

        code.shown -= CODE_LIFETIME;
        assert!(code.refresh_if_due());
        assert!(!code.pins().any(|p| *p == first), "two codes old: expired");
    }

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
