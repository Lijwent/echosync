//! Control messages, carried on the reliable QUIC stream (ARCHITECTURE §4.2).
//!
//! Each message is one frame: a big-endian `u32` length, then the message
//! serialized with `postcard`.

use crate::{ProtoError, StreamConfig};
use serde::{Deserialize, Serialize};

/// Version of the control protocol, exchanged in [`Control::Hello`].
/// v2: [`ReceiverReport`] gained underrun counters and stall timers.
/// v3: [`Control::Mode`].
/// v4: [`ReceiverReport`] gained the playout latency; [`Control::NowPlaying`],
/// [`Control::Player`] and [`Control::Volume`].
pub const CONTROL_VERSION: u16 = 4;

/// Largest control frame accepted. Real messages are well under 1 KB.
pub const MAX_CONTROL_FRAME: usize = 64 * 1024;

/// One control message.
///
/// Connection setup (the sender is the QUIC client):
/// 1. sender → `Hello`. `pake` is set when the sender wants to pair with a PIN.
/// 2. Already paired: receiver → `Welcome`.
///    Pairing: receiver → `PairChallenge`, sender → `PairConfirm`,
///    receiver → `PairConfirm`, then `Welcome`.
///    Refused: receiver → `Reject`, then closes the connection.
/// 3. sender → `StreamConfig` and `Mode`, then audio datagrams; the receiver
///    sends a `Report` about once a second. `Mode` may come again later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Control {
    Hello {
        name: String,
        version: u16,
        /// First SPAKE2 message, when pairing.
        pake: Option<Vec<u8>>,
    },
    /// The receiver's SPAKE2 message.
    PairChallenge {
        pake: Vec<u8>,
    },
    /// Key confirmation: proves knowledge of the PIN, bound to both TLS
    /// certificate fingerprints.
    PairConfirm {
        mac: Vec<u8>,
    },
    Welcome {
        name: String,
        version: u16,
    },
    Reject {
        reason: RejectReason,
    },
    /// Sender → receiver: the stream about to start. `bitrate` is in bits/s
    /// (0 for uncompressed codecs).
    StreamConfig {
        config: StreamConfig,
        bitrate: u32,
    },
    Report(ReceiverReport),
    /// The sender is ending the stream on purpose.
    Stop,
    /// Receiver → sender, on a connection the *receiver* opens to the
    /// address in the sender's pairing code: "I scanned your code". The
    /// sender answers `Welcome`, asks its user, then connects and pairs as
    /// usual. Only a notice: pairing still needs the code's PIN.
    Scanned {
        name: String,
    },
    /// Sender → receiver: what the audio is for, which sets how much the
    /// receiver buffers. Without one, a receiver assumes `Media`.
    Mode(PlaybackMode),
    /// Sender → receiver: what its media player plays, at the start and
    /// whenever it changes. `None`: no player, or it stopped.
    NowPlaying(Option<NowPlaying>),
    /// Receiver → sender: a media key pressed at the receiver (headphones,
    /// lock screen), for the player of the last `NowPlaying`.
    Player(PlayerCommand),
    /// The receiver's volume, in percent. Receiver → sender: what it is, at
    /// the start and whenever it changes. Sender → receiver: set it.
    Volume(u8),
}

/// What a sender's media player plays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowPlaying {
    /// The player's name.
    pub app: String,
    /// Empty when the player does not say.
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub can_play_pause: bool,
    pub can_next: bool,
    pub can_previous: bool,
}

impl NowPlaying {
    /// Longest text sent, in characters: titles come from web pages too.
    pub const MAX_TEXT: usize = 200;

    /// Cuts the texts to [`Self::MAX_TEXT`].
    pub fn shortened(mut self) -> Self {
        for s in [&mut self.app, &mut self.title, &mut self.artist] {
            if let Some((i, _)) = s.char_indices().nth(Self::MAX_TEXT) {
                s.truncate(i);
            }
        }
        self
    }
}

/// A media key. `Play` and `Pause` do nothing when that is already the case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlayerCommand {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
}

/// What the stream is for (ARCHITECTURE §8, M5 latency reporting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PlaybackMode {
    /// Music, films, video: anything a player can keep in sync by holding
    /// the picture back. Latency matters little, dropouts do: buffer
    /// generously (a phone's Wi-Fi dozing with its screen off is covered).
    #[default]
    Media,
    /// Games, calls, desktop sounds: nothing can wait for the audio. Buffer
    /// as little as possible and accept a short dropout now and then.
    Live,
}

impl PlaybackMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PlaybackMode::Media => "media",
            PlaybackMode::Live => "live",
        }
    }
}

impl std::str::FromStr for PlaybackMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "media" => Ok(PlaybackMode::Media),
            "live" => Ok(PlaybackMode::Live),
            _ => Err(format!("unknown mode {s:?} (media or live)")),
        }
    }
}

/// Why a receiver refused a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectReason {
    /// The sender's certificate is not trusted and no PIN was offered.
    NotPaired,
    /// The sender offered a PIN, but the receiver is not accepting pairings.
    PairingClosed,
    /// Key confirmation failed: wrong PIN (or a man in the middle).
    WrongPin,
    /// Too many wrong PINs; the receiver picked a new one.
    TooManyAttempts,
    /// Incompatible control protocol; carries the receiver's version.
    VersionMismatch(u16),
    /// Answer to an untrusted sender's `Hello` without a PIN when the
    /// receiver scanned that sender's invite (QR code): pair now, with the
    /// invite's PIN. Lets a sender wait for the scan without spending a PIN
    /// attempt on each check.
    InviteReady,
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RejectReason::NotPaired => write!(f, "this device is not paired with the receiver"),
            RejectReason::PairingClosed => write!(
                f,
                "the receiver is not accepting new devices (start it with --pair)"
            ),
            RejectReason::WrongPin => write!(f, "wrong PIN"),
            RejectReason::TooManyAttempts => {
                write!(f, "too many wrong PINs; the receiver shows a new one")
            }
            RejectReason::VersionMismatch(v) => {
                write!(f, "incompatible versions (receiver speaks control protocol v{v}, we speak v{CONTROL_VERSION})")
            }
            RejectReason::InviteReady => {
                write!(
                    f,
                    "the receiver scanned this device's code: pair with its PIN"
                )
            }
        }
    }
}

/// Receiver → sender feedback, sent about once a second.
///
/// Counters are cumulative since the stream started: the sender works with
/// the difference between two reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiverReport {
    /// Highest sequence number received.
    pub highest_sequence: u32,
    /// Audio packets received.
    pub received: u32,
    /// Frames played from a received packet.
    pub played: u32,
    /// Frames concealed because their packet was lost or arrived too late.
    pub concealed: u32,
    /// Interarrival jitter, in microseconds.
    pub jitter_us: u32,
    /// Jitter buffer target and current level, in milliseconds.
    pub buffer_target_ms: u16,
    pub buffer_level_ms: u16,
    /// Drift correction applied by the receiver, in ppm (positive: sender
    /// clock fast).
    pub drift_ppm: i32,
    /// Times the jitter buffer ran dry (each a concealed frame).
    pub underruns: u32,
    /// Audio the output device had to fill with silence, in milliseconds.
    pub device_underrun_ms: u32,
    /// Longest gaps since the previous report, in milliseconds, to locate
    /// stalls: between two audio datagrams as the network thread got them,
    /// between two as the receive loop got them, and between two passes of
    /// the receive loop.
    pub max_gap_net_ms: u16,
    pub max_gap_loop_ms: u16,
    pub max_loop_ms: u16,
    /// Time from a packet's arrival to its audio being heard: both buffers
    /// and the output device. 0 while nothing plays.
    pub playout_ms: u16,
    /// The output device's part of it (large with Bluetooth headphones).
    pub device_ms: u16,
}

/// Serializes `msg` as one length-prefixed frame.
pub fn encode_control(msg: &Control) -> Vec<u8> {
    let body = postcard::to_allocvec(msg).expect("control messages always serialize");
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Reassembles control frames from a byte stream.
#[derive(Debug, Default)]
pub struct ControlDecoder {
    buf: Vec<u8>,
}

impl ControlDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete message, if one has arrived.
    pub fn next_message(&mut self) -> Result<Option<Control>, ProtoError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if len > MAX_CONTROL_FRAME {
            return Err(ProtoError::FrameTooLarge(len));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let msg = postcard::from_bytes(&self.buf[4..4 + len])
            .map_err(|e| ProtoError::Malformed(e.to_string()));
        self.buf.drain(..4 + len);
        msg.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Codec;

    fn all_messages() -> Vec<Control> {
        vec![
            Control::Hello {
                name: "studio-pc".into(),
                version: CONTROL_VERSION,
                pake: Some(vec![1; 33]),
            },
            Control::PairChallenge { pake: vec![2; 33] },
            Control::PairConfirm { mac: vec![3; 32] },
            Control::Welcome {
                name: "living room".into(),
                version: CONTROL_VERSION,
            },
            Control::Reject {
                reason: RejectReason::VersionMismatch(7),
            },
            Control::StreamConfig {
                config: StreamConfig {
                    codec: Codec::Opus,
                    ..StreamConfig::default()
                },
                bitrate: 192_000,
            },
            Control::Report(ReceiverReport {
                highest_sequence: 123_456,
                received: 1000,
                played: 990,
                concealed: 10,
                jitter_us: 2_500,
                buffer_target_ms: 40,
                buffer_level_ms: 38,
                drift_ppm: -312,
                underruns: 3,
                device_underrun_ms: 7,
                max_gap_net_ms: 12,
                max_gap_loop_ms: 14,
                max_loop_ms: 3,
                playout_ms: 75,
                device_ms: 12,
            }),
            Control::Stop,
            Control::Mode(PlaybackMode::Live),
            Control::NowPlaying(None),
            Control::NowPlaying(Some(NowPlaying {
                app: "Player".into(),
                title: "Été".into(),
                artist: "Café PC & co".into(),
                playing: true,
                can_play_pause: true,
                can_next: true,
                can_previous: false,
            })),
            Control::Player(PlayerCommand::Next),
            Control::Volume(65),
        ]
    }

    #[test]
    fn long_titles_are_cut() {
        let long = NowPlaying {
            title: "é".repeat(1000),
            artist: "short".into(),
            ..NowPlaying::default()
        }
        .shortened();
        assert_eq!(long.title.chars().count(), NowPlaying::MAX_TEXT);
        assert_eq!(long.artist, "short");
    }

    #[test]
    fn roundtrip_byte_by_byte() {
        let msgs = all_messages();
        let stream: Vec<u8> = msgs.iter().flat_map(encode_control).collect();
        let mut dec = ControlDecoder::new();
        let mut out = Vec::new();
        for b in stream {
            dec.push(&[b]);
            while let Some(m) = dec.next_message().unwrap() {
                out.push(m);
            }
        }
        assert_eq!(out, msgs);
    }

    #[test]
    fn rejects_oversized_and_garbage_frames() {
        let mut dec = ControlDecoder::new();
        dec.push(&(MAX_CONTROL_FRAME as u32 + 1).to_be_bytes());
        assert!(matches!(
            dec.next_message(),
            Err(ProtoError::FrameTooLarge(_))
        ));

        let mut dec = ControlDecoder::new();
        dec.push(&[0, 0, 0, 2, 0xFF, 0xFF]);
        assert!(matches!(dec.next_message(), Err(ProtoError::Malformed(_))));
    }
}
