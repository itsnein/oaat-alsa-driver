pub mod config;
pub mod convert;
pub mod registry;
pub mod sender;

#[cfg(target_os = "linux")]
pub mod alsa_ffi;

use std::fs::OpenOptions;
use std::sync::{Mutex, OnceLock};

use crate::config::DriverConfig;

static LOG_INIT: OnceLock<()> = OnceLock::new();

pub fn init_logging() {
    LOG_INIT.get_or_init(|| {
        let cfg = DriverConfig::load();
        let default_spec = match cfg.log_level.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(lvl) if lvl.contains('=') => lvl.to_string(),
            Some(lvl) => format!("oaat_alsa_driver={lvl},asound_module_pcm_oaat={lvl},oaat=warn"),
            None => "oaat_alsa_driver=info,asound_module_pcm_oaat=info,oaat=warn".to_string(),
        };
        let filter = tracing_subscriber::EnvFilter::try_from_env("OAAT_DRIVER_LOG_LEVEL")
            .or_else(|_| tracing_subscriber::EnvFilter::try_from_default_env())
            .unwrap_or_else(|_| default_spec.into());

        if let Some(ref log_path) = cfg.log_file
            && let Ok(file) = OpenOptions::new().create(true).append(true).open(log_path)
        {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .try_init();
            return;
        }

        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .try_init();
    });
}
