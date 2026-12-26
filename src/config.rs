use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_PATHS: &[&str] = &[
    "/etc/oaat-alsa-driver.toml",
    "/usr/local/etc/oaat-alsa-driver.toml",
    "/musicapps/celmusper/etc/oaat_driver.toml",
    "/musicapps/custom/oaat/oaat_driver.toml",
    "/celmusper/etc.default/oaat_driver.toml",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DriverConfig {
    /// Controller name reported to remote OAAT endpoints.
    pub controller_name: String,
    /// UDP port bound by the controller's PTP-style ClockResponder (`0` = ephemeral OS-assigned port, default `9742`).
    pub clock_port: u16,
    /// Automatically discover `_oaat._tcp.local.` endpoints on the LAN via mDNS.
    pub auto_discover: bool,
    /// Exclude endpoints running on this host's own IPv4 addresses (prevents loopback to a local receiver).
    pub exclude_local: bool,
    /// Lead time in milliseconds between sending packet 0 and its scheduled PTS on the endpoint.
    pub play_delay_ms: u64,
    /// XOR Forward Error Correction group size (0 = disabled [default, wired LAN],
    /// 2..=16 = 1 parity packet per N data packets; e.g. 16 = 6.25%, 8 = 12.5%, 4 = 25% Wi-Fi).
    /// Overridable via `OAAT_FEC_GROUP_SIZE`.
    pub fec_group_size: u8,
    /// Maximum PCM bit depth advertised to ALSA / Roon (`24` or `32`, default `32`).
    /// Setting `24` omits `S32_LE` so hosts negotiate packed 3-byte `PCM_S24LE` (-25% wire traffic)
    /// while remaining bit-perfect for all 16/24-bit PCM and keeping Native DSD unaffected.
    /// Overridable via `OAAT_MAX_PCM_BITS`.
    pub max_pcm_bits: u8,
    /// Optional log file path for driver diagnostics (can also be overridden via `OAAT_DRIVER_LOG`).
    pub log_file: Option<String>,
    /// Optional log level filter (e.g. `"info"`, `"debug"`, `"warn"`; overridden by `OAAT_DRIVER_LOG_LEVEL` / `RUST_LOG`).
    pub log_level: Option<String>,
    /// Optional static/pinned endpoints (registered immediately even before mDNS responses arrive).
    pub targets: Vec<TargetEndpointConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetEndpointConfig {
    /// Friendly name shown in ALSA / Roon Audio Settings (e.g., "Living Room DAC").
    pub name: String,
    /// `IP:port` of the OAAT endpoint (default `tune-bridge` port is `9740`).
    pub addr: SocketAddr,
    /// Optional short ALSA card ID suffix (ASCII alphanumeric, max 9 chars, e.g. "DAC1").
    pub id: Option<String>,
}

impl Default for DriverConfig {
    fn default() -> Self {
        let host = hostname::get()
            .ok()
            .and_then(|h| h.into_string().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Linux".to_string());
        Self {
            controller_name: format!("{host} (OAAT ALSA)"),
            clock_port: oaat_core::DEFAULT_CLOCK_PORT,
            auto_discover: true,
            exclude_local: true,
            play_delay_ms: 250,
            fec_group_size: 0,
            max_pcm_bits: 32,
            log_file: None,
            log_level: None,
            targets: Vec::new(),
        }
    }
}

impl DriverConfig {
    pub fn sanitize(&mut self) {
        if self.fec_group_size == 1 || self.fec_group_size > 16 {
            self.fec_group_size = 0;
        }
        self.max_pcm_bits = match self.max_pcm_bits {
            24 => 24,
            _ => 32,
        };
        self.play_delay_ms = self.play_delay_ms.clamp(50, 2000);
    }

    pub fn apply_env_overrides(&mut self) {
        if let Ok(env_fec) = std::env::var("OAAT_FEC_GROUP_SIZE")
            && let Ok(v) = env_fec.trim().parse::<u8>()
        {
            self.fec_group_size = v;
        }
        if let Ok(env_bits) = std::env::var("OAAT_MAX_PCM_BITS")
            && let Ok(v) = env_bits.trim().parse::<u8>()
        {
            self.max_pcm_bits = v;
        }
        if let Ok(env_log) = std::env::var("OAAT_DRIVER_LOG")
            && !env_log.is_empty()
        {
            self.log_file = Some(env_log);
        }
        if let Ok(env_lvl) = std::env::var("OAAT_DRIVER_LOG_LEVEL")
            && !env_lvl.is_empty()
        {
            self.log_level = Some(env_lvl);
        }
        self.sanitize();
    }

    pub fn load() -> Self {
        if let Ok(env_path) = std::env::var("OAAT_DRIVER_CONFIG") {
            let p = PathBuf::from(env_path);
            if p.is_file()
                && let Ok(cfg) = Self::load_from_path(&p)
            {
                return cfg;
            }
        }
        for candidate in DEFAULT_CONFIG_PATHS {
            let p = Path::new(candidate);
            if p.is_file()
                && let Ok(cfg) = Self::load_from_path(p)
            {
                return cfg;
            }
        }
        let mut cfg = Self::default();
        cfg.apply_env_overrides();
        cfg
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .map_err(|e| format!("failed parsing {}: {e}", path.display()))?;
        cfg.apply_env_overrides();
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_sanitization() {
        let mut cfg = DriverConfig::default();
        assert_eq!(cfg.fec_group_size, 0);
        assert_eq!(cfg.max_pcm_bits, 32);

        // Valid FEC values stay intact; invalid (1, >16) reset to 0
        for valid in [0u8, 2, 4, 8, 16] {
            cfg.fec_group_size = valid;
            cfg.sanitize();
            assert_eq!(cfg.fec_group_size, valid);
        }
        for invalid in [1u8, 17, 255] {
            cfg.fec_group_size = invalid;
            cfg.sanitize();
            assert_eq!(cfg.fec_group_size, 0);
        }

        // max_pcm_bits accepts 24 or 32; anything else defaults to 32
        cfg.max_pcm_bits = 24;
        cfg.sanitize();
        assert_eq!(cfg.max_pcm_bits, 24);
        for other in [0u8, 16, 32, 64] {
            cfg.max_pcm_bits = other;
            cfg.sanitize();
            assert_eq!(cfg.max_pcm_bits, 32);
        }
    }

    #[test]
    fn toml_parses_fec_and_max_pcm_bits() {
        let mut cfg: DriverConfig = toml::from_str(
            r#"
            fec_group_size = 16
            max_pcm_bits = 24
            play_delay_ms = 200
            "#,
        )
        .unwrap();
        cfg.sanitize();
        assert_eq!(cfg.fec_group_size, 16);
        assert_eq!(cfg.max_pcm_bits, 24);
        assert_eq!(cfg.play_delay_ms, 200);
    }
}
