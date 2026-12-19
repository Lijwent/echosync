//! QUIC sessions: connection setup, pairing handshake, and a non-blocking
//! API for the audio loops.

use crate::pairing::{random_pin, PakeStart, Side};
use crate::{is_local_address, tls, Fingerprint, Identity, NetError, TrustStore, TrustedPeer};
use bytes::Bytes;
use echosync_proto::{encode_control, Control, ControlDecoder, RejectReason, CONTROL_VERSION};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::time::timeout;

/// Wrong PINs accepted before the receiver picks a new one.
pub const MAX_PIN_FAILURES: u32 = 5;

/// Time allowed for each handshake step.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// QUIC application close codes.
const CLOSE_NORMAL: u32 = 0;
const CLOSE_REJECTED: u32 = 1;
const CLOSE_PROTOCOL: u32 = 2;
/// The peer was removed from the paired devices while connected.
const CLOSE_UNPAIRED: u32 = 3;

/// How often a connected sender is checked to be still paired.
const TRUST_CHECK: Duration = Duration::from_millis(300);

/// The network runtime. Global, so it is never dropped from inside one of its
/// own tasks.
fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("echosync-net")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

fn conn_err(e: impl std::fmt::Display) -> NetError {
    NetError::Connection(e.to_string())
}

async fn write_msg(send: &mut quinn::SendStream, msg: &Control) -> Result<(), NetError> {
    send.write_all(&encode_control(msg)).await.map_err(conn_err)
}

async fn read_msg(
    recv: &mut quinn::RecvStream,
    dec: &mut ControlDecoder,
) -> Result<Control, NetError> {
    let mut buf = [0u8; 2048];
    loop {
        if let Some(m) = dec
            .next_message()
            .map_err(|e| NetError::Protocol(e.to_string()))?
        {
            return Ok(m);
        }
        match timeout(STEP_TIMEOUT, recv.read(&mut buf)).await {
            Err(_) => return Err(NetError::Timeout),
            Ok(Ok(Some(n))) => dec.push(&buf[..n]),
            Ok(Ok(None)) => return Err(NetError::Protocol("control stream ended".into())),
            Ok(Err(e)) => return Err(conn_err(e)),
        }
    }
}

fn unexpected(m: &Control) -> NetError {
    NetError::Protocol(format!("unexpected message {m:?}"))
}

/// The other end of a session.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub name: String,
    pub fingerprint: Fingerprint,
    pub addr: SocketAddr,
    /// Paired with a PIN while setting up this session.
    pub newly_paired: bool,
}

/// Why an audio datagram could not be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatagramError {
    /// Larger than the path allows; carries the current limit.
    TooLarge(usize),
    Closed,
}

/// An established, authenticated connection.
pub struct Session {
    conn: quinn::Connection,
    /// Client sessions own their endpoint, to flush the close on drop.
    endpoint: Option<quinn::Endpoint>,
    peer: PeerInfo,
    control_tx: tokio_mpsc::UnboundedSender<Control>,
    control_rx: std_mpsc::Receiver<Control>,
    audio_rx: std_mpsc::Receiver<Bytes>,
    datagrams_queued: AtomicU64,
    waiting: Mutex<Waiting>,
    /// Longest gap between two received datagrams, in µs, since last taken.
    datagram_gap_us: Arc<AtomicU64>,
    flags: Arc<Flags>,
}

/// Audio packets quinn has no room for yet, oldest first, with when each was
/// due. See [`Session::set_patience`].
#[derive(Default)]
struct Waiting {
    packets: VecDeque<(std::time::Instant, Bytes)>,
    patience: Duration,
}

#[derive(Default)]
struct Flags {
    /// The peer sent a control message or audio after the setup.
    active: AtomicBool,
    /// Closed here because the peer is not paired any more.
    unpaired: AtomicBool,
}

impl Session {
    fn start(
        conn: quinn::Connection,
        endpoint: Option<quinn::Endpoint>,
        peer: PeerInfo,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
        mut dec: ControlDecoder,
    ) -> Self {
        let (control_tx, mut out_rx) = tokio_mpsc::unbounded_channel::<Control>();
        let (in_tx, control_rx) = std_mpsc::channel();
        let (audio_tx, audio_rx) = std_mpsc::channel();

        rt().spawn(async move {
            while let Some(m) = out_rx.recv().await {
                if write_msg(&mut send, &m).await.is_err() {
                    return;
                }
            }
            let _ = send.finish();
        });
        let flags = Arc::new(Flags::default());
        let c = conn.clone();
        let f = flags.clone();
        rt().spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                loop {
                    match dec.next_message() {
                        Ok(Some(m)) => {
                            if in_tx.send(m).is_err() {
                                return;
                            }
                            f.active.store(true, Ordering::Release);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            c.close(CLOSE_PROTOCOL.into(), b"malformed control message");
                            return;
                        }
                    }
                }
                match recv.read(&mut buf).await {
                    Ok(Some(n)) => dec.push(&buf[..n]),
                    _ => return,
                }
            }
        });
        let c = conn.clone();
        let datagram_gap_us = Arc::new(AtomicU64::new(0));
        let gap = datagram_gap_us.clone();
        let f = flags.clone();
        rt().spawn(async move {
            let mut last: Option<std::time::Instant> = None;
            while let Ok(d) = c.read_datagram().await {
                let now = std::time::Instant::now();
                if let Some(l) = last {
                    gap.fetch_max((now - l).as_micros() as u64, Ordering::Relaxed);
                }
                last = Some(now);
                if audio_tx.send(d).is_err() {
                    return;
                }
                f.active.store(true, Ordering::Release);
            }
        });
        Self {
            conn,
            endpoint,
            peer,
            control_tx,
            control_rx,
            audio_rx,
            datagrams_queued: AtomicU64::new(0),
            waiting: Mutex::default(),
            datagram_gap_us,
            flags,
        }
    }

    /// Closes the session once its peer is forgotten: pairing is what lets
    /// it in, and that must hold for a running stream too.
    fn close_when_unpaired(&self, shared: Arc<Mutex<Shared>>) {
        let (conn, fp, flags) = (self.conn.clone(), self.peer.fingerprint, self.flags.clone());
        rt().spawn(async move {
            while timeout(TRUST_CHECK, conn.closed()).await.is_err() {
                let trusted = {
                    let mut s = shared.lock().unwrap();
                    s.trust.refresh();
                    s.trust.is_trusted(&fp)
                };
                if !trusted {
                    flags.unpaired.store(true, Ordering::Release);
                    conn.close(CLOSE_UNPAIRED.into(), b"not paired any more");
                }
            }
        });
    }

    /// Whether this end closed the session because the peer was forgotten.
    pub fn unpaired(&self) -> bool {
        self.flags.unpaired.load(Ordering::Acquire)
    }

    /// Whether the peer sent anything since the session was set up. A sender
    /// that only pairs, or checks whether its code was scanned, connects and
    /// leaves without a word; one that streams announces its stream at once.
    pub fn active(&self) -> bool {
        self.flags.active.load(Ordering::Acquire)
    }

    /// The longest gap between two audio datagrams as the network thread
    /// received them, since the previous call (for locating stalls).
    pub fn take_max_datagram_gap(&self) -> Duration {
        Duration::from_micros(self.datagram_gap_us.swap(0, Ordering::Relaxed))
    }

    pub fn peer(&self) -> &PeerInfo {
        &self.peer
    }

    /// How old audio may get while the link is held up and still be worth
    /// sending: what the receiver buffers decides. Without it, only the
    /// 50 ms of [`audio_send_buffer`] wait. A dozing phone acknowledges
    /// nothing for 200 to 600 ms, and the congestion window is full long
    /// before that.
    pub fn set_patience(&self, patience: Duration) {
        self.waiting.lock().unwrap().patience = patience;
    }

    /// Sends one audio packet as an unreliable datagram. Never blocks: when
    /// the link is congested, packets wait (see [`Self::set_patience`]), and
    /// the oldest are dropped. Those waiting go out with the next call, so
    /// call it once per frame.
    pub fn send_audio(&self, packet: &[u8]) -> Result<(), DatagramError> {
        self.datagrams_queued.fetch_add(1, Ordering::Relaxed);
        let now = std::time::Instant::now();
        let mut w = self.waiting.lock().unwrap();
        let patience = w.patience;
        w.packets.push_back((now, Bytes::copy_from_slice(packet)));
        while let Some((due, p)) = w.packets.front() {
            let room = self.conn.datagram_send_buffer_space() >= p.len() + DATAGRAM_ACCOUNTING;
            // Too old to wait any longer: into quinn's queue, which drops
            // its oldest for it.
            if !room && now - *due < patience {
                break;
            }
            let (_, p) = w.packets.pop_front().expect("a first packet");
            self.send_now(p)?;
        }
        Ok(())
    }

    fn send_now(&self, packet: Bytes) -> Result<(), DatagramError> {
        use quinn::SendDatagramError as E;
        match self.conn.send_datagram(packet) {
            Ok(()) => Ok(()),
            Err(E::TooLarge) => {
                // Was never queued.
                self.datagrams_queued.fetch_sub(1, Ordering::Relaxed);
                Err(DatagramError::TooLarge(
                    self.conn.max_datagram_size().unwrap_or(0),
                ))
            }
            Err(_) => Err(DatagramError::Closed),
        }
    }

    /// The next audio datagram received, if any.
    pub fn try_recv_audio(&self) -> Option<Bytes> {
        self.audio_rx.try_recv().ok()
    }

    /// Queues a control message (reliable, in order).
    pub fn send_control(&self, msg: Control) {
        let _ = self.control_tx.send(msg);
    }

    /// The next control message received, if any.
    pub fn try_recv_control(&self) -> Option<Control> {
        self.control_rx.try_recv().ok()
    }

    /// Largest audio datagram the path currently carries.
    pub fn max_datagram_size(&self) -> Option<usize> {
        self.conn.max_datagram_size()
    }

    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    pub fn link_stats(&self) -> LinkStats {
        let s = self.conn.stats();
        LinkStats {
            rtt: s.path.rtt,
            cwnd: s.path.cwnd,
            congestion_events: s.path.congestion_events,
            lost_packets: s.path.lost_packets,
            datagrams_queued: self.datagrams_queued.load(Ordering::Relaxed),
            datagrams_sent: s.frame_tx.datagram,
        }
    }

    /// `Some(reason)` once the connection has ended.
    pub fn closed(&self) -> Option<String> {
        self.conn.close_reason().map(|e| match e {
            quinn::ConnectionError::ApplicationClosed(c) if c.error_code == CLOSE_NORMAL.into() => {
                "closed by peer".to_string()
            }
            quinn::ConnectionError::ApplicationClosed(c)
                if c.error_code == CLOSE_UNPAIRED.into() =>
            {
                "it removed this device from its paired devices".to_string()
            }
            quinn::ConnectionError::LocallyClosed if self.unpaired() => {
                "not paired any more".to_string()
            }
            quinn::ConnectionError::TimedOut => "peer stopped responding".to_string(),
            quinn::ConnectionError::LocallyClosed => "closed".to_string(),
            other => other.to_string(),
        })
    }

    /// Closes the session, telling the peer it was on purpose.
    pub fn close(&self) {
        self.conn.close(CLOSE_NORMAL.into(), b"bye");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
        // Give the endpoint a moment to deliver the close, so the peer does
        // not wait for an idle timeout.
        if let Some(ep) = self.endpoint.take() {
            if tokio::runtime::Handle::try_current().is_err() {
                rt().block_on(async {
                    let _ = timeout(Duration::from_millis(300), ep.wait_idle()).await;
                });
            }
        }
    }
}

/// How a sender connects.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Our display name, shown by the receiver.
    pub name: String,
    /// PIN shown by the receiver; pairs (or re-pairs) when set.
    pub pin: Option<String>,
    /// The receiver's fingerprint when known out of band (QR code / link).
    pub expected: Option<Fingerprint>,
    /// Ask an untrusted receiver whether it scanned our invite, without a
    /// PIN: it answers [`RejectReason::InviteReady`] if so, else `NotPaired`.
    pub probe: bool,
    pub timeout: Duration,
    /// Bytes of audio datagrams that may wait to be sent before quinn drops
    /// the oldest; see [`audio_send_buffer`].
    pub send_buffer: usize,
}

/// How long audio may wait in the sender's queue before it counts as stale.
pub const SEND_QUEUE_TARGET: Duration = Duration::from_millis(50);

/// Per queued datagram, quinn counts its payload plus this much bookkeeping
/// (`size_of::<Datagram>()`, a `Bytes`) against the send buffer.
const DATAGRAM_ACCOUNTING: usize = 32;

/// Send buffer that holds about [`SEND_QUEUE_TARGET`] of a stream of
/// `frame`-long packets totalling `bitrate` bits/s (codec payload; the audio
/// header is added here).
///
/// When the congestion controller holds packets back, quinn drops the oldest
/// once the queue is full, so audio arrives at most this late instead of
/// after the receiver's jitter buffer has given up on it. The floor is one
/// largest possible datagram, which quinn would otherwise refuse as too large;
/// it dominates for low-bitrate Opus (about 50 ms at 192 kbps / 10 ms frames,
/// up to about 150 ms at 64 kbps / 20 ms).
pub fn audio_send_buffer(bitrate: u32, frame: Duration) -> usize {
    let frame_s = frame.as_secs_f64().max(1e-3);
    let packet = (bitrate as f64 / 8.0 * frame_s).ceil() as usize
        + echosync_proto::AUDIO_HEADER_LEN
        + DATAGRAM_ACCOUNTING;
    let packets = (SEND_QUEUE_TARGET.as_secs_f64() / frame_s).ceil() as usize;
    (packets * packet).max(tls::MAX_UDP_PAYLOAD + DATAGRAM_ACCOUNTING)
}

/// Congestion state of a connection's path, for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkStats {
    pub rtt: Duration,
    /// Congestion window, in bytes.
    pub cwnd: u64,
    /// Times the congestion controller backed off.
    pub congestion_events: u64,
    /// QUIC packets declared lost since the connection started.
    pub lost_packets: u64,
    /// Audio datagrams handed to quinn, and datagram frames it actually sent.
    /// The gap (beyond the few that are queued) is what the send queue dropped.
    pub datagrams_queued: u64,
    pub datagrams_sent: u64,
}

/// Connects to a receiver: TLS, then pairing (with a PIN) or the pinned
/// fingerprint check. On success, the receiver is (re)saved in `trust`,
/// except that a [`ConnectOptions::probe`] never adds one: a device this one
/// has forgotten may still trust it, but is only paired again on purpose.
pub fn connect(
    identity: &Identity,
    trust: &mut TrustStore,
    addr: SocketAddr,
    opts: &ConnectOptions,
) -> Result<Session, NetError> {
    let bind: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let endpoint = {
        let _guard = rt().enter();
        quinn::Endpoint::client(bind)?
    };
    connect_via(endpoint, identity, trust, addr, opts)
}

fn connect_via(
    endpoint: quinn::Endpoint,
    identity: &Identity,
    trust: &mut TrustStore,
    addr: SocketAddr,
    opts: &ConnectOptions,
) -> Result<Session, NetError> {
    rt().block_on(async {
        match timeout(
            opts.timeout,
            connect_inner(endpoint, identity, trust, addr, opts),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(NetError::Timeout),
        }
    })
}

async fn connect_inner(
    endpoint: quinn::Endpoint,
    identity: &Identity,
    trust: &mut TrustStore,
    addr: SocketAddr,
    opts: &ConnectOptions,
) -> Result<Session, NetError> {
    let conn = endpoint
        .connect_with(
            tls::client_config(identity, opts.send_buffer)?,
            addr,
            "echosync",
        )
        .map_err(conn_err)?
        .await
        .map_err(conn_err)?;
    let receiver_fp = tls::peer_fingerprint(&conn)?;
    if let Some(expected) = opts.expected {
        if expected != receiver_fp {
            return Err(NetError::FingerprintMismatch {
                expected,
                actual: receiver_fp,
            });
        }
    }
    trust.refresh();
    let trusted = trust.is_trusted(&receiver_fp);
    if opts.pin.is_none() && !opts.probe && !trusted {
        conn.close(CLOSE_NORMAL.into(), b"pin required");
        return Err(NetError::PinRequired {
            fingerprint: receiver_fp,
        });
    }

    let (mut send, mut recv) = conn.open_bi().await.map_err(conn_err)?;
    let mut dec = ControlDecoder::new();
    let pake = opts.pin.as_deref().map(|p| PakeStart::new(p, Side::Sender));
    write_msg(
        &mut send,
        &Control::Hello {
            name: opts.name.clone(),
            version: CONTROL_VERSION,
            pake: pake.as_ref().map(|p| p.message.clone()),
        },
    )
    .await?;

    let mut newly_paired = false;
    if let Some(pake) = pake {
        let challenge = match read_msg(&mut recv, &mut dec).await? {
            Control::PairChallenge { pake } => pake,
            Control::Reject { reason } => return Err(NetError::Rejected(reason)),
            m => return Err(unexpected(&m)),
        };
        let key = pake.finish(&challenge, identity.fingerprint, receiver_fp)?;
        write_msg(&mut send, &Control::PairConfirm { mac: key.confirm() }).await?;
        match read_msg(&mut recv, &mut dec).await? {
            Control::PairConfirm { mac } if key.verify(&mac) => newly_paired = true,
            Control::PairConfirm { .. } => {
                conn.close(CLOSE_REJECTED.into(), b"pairing failed");
                return Err(NetError::PeerFailedPairing);
            }
            Control::Reject { reason } => return Err(NetError::Rejected(reason)),
            m => return Err(unexpected(&m)),
        }
    }
    let name = match read_msg(&mut recv, &mut dec).await? {
        Control::Welcome { name, .. } => name,
        Control::Reject { reason } => return Err(NetError::Rejected(reason)),
        m => return Err(unexpected(&m)),
    };
    if trusted || newly_paired {
        trust.pin(TrustedPeer {
            fingerprint: receiver_fp,
            name: name.clone(),
            last_addr: Some(addr),
        })?;
    }
    let peer = PeerInfo {
        name,
        fingerprint: receiver_fp,
        addr,
        newly_paired,
    };
    Ok(Session::start(conn, Some(endpoint), peer, send, recv, dec))
}

/// How a receiver listens.
#[derive(Debug, Clone)]
pub struct ListenOptions {
    pub bind: SocketAddr,
    /// Our display name, shown by senders.
    pub name: String,
    /// Accept connections from outside the local network.
    pub allow_any_address: bool,
}

/// Something that happened on a [`Listener`].
pub enum ListenerEvent {
    /// A sender connected and was authenticated.
    Connected(Box<Session>),
    /// A new sender was paired (a `Connected` event follows).
    Paired {
        name: String,
        fingerprint: Fingerprint,
    },
    /// A connection was refused or its setup failed.
    Refused { addr: SocketAddr, reason: String },
    /// Too many wrong PINs: the pairing PIN changed.
    NewPin(String),
    /// Outcome of [`Listener::announce_scan`]: `error` is `None` when the
    /// sender got the news.
    ScanAnnounced {
        sender: String,
        error: Option<String>,
    },
}

struct PairingWindow {
    pin: String,
    failures: u32,
}

/// A sender's invite, scanned on the receiver: pairing open to that one
/// sender, with its PIN.
struct ScannedInvite {
    fingerprint: Fingerprint,
    pin: String,
    expires: std::time::Instant,
    failures: u32,
}

/// How long a scanned invite waits for its sender.
pub const INVITE_LIFETIME: Duration = Duration::from_secs(300);

/// Wrong PINs that spend an invite. Two: a sender replaces its code every
/// few minutes, and tries its current PIN and then the previous one, in
/// case the receiver scanned the code just before it changed. Only the
/// sender whose fingerprint is in the invite gets these attempts.
pub const INVITE_ATTEMPTS: u32 = 2;

struct Shared {
    trust: TrustStore,
    pairing: Option<PairingWindow>,
    invite: Option<ScannedInvite>,
}

impl Shared {
    /// The PIN of a live invite from `fp`.
    fn invite_pin(&mut self, fp: &Fingerprint) -> Option<String> {
        if self
            .invite
            .as_ref()
            .is_some_and(|i| i.expires <= std::time::Instant::now())
        {
            self.invite = None;
        }
        self.invite
            .as_ref()
            .filter(|i| i.fingerprint == *fp)
            .map(|i| i.pin.clone())
    }
}

/// A receiver endpoint accepting senders.
pub struct Listener {
    endpoint: quinn::Endpoint,
    events: std_mpsc::Receiver<ListenerEvent>,
    events_tx: std_mpsc::Sender<ListenerEvent>,
    shared: Arc<Mutex<Shared>>,
    /// For connecting out to a sender that showed us its code.
    client: quinn::ClientConfig,
    name: String,
}

impl Listener {
    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint.local_addr().expect("bound endpoint")
    }

    pub fn try_event(&self) -> Option<ListenerEvent> {
        self.events.try_recv().ok()
    }

    /// Starts accepting new senders with a fresh PIN, which it returns. The
    /// window closes after one successful pairing. A code scanned before no
    /// longer counts: its sender may now be given this PIN instead.
    pub fn open_pairing(&self) -> String {
        let pin = random_pin();
        let mut s = self.shared.lock().unwrap();
        s.pairing = Some(PairingWindow {
            pin: pin.clone(),
            failures: 0,
        });
        s.invite = None;
        pin
    }

    /// Accepts a sender's invite (its QR code, scanned here): that sender may
    /// pair with the invite's PIN for [`INVITE_LIFETIME`], whether or not
    /// the pairing window is open. Replaces an earlier invite.
    pub fn accept_invite(&self, invite: &crate::Invite) {
        self.shared.lock().unwrap().invite = Some(ScannedInvite {
            fingerprint: invite.fingerprint,
            pin: invite.pin.clone(),
            expires: std::time::Instant::now() + INVITE_LIFETIME,
            failures: 0,
        });
    }

    /// Tells the sender of a scanned `invite` that we scanned it, at the
    /// addresses in the code, from our own endpoint: the sender sees our real
    /// address and port, and stateful firewalls on its side let it in when it
    /// was already checking us from that port. Reports the outcome as
    /// [`ListenerEvent::ScanAnnounced`]. Does nothing for a code without
    /// addresses: the sender finds us itself.
    pub fn announce_scan(&self, invite: &crate::Invite) {
        if invite.addrs.is_empty() {
            return;
        }
        let (ep, cfg, name, tx) = (
            self.endpoint.clone(),
            self.client.clone(),
            self.name.clone(),
            self.events_tx.clone(),
        );
        let invite = invite.clone();
        rt().spawn(async move {
            let mut error = String::from("no address");
            for &addr in &invite.addrs {
                match timeout(
                    Duration::from_secs(3),
                    announce(&ep, cfg.clone(), addr, invite.fingerprint, &name),
                )
                .await
                {
                    Ok(Ok(())) => {
                        let _ = tx.send(ListenerEvent::ScanAnnounced {
                            sender: invite.name.clone(),
                            error: None,
                        });
                        return;
                    }
                    Ok(Err(e)) => error = format!("{addr}: {e}"),
                    Err(_) => error = format!("{addr}: no answer"),
                }
            }
            let _ = tx.send(ListenerEvent::ScanAnnounced {
                sender: invite.name.clone(),
                error: Some(error),
            });
        });
    }

    pub fn close_pairing(&self) {
        self.shared.lock().unwrap().pairing = None;
    }

    pub fn pairing_pin(&self) -> Option<String> {
        self.shared
            .lock()
            .unwrap()
            .pairing
            .as_ref()
            .map(|w| w.pin.clone())
    }

    /// Whether any device is paired with this one.
    pub fn has_paired_devices(&self) -> bool {
        !self.shared.lock().unwrap().trust.peers().is_empty()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.endpoint
            .close(CLOSE_NORMAL.into(), b"receiver stopped");
        // The socket stays bound until the closed connections have drained.
        // Wait for that, so a receiver started right after this one (the
        // desktop app switching outputs) can bind the same port.
        if tokio::runtime::Handle::try_current().is_err() {
            rt().block_on(async {
                let _ = timeout(LISTENER_DRAIN, self.endpoint.wait_idle()).await;
            });
        }
    }
}

/// How long dropping a [`Listener`] waits for its connections to drain.
const LISTENER_DRAIN: Duration = Duration::from_secs(1);

/// Starts a receiver endpoint. Senders are checked against `trust` (read
/// again for each, so devices paired or forgotten meanwhile count); newly
/// paired ones are added to it and saved.
pub fn listen(
    identity: &Identity,
    trust: TrustStore,
    opts: ListenOptions,
) -> Result<Listener, NetError> {
    let _guard = rt().enter();
    let endpoint = quinn::Endpoint::server(tls::server_config(identity)?, opts.bind)?;
    let client = tls::client_config(identity, tls::MAX_UDP_PAYLOAD * 2)?;
    let name = opts.name.clone();
    let shared = Arc::new(Mutex::new(Shared {
        trust,
        pairing: None,
        invite: None,
    }));
    let (events_tx, events) = std_mpsc::channel();
    let tx_keep = events_tx.clone();
    let ep = endpoint.clone();
    let our_fp = identity.fingerprint;
    let sh = shared.clone();
    rt().spawn(async move {
        while let Some(incoming) = ep.accept().await {
            let addr = incoming.remote_address();
            if !opts.allow_any_address && !is_local_address(addr.ip()) {
                incoming.refuse();
                let _ = events_tx.send(ListenerEvent::Refused {
                    addr,
                    reason: "not on the local network (see --allow-any-address)".into(),
                });
                continue;
            }
            let (tx, sh, name) = (events_tx.clone(), sh.clone(), opts.name.clone());
            rt().spawn(async move {
                let result = match incoming.await {
                    Ok(conn) => accept_inner(conn, our_fp, &name, &sh, &tx).await,
                    Err(e) => Err(conn_err(e)),
                };
                let event = match result {
                    Ok(s) => {
                        s.close_when_unpaired(sh);
                        ListenerEvent::Connected(Box::new(s))
                    }
                    // Not a refusal to report: the sender pairs next.
                    Err(NetError::Rejected(RejectReason::InviteReady)) => return,
                    Err(e) => ListenerEvent::Refused {
                        addr,
                        reason: e.to_string(),
                    },
                };
                let _ = tx.send(event);
            });
        }
    });
    Ok(Listener {
        endpoint,
        events,
        events_tx: tx_keep,
        shared,
        client,
        name,
    })
}

/// One announcement: connect to the sender, check it is the one in the
/// code, say we scanned it, wait for its acknowledgement.
async fn announce(
    ep: &quinn::Endpoint,
    cfg: quinn::ClientConfig,
    addr: SocketAddr,
    expected: Fingerprint,
    our_name: &str,
) -> Result<(), NetError> {
    let conn = ep
        .connect_with(cfg, addr, "echosync")
        .map_err(conn_err)?
        .await
        .map_err(conn_err)?;
    let actual = tls::peer_fingerprint(&conn)?;
    if actual != expected {
        conn.close(CLOSE_REJECTED.into(), b"not the sender in the code");
        return Err(NetError::FingerprintMismatch { expected, actual });
    }
    let (mut send, mut recv) = conn.open_bi().await.map_err(conn_err)?;
    write_msg(
        &mut send,
        &Control::Scanned {
            name: our_name.to_string(),
        },
    )
    .await?;
    let mut dec = ControlDecoder::new();
    let reply = read_msg(&mut recv, &mut dec).await;
    conn.close(CLOSE_NORMAL.into(), b"done");
    match reply? {
        Control::Welcome { .. } => Ok(()),
        m => Err(unexpected(&m)),
    }
}

/// A receiver saying it scanned our code (see [`Listener::announce_scan`]).
#[derive(Debug, Clone)]
pub struct ScanNotice {
    pub name: String,
    pub fingerprint: Fingerprint,
    /// The receiver's own endpoint (it announces from there): where to
    /// connect and pair.
    pub addr: SocketAddr,
}

/// A sender's endpoint while its pairing code is shown: receivers that
/// scanned the code report here, and the sender's checks on receivers go
/// out from here too, so a stateful firewall on the sender lets a
/// receiver's report in once the sender has contacted that receiver.
pub struct ScanListener {
    endpoint: quinn::Endpoint,
    notices: std_mpsc::Receiver<ScanNotice>,
}

/// Starts a [`ScanListener`] on a free UDP port (IPv4).
pub fn listen_for_scans(identity: &Identity) -> Result<ScanListener, NetError> {
    let _guard = rt().enter();
    let endpoint =
        quinn::Endpoint::server(tls::server_config(identity)?, "0.0.0.0:0".parse().unwrap())?;
    let (tx, notices) = std_mpsc::channel();
    let ep = endpoint.clone();
    rt().spawn(async move {
        while let Some(incoming) = ep.accept().await {
            if !is_local_address(incoming.remote_address().ip()) {
                incoming.refuse();
                continue;
            }
            let tx = tx.clone();
            rt().spawn(async move {
                let _ = timeout(STEP_TIMEOUT, async {
                    let conn = incoming.await.map_err(conn_err)?;
                    let fingerprint = tls::peer_fingerprint(&conn)?;
                    let (mut send, mut recv) = conn.accept_bi().await.map_err(conn_err)?;
                    let mut dec = ControlDecoder::new();
                    if let Control::Scanned { name } = read_msg(&mut recv, &mut dec).await? {
                        let _ = tx.send(ScanNotice {
                            name: name.clone(),
                            fingerprint,
                            addr: conn.remote_address(),
                        });
                        write_msg(
                            &mut send,
                            &Control::Welcome {
                                name,
                                version: CONTROL_VERSION,
                            },
                        )
                        .await?;
                        let _ = send.finish();
                        let _ = timeout(Duration::from_secs(2), conn.closed()).await;
                    }
                    conn.close(CLOSE_NORMAL.into(), b"noted");
                    Ok::<(), NetError>(())
                })
                .await;
            });
        }
    });
    Ok(ScanListener { endpoint, notices })
}

impl ScanListener {
    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint.local_addr().expect("bound endpoint")
    }

    /// A receiver that reported a scan, if any arrived.
    pub fn try_notice(&self) -> Option<ScanNotice> {
        self.notices.try_recv().ok()
    }

    /// [`connect`], from this endpoint (IPv4 addresses only).
    pub fn connect(
        &self,
        identity: &Identity,
        trust: &mut TrustStore,
        addr: SocketAddr,
        opts: &ConnectOptions,
    ) -> Result<Session, NetError> {
        if !addr.is_ipv4() {
            return Err(NetError::Connection(
                "IPv6 address on an IPv4 endpoint".into(),
            ));
        }
        connect_via(self.endpoint.clone(), identity, trust, addr, opts)
    }
}

impl Drop for ScanListener {
    fn drop(&mut self) {
        self.endpoint.close(CLOSE_NORMAL.into(), b"code closed");
    }
}

/// Tells the sender why, then closes.
async fn reject(
    conn: &quinn::Connection,
    send: &mut quinn::SendStream,
    reason: RejectReason,
) -> NetError {
    let _ = write_msg(send, &Control::Reject { reason }).await;
    let _ = send.finish();
    // Let the sender read the reason and close first.
    let _ = timeout(Duration::from_secs(2), conn.closed()).await;
    conn.close(CLOSE_REJECTED.into(), b"rejected");
    NetError::Rejected(reason)
}

async fn accept_inner(
    conn: quinn::Connection,
    our_fp: Fingerprint,
    our_name: &str,
    shared: &Mutex<Shared>,
    events: &std_mpsc::Sender<ListenerEvent>,
) -> Result<Session, NetError> {
    let sender_fp = tls::peer_fingerprint(&conn)?;
    let (mut send, mut recv) = match timeout(STEP_TIMEOUT, conn.accept_bi()).await {
        Err(_) => return Err(NetError::Timeout),
        Ok(r) => r.map_err(conn_err)?,
    };
    let mut dec = ControlDecoder::new();
    let (name, pake) = match read_msg(&mut recv, &mut dec).await? {
        Control::Hello { version, .. } if version != CONTROL_VERSION => {
            return Err(reject(
                &conn,
                &mut send,
                RejectReason::VersionMismatch(CONTROL_VERSION),
            )
            .await)
        }
        Control::Hello { name, pake, .. } => (name, pake),
        m => return Err(unexpected(&m)),
    };

    let mut newly_paired = false;
    match pake {
        Some(sender_msg) => {
            // An invite scanned from this sender takes precedence over the
            // pairing window: its PIN is the one the sender holds.
            let (pin, invited) = {
                let mut s = shared.lock().unwrap();
                match s.invite_pin(&sender_fp) {
                    Some(p) => (Some(p), true),
                    None => (s.pairing.as_ref().map(|w| w.pin.clone()), false),
                }
            };
            let Some(pin) = pin else {
                return Err(reject(&conn, &mut send, RejectReason::PairingClosed).await);
            };
            let start = PakeStart::new(&pin, Side::Receiver);
            write_msg(
                &mut send,
                &Control::PairChallenge {
                    pake: start.message.clone(),
                },
            )
            .await?;
            let key = start.finish(&sender_msg, sender_fp, our_fp)?;
            let mac = match read_msg(&mut recv, &mut dec).await? {
                Control::PairConfirm { mac } => mac,
                m => return Err(unexpected(&m)),
            };
            if !key.verify(&mac) {
                if invited {
                    {
                        let mut s = shared.lock().unwrap();
                        if let Some(i) = s.invite.as_mut() {
                            i.failures += 1;
                            if i.failures >= INVITE_ATTEMPTS {
                                s.invite = None;
                            }
                        }
                    }
                    return Err(reject(&conn, &mut send, RejectReason::WrongPin).await);
                }
                let new_pin = {
                    let mut s = shared.lock().unwrap();
                    match s.pairing.as_mut() {
                        Some(w) if w.pin == pin => {
                            w.failures += 1;
                            (w.failures >= MAX_PIN_FAILURES).then(|| {
                                *w = PairingWindow {
                                    pin: random_pin(),
                                    failures: 0,
                                };
                                w.pin.clone()
                            })
                        }
                        _ => None,
                    }
                };
                let reason = match new_pin {
                    Some(p) => {
                        let _ = events.send(ListenerEvent::NewPin(p));
                        RejectReason::TooManyAttempts
                    }
                    None => RejectReason::WrongPin,
                };
                return Err(reject(&conn, &mut send, reason).await);
            }
            write_msg(&mut send, &Control::PairConfirm { mac: key.confirm() }).await?;
            {
                let mut s = shared.lock().unwrap();
                s.trust.pin(TrustedPeer {
                    fingerprint: sender_fp,
                    name: name.clone(),
                    last_addr: None,
                })?;
                s.pairing = None;
                s.invite = None;
            }
            newly_paired = true;
            let _ = events.send(ListenerEvent::Paired {
                name: name.clone(),
                fingerprint: sender_fp,
            });
        }
        None => {
            let (trusted, invited) = {
                let mut s = shared.lock().unwrap();
                s.trust.refresh();
                (
                    s.trust.is_trusted(&sender_fp),
                    s.invite_pin(&sender_fp).is_some(),
                )
            };
            if !trusted {
                let reason = if invited {
                    RejectReason::InviteReady
                } else {
                    RejectReason::NotPaired
                };
                return Err(reject(&conn, &mut send, reason).await);
            }
        }
    }
    write_msg(
        &mut send,
        &Control::Welcome {
            name: our_name.to_string(),
            version: CONTROL_VERSION,
        },
    )
    .await?;
    let peer = PeerInfo {
        name,
        fingerprint: sender_fp,
        addr: conn.remote_address(),
        newly_paired,
    };
    Ok(Session::start(conn, None, peer, send, recv, dec))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Milliseconds of `bitrate`/`frame_ms` audio that fit in the buffer.
    fn queued_ms(bitrate: u32, frame_ms: u64) -> f64 {
        let frame = Duration::from_millis(frame_ms);
        let buf = audio_send_buffer(bitrate, frame);
        let packet = bitrate as f64 / 8.0 * frame.as_secs_f64()
            + (echosync_proto::AUDIO_HEADER_LEN + DATAGRAM_ACCOUNTING) as f64;
        buf as f64 / packet * frame_ms as f64
    }

    #[test]
    fn send_buffer_holds_about_50_ms_of_any_stream() {
        // Raw f32 (3 ms) and 16-bit PCM (5 ms): sized by the target.
        for (bitrate, frame_ms) in [(3_072_000, 3), (1_536_000, 5)] {
            let ms = queued_ms(bitrate, frame_ms);
            assert!((50.0..=60.0).contains(&ms), "{bitrate} bps: {ms:.0} ms");
        }
        // Opus: the one-datagram floor dominates, but stays well under the
        // receiver's 200 ms late limit (before: 32 KB, about 1.3 s at 192 kbps).
        for (bitrate, frame_ms) in [(192_000, 10), (128_000, 10), (64_000, 20)] {
            let ms = queued_ms(bitrate, frame_ms);
            assert!((50.0..=150.0).contains(&ms), "{bitrate} bps: {ms:.0} ms");
        }
    }

    #[test]
    fn send_buffer_always_fits_the_largest_datagram() {
        for bitrate in [0, 6_000, 64_000, 192_000] {
            assert!(
                audio_send_buffer(bitrate, Duration::from_millis(20))
                    >= tls::MAX_UDP_PAYLOAD + DATAGRAM_ACCOUNTING
            );
        }
    }
}
