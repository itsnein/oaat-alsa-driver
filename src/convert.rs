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
    /// Number of consecutive ALSA frames needed to emit one complete wire frame
    /// (`1` for all PCM and `DSD_U32_*`, `2` for `DSD_U16_*`, `4` for `DSD_U8`).
    pub alsa_frames_per_wire_frame: usize,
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
                alsa_frames_per_wire_frame: 1,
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
                alsa_frames_per_wire_frame: 1,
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
                alsa_frames_per_wire_frame: 1,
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
                alsa_frames_per_wire_frame: 1,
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
                alsa_frames_per_wire_frame: 1,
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
                    alsa_frames_per_wire_frame: 1,
                })
            }
            // Repack ALSA DSD_U16_* and DSD_U8 directly into OAAT DsdU32le on the host side:
            // - Avoids upstream tune-bridge v0.2.9 missing `AudioFormat::DsdU16le` in `AlsaDirectOutput::write_audio`
            // - Avoids upstream `pack_dsd_u8_to_u32_be` reversing bits (it assumes DSF LSB-first rather than ALSA MSB-first)
            // - Keeps `wire_sample_rate` and `sample_offset` in exact DSD32 container frames (`bit_rate / 32`).
            SND_PCM_FORMAT_DSD_U16_BE | SND_PCM_FORMAT_DSD_U16_LE => {
                let bit_rate = alsa_rate as u64 * 16;
                let mult = dsd_multiplier_from_bit_rate(bit_rate)?;
                Some(Self {
                    alsa_format,
                    wire_format: AudioFormat::DsdU32le,
                    wire_sample_rate: (bit_rate / 32) as u32,
                    channels,
                    bits_per_sample: 1,
                    dsd_rate: Some(mult),
                    alsa_bytes_per_sample: 2,
                    wire_bytes_per_sample: 4,
                    alsa_frames_per_wire_frame: 2,
                })
            }
            SND_PCM_FORMAT_DSD_U8 => {
                let bit_rate = alsa_rate as u64 * 8;
                let mult = dsd_multiplier_from_bit_rate(bit_rate)?;
                Some(Self {
                    alsa_format,
                    wire_format: AudioFormat::DsdU32le,
                    wire_sample_rate: (bit_rate / 32) as u32,
                    channels,
                    bits_per_sample: 1,
                    dsd_rate: Some(mult),
                    alsa_bytes_per_sample: 1,
                    wire_bytes_per_sample: 4,
                    alsa_frames_per_wire_frame: 4,
                })
            }
            _ => None,
        }
    }

    #[inline]
    pub fn alsa_frame_bytes(self) -> usize {
        self.alsa_bytes_per_sample * self.channels as usize
    }

    /// Minimum ALSA byte quantum required to produce one complete wire frame.
    #[inline]
    pub fn alsa_convert_quantum_bytes(self) -> usize {
        self.alsa_frame_bytes() * self.alsa_frames_per_wire_frame.max(1)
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
    /// Returns the number of input bytes consumed from `alsa_bytes` (always a multiple of
    /// [`Self::alsa_convert_quantum_bytes`]).
    pub fn convert_alsa_to_wire(self, alsa_bytes: &[u8], out: &mut Vec<u8>) -> usize {
        let quantum = self.alsa_convert_quantum_bytes().max(1);
        let usable = alsa_bytes.len() - (alsa_bytes.len() % quantum);
        if usable == 0 {
            return 0;
        }
        let src = &alsa_bytes[..usable];
        let ch = self.channels as usize;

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
                // Pack 2 consecutive ALSA DSD_U16_BE frames ([b0, b1] then [b2, b3] per channel)
                // into one DsdU32le frame ([b3, b2, b1, b0] per channel).
                out.reserve(usable);
                let stride = 2 * ch;
                for pair in src.chunks_exact(quantum) {
                    for c in 0..ch {
                        let b0 = pair[2 * c];
                        let b1 = pair[2 * c + 1];
                        let b2 = pair[stride + 2 * c];
                        let b3 = pair[stride + 2 * c + 1];
                        out.extend_from_slice(&[b3, b2, b1, b0]);
                    }
                }
            }
            SND_PCM_FORMAT_DSD_U16_LE => {
                // Pack 2 consecutive ALSA DSD_U16_LE frames ([b1, b0] then [b3, b2] per channel)
                // into one DsdU32le frame ([b3, b2, b1, b0] per channel).
                out.reserve(usable);
                let stride = 2 * ch;
                for pair in src.chunks_exact(quantum) {
                    for c in 0..ch {
                        let b1 = pair[2 * c];
                        let b0 = pair[2 * c + 1];
                        let b3 = pair[stride + 2 * c];
                        let b2 = pair[stride + 2 * c + 1];
                        out.extend_from_slice(&[b3, b2, b1, b0]);
                    }
                }
            }
            SND_PCM_FORMAT_DSD_U8 => {
                // Pack 4 consecutive ALSA DSD_U8 frames (b0, b1, b2, b3 per channel, MSB-first)
                // into one DsdU32le frame ([b3, b2, b1, b0] per channel).
                out.reserve(usable);
                for quad in src.chunks_exact(quantum) {
                    for c in 0..ch {
                        let b0 = quad[c];
                        let b1 = quad[ch + c];
                        let b2 = quad[2 * ch + c];
                        let b3 = quad[3 * ch + c];
                        out.extend_from_slice(&[b3, b2, b1, b0]);
                    }
                }
            }
            _ => {
                out.extend_from_slice(src);
            }
        }
        usable
    }
}

pub fn dsd_multiplier_from_bit_rate(bit_rate: u64) -> Option<u16> {
    // Upstream tune-bridge probes and negotiates 44.1 kHz-base DSD rates (DSD64..DSD512).
    match bit_rate {
        2_822_400 => Some(64),
        5_644_800 => Some(128),
        11_289_600 => Some(256),
        22_579_200 => Some(512),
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
    fn test_dsd_u8_and_u16_repack_to_dsd_u32le() {
        // DSD64 in DSD_U8 uses ALSA byte-rate 352,800 Hz -> wire DsdU32le @ 88,200 Hz
        let spec8 = NegotiatedStreamSpec::from_alsa(SND_PCM_FORMAT_DSD_U8, 352_800, 2).unwrap();
        assert_eq!(spec8.wire_format, AudioFormat::DsdU32le);
        assert_eq!(spec8.wire_sample_rate, 88_200);
        assert_eq!(spec8.dsd_rate, Some(64));
        assert_eq!(spec8.alsa_convert_quantum_bytes(), 8);

        // 4 stereo DSD_U8 frames: L=[0x10,0x20,0x30,0x40], R=[0xA0,0xB0,0xC0,0xD0] + 1 trailing incomplete frame
        let alsa_u8 = [0x10, 0xA0, 0x20, 0xB0, 0x30, 0xC0, 0x40, 0xD0, 0xFF, 0xEE];
        let mut wire8 = Vec::new();
        let used8 = spec8.convert_alsa_to_wire(&alsa_u8, &mut wire8);
        assert_eq!(used8, 8);
        // Tune Bridge swaps DsdU32le [b3,b2,b1,b0] back to DSD_U32_BE [b0,b1,b2,b3]
        assert_eq!(wire8, vec![0x40, 0x30, 0x20, 0x10, 0xD0, 0xC0, 0xB0, 0xA0]);

        // DSD64 in DSD_U16_BE uses ALSA rate 176,400 Hz -> wire DsdU32le @ 88,200 Hz
        let spec16 =
            NegotiatedStreamSpec::from_alsa(SND_PCM_FORMAT_DSD_U16_BE, 176_400, 2).unwrap();
        assert_eq!(spec16.wire_format, AudioFormat::DsdU32le);
        assert_eq!(spec16.wire_sample_rate, 88_200);
        let alsa_u16_be = [0x10, 0x20, 0xA0, 0xB0, 0x30, 0x40, 0xC0, 0xD0];
        let mut wire16 = Vec::new();
        assert_eq!(spec16.convert_alsa_to_wire(&alsa_u16_be, &mut wire16), 8);
        assert_eq!(wire16, vec![0x40, 0x30, 0x20, 0x10, 0xD0, 0xC0, 0xB0, 0xA0]);

        // DSD64 in DSD_U16_LE ([b1, b0] per 16-bit LE word)
        let spec16le =
            NegotiatedStreamSpec::from_alsa(SND_PCM_FORMAT_DSD_U16_LE, 176_400, 2).unwrap();
        let alsa_u16_le = [0x20, 0x10, 0xB0, 0xA0, 0x40, 0x30, 0xD0, 0xC0];
        let mut wire16le = Vec::new();
        assert_eq!(spec16le.convert_alsa_to_wire(&alsa_u16_le, &mut wire16le), 8);
        assert_eq!(wire16le, vec![0x40, 0x30, 0x20, 0x10, 0xD0, 0xC0, 0xB0, 0xA0]);
    }

    #[test]
    fn test_samples_to_ns_no_overflow_or_drift() {
        // 10 hours at 768 kHz = 27,648,000,000 samples = exactly 36,000,000,000,000 ns
        let samples = 768_000u64 * 36_000;
        assert_eq!(samples_to_ns(samples, 768_000), 36_000_000_000_000);
    }
}
