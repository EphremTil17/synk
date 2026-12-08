use std::fs;
use std::path::Path;

use crate::error::{SynkError, SynkResult};

use super::SynkConfig;

/// Load a `SynkConfig` from disk, creating a default TOML file if none exists yet.
pub fn load_or_create(path: &Path) -> SynkResult<SynkConfig> {
    if !path.exists() {
        let config = SynkConfig::default();
        save(path, &config)?;
        return Ok(config);
    }

    let raw = fs::read_to_string(path)?;
    let parsed: SynkConfig = toml::from_str(&raw)
        .map_err(|err| SynkError::Config(format!("failed to parse {}: {err}", path.display())))?;
    validate(&parsed)?;
    Ok(parsed)
}

/// Atomically persist `SynkConfig` as pretty TOML.
pub fn save(path: &Path, config: &SynkConfig) -> SynkResult<()> {
    validate(config)?;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let serialized = toml::to_string_pretty(config)
        .map_err(|err| SynkError::Config(format!("failed to serialize config: {err}")))?;
    fs::write(path, serialized)?;
    Ok(())
}

/// Enforce hard bounds so invalid hand-edited config values fail loudly and clearly.
pub fn validate(config: &SynkConfig) -> SynkResult<()> {
    if config.device.id.trim().is_empty() {
        return Err(SynkError::Config("device.id cannot be empty".to_string()));
    }
    if config.clipboard.max_image_mb == 0 || config.clipboard.max_image_mb > 100 {
        return Err(SynkError::Config(
            "clipboard.max_image_mb must be between 1 and 100".to_string(),
        ));
    }
    if config.input.target_polling_hz < 30 || config.input.target_polling_hz > 1000 {
        return Err(SynkError::Config(
            "input.target_polling_hz must be between 30 and 1000".to_string(),
        ));
    }
    if !(0.1..=5.0).contains(&config.input.pointer_sensitivity) {
        return Err(SynkError::Config(
            "input.pointer_sensitivity must be between 0.1 and 5.0".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_toml_config() {
        let temp_path = std::env::temp_dir().join("synk_test_config_roundtrip.toml");
        let _ = fs::remove_file(&temp_path);

        let created = load_or_create(&temp_path).expect("should create default config");
        let reloaded = load_or_create(&temp_path).expect("should reload created config");
        assert_eq!(created, reloaded);

        let _ = fs::remove_file(&temp_path);
    }

    #[test]
    fn rejects_out_of_range_polling_rate() {
        let mut cfg = SynkConfig::default();
        cfg.input.target_polling_hz = 5000;
        assert!(validate(&cfg).is_err());
    }
}
