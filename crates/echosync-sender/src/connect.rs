//! Finding, pairing with and connecting to a receiver (M3). What to tell or
//! ask the user goes through the [`Host`]: events, typed PINs, and the
//! confirmation of a receiver that scanned our code.

use crate::{CodeReason, Controls, Event, Host, Result, SendError, Typed};
use echosync_net::{
    browse, connect, listen_for_scans, local_ip, normalize_pin, random_pin, Browser,
    ConnectOptions, Discovered, Fingerprint, Identity, Invite, NetError, ScanListener, ScanNotice,
    Session, TrustStore, TrustedPeer, DEFAULT_PORT,
};
use echosync_proto::RejectReason;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

/// How long a sender looks for receivers on the network.
const BROWSE_TIME: Duration = Duration::from_secs(3);

/// How long the code waits to be scanned when nobody is there to type a PIN.
const SCAN_WAIT: Duration = Duration::from_secs(600);

/// How long one code is shown before it is replaced by a new one (a new
/// PIN): a photo of the code stops being useful after this, plus one more
/// period during which the previous code is still accepted.
pub const CODE_LIFETIME: Duration = Duration::from_secs(300);

/// How often receivers are checked while the code is shown. A receiver that
/// scans the code normally reports it at once (to the address in the code);
/// checking is the fallback for when it cannot reach us (a firewall, another
/// subnet), so it need not be frequent.
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Where to connect, and what we know about the receiver beforehand.
#[derive(Debug, Clone, PartialEq)]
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

impl Target {
    fn at(addr: SocketAddr, name: String, expected: Option<Fingerprint>) -> Self {
        Self {
            addr,
            alternates: Vec::new(),
            name,
            expected,
            pin: None,
        }
    }
}

pub(crate) fn parse_link(link: &str) -> Result<Target> {
    let rest = link
        .strip_prefix("echosync://")
        .ok_or("not an echosync:// link")?;
    let (host, query) = rest.split_once('?').unwrap_or((rest, ""));
    let host = host.trim_end_matches('/');
    let addr = resolve_host(host)?;
    let mut t = Target::at(addr, addr.to_string(), None);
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
pub(crate) fn resolve_host(s: &str) -> Result<SocketAddr> {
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

/// Whether a discovered receiver is one we paired with.
pub fn is_paired(trust: &TrustStore, d: &Discovered) -> bool {
    d.fingerprint.is_some_and(|fp| trust.is_trusted(&fp))
}

/// Whether this device has sent to (or paired by connecting to) a
/// discovered receiver before. With none chosen, these come first: a paired
/// device that only ever sent to this one is the second choice.
fn is_known_receiver(trust: &TrustStore, d: &Discovered) -> bool {
    d.fingerprint
        .and_then(|fp| trust.get(&fp))
        .is_some_and(|p| p.last_addr.is_some())
}

/// The last known address of a paired receiver (`name`: of that name).
fn last_seen(trust: &TrustStore, name: Option<&str>) -> Option<Target> {
    trust
        .peers()
        .iter()
        .filter(|p| name.is_none_or(|n| p.name.eq_ignore_ascii_case(n)))
        .find_map(|p| {
            p.last_addr
                .map(|a| Target::at(a, p.name.clone(), Some(p.fingerprint)))
        })
}

/// What to connect to.
pub(crate) enum Resolved {
    Target(Target),
    /// No receiver to pick: show our code and pair with whichever receiver
    /// scans it ([`Connector::pair_by_code`]).
    ByCode,
}

/// Turns the receiver asked for (or its absence) into a connection target.
///
/// - `echosync://…` link: address, expected fingerprint and PIN.
/// - an address or a name: a receiver discovered under that name, else DNS.
/// - nothing: a paired receiver on the network, else the last address of a
///   paired one. Otherwise, with `by_code`, pair by showing our code;
///   without, the only receiver on the network.
pub(crate) fn resolve_target(
    arg: Option<&str>,
    trust: &TrustStore,
    by_code: bool,
    host: &mut dyn Host,
) -> Result<Resolved> {
    let target = match arg {
        Some(link) if link.starts_with("echosync://") => parse_link(link)?,
        Some(s) if s.parse::<SocketAddr>().is_ok() || s.parse::<IpAddr>().is_ok() => {
            Target::at(resolve_host(s)?, s.to_string(), None)
        }
        Some(name) => {
            host.event(Event::Looking {
                name: Some(name.to_string()),
            });
            let found = browse(BROWSE_TIME, |d| d.name.eq_ignore_ascii_case(name))?;
            // Not discovered: a paired receiver of that name may still be
            // there, just not answering (a phone with its screen off filters
            // multicast), so try where it was last seen before DNS.
            match found.iter().find(|d| d.name.eq_ignore_ascii_case(name)) {
                Some(d) => discovered_target(d),
                None => match last_seen(trust, Some(name)) {
                    Some(t) => {
                        host.event(Event::TryingLastAddress {
                            name: t.name.clone(),
                            addr: t.addr,
                        });
                        t
                    }
                    None => {
                        let addr = resolve_host(name)
                            .map_err(|_| SendError::NotFound(name.to_string()))?;
                        Target::at(addr, name.to_string(), None)
                    }
                },
            }
        }
        None => {
            host.event(Event::Looking { name: None });
            let found = browse(BROWSE_TIME, |d| is_known_receiver(trust, d))?;
            let known = found.iter().find(|d| is_known_receiver(trust, d));
            if let Some(d) = known.or_else(|| found.iter().find(|d| is_paired(trust, d))) {
                return Ok(Resolved::Target(discovered_target(d)));
            }
            let last = last_seen(trust, None);
            if by_code && !(found.is_empty() && last.is_some()) {
                return Ok(Resolved::ByCode);
            }
            match found.as_slice() {
                [d] => discovered_target(d),
                // Discovery can be blocked (firewall, VPN, Wi-Fi isolation):
                // fall back to where a paired receiver was last seen.
                [] => match last {
                    Some(t) => {
                        host.event(Event::TryingLastAddress {
                            name: t.name.clone(),
                            addr: t.addr,
                        });
                        t
                    }
                    None => return Err(SendError::NoReceiver.into()),
                },
                many => {
                    let found = many.iter().map(|d| (d.name.clone(), d.addrs[0])).collect();
                    return Err(SendError::SeveralReceivers(found).into());
                }
            }
        }
    };
    Ok(Resolved::Target(target))
}

/// The code shown for a receiver to scan: our fingerprint, a PIN, our name,
/// and where we wait for the receiver's report ([`ScanListener`]). The PIN
/// changes every [`CODE_LIFETIME`]; the previous one still pairs for one
/// more period, in case it was scanned just before.
pub(crate) struct PairingCode {
    fingerprint: Fingerprint,
    name: String,
    current: String,
    previous: Option<String>,
    shown: Instant,
    /// `None` if it could not be opened: receivers are then only checked.
    scans: Option<ScanListener>,
    addrs: Vec<SocketAddr>,
}

impl PairingCode {
    pub fn new(id: &Identity, name: &str, host: &mut dyn Host) -> Self {
        let scans = match listen_for_scans(id) {
            Ok(s) => Some(s),
            Err(e) => {
                host.event(Event::ScanReportsUnavailable(e.to_string()));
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
            shown: Instant::now(),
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

    fn show(&self, reason: CodeReason, host: &mut dyn Host) {
        host.event(Event::PairingCode {
            link: self.invite().link(),
            lifetime: CODE_LIFETIME,
            reason,
        });
    }

    /// Replaces the code once it has been shown for [`CODE_LIFETIME`];
    /// returns whether it did.
    fn refresh_if_due(&mut self, host: &mut dyn Host) -> bool {
        if self.shown.elapsed() < CODE_LIFETIME {
            return false;
        }
        self.previous = Some(std::mem::replace(&mut self.current, random_pin()));
        self.shown = Instant::now();
        self.show(CodeReason::Renewed, host);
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

/// What ended the wait in [`Connector::pin_or_scan`].
enum Waited {
    /// Pair with this typed PIN.
    Pin(String),
    /// Paired by our code, or the receiver still trusted us: connected.
    Connected(Box<Session>),
}

/// Where a receiver that reported a scan listens.
fn reported_target(n: &ScanNotice) -> Target {
    Target::at(n.addr, n.name.clone(), Some(n.fingerprint))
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

/// Connects to receivers on behalf of [`crate::run`].
pub(crate) struct Connector<'a> {
    pub id: &'a Identity,
    pub trust: &'a mut TrustStore,
    pub host: &'a mut dyn Host,
    pub controls: &'a Controls,
    /// Our name, shown to receivers.
    pub name: String,
    pub send_buffer: usize,
    /// Wait for the code to be scanned even with nobody to type a PIN.
    pub wait_scan: bool,
}

impl Connector<'_> {
    fn options(&self) -> ConnectOptions {
        ConnectOptions {
            name: self.name.clone(),
            pin: None,
            expected: None,
            probe: false,
            // Per address; a LAN handshake takes milliseconds.
            timeout: Duration::from_secs(4),
            send_buffer: self.send_buffer,
        }
    }

    fn check_stop(&self) -> Result<()> {
        if self.controls.stopped() {
            return Err(SendError::Stopped.into());
        }
        Ok(())
    }

    /// A receiver scanned the code (it said so, or a check found out): asks
    /// the host (unless it is paired already: the other side may have
    /// forgotten us), then pairs. `None` if turned down (added to
    /// `declined`) or failed.
    fn scanned_by(
        &mut self,
        target: Target,
        opts: &ConnectOptions,
        code: &PairingCode,
        declined: &mut Vec<Fingerprint>,
    ) -> Option<(Target, Session)> {
        let fp = target.expected?;
        if !self.trust.is_trusted(&fp) && !self.host.confirm_pairing(&target.name, &fp) {
            // Until the code changes: it still holds this one.
            declined.push(fp);
            return None;
        }
        match pair_scanned(self.id, self.trust, &target, opts, code) {
            Ok(s) => Some((target, s)),
            Err(e) => {
                self.host.event(Event::PairingFailed {
                    name: target.name.clone(),
                    error: e.to_string(),
                });
                None
            }
        }
    }

    /// No receiver to pick: shows our code right away and pairs with the
    /// receiver that scans it, after confirmation. The receiver normally
    /// reports the scan itself, to the address in the code. As a fallback,
    /// receivers on the network are checked every [`CHECK_INTERVAL`] (which
    /// costs them no PIN attempt); a paired one that appears is connected to
    /// directly. A PIN typed in pairs with the receiver showing it, when
    /// there is only one.
    ///
    /// `reason` is why the code is shown. For [`CodeReason::Pairing`], paired
    /// receivers that come online are left alone: the user asked for a new
    /// device, not for a connection.
    pub fn pair_by_code(&mut self, reason: CodeReason) -> Result<(Target, Session)> {
        let pair_only = reason == CodeReason::Pairing;
        let opts = self.options();
        let interactive = self.host.interactive();
        let mut code = PairingCode::new(self.id, &self.name, self.host);
        code.show(reason, self.host);
        let mut browser = Browser::start()?;
        let mut declined: Vec<Fingerprint> = Vec::new();
        let started = Instant::now();
        let mut last_check = Instant::now() - CHECK_INTERVAL;
        loop {
            self.check_stop()?;
            if code.refresh_if_due(self.host) {
                // A receiver turned down holds an old code: ask again if it
                // scans the new one.
                declined.clear();
            }
            if !interactive && started.elapsed() > SCAN_WAIT {
                return Err(SendError::NotScanned.into());
            }
            // Wait for news from the network; reports are looked at between.
            browser.next(Duration::from_millis(100));
            if interactive {
                if let Typed::Line(line) = self.host.typed(Duration::ZERO) {
                    let found = self.others(&mut browser);
                    if let Some(r) = self.typed_pin(&opts, &found, &line) {
                        return Ok(r);
                    }
                }
            }
            while let Some(n) = code.report() {
                if declined.contains(&n.fingerprint) {
                    continue;
                }
                let target = reported_target(&n);
                if !pair_only && self.trust.is_trusted(&n.fingerprint) {
                    if let Ok(s) = connect_any(self.id, self.trust, &target, &opts, None) {
                        return Ok((target, s));
                    }
                    // It forgot us: pair again, below.
                }
                if let Some(r) = self.scanned_by(target, &opts, &code, &mut declined) {
                    return Ok(r);
                }
            }
            if last_check.elapsed() < CHECK_INTERVAL {
                continue;
            }
            last_check = Instant::now();
            for d in self.others(&mut browser) {
                let Some(fp) = d.fingerprint else { continue };
                if declined.contains(&fp) {
                    continue;
                }
                let mut target = discovered_target(&d);
                // With `pair_only`, checked like any other: it may have
                // forgotten this device and scanned the code to pair again.
                if !pair_only && is_paired(self.trust, &d) {
                    // A paired receiver came online: no pairing needed.
                    if let Ok(s) = connect_any(self.id, self.trust, &target, &opts, None) {
                        self.host.event(Event::FoundPaired {
                            name: target.name.clone(),
                        });
                        return Ok((target, s));
                    }
                    continue;
                }
                match probe(self.id, self.trust, &target, &opts, &code)? {
                    // Connected: it still trusts us, but this device forgot
                    // it. Only a scan pairs them again.
                    Probe::NotYet | Probe::Connected(_) => {}
                    Probe::Scanned => {
                        target.expected = Some(fp);
                        if let Some(r) = self.scanned_by(target, &opts, &code, &mut declined) {
                            return Ok(r);
                        }
                    }
                }
            }
        }
    }

    /// The receivers on the network, without this device's own.
    fn others(&self, browser: &mut Browser) -> Vec<Discovered> {
        let mut found = browser.poll();
        found.retain(|d| d.fingerprint != Some(self.id.fingerprint));
        found
    }

    /// A line typed while [`Self::pair_by_code`] waits: a PIN pairs with the
    /// only unpaired receiver around.
    fn typed_pin(
        &mut self,
        opts: &ConnectOptions,
        found: &[Discovered],
        line: &str,
    ) -> Option<(Target, Session)> {
        let Some(pin) = normalize_pin(line) else {
            if !line.trim().is_empty() {
                self.host.event(Event::BadPin);
            }
            return None;
        };
        let unpaired: Vec<&Discovered> =
            found.iter().filter(|d| !is_paired(self.trust, d)).collect();
        let [d] = unpaired.as_slice() else {
            self.host.event(Event::PinNeedsOneReceiver {
                found: unpaired.len(),
            });
            return None;
        };
        let target = discovered_target(d);
        let o = ConnectOptions {
            pin: Some(pin),
            expected: d.fingerprint,
            ..opts.clone()
        };
        match connect_any(self.id, self.trust, &target, &o, None) {
            Ok(s) => Some((target, s)),
            Err(e) => {
                self.host.event(Event::PairingFailed {
                    name: target.name.clone(),
                    error: e.to_string(),
                });
                None
            }
        }
    }

    /// For a chosen receiver that is not paired: waits for a typed PIN (when
    /// the host is interactive) or for that receiver to scan our code (it
    /// reports the scan, or a check every [`CHECK_INTERVAL`] finds out).
    fn pin_or_scan(
        &mut self,
        target: &Target,
        opts: &ConnectOptions,
        code: &mut PairingCode,
    ) -> Result<Waited> {
        let interactive = self.host.interactive();
        code.show(CodeReason::ForReceiver(target.name.clone()), self.host);
        let started = Instant::now();
        let mut last_check = Instant::now() - CHECK_INTERVAL;
        let is_target = |n: &ScanNotice| {
            target.expected == Some(n.fingerprint)
                || std::iter::once(&target.addr)
                    .chain(&target.alternates)
                    .any(|a| a.ip() == n.addr.ip())
        };
        loop {
            if interactive {
                self.host.event(Event::PinPrompt {
                    receiver: target.name.clone(),
                });
            }
            // One prompt per typed line; checks run in between.
            loop {
                self.check_stop()?;
                let tick = Duration::from_millis(200);
                if interactive {
                    match self.host.typed(tick) {
                        Typed::Line(line) => match normalize_pin(&line) {
                            Some(p) => return Ok(Waited::Pin(p)),
                            None => {
                                self.host.event(Event::BadPin);
                                break;
                            }
                        },
                        Typed::Closed => return Err(SendError::NoPin.into()),
                        Typed::Nothing => {}
                    }
                } else {
                    std::thread::sleep(tick);
                }
                code.refresh_if_due(self.host);
                // The receiver the user picked: no need to confirm.
                let mut scanned = None;
                while let Some(n) = code.report() {
                    if is_target(&n) {
                        scanned = Some(reported_target(&n));
                    }
                }
                if scanned.is_none() && last_check.elapsed() >= CHECK_INTERVAL {
                    last_check = Instant::now();
                    match probe(self.id, self.trust, target, opts, code)? {
                        Probe::NotYet => {}
                        Probe::Connected(s) => {
                            // The user picked it by name: trusted again.
                            let p = s.peer();
                            self.trust.pin(TrustedPeer {
                                fingerprint: p.fingerprint,
                                name: p.name.clone(),
                                last_addr: Some(p.addr),
                            })?;
                            return Ok(Waited::Connected(s));
                        }
                        Probe::Scanned => scanned = Some(target.clone()),
                    }
                }
                if let Some(t) = scanned {
                    self.host.event(Event::Scanned {
                        name: target.name.clone(),
                    });
                    let s = pair_scanned(self.id, self.trust, &t, opts, code)?;
                    return Ok(Waited::Connected(Box::new(s)));
                }
                if !interactive && started.elapsed() > SCAN_WAIT {
                    return Err(SendError::NotScanned.into());
                }
            }
        }
    }

    /// Connects, asking for a PIN when the receiver is not paired yet (or
    /// the PIN was wrong), while showing our code for the receiver to scan
    /// instead. With nobody to type a PIN, waits for the scan only if
    /// [`Self::wait_scan`].
    pub fn connect_to(&mut self, target: &Target, pin: Option<String>) -> Result<Session> {
        let interactive = self.host.interactive();
        let mut opts = ConnectOptions {
            pin: pin.or_else(|| target.pin.clone()),
            expected: target.expected,
            ..self.options()
        };
        // Opened (with its endpoint) only if the receiver turns out unpaired.
        let mut code: Option<PairingCode> = None;
        let can_wait = interactive || self.wait_scan;
        loop {
            self.check_stop()?;
            match connect_any(self.id, self.trust, target, &opts, None) {
                Ok(s) => return Ok(s),
                Err(NetError::PinRequired { .. })
                | Err(NetError::Rejected(RejectReason::NotPaired))
                    if can_wait && opts.pin.is_none() =>
                {
                    self.host.event(Event::NotPaired {
                        name: target.name.clone(),
                        addr: target.addr,
                        forgot_us: target.expected.filter(|fp| self.trust.is_trusted(fp)),
                    });
                }
                Err(NetError::Rejected(
                    r @ (RejectReason::WrongPin | RejectReason::TooManyAttempts),
                )) if interactive => {
                    self.host.event(Event::PinRejected(r));
                    opts.pin = None;
                }
                Err(e @ NetError::PinRequired { .. }) => {
                    return Err(SendError::PinRequired(e.to_string()).into())
                }
                // No QUIC answer at all: not receiving, or behind a firewall.
                Err(NetError::Timeout) => {
                    return Err(SendError::NoAnswer {
                        name: target.name.clone(),
                        addr: target.addr,
                    }
                    .into())
                }
                Err(e) => return Err(e.into()),
            }
            if code.is_none() {
                code = Some(PairingCode::new(self.id, &self.name, self.host));
            }
            let code = code.as_mut().unwrap();
            match self.pin_or_scan(target, &opts, code)? {
                Waited::Pin(p) => opts.pin = Some(p),
                Waited::Connected(s) => return Ok(*s),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echosync_net::{listen, pairing_link, ListenOptions, ListenerEvent};

    /// Scans the code as the phone app does.
    struct Scanner<'a>(&'a echosync_net::Listener);
    impl Host for Scanner<'_> {
        fn event(&mut self, e: Event) {
            if let Event::PairingCode { link, reason, .. } = e {
                assert_eq!(reason, CodeReason::Pairing);
                let invite = Invite::parse(&link).unwrap();
                self.0.accept_invite(&invite);
                self.0.announce_scan(&invite);
            }
        }
    }

    #[test]
    fn a_scan_pairs_without_streaming() {
        let phone = Identity::generate().unwrap();
        let listener = listen(
            &phone,
            TrustStore::in_memory(),
            ListenOptions {
                bind: "0.0.0.0:0".parse().unwrap(),
                name: "phone".into(),
                allow_any_address: true,
            },
        )
        .unwrap();
        let id = Identity::generate().unwrap();
        let mut trust = TrustStore::in_memory();
        let peer = crate::pair(
            "PC",
            &id,
            &mut trust,
            &Controls::new(),
            &mut Scanner(&listener),
        )
        .unwrap()
        .expect("not stopped");
        assert_eq!(peer.fingerprint, phone.fingerprint);
        assert!(peer.newly_paired);
        assert!(trust.is_trusted(&phone.fingerprint));
        assert!(listener.has_paired_devices());
        // The phone sees a session that ends without a word.
        let deadline = Instant::now() + Duration::from_secs(5);
        let s = loop {
            assert!(Instant::now() < deadline, "no session");
            match listener.try_event() {
                Some(ListenerEvent::Connected(s)) => break *s,
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        while s.closed().is_none() {
            assert!(Instant::now() < deadline, "session still open");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!s.active());
    }

    struct Quiet;
    impl Host for Quiet {
        fn event(&mut self, _: Event) {}
    }

    #[test]
    fn code_refresh_keeps_the_previous_pin() {
        let id = Identity::generate().unwrap();
        let mut code = PairingCode::new(&id, "PC", &mut Quiet);
        let first = code.current.clone();
        assert!(!code.refresh_if_due(&mut Quiet));
        assert_eq!(code.pins().collect::<Vec<_>>(), [&first]);

        code.shown -= CODE_LIFETIME;
        assert!(code.refresh_if_due(&mut Quiet));
        let second = code.current.clone();
        // Current first; the scanned-just-before one still accepted.
        assert_eq!(code.pins().collect::<Vec<_>>(), [&second, &first]);
        assert_eq!(code.invite().pin, second);

        code.shown -= CODE_LIFETIME;
        assert!(code.refresh_if_due(&mut Quiet));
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
