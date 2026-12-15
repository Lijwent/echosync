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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::TooShort(n) => write!(f, "packet too short ({n} bytes)"),
            ProtoError::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            ProtoError::UnknownCodec(c) => write!(f, "unknown codec id {c}"),
        }
    }
}

impl std::error::Error for ProtoError {}

/// First byte of a [`ReceiverReport`] datagram. Audio datagrams start with
/// [`PROTOCOL_VERSION`] instead, so both can share one UDP socket.
pub const REPORT_MAGIC: u8 = 0xE5;

/// Size of a [`ReceiverReport`] on the wire.
pub const REPORT_LEN: usize = 28;

/// Receiver → sender feedback, sent about once a second (M2).
///
/// Counters are cumulative since the stream started, so a lost report
/// loses no information: the sender works with the difference between two
/// reports. In M3 this moves to the QUIC control stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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
    /// clock fast). Sent as i16, so it saturates at ±32767.
    pub drift_ppm: i32,
}

impl ReceiverReport {
    pub fn encode(&self) -> [u8; REPORT_LEN] {
        let mut b = [0u8; REPORT_LEN];
        b[0] = REPORT_MAGIC;
        b[1] = PROTOCOL_VERSION;
        // b[2..4]: drift in ppm as i16 (saturated: ±32767 ppm is far beyond real clocks)
        let ppm = self.drift_ppm.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        b[2..4].copy_from_slice(&ppm.to_be_bytes());
        b[4..8].copy_from_slice(&self.highest_sequence.to_be_bytes());
        b[8..12].copy_from_slice(&self.received.to_be_bytes());
        b[12..16].copy_from_slice(&self.played.to_be_bytes());
        b[16..20].copy_from_slice(&self.concealed.to_be_bytes());
        b[20..24].copy_from_slice(&self.jitter_us.to_be_bytes());
        b[24..26].copy_from_slice(&self.buffer_target_ms.to_be_bytes());
        b[26..28].copy_from_slice(&self.buffer_level_ms.to_be_bytes());
        b
    }

    /// Parses a report; `Ok(None)` means the datagram is not a report.
    pub fn decode(buf: &[u8]) -> Result<Option<Self>, ProtoError> {
        if buf.first() != Some(&REPORT_MAGIC) {
            return Ok(None);
        }
        if buf.len() < REPORT_LEN {
            return Err(ProtoError::TooShort(buf.len()));
        }
        if buf[1] != PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedVersion(buf[1]));
        }
        let u32_at = |i: usize| u32::from_be_bytes(buf[i..i + 4].try_into().unwrap());
        let u16_at = |i: usize| u16::from_be_bytes([buf[i], buf[i + 1]]);
        Ok(Some(Self {
            drift_ppm: i16::from_be_bytes([buf[2], buf[3]]) as i32,
            highest_sequence: u32_at(4),
            received: u32_at(8),
            played: u32_at(12),
            concealed: u32_at(16),
            jitter_us: u32_at(20),
            buffer_target_ms: u16_at(24),
            buffer_level_ms: u16_at(26),
        }))
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;

    #[test]
    fn report_roundtrip() {
        let r = ReceiverReport {
            highest_sequence: 123_456,
            received: 1000,
            played: 990,
            concealed: 10,
            jitter_us: 2_500,
            buffer_target_ms: 40,
            buffer_level_ms: 38,
            drift_ppm: -312,
        };
        assert_eq!(ReceiverReport::decode(&r.encode()), Ok(Some(r)));
    }

    #[test]
    fn report_is_distinguished_from_audio() {
        let audio = AudioHeader::new(Codec::Opus, 1, 7, 0).encode_packet(&[1, 2, 3]);
        assert_eq!(ReceiverReport::decode(&audio), Ok(None));
        assert_eq!(
            ReceiverReport::decode(&[REPORT_MAGIC, 1, 0]),
            Err(ProtoError::TooShort(3))
        );
        let mut r = ReceiverReport::default().encode();
        r[1] = 9;
        assert_eq!(
            ReceiverReport::decode(&r),
            Err(ProtoError::UnsupportedVersion(9))
        );
    }

    #[test]
    fn report_saturates_extreme_drift() {
        let r = ReceiverReport {
            drift_ppm: 1_000_000,
            ..Default::default()
        };
        let d = ReceiverReport::decode(&r.encode()).unwrap().unwrap();
        assert_eq!(d.drift_ppm, i16::MAX as i32);
    }
}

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
