//! Opus decoding for TALIA Band codec 20 (talia-band `docs/protocol.md` §5).
//!
//! A small safe wrapper over the vendored fixed-point libopus 1.5.2 decoder (`vendor/opus`, compiled by
//! `build.rs`). Fixed point makes the output bit-exact with the firmware's reference decode on every CPU.

use std::os::raw::{c_int, c_uchar};
use std::ptr::NonNull;

/// The protocol's rate: 16 kHz mono.
pub const SAMPLE_RATE: i32 = 16_000;
/// One codec-20 packet: 20 ms at 16 kHz.
pub const PACKET_SAMPLES: usize = 320;
/// The longest an Opus packet can be (120 ms), so any valid packet fits.
const MAX_SAMPLES: usize = 1920;

#[repr(C)]
struct OpusDecoder {
    _private: [u8; 0],
}

extern "C" {
    fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut OpusDecoder;
    fn opus_decode(
        st: *mut OpusDecoder,
        data: *const c_uchar,
        len: i32,
        pcm: *mut i16,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;
    fn opus_decoder_destroy(st: *mut OpusDecoder);
}

/// A libopus error code (`OPUS_BAD_ARG` = -1, `OPUS_INVALID_PACKET` = -4, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub i32);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "libopus error {}", self.0)
    }
}

impl std::error::Error for Error {}

/// One Opus decoder at 16 kHz mono. A codec-20 stream needs a fresh one per session, because the
/// Band restarts its encoder with each session.
pub struct Decoder {
    st: NonNull<OpusDecoder>,
}

// The decoder state is plain memory owned by this value; libopus keeps no thread-local state.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Self, Error> {
        let mut err: c_int = 0;
        // SAFETY: valid rate and channel count; `err` outlives the call.
        let st = unsafe { opus_decoder_create(SAMPLE_RATE, 1, &mut err) };
        match NonNull::new(st) {
            Some(st) if err == 0 => Ok(Self { st }),
            Some(st) => {
                // SAFETY: created above and not used again.
                unsafe { opus_decoder_destroy(st.as_ptr()) };
                Err(Error(err))
            }
            None => Err(Error(if err == 0 { -7 } else { err })),
        }
    }

    /// Decodes one Opus packet (RFC 6716) into PCM16 samples. An empty packet is an error here (libopus
    /// would treat it as a loss); use [`Decoder::conceal`] for that.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<i16>, Error> {
        if packet.is_empty() {
            return Err(Error(-4));
        }
        let len = i32::try_from(packet.len()).map_err(|_| Error(-4))?;
        let mut pcm = vec![0i16; MAX_SAMPLES];
        // SAFETY: `packet` is `len` readable bytes and `pcm` has room for `MAX_SAMPLES` samples, the
        // frame size passed; libopus writes at most that many.
        let n = unsafe { opus_decode(self.st.as_ptr(), packet.as_ptr(), len, pcm.as_mut_ptr(), MAX_SAMPLES as c_int, 0) };
        if n < 0 {
            return Err(Error(n));
        }
        pcm.truncate(n as usize);
        Ok(pcm)
    }

    /// Packet-loss concealment for one lost codec-20 packet: 320 samples extrapolated from the audio
    /// before it, fading out over a long loss.
    pub fn conceal(&mut self) -> Vec<i16> {
        let mut pcm = vec![0i16; PACKET_SAMPLES];
        // SAFETY: a null packet asks for concealment of exactly `PACKET_SAMPLES` samples, which `pcm`
        // holds.
        let n = unsafe {
            opus_decode(self.st.as_ptr(), std::ptr::null(), 0, pcm.as_mut_ptr(), PACKET_SAMPLES as c_int, 0)
        };
        // Concealment can't fail for a valid decoder and frame size; silence if it ever does.
        if n < 0 {
            pcm.fill(0);
        } else {
            pcm.truncate(n as usize);
        }
        pcm
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by `opus_decoder_create` and destroyed once.
        unsafe { opus_decoder_destroy(self.st.as_ptr()) }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/opus").join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    pub(crate) fn pcm(bytes: &[u8]) -> Vec<i16> {
        bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect()
    }

    /// `[u16 LE length][packet]` records.
    pub(crate) fn packets() -> Vec<Vec<u8>> {
        let bytes = fixture("opus-tv.packets");
        let mut out = Vec::new();
        let mut rest = &bytes[..];
        while rest.len() >= 2 {
            let len = u16::from_le_bytes([rest[0], rest[1]]) as usize;
            out.push(rest[2..2 + len].to_vec());
            rest = &rest[2 + len..];
        }
        assert!(rest.is_empty(), "trailing bytes in opus-tv.packets");
        out
    }

    fn fnv1a64(bytes: impl IntoIterator<Item = u8>) -> u64 {
        bytes.into_iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
    }

    /// Signal-to-error ratio in dB of `got` against `want`.
    fn snr_db(want: &[i16], got: &[i16]) -> f64 {
        let signal: f64 = want.iter().map(|&s| (s as f64).powi(2)).sum();
        let noise: f64 = want.iter().zip(got).map(|(&a, &b)| (a as f64 - b as f64).powi(2)).sum();
        10.0 * (signal / noise.max(1e-9)).log10()
    }

    #[test]
    fn the_firmware_test_vector_is_the_pinned_one() {
        let packets = packets();
        assert_eq!(packets.len(), 150);
        assert!(packets.iter().all(|p| p.len() == 79 && p[0] == 0xB1), "79-byte packets, TOC 0xB1");
        assert_eq!(format!("{:016x}", fnv1a64(packets.concat())), "0372b0a5b0db0168");
    }

    #[test]
    fn decodes_the_firmware_vector_bit_exactly() {
        let mut decoder = Decoder::new().unwrap();
        let mut out = Vec::new();
        for packet in packets() {
            let samples = decoder.decode(&packet).unwrap();
            assert_eq!(samples.len(), PACKET_SAMPLES, "one call per packet gives 20 ms");
            out.extend(samples);
        }
        let reference = pcm(&fixture("opus-tv.decoded.pcm"));
        assert_eq!(out.len(), 48_000);
        let first_diff = out.iter().zip(&reference).position(|(a, b)| a != b);
        assert_eq!(first_diff, None, "fixed-point libopus 1.5.2 reproduces the reference decode");

        // Against the encoder's input: 40 samples of lookahead, the first 0.5 s skipped. The firmware
        // measures 20.0 dB and requires 15.
        let input = pcm(&fixture("opus-tv.input.pcm"));
        let snr = snr_db(&input[8000..48_000 - 40], &out[8040..]);
        eprintln!("codec 20 vector: {snr:.2} dB vs input");
        assert!(snr >= 15.0, "{snr:.2} dB");
    }

    #[test]
    fn concealment_and_bad_packets_never_panic() {
        let packets = packets();
        let mut decoder = Decoder::new().unwrap();
        assert_eq!(decoder.conceal().len(), PACKET_SAMPLES, "concealment before any packet");
        decoder.decode(&packets[0]).unwrap();
        let concealed = decoder.conceal();
        assert_eq!(concealed.len(), PACKET_SAMPLES);
        assert!(concealed.iter().any(|&s| s != 0), "concealment continues the signal");
        assert_eq!(decoder.decode(&[]), Err(Error(-4)));
        // A TOC claiming code 1 (two equal frames) with an odd remaining length is malformed.
        assert!(decoder.decode(&[0xB1, 1, 2, 3]).is_err());
        // A truncated packet (even length, so structurally valid) decodes to something or fails; no panic.
        let _ = decoder.decode(&packets[1][..40]);
        assert_eq!(decoder.decode(&packets[2]).unwrap().len(), PACKET_SAMPLES, "still decodes afterwards");
    }
}
