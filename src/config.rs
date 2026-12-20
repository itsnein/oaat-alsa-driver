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
    /// XOR Forward Error Correction group size (0 = disabled, 2..=16 = 1 parity packet per N data packets).
    pub fec_group_size: u8,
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
            fec_group_size: 4,
            log_file: std::env::var("OAAT_DRIVER_LOG").ok().filter(|s| !s.is_empty()),
            log_level: std::env::var("OAAT_DRIVER_LOG_LEVEL")
                .ok()
                .filter(|s| !s.is_empty()),
            targets: Vec::new(),
        }
    }
}

impl DriverConfig {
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
        Self::default()
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
        let mut cfg: Self = toml::from_str(&raw)
            .map_err(|e| format!("failed parsing {}: {e}", path.display()))?;
        if cfg.fec_group_size == 1 || cfg.fec_group_size > 16 {
            cfg.fec_group_size = if cfg.fec_group_size == 0 { 0 } else { 4 };
        }
        cfg.play_delay_ms = cfg.play_delay_ms.clamp(50, 2000);
        if let Ok(env_log) = std::env::var("OAAT_DRIVER_LOG")
            && !env_log.is_empty()
        {
            cfg.log_file = Some(env_log);
        }
        if let Ok(env_lvl) = std::env::var("OAAT_DRIVER_LOG_LEVEL")
            && !env_lvl.is_empty()
        {
            cfg.log_level = Some(env_lvl);
        }
        Ok(cfg)
    }
}
