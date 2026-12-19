//! EchoSync wire formats. Pure data: no sockets, no audio devices.
//!
//! See `docs/ARCHITECTURE.md` §4 for the layout.

use std::fmt;

/// Current protocol version carried in every audio datagram.
pub const PROTOCOL_VERSION: u8 = 1;

/// Canonical stream sample rate. Senders resample to this before encoding.
pub const STREAM_SAMPLE_RATE: u32 = 48_000;

/// Size of [`AudioHeader`] on the wire.
pub const AUDIO_HEADER_LEN: usize = 16;

/// Header flags.
pub mod flags {
    /// Discontinuity: the stream (re)started; receivers must reset their timeline.
    pub const MARKER: u8 = 0b0000_0001;
    /// Bits 1–2: codec hint (see [`super::Codec`]).
    pub const CODEC_MASK: u8 = 0b0000_0110;
    pub const CODEC_SHIFT: u8 = 1;
}

/// Payload encoding of an audio datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Codec {
    PcmS16 = 0,
    PcmF32 = 1,
    Opus = 2,
}

impl Codec {
    fn from_bits(bits: u8) -> Result<Self, ProtoError> {
        match bits {
            0 => Ok(Codec::PcmS16),
            1 => Ok(Codec::PcmF32),
            2 => Ok(Codec::Opus),
            other => Err(ProtoError::UnknownCodec(other)),
        }
    }
}

/// Fixed 16-byte big-endian header in front of every audio payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub flags: u8,
    pub stream_id: u16,
    /// Per-frame counter; wraps at `u32::MAX`.
    pub sequence: u32,
    /// Position of the first sample of this frame, in samples at 48 kHz.
    pub timestamp: u64,
}

impl AudioHeader {
    pub fn new(codec: Codec, stream_id: u16, sequence: u32, timestamp: u64) -> Self {
        Self {
            flags: (codec as u8) << flags::CODEC_SHIFT,
            stream_id,
            sequence,
            timestamp,
        }
    }

    pub fn with_marker(mut self) -> Self {
        self.flags |= flags::MARKER;
        self
    }

    pub fn is_marker(&self) -> bool {
        self.flags & flags::MARKER != 0
    }

    pub fn codec(&self) -> Result<Codec, ProtoError> {
        Codec::from_bits((self.flags & flags::CODEC_MASK) >> flags::CODEC_SHIFT)
    }

    /// Writes the header into the first [`AUDIO_HEADER_LEN`] bytes of `out`.
    pub fn write_to(&self, out: &mut [u8]) -> Result<(), ProtoError> {
        if out.len() < AUDIO_HEADER_LEN {
            return Err(ProtoError::TooShort(out.len()));
        }
        out[0] = PROTOCOL_VERSION;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.stream_id.to_be_bytes());
        out[4..8].copy_from_slice(&self.sequence.to_be_bytes());
        out[8..16].copy_from_slice(&self.timestamp.to_be_bytes());
        Ok(())
    }

    /// Builds a complete datagram: header + payload.
    pub fn encode_packet(&self, payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; AUDIO_HEADER_LEN + payload.len()];
        self.write_to(&mut buf).expect("buffer sized for header");
        buf[AUDIO_HEADER_LEN..].copy_from_slice(payload);
        buf
    }

    /// Parses a datagram, returning the header and a borrowed payload.
    pub fn decode_packet(buf: &[u8]) -> Result<(Self, &[u8]), ProtoError> {
        if buf.len() < AUDIO_HEADER_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        if buf[0] != PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedVersion(buf[0]));
        }
        let header = Self {
            flags: buf[1],
            stream_id: u16::from_be_bytes([buf[2], buf[3]]),
            sequence: u32::from_be_bytes(buf[4..8].try_into().unwrap()),
            timestamp: u64::from_be_bytes(buf[8..16].try_into().unwrap()),
        };
        header.codec()?;
        Ok((header, &buf[AUDIO_HEADER_LEN..]))
    }
}

/// Signed distance `a - b` between two wrapping sequence numbers.
/// Positive when `a` is newer than `b`.
pub fn seq_diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

/// Stream parameters announced over the control channel before audio starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StreamConfig {
    pub codec: Codec,
    pub sample_rate: u32,
    pub channels: u16,
    /// Frame duration in milliseconds (Opus allows 2.5, 5, 10, 20; we use whole ms).
    pub frame_ms: u16,
}

impl StreamConfig {
    pub fn samples_per_channel(&self) -> usize {
        (self.sample_rate as usize * self.frame_ms as usize) / 1000
    }
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            codec: Codec::PcmS16,
            sample_rate: STREAM_SAMPLE_RATE,
            channels: 2,
            frame_ms: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    TooShort(usize),
    UnsupportedVersion(u8),
    UnknownCodec(u8),
    /// A control frame announced more than [`MAX_CONTROL_FRAME`] bytes.
    FrameTooLarge(usize),
    /// A control frame did not decode.
    Malformed(String),
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::TooShort(n) => write!(f, "packet too short ({n} bytes)"),
            ProtoError::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            ProtoError::UnknownCodec(c) => write!(f, "unknown codec id {c}"),
            ProtoError::FrameTooLarge(n) => write!(f, "control frame too large ({n} bytes)"),
            ProtoError::Malformed(e) => write!(f, "malformed control frame: {e}"),
        }
    }
}

impl std::error::Error for ProtoError {}

pub mod control;
pub use control::{
    encode_control, Control, ControlDecoder, NowPlaying, PlaybackMode, PlayerCommand,
    ReceiverReport, RejectReason, CONTROL_VERSION, MAX_CONTROL_FRAME,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let h = AudioHeader::new(Codec::Opus, 7, u32::MAX, 123_456_789).with_marker();
        let pkt = h.encode_packet(b"hello");
        assert_eq!(pkt.len(), AUDIO_HEADER_LEN + 5);
        let (d, payload) = AudioHeader::decode_packet(&pkt).unwrap();
        assert_eq!(d, h);
        assert!(d.is_marker());
        assert_eq!(d.codec().unwrap(), Codec::Opus);
        assert_eq!(payload, b"hello");
    }

    #[test]
    fn rejects_bad_packets() {
        assert_eq!(
            AudioHeader::decode_packet(&[1, 0, 0]),
            Err(ProtoError::TooShort(3))
        );
        let mut pkt = AudioHeader::new(Codec::PcmS16, 0, 0, 0).encode_packet(&[]);
        pkt[0] = 9;
        assert_eq!(
            AudioHeader::decode_packet(&pkt),
            Err(ProtoError::UnsupportedVersion(9))
        );
        pkt[0] = PROTOCOL_VERSION;
        pkt[1] = 3 << flags::CODEC_SHIFT;
        assert_eq!(
            AudioHeader::decode_packet(&pkt),
            Err(ProtoError::UnknownCodec(3))
        );
    }

    #[test]
    fn sequence_wraparound() {
        assert_eq!(seq_diff(0, u32::MAX), 1);
        assert_eq!(seq_diff(u32::MAX, 0), -1);
        assert_eq!(seq_diff(10, 5), 5);
    }

    #[test]
    fn frame_size() {
        assert_eq!(StreamConfig::default().samples_per_channel(), 480);
    }
}
