use crate::types::{AppConfig, AppResult};
use std::path::PathBuf;

pub fn load_config() -> AppConfig {
    AppConfig::default()
}

pub fn save_config(_config: &AppConfig) -> AppResult<()> {
    Ok(())
}

pub fn detect_vrc_screenshot_dir(_config: &AppConfig) -> Option<PathBuf> {
    None
}
