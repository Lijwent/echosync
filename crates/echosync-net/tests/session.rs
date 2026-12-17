//! End-to-end sessions over loopback: pairing, pinned reconnects, refusals,
//! audio datagrams and control messages.

use echosync_net::*;
use echosync_proto::{Control, RejectReason};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

fn receiver(trust: TrustStore) -> (Identity, Listener) {
    let id = Identity::generate().unwrap();
    let l = listen(
        &id,
        trust,
        ListenOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            name: "test receiver".into(),
            allow_any_address: false,
        },
    )
    .unwrap();
    (id, l)
}

fn opts(pin: Option<&str>) -> ConnectOptions {
    ConnectOptions {
        name: "test sender".into(),
        pin: pin.map(str::to_string),
        expected: None,
        timeout: Duration::from_secs(5),
        // Raw f32, 3 ms frames: the largest stream the CLI sends.
        send_buffer: echosync_net::audio_send_buffer(3_072_000, Duration::from_millis(3)),
    }
}

/// Waits for the next listener event other than `Paired`/`NewPin`.
fn next_outcome(l: &Listener) -> ListenerEvent {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match l.try_event() {
            Some(ListenerEvent::Paired { .. }) | Some(ListenerEvent::NewPin(_)) | None => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Some(e) => return e,
        }
    }
    panic!("no listener event");
}

fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn pair_then_reconnect_without_pin() {
    let (rid, l) = receiver(TrustStore::in_memory());
    let addr: SocketAddr = l.local_addr();
    let sid = Identity::generate().unwrap();
    let mut trust = TrustStore::in_memory();

    // Not paired, no PIN: the sender stops before sending anything.
    match connect(&sid, &mut trust, addr, &opts(None)) {
        Err(NetError::PinRequired { fingerprint }) => assert_eq!(fingerprint, rid.fingerprint),
        other => panic!("{:?}", other.err()),
    }
    match next_outcome(&l) {
        ListenerEvent::Refused { reason, .. } => eprintln!("refused: {reason}"),
        _ => panic!("expected a refusal"),
    }

    let pin = l.open_pairing();
    let s = connect(&sid, &mut trust, addr, &opts(Some(&pin))).unwrap();
    assert!(s.peer().newly_paired);
    assert_eq!(s.peer().name, "test receiver");
    assert!(trust.is_trusted(&rid.fingerprint, PeerRole::Receiver));
    let ListenerEvent::Connected(r) = next_outcome(&l) else {
        panic!("expected a session")
    };
    assert_eq!(r.peer().fingerprint, sid.fingerprint);
    assert!(l.pairing_pin().is_none(), "window closes after pairing");
    assert!(l.has_paired_senders());

    // Audio one way, control both ways.
    let max = s.max_datagram_size().unwrap();
    assert!(max >= 1168, "a 3 ms raw frame must fit: {max}");
    for i in 0..20u8 {
        s.send_audio(&[i; 900]).unwrap();
    }
    let got = wait_for(|| r.try_recv_audio());
    assert_eq!(got.len(), 900);
    assert_eq!(
        s.send_audio(&vec![0; max + 1]),
        Err(DatagramError::TooLarge(max))
    );
    s.send_control(Control::Stop);
    assert_eq!(wait_for(|| r.try_recv_control()), Control::Stop);
    r.send_control(Control::Report(Default::default()));
    assert!(matches!(
        wait_for(|| s.try_recv_control()),
        Control::Report(_)
    ));

    // Closing is seen by the other side quickly (not after the idle timeout).
    drop(s);
    wait_for(|| r.closed());

    // Pinned: reconnects without a PIN, even with pairing closed.
    let s2 = connect(&sid, &mut trust, addr, &opts(None)).unwrap();
    assert!(!s2.peer().newly_paired);
    assert!(matches!(next_outcome(&l), ListenerEvent::Connected(_)));
}

#[test]
fn wrong_pin_and_closed_window_are_refused() {
    let (_rid, l) = receiver(TrustStore::in_memory());
    let addr = l.local_addr();
    let sid = Identity::generate().unwrap();
    let mut trust = TrustStore::in_memory();

    match connect(&sid, &mut trust, addr, &opts(Some("123456"))) {
        Err(NetError::Rejected(RejectReason::PairingClosed)) => {}
        other => panic!("{:?}", other.err()),
    }
    assert!(matches!(next_outcome(&l), ListenerEvent::Refused { .. }));

    let pin = l.open_pairing();
    let wrong = if pin == "000000" { "000001" } else { "000000" };
    match connect(&sid, &mut trust, addr, &opts(Some(wrong))) {
        Err(NetError::Rejected(RejectReason::WrongPin)) => {}
        other => panic!("{:?}", other.err()),
    }
    assert!(trust.peers().is_empty());
    assert_eq!(l.pairing_pin(), Some(pin));
}

#[test]
fn pin_changes_after_too_many_failures() {
    let (_rid, l) = receiver(TrustStore::in_memory());
    let addr = l.local_addr();
    let sid = Identity::generate().unwrap();
    let mut trust = TrustStore::in_memory();
    let pin = l.open_pairing();
    let wrong = if pin == "000000" { "000001" } else { "000000" };
    let mut last = None;
    for _ in 0..MAX_PIN_FAILURES {
        last = connect(&sid, &mut trust, addr, &opts(Some(wrong))).err();
    }
    assert!(matches!(
        last,
        Some(NetError::Rejected(RejectReason::TooManyAttempts))
    ));
    let new_pin = l.pairing_pin().unwrap();
    assert_ne!(new_pin, pin);
    // The old PIN is now useless.
    assert!(connect(&sid, &mut trust, addr, &opts(Some(&pin))).is_err());
    assert!(connect(&sid, &mut trust, addr, &opts(Some(&new_pin))).is_ok());
}

#[test]
fn unknown_sender_is_refused_even_if_it_pinned_the_receiver() {
    let (rid, l) = receiver(TrustStore::in_memory());
    let sid = Identity::generate().unwrap();
    // The sender trusts the receiver, but the receiver never paired with it.
    let mut trust = TrustStore::in_memory();
    trust.upsert(TrustedPeer {
        fingerprint: rid.fingerprint,
        role: PeerRole::Receiver,
        name: "x".into(),
        last_addr: None,
    });
    match connect(&sid, &mut trust, l.local_addr(), &opts(None)) {
        Err(NetError::Rejected(RejectReason::NotPaired)) => {}
        other => panic!("{:?}", other.err()),
    }
}

#[test]
fn expected_fingerprint_is_enforced() {
    let (_rid, l) = receiver(TrustStore::in_memory());
    let sid = Identity::generate().unwrap();
    let mut o = opts(Some(&l.open_pairing()));
    o.expected = Some(Fingerprint([7; 32]));
    match connect(&sid, &mut TrustStore::in_memory(), l.local_addr(), &o) {
        Err(NetError::FingerprintMismatch { .. }) => {}
        other => panic!("{:?}", other.err()),
    }
}
