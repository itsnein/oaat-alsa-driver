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
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "oaat_alsa_driver=info,asound_module_pcm_oaat=info,oaat=warn".into());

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
