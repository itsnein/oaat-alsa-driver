use oaat_core::format::AudioFormat;

/// ALSA `snd_pcm_format_t` integer constants (Linux UAPI / `alsa/pcm.h` on little-endian x86_64/ARM).
pub const SND_PCM_FORMAT_S16_LE: i32 = 2;
pub const SND_PCM_FORMAT_S24_LE: i32 = 6; // 24-bit in low 3 bytes of 32-bit word
pub const SND_PCM_FORMAT_S32_LE: i32 = 10;
pub const SND_PCM_FORMAT_FLOAT_LE: i32 = 14;
pub const SND_PCM_FORMAT_S24_3LE: i32 = 32; // Packed 3-byte 24-bit little-endian
pub const SND_PCM_FORMAT_DSD_U8: i32 = 48;
pub const SND_PCM_FORMAT_DSD_U16_LE: i32 = 49;
pub const SND_PCM_FORMAT_DSD_U32_LE: i32 = 50;
pub const SND_PCM_FORMAT_DSD_U16_BE: i32 = 51;
pub const SND_PCM_FORMAT_DSD_U32_BE: i32 = 52;

/// 1344 bytes is divisible by 2, 3, 4, 6, 8, 12, 16, 24, 32 (every 1..8ch PCM/DSD frame size)
/// and keeps UDP packet size (1344 + 32 OAAT + 28 IPv4/UDP = 1404 bytes) safely under MTU 1500.
pub const TARGET_PACKET_PAYLOAD_BYTES: usize = 1344;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedStreamSpec {
    pub alsa_format: i32,
    pub wire_format: AudioFormat,
    /// Sample rate sent in `FormatPropose` and used for PTS progression.
    /// Note: for `DsdU32le`, `tune-bridge` expects the ALSA DSD32 frame rate (e.g. 88200 for DSD64).
    pub wire_sample_rate: u32,
    pub channels: u8,
    pub bits_per_sample: u8,
    /// Some(64 | 128 | 256 | 512) for DSD formats, None for PCM.
    pub dsd_rate: Option<u16>,
    pub alsa_bytes_per_sample: usize,
    pub wire_bytes_per_sample: usize,
}

impl NegotiatedStreamSpec {
    pub fn from_alsa(alsa_format: i32, alsa_rate: u32, channels: u8) -> Option<Self> {
        if channels == 0 || alsa_rate == 0 {
            return None;
        }
        match alsa_format {
            SND_PCM_FORMAT_S16_LE => Some(Self {
                alsa_format,
                wire_format: AudioFormat::PcmS16le,
                wire_sample_rate: alsa_rate,
                channels,
                bits_per_sample: 16,
                dsd_rate: None,
                alsa_bytes_per_sample: 2,
                wire_bytes_per_sample: 2,
            }),
            // Tune Bridge advertises PcmS24le (3-byte packed), NOT PcmS24le4.
            // Packing S24_LE's low 3 significant bytes into PcmS24le is 100% bit-perfect
            // and saves 25% network bandwidth.
            SND_PCM_FORMAT_S24_LE => Some(Self {
                alsa_format,
                wire_format: AudioFormat::PcmS24le,
                wire_sample_rate: alsa_rate,
                channels,
                bits_per_sample: 24,
                dsd_rate: None,
                alsa_bytes_per_sample: 4,
                wire_bytes_per_sample: 3,
            }),
            SND_PCM_FORMAT_S24_3LE => Some(Self {
                alsa_format,
                wire_format: AudioFormat::PcmS24le,
                wire_sample_rate: alsa_rate,
                channels,
                bits_per_sample: 24,
                dsd_rate: None,
                alsa_bytes_per_sample: 3,
                wire_bytes_per_sample: 3,
            }),
            SND_PCM_FORMAT_S32_LE => Some(Self {
                alsa_format,
                wire_format: AudioFormat::PcmS32le,
                wire_sample_rate: alsa_rate,
                channels,
                bits_per_sample: 32,
                dsd_rate: None,
                alsa_bytes_per_sample: 4,
                wire_bytes_per_sample: 4,
            }),
            SND_PCM_FORMAT_FLOAT_LE => Some(Self {
                alsa_format,
                wire_format: AudioFormat::PcmF32le,
                wire_sample_rate: alsa_rate,
                channels,
                bits_per_sample: 32,
                dsd_rate: None,
                alsa_bytes_per_sample: 4,
                wire_bytes_per_sample: 4,
            }),
            SND_PCM_FORMAT_DSD_U32_BE | SND_PCM_FORMAT_DSD_U32_LE => {
                // ALSA DSD_U32 frame rate is bit_rate / 32 (88200 = DSD64, 176400 = DSD128, etc.)
                let mult = dsd_multiplier_from_bit_rate(alsa_rate as u64 * 32)?;
                Some(Self {
                    alsa_format,
                    wire_format: AudioFormat::DsdU32le,
                    wire_sample_rate: alsa_rate,
                    channels,
                    bits_per_sample: 1,
                    dsd_rate: Some(mult),
                    alsa_bytes_per_sample: 4,
                    wire_bytes_per_sample: 4,
                })
            }
            SND_PCM_FORMAT_DSD_U16_BE | SND_PCM_FORMAT_DSD_U16_LE => {
                // Tune Bridge's alsa_format_and_rate divides sample_rate by 16 for DsdU16le!
                let bit_rate = alsa_rate as u64 * 16;
                let mult = dsd_multiplier_from_bit_rate(bit_rate)?;
                Some(Self {
                    alsa_format,
                    wire_format: AudioFormat::DsdU16le,
                    wire_sample_rate: bit_rate as u32,
                    channels,
                    bits_per_sample: 1,
                    dsd_rate: Some(mult),
                    alsa_bytes_per_sample: 2,
                    wire_bytes_per_sample: 2,
                })
            }
            SND_PCM_FORMAT_DSD_U8 => {
                // ALSA DSD_U8 rate is byte rate (bit_rate / 8 = 352800 for DSD64);
                // Tune Bridge's alsa_format_and_rate expects full bit_rate (2_822_400) for DsdU8.
                let bit_rate = alsa_rate as u64 * 8;
                let mult = dsd_multiplier_from_bit_rate(bit_rate)?;
                Some(Self {
                    alsa_format,
                    wire_format: AudioFormat::DsdU8,
                    wire_sample_rate: bit_rate as u32,
                    channels,
                    bits_per_sample: 1,
                    dsd_rate: Some(mult),
                    alsa_bytes_per_sample: 1,
                    wire_bytes_per_sample: 1,
                })
            }
            _ => None,
        }
    }

    #[inline]
    pub fn alsa_frame_bytes(self) -> usize {
        self.alsa_bytes_per_sample * self.channels as usize
    }

    #[inline]
    pub fn wire_frame_bytes(self) -> usize {
        self.wire_bytes_per_sample * self.channels as usize
    }

    /// Optimal frames per UDP packet to stay <= 1344 bytes payload.
    #[inline]
    pub fn frames_per_packet(self) -> usize {
        let fb = self.wire_frame_bytes().max(1);
        (TARGET_PACKET_PAYLOAD_BYTES / fb).max(1)
    }

    /// Convert interleaved ALSA frames into OAAT wire payload bytes.
    pub fn convert_alsa_to_wire(self, alsa_bytes: &[u8], out: &mut Vec<u8>) {
        let afb = self.alsa_frame_bytes();
        let usable = alsa_bytes.len() - (alsa_bytes.len() % afb);
        let src = &alsa_bytes[..usable];

        match self.alsa_format {
            SND_PCM_FORMAT_S24_LE => {
                // Extract low 3 significant bytes from each 4-byte little-endian sample
                out.reserve(usable / 4 * 3);
                for word in src.chunks_exact(4) {
                    out.extend_from_slice(&[word[0], word[1], word[2]]);
                }
            }
            SND_PCM_FORMAT_DSD_U32_BE => {
                // Byte-swap each 32-bit big-endian DSD word to DsdU32le
                // (Tune Bridge swaps DsdU32le right back to DSD_U32_BE bit-perfectly)
                out.reserve(usable);
                for word in src.chunks_exact(4) {
                    out.extend_from_slice(&[word[3], word[2], word[1], word[0]]);
                }
            }
            SND_PCM_FORMAT_DSD_U16_BE => {
                out.reserve(usable);
                for word in src.chunks_exact(2) {
                    out.extend_from_slice(&[word[1], word[0]]);
                }
            }
            _ => {
                out.extend_from_slice(src);
            }
        }
    }
}

pub fn dsd_multiplier_from_bit_rate(bit_rate: u64) -> Option<u16> {
    match bit_rate {
        2_822_400 | 3_072_000 => Some(64),
        5_644_800 | 6_144_000 => Some(128),
        11_289_600 | 12_288_000 => Some(256),
        22_579_200 | 24_576_000 => Some(512),
        _ => None,
    }
}

/// Compute exact nanosecond offset for `sample_offset` at `sample_rate` using `u128`
/// integer arithmetic (zero floating-point drift over multi-hour sessions).
#[inline]
pub fn samples_to_ns(sample_offset: u64, sample_rate: u32) -> u64 {
    if sample_rate == 0 {
        return 0;
    }
    ((sample_offset as u128 * 1_000_000_000u128) / sample_rate as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_s24_le_packing() {
        let spec = NegotiatedStreamSpec::from_alsa(SND_PCM_FORMAT_S24_LE, 96_000, 2).unwrap();
        assert_eq!(spec.wire_format, AudioFormat::PcmS24le);
        assert_eq!(spec.alsa_frame_bytes(), 8);
        assert_eq!(spec.wire_frame_bytes(), 6);
        assert_eq!(spec.frames_per_packet(), 224); // 224 * 6 = 1344

        let alsa_in = [0x11, 0x22, 0x33, 0x00, 0xAA, 0xBB, 0xCC, 0xFF];
        let mut wire = Vec::new();
        spec.convert_alsa_to_wire(&alsa_in, &mut wire);
        assert_eq!(wire, vec![0x11, 0x22, 0x33, 0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn test_dsd_u32_be_conversion() {
        // DSD64 in DSD_U32_BE uses ALSA frame rate 88200 Hz (2_822_400 / 32)
        let spec = NegotiatedStreamSpec::from_alsa(SND_PCM_FORMAT_DSD_U32_BE, 88_200, 2).unwrap();
        assert_eq!(spec.wire_format, AudioFormat::DsdU32le);
        assert_eq!(spec.dsd_rate, Some(64));
        assert_eq!(spec.wire_sample_rate, 88_200);

        let alsa_in = [0x01, 0x02, 0x03, 0x04, 0xA1, 0xA2, 0xA3, 0xA4];
        let mut wire = Vec::new();
        spec.convert_alsa_to_wire(&alsa_in, &mut wire);
        assert_eq!(wire, vec![0x04, 0x03, 0x02, 0x01, 0xA4, 0xA3, 0xA2, 0xA1]);
    }

    #[test]
    fn test_samples_to_ns_no_overflow_or_drift() {
        // 10 hours at 768 kHz = 27,648,000,000 samples = exactly 36,000,000,000,000 ns
        let samples = 768_000u64 * 36_000;
        assert_eq!(samples_to_ns(samples, 768_000), 36_000_000_000_000);
    }
}
