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
        probe: false,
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
    assert!(trust.is_trusted(&rid.fingerprint));
    let ListenerEvent::Connected(r) = next_outcome(&l) else {
        panic!("expected a session")
    };
    assert_eq!(r.peer().fingerprint, sid.fingerprint);
    assert!(l.pairing_pin().is_none(), "window closes after pairing");
    assert!(l.has_paired_devices());

    // Audio one way, control both ways.
    let max = s.max_datagram_size().unwrap();
    assert!(max >= 1168, "a 3 ms raw frame must fit: {max}");
    for i in 0..20u8 {
        s.send_audio(&[i; 900]).unwrap();
    }
    let got = wait_for(|| r.try_recv_audio());
    assert_eq!(got.len(), 900);
    // Larger than any path MTU: MTU discovery may raise the limit between
    // reading it and sending, so `max + 1` could fit by then.
    match s.send_audio(&[0; 2000]) {
        Err(DatagramError::TooLarge(m)) => assert!(m >= max, "{m} < {max}"),
        other => panic!("{other:?}"),
    }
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
fn pair_through_a_scanned_invite() {
    let (rid, l) = receiver(TrustStore::in_memory());
    let addr = l.local_addr();
    let sid = Identity::generate().unwrap();
    let other = Identity::generate().unwrap();
    let mut trust = TrustStore::in_memory();
    let probe = ConnectOptions {
        probe: true,
        ..opts(None)
    };
    // The window is open with its own PIN, as on a fresh phone.
    let window_pin = l.open_pairing();

    // Not scanned yet: probing costs nothing.
    match connect(&sid, &mut trust, addr, &probe) {
        Err(NetError::Rejected(RejectReason::NotPaired)) => {}
        other => panic!("{:?}", other.err()),
    }
    let invite = Invite {
        fingerprint: sid.fingerprint,
        pin: if window_pin == "111111" {
            "222222"
        } else {
            "111111"
        }
        .into(),
        name: "test sender".into(),
        addrs: vec![],
    };
    l.accept_invite(&Invite::parse(&invite.link()).unwrap());

    // Another sender still gets the window's rules, not the invite.
    let mut other_trust = TrustStore::in_memory();
    match connect(&other, &mut other_trust, addr, &probe) {
        Err(NetError::Rejected(RejectReason::NotPaired)) => {}
        r => panic!("{:?}", r.err()),
    }
    match connect(&other, &mut other_trust, addr, &opts(Some(&invite.pin))) {
        Err(NetError::Rejected(RejectReason::WrongPin)) => {}
        r => panic!("{:?}", r.err()),
    }

    // The invited sender is told to go ahead, and pairs with its PIN.
    match connect(&sid, &mut trust, addr, &probe) {
        Err(NetError::Rejected(RejectReason::InviteReady)) => {}
        other => panic!("{:?}", other.err()),
    }
    let s = connect(&sid, &mut trust, addr, &opts(Some(&invite.pin))).unwrap();
    assert!(s.peer().newly_paired);
    assert!(trust.is_trusted(&rid.fingerprint));
    assert!(l.pairing_pin().is_none(), "window closes after pairing");
    drop(s);

    // Spent: a second sender with the same code is refused.
    match connect(&other, &mut other_trust, addr, &probe) {
        Err(NetError::Rejected(RejectReason::NotPaired)) => {}
        r => panic!("{:?}", r.err()),
    }
}

/// Waits for the listener's `ScanAnnounced` event.
fn announced(l: &Listener) -> Option<String> {
    wait_for(|| match l.try_event() {
        Some(ListenerEvent::ScanAnnounced { error, .. }) => Some(error),
        _ => None,
    })
}

#[test]
fn the_receiver_reports_a_scan_to_the_sender() {
    let (rid, l) = receiver(TrustStore::in_memory());
    let sid = Identity::generate().unwrap();
    let scans = listen_for_scans(&sid).unwrap();
    let at: SocketAddr = format!("127.0.0.1:{}", scans.local_addr().port())
        .parse()
        .unwrap();
    let invite = Invite {
        fingerprint: sid.fingerprint,
        pin: "246810".into(),
        name: "test sender".into(),
        addrs: vec![at],
    };
    l.accept_invite(&invite);
    l.announce_scan(&invite);
    assert_eq!(announced(&l), None);

    // The sender hears who scanned, and from where: the receiver's own port.
    let notice = wait_for(|| scans.try_notice());
    assert_eq!(notice.fingerprint, rid.fingerprint);
    assert_eq!(notice.name, "test receiver");
    assert_eq!(notice.addr, l.local_addr());

    // And pairs there, with the code's PIN, pinning the announced identity.
    let mut trust = TrustStore::in_memory();
    let o = ConnectOptions {
        expected: Some(notice.fingerprint),
        ..opts(Some(&invite.pin))
    };
    let s = connect(&sid, &mut trust, notice.addr, &o).unwrap();
    assert!(s.peer().newly_paired);
}

#[test]
fn a_scan_report_only_goes_to_the_sender_in_the_code() {
    let (_rid, l) = receiver(TrustStore::in_memory());
    let sid = Identity::generate().unwrap();
    let impostor = Identity::generate().unwrap();
    // Someone else listens at the address in the code.
    let scans = listen_for_scans(&impostor).unwrap();
    let invite = Invite {
        fingerprint: sid.fingerprint,
        pin: "246810".into(),
        name: "test sender".into(),
        addrs: vec![format!("127.0.0.1:{}", scans.local_addr().port())
            .parse()
            .unwrap()],
    };
    l.announce_scan(&invite);
    let error = announced(&l).expect("must fail");
    assert!(error.contains("mismatch"), "{error}");
    std::thread::sleep(Duration::from_millis(100));
    assert!(scans.try_notice().is_none());
}

#[test]
fn checks_can_go_out_from_the_scan_endpoint() {
    let (_rid, l) = receiver(TrustStore::in_memory());
    let sid = Identity::generate().unwrap();
    let scans = listen_for_scans(&sid).unwrap();
    let mut trust = TrustStore::in_memory();
    let probe = ConnectOptions {
        probe: true,
        ..opts(None)
    };
    match scans.connect(&sid, &mut trust, l.local_addr(), &probe) {
        Err(NetError::Rejected(RejectReason::NotPaired)) => {}
        other => panic!("{:?}", other.err()),
    }
}

#[test]
fn two_wrong_pins_spend_an_invite() {
    let (_rid, l) = receiver(TrustStore::in_memory());
    let addr = l.local_addr();
    let sid = Identity::generate().unwrap();
    let mut trust = TrustStore::in_memory();
    l.accept_invite(&Invite {
        fingerprint: sid.fingerprint,
        pin: "123456".into(),
        name: String::new(),
        addrs: vec![],
    });
    // The sender's previous code, then the current one: still pairs.
    match connect(&sid, &mut trust, addr, &opts(Some("654321"))) {
        Err(NetError::Rejected(RejectReason::WrongPin)) => {}
        other => panic!("{:?}", other.err()),
    }
    let s = connect(&sid, &mut trust, addr, &opts(Some("123456"))).unwrap();
    assert!(s.peer().newly_paired);
    drop(s);

    // A second invite, two wrong PINs: spent.
    let sid = Identity::generate().unwrap();
    let mut trust = TrustStore::in_memory();
    l.accept_invite(&Invite {
        fingerprint: sid.fingerprint,
        pin: "123456".into(),
        name: String::new(),
        addrs: vec![],
    });
    for wrong in ["654321", "111111"] {
        match connect(&sid, &mut trust, addr, &opts(Some(wrong))) {
            Err(NetError::Rejected(RejectReason::WrongPin)) => {}
            other => panic!("{:?}", other.err()),
        }
    }
    // Gone, and the pairing window was never open.
    match connect(&sid, &mut trust, addr, &opts(Some("123456"))) {
        Err(NetError::Rejected(RejectReason::PairingClosed)) => {}
        other => panic!("{:?}", other.err()),
    }
}

/// More audio at once than the congestion window and quinn's queue take (a
/// link held up, then released): with patience it all arrives, in order.
#[test]
fn held_up_audio_waits_as_long_as_it_is_worth_it() {
    let received = |patience: Duration| -> Vec<u8> {
        let (_rid, l) = receiver(TrustStore::in_memory());
        let pin = l.open_pairing();
        let sid = Identity::generate().unwrap();
        let mut trust = TrustStore::in_memory();
        let mut o = opts(Some(&pin));
        o.send_buffer = 3000;
        let s = connect(&sid, &mut trust, l.local_addr(), &o).unwrap();
        let r = wait_for(|| match l.try_event() {
            Some(ListenerEvent::Connected(r)) => Some(r),
            _ => None,
        });
        s.set_patience(patience);
        for k in 0..100u8 {
            s.send_audio(&[k; 1000]).unwrap();
        }
        // The stream goes on, a frame at a time.
        for k in 100..200u8 {
            std::thread::sleep(Duration::from_millis(5));
            s.send_audio(&[k; 100]).unwrap();
        }
        let mut got = Vec::new();
        wait_for(|| {
            got.extend(r.try_recv_audio().map(|p| p[0]));
            (got.last() == Some(&199)).then_some(())
        });
        got
    };
    assert_eq!(
        received(Duration::from_secs(5)),
        (0..200).collect::<Vec<u8>>()
    );
    let got = received(Duration::ZERO);
    assert!(got.len() < 190, "nothing was held up: {}", got.len());
}

/// The code was scanned but its sender could not finish; the user then opens
/// pairing by PIN for the same sender: the new PIN counts.
#[test]
fn a_pin_replaces_an_invite_scanned_before() {
    let (_rid, l) = receiver(TrustStore::in_memory());
    let sid = Identity::generate().unwrap();
    let mut trust = TrustStore::in_memory();
    l.accept_invite(&Invite {
        fingerprint: sid.fingerprint,
        pin: "not a PIN".into(),
        name: String::new(),
        addrs: vec![],
    });
    let pin = l.open_pairing();
    let s = connect(&sid, &mut trust, l.local_addr(), &opts(Some(&pin))).unwrap();
    assert!(s.peer().newly_paired);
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
    trust
        .pin(TrustedPeer {
            fingerprint: rid.fingerprint,
            name: "x".into(),
            last_addr: None,
        })
        .unwrap();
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

#[test]
fn pairing_works_in_both_directions() {
    // Two devices, each able to send and to receive, each with its file.
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (pa, pb) = (da.path().join(TRUST_FILE), db.path().join(TRUST_FILE));
    let (ida, la) = receiver(TrustStore::load(&pa).unwrap());
    let (idb, lb) = receiver(TrustStore::load(&pb).unwrap());

    // A pairs with B, sending to it.
    let pin = lb.open_pairing();
    let mut ta = TrustStore::load(&pa).unwrap();
    drop(connect(&ida, &mut ta, lb.local_addr(), &opts(Some(&pin))).unwrap());

    // The other way round, without a PIN: A's listener was started before
    // the pairing and did not see it happen.
    let mut tb = TrustStore::load(&pb).unwrap();
    let s = connect(&idb, &mut tb, la.local_addr(), &opts(None)).unwrap();
    assert!(!s.peer().newly_paired);
    drop(s);

    // Forgotten on A: refused at once, without restarting A's listener.
    assert_eq!(ta.forget(&idb.fingerprint.to_hex()).unwrap(), 1);
    match connect(&idb, &mut tb, la.local_addr(), &opts(None)) {
        Err(NetError::Rejected(RejectReason::NotPaired)) => {}
        other => panic!("{:?}", other.err()),
    }
    // B still trusts A, but a check from A does not pair it again.
    let probe = ConnectOptions {
        probe: true,
        ..opts(None)
    };
    connect(&ida, &mut ta, lb.local_addr(), &probe).unwrap();
    assert!(ta.peers().is_empty());
    assert!(TrustStore::load(&pa).unwrap().peers().is_empty());
}
