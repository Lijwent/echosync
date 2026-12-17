//! PIN pairing: SPAKE2 on the 6-digit PIN, then key confirmation bound to
//! both TLS certificate fingerprints.
//!
//! SPAKE2 gives an attacker one PIN guess per attempt, with nothing to test
//! offline. Binding the confirmation to the fingerprints each side saw in its
//! own TLS handshake defeats a man in the middle: a relay terminates two TLS
//! sessions with its own certificate, so the fingerprints differ between the
//! two legs and the MACs cannot match.

use crate::Fingerprint;
use ring::hmac;
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// Number of digits in a pairing PIN.
pub const PIN_DIGITS: usize = 6;

const ID_SENDER: &[u8] = b"echosync-sender";
const ID_RECEIVER: &[u8] = b"echosync-receiver";

/// Which end of the pairing this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The QUIC client.
    Sender,
    /// The QUIC server, which shows the PIN.
    Receiver,
}

/// A random PIN, uniformly distributed over all `PIN_DIGITS`-digit strings.
pub fn random_pin() -> String {
    use ring::rand::SecureRandom;
    let rng = ring::rand::SystemRandom::new();
    let limit = 10u32.pow(PIN_DIGITS as u32);
    // Rejection sampling avoids the modulo bias.
    let zone = u32::MAX - u32::MAX % limit;
    loop {
        let mut b = [0u8; 4];
        rng.fill(&mut b).expect("system RNG");
        let v = u32::from_be_bytes(b);
        if v < zone {
            return format!("{:0width$}", v % limit, width = PIN_DIGITS);
        }
    }
}

/// Normalizes user input ("123 456", "123-456") to digits; `None` if it is
/// not a PIN.
pub fn normalize_pin(input: &str) -> Option<String> {
    let digits: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    (digits.len() == PIN_DIGITS && digits.bytes().all(|b| b.is_ascii_digit())).then_some(digits)
}

/// First half of a pairing: our SPAKE2 message is ready to send.
pub struct PakeStart {
    side: Side,
    state: Spake2<Ed25519Group>,
    pub message: Vec<u8>,
}

impl PakeStart {
    pub fn new(pin: &str, side: Side) -> Self {
        let pw = Password::new(pin.as_bytes());
        let (a, b) = (Identity::new(ID_SENDER), Identity::new(ID_RECEIVER));
        let (state, message) = match side {
            Side::Sender => Spake2::<Ed25519Group>::start_a(&pw, &a, &b),
            Side::Receiver => Spake2::<Ed25519Group>::start_b(&pw, &a, &b),
        };
        Self {
            side,
            state,
            message,
        }
    }

    /// Combines the peer's message into the shared key. A wrong PIN does not
    /// fail here: it yields a different key, caught by [`PairKey::verify`].
    pub fn finish(
        self,
        peer_message: &[u8],
        sender_fp: Fingerprint,
        receiver_fp: Fingerprint,
    ) -> Result<PairKey, crate::NetError> {
        let key = self
            .state
            .finish(peer_message)
            .map_err(|e| crate::NetError::Protocol(format!("bad pairing message: {e:?}")))?;
        Ok(PairKey {
            side: self.side,
            key: hmac::Key::new(hmac::HMAC_SHA256, &key),
            sender_fp,
            receiver_fp,
        })
    }
}

/// The key both sides derived; proves PIN knowledge without revealing it.
pub struct PairKey {
    side: Side,
    key: hmac::Key,
    sender_fp: Fingerprint,
    receiver_fp: Fingerprint,
}

impl PairKey {
    fn transcript(&self, side: Side) -> Vec<u8> {
        let label: &[u8] = match side {
            Side::Sender => b"echosync pair v1 sender",
            Side::Receiver => b"echosync pair v1 receiver",
        };
        [label, &self.sender_fp.0, &self.receiver_fp.0].concat()
    }

    /// Our confirmation MAC.
    pub fn confirm(&self) -> Vec<u8> {
        hmac::sign(&self.key, &self.transcript(self.side))
            .as_ref()
            .to_vec()
    }

    /// Checks the peer's confirmation MAC (constant time).
    pub fn verify(&self, peer_mac: &[u8]) -> bool {
        let peer = match self.side {
            Side::Sender => Side::Receiver,
            Side::Receiver => Side::Sender,
        };
        hmac::verify(&self.key, &self.transcript(peer), peer_mac).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Fingerprint = Fingerprint([1; 32]);
    const R: Fingerprint = Fingerprint([2; 32]);

    /// Runs the exchange; returns (receiver accepts sender, sender accepts receiver).
    fn pair(
        sender_pin: &str,
        receiver_pin: &str,
        sender_view: (Fingerprint, Fingerprint),
        receiver_view: (Fingerprint, Fingerprint),
    ) -> (bool, bool) {
        let s = PakeStart::new(sender_pin, Side::Sender);
        let r = PakeStart::new(receiver_pin, Side::Receiver);
        let (sm, rm) = (s.message.clone(), r.message.clone());
        let sk = s.finish(&rm, sender_view.0, sender_view.1).unwrap();
        let rk = r.finish(&sm, receiver_view.0, receiver_view.1).unwrap();
        (rk.verify(&sk.confirm()), sk.verify(&rk.confirm()))
    }

    #[test]
    fn same_pin_pairs() {
        assert_eq!(pair("123456", "123456", (S, R), (S, R)), (true, true));
    }

    #[test]
    fn wrong_pin_fails_both_ways() {
        assert_eq!(pair("123456", "123457", (S, R), (S, R)), (false, false));
    }

    #[test]
    fn relay_with_its_own_certificate_fails() {
        // A man in the middle who even knows the PIN cannot make the
        // fingerprints match: the sender saw the relay's certificate.
        let relay = Fingerprint([9; 32]);
        assert_eq!(pair("123456", "123456", (S, relay), (S, R)), (false, false));
    }

    #[test]
    fn a_confirmation_cannot_be_reflected() {
        let s = PakeStart::new("000000", Side::Sender);
        let r = PakeStart::new("000000", Side::Receiver);
        let (sm, rm) = (s.message.clone(), r.message.clone());
        let sk = s.finish(&rm, S, R).unwrap();
        let rk = r.finish(&sm, S, R).unwrap();
        assert!(!sk.verify(&sk.confirm()));
        assert!(!rk.verify(&rk.confirm()));
    }

    #[test]
    fn pins() {
        for _ in 0..100 {
            let p = random_pin();
            assert_eq!(normalize_pin(&p), Some(p));
        }
        assert_eq!(normalize_pin(" 123-456 "), Some("123456".into()));
        assert_eq!(normalize_pin("12345"), None);
        assert_eq!(normalize_pin("12345a"), None);
    }
}
