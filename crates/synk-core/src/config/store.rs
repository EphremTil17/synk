use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use tracing::warn;

use crate::error::{SynkError, SynkResult};
use crate::fsutil::write_atomic;

use super::SynkConfig;

/// Longest `device.id` and `device.name` the discovery beacon carries.
const MAX_ID_BYTES: usize = 64;
const MAX_NAME_BYTES: usize = 64;

/// Largest `clipboard.max_image_mb`, derived from `sanitize::MAX_CLIPBOARD_IMAGE_BYTES`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the megabyte limit is 32, which fits u32"
)]
const MAX_IMAGE_MB_LIMIT: u32 = (crate::sanitize::MAX_CLIPBOARD_IMAGE_BYTES >> 20) as u32;

/// Load a `SynkConfig` from disk, creating a default TOML file if none exists yet.
///
/// A file that cannot be read as valid configuration is renamed to `<name>.corrupt` (replacing
/// an older one) and replaced with defaults, so a damaged file never stops the app from starting.
/// Whatever the damage, the `device.id` (and `device.name`) the file still spells out validly is
/// kept, so a paired phone keeps recognising this PC; a file without a `device.id` is rewritten so
/// the generated one persists.
pub fn load_or_create(path: &Path) -> SynkResult<SynkConfig> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return write_defaults(path, None, None),
        Err(err) => return Err(err.into()),
    };

    let (config, has_id) = match parse(&bytes) {
        Ok(parsed) => parsed,
        Err(err) => return reset(path, &err, salvage_identity(&bytes)),
    };
    match validate(&config) {
        Ok(()) => {
            // The generated id only has to persist eventually; a read-only file must still load.
            if !has_id {
                if let Err(err) = save(path, &config) {
                    warn!(
                        "could not save the generated device id to {}: {err}",
                        path.display()
                    );
                }
            }
            Ok(config)
        }
        Err(err) => {
            let identity = (
                valid_id(&config.device.id).map(str::to_owned),
                valid_name(&config.device.name).map(str::to_owned),
            );
            reset(path, &err, identity)
        }
    }
}

/// Set the unusable file at `path` aside as `<name>.corrupt` and write defaults in its place.
fn reset(
    path: &Path,
    err: &SynkError,
    (device_id, device_name): (Option<String>, Option<String>),
) -> SynkResult<SynkConfig> {
    let mut corrupt_name: OsString = path.file_name().unwrap_or_default().to_owned();
    corrupt_name.push(".corrupt");
    let corrupt = path.with_file_name(corrupt_name);
    match fs::rename(path, &corrupt) {
        Ok(()) => warn!(
            "config {} is unusable ({err}); kept as {} and reset to defaults",
            path.display(),
            corrupt.display()
        ),
        Err(rename_err) => warn!(
            "config {} is unusable ({err}) and could not be set aside ({rename_err}); resetting to defaults",
            path.display()
        ),
    }
    write_defaults(path, device_id, device_name)
}

fn write_defaults(
    path: &Path,
    device_id: Option<String>,
    device_name: Option<String>,
) -> SynkResult<SynkConfig> {
    let mut config = SynkConfig::default();
    if let Some(id) = device_id {
        config.device.id = id;
    }
    if let Some(name) = device_name {
        config.device.name = name;
    }
    save(path, &config)?;
    Ok(config)
}

/// The `device.id` and `device.name` that the `[device]` section of an unusable file still spells
/// out as plain TOML strings, when they are valid values. Reads the text line by line, so it works
/// for a file that is not valid TOML as well as for one that only fails typed deserialization.
fn salvage_identity(bytes: &[u8]) -> (Option<String>, Option<String>) {
    let (mut id, mut name) = (None, None);
    let mut in_device = false;
    for line in String::from_utf8_lossy(bytes).lines() {
        let line = line.trim();
        if let Some(header) = line.strip_prefix('[') {
            in_device = header
                .split(']')
                .next()
                .is_some_and(|h| h.trim() == "device");
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| in_device) else {
            continue;
        };
        match (key.trim(), toml_string(value)) {
            ("id", Some(v)) => id = valid_id(v).map(str::to_owned).or(id),
            ("name", Some(v)) => name = valid_name(v).map(str::to_owned).or(name),
            _ => {}
        }
    }
    (id, name)
}

/// A `device.id` worth keeping: it must fit the discovery beacon and stay printable.
fn valid_id(id: &str) -> Option<&str> {
    ((1..=MAX_ID_BYTES).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic()))
        .then_some(id)
}

/// A `device.name` worth keeping.
fn valid_name(name: &str) -> Option<&str> {
    (!name.trim().is_empty() && name.len() <= MAX_NAME_BYTES && !name.chars().any(char::is_control))
        .then_some(name)
}

/// The content of a complete one-line TOML string without escapes (`"x"` or `'x'`), optionally
/// followed by a comment.
fn toml_string(value: &str) -> Option<&str> {
    let value = value.trim_start();
    let quote = value.chars().next().filter(|q| matches!(q, '"' | '\''))?;
    let (content, after) = value[1..].split_once(quote)?;
    let after = after.trim();
    (!content.contains('\\') && (after.is_empty() || after.starts_with('#'))).then_some(content)
}

/// Deserialize `bytes`; the flag tells whether the file spelled out `device.id`.
fn parse(bytes: &[u8]) -> SynkResult<(SynkConfig, bool)> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|err| SynkError::Config(format!("not valid UTF-8: {err}")))?;
    let table: toml::Table = raw
        .parse()
        .map_err(|err| SynkError::Config(format!("failed to parse: {err}")))?;
    let has_id = table
        .get("device")
        .and_then(|device| device.get("id"))
        .is_some();
    let config = table
        .try_into()
        .map_err(|err| SynkError::Config(format!("failed to parse: {err}")))?;
    Ok((config, has_id))
}

/// Atomically persist `SynkConfig` as pretty TOML.
pub fn save(path: &Path, config: &SynkConfig) -> SynkResult<()> {
    validate(config)?;
    let serialized = toml::to_string_pretty(config)
        .map_err(|err| SynkError::Config(format!("failed to serialize config: {err}")))?;
    write_atomic(path, serialized.as_bytes())?;
    Ok(())
}

/// Apply `edit` to a copy of `current`, validate and persist the copy, and return it.
///
/// `current` is never touched, so when validation or the write fails the caller's in-memory
/// config stays exactly as it was; the caller swaps in the returned config on success.
pub fn update(
    path: &Path,
    current: &SynkConfig,
    edit: impl FnOnce(&mut SynkConfig),
) -> SynkResult<SynkConfig> {
    let mut next = current.clone();
    edit(&mut next);
    save(path, &next)?;
    Ok(next)
}

/// Enforce hard bounds so invalid hand-edited config values fail loudly and clearly.
pub fn validate(config: &SynkConfig) -> SynkResult<()> {
    if config.device.id.trim().is_empty() {
        return Err(SynkError::Config("device.id cannot be empty".to_string()));
    }
    if !(1..=MAX_IMAGE_MB_LIMIT).contains(&config.clipboard.max_image_mb) {
        return Err(SynkError::Config(format!(
            "clipboard.max_image_mb must be between 1 and {MAX_IMAGE_MB_LIMIT}"
        )));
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
    use crate::config::{FilesConfig, NetworkConfig};
    use std::path::PathBuf;

    /// Fresh per-test directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("synk-config-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn config(&self) -> PathBuf {
            self.0.join("config.toml")
        }

        fn corrupt(&self) -> PathBuf {
            self.0.join("config.toml.corrupt")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn roundtrip_toml_config() {
        let dir = TempDir::new("roundtrip");
        let created = load_or_create(&dir.config()).expect("should create default config");
        let reloaded = load_or_create(&dir.config()).expect("should reload created config");
        assert_eq!(created, reloaded);
        assert!(!dir.corrupt().exists());
    }

    #[test]
    fn garbage_config_is_kept_as_corrupt_and_replaced_by_defaults() {
        for (tag, bytes) in [
            ("garbage", &b"\x00\xff\xfe not toml at all [[["[..]),
            ("truncated", &b"[device]\nid = \"abc"[..]),
            ("wrong-type", &b"[network]\ncontrol_port = \"nope\"\n"[..]),
        ] {
            let dir = TempDir::new(tag);
            fs::write(dir.config(), bytes).unwrap();
            fs::write(dir.corrupt(), b"older corrupt file").unwrap();

            let cfg = load_or_create(&dir.config()).expect("must not fail on a corrupt file");
            assert_eq!(cfg.network, NetworkConfig::default(), "{tag}");
            assert_eq!(
                fs::read(dir.corrupt()).unwrap(),
                bytes,
                "{tag}: bad file is kept"
            );
            let rewritten = load_or_create(&dir.config()).unwrap();
            assert_eq!(rewritten, cfg, "{tag}: defaults were written to disk");
        }
    }

    /// A paired phone knows this PC by `device.id`: it must survive however the file is damaged.
    #[test]
    fn a_damaged_config_keeps_the_device_id_and_name() {
        let id = "0123456789abcdef0123456789abcdef";
        for (tag, text) in [
            // Not valid TOML.
            (
                "syntax",
                format!("[device]\nid = \"{id}\"\nname = \"Desk PC\" # mine\n[[[ broken\n"),
            ),
            // Valid TOML that fails typed deserialization.
            (
                "typed",
                format!("[device]\nid = \"{id}\"\nname = 'Desk PC'\n[input]\npointer_sensitivity = \"1.5\"\n"),
            ),
            (
                "typed-after-other-sections",
                format!("[clipboard]\nreceive_enabled = 1\n[device]\nid = \"{id}\"\nname = \"Desk PC\"\n"),
            ),
        ] {
            let dir = TempDir::new(tag);
            fs::write(dir.config(), &text).unwrap();
            let cfg = load_or_create(&dir.config()).unwrap();
            assert_eq!(cfg.device.id, id, "{tag}");
            assert_eq!(cfg.device.name, "Desk PC", "{tag}");
            assert_eq!(fs::read_to_string(dir.corrupt()).unwrap(), text, "{tag}");
            assert_eq!(load_or_create(&dir.config()).unwrap().device.id, id, "{tag}");
        }
    }

    #[test]
    fn a_validation_failure_keeps_the_parsed_identity_however_it_was_written() {
        let dir = TempDir::new("validation-identity");
        fs::write(
            dir.config(),
            "device.id = \"dotted-id\"\ndevice.name = \"Dotted PC\"\n[clipboard]\nmax_image_mb = 99\n",
        )
        .unwrap();
        let cfg = load_or_create(&dir.config()).unwrap();
        assert_eq!(cfg.device.id, "dotted-id");
        assert_eq!(cfg.device.name, "Dotted PC");
        assert_eq!(cfg.clipboard.max_image_mb, 25);
        assert!(dir.corrupt().exists());
    }

    #[test]
    fn unusable_identity_values_are_not_salvaged() {
        for text in [
            "[device]\nid = \"\"\nname = \"  \"\n[[[",
            "[device]\nid = \"abc\ndef\"\n[[[",
            "[device]\nid = \"cut off\n[[[",
            "[device]\nid = \"has space\"\n[[[",
            "[other]\nid = \"abc123\"\n[[[",
            "id = \"abc123\"\n[[[",
        ] {
            assert_eq!(salvage_identity(text.as_bytes()), (None, None), "{text:?}");
        }
        let (id, _) =
            salvage_identity(format!("[device]\nid = \"{}\"\n", "x".repeat(65)).as_bytes());
        assert_eq!(id, None);
    }

    #[test]
    fn out_of_range_file_is_treated_as_corrupt() {
        let dir = TempDir::new("range");
        let mut cfg = SynkConfig::default();
        cfg.clipboard.max_image_mb = 33;
        let mut raw = toml::to_string_pretty(&cfg).unwrap();
        raw.push('\n');
        fs::write(dir.config(), &raw).unwrap();

        let loaded = load_or_create(&dir.config()).unwrap();
        assert_eq!(loaded.clipboard.max_image_mb, 25);
        assert_eq!(
            loaded.device.id, cfg.device.id,
            "device identity survives a reset"
        );
        assert_eq!(fs::read_to_string(dir.corrupt()).unwrap(), raw);
    }

    #[test]
    fn v0_1_config_with_polling_rate_and_no_files_section_loads() {
        let dir = TempDir::new("v01");
        fs::write(
            dir.config(),
            r#"
[device]
id = "0123456789abcdef0123456789abcdef"
name = "Old PC"

[network]
discovery_port = 41720
control_port = 41721
input_udp_port = 41722

[clipboard]
receive_enabled = false
send_enabled = true
allow_images = true
max_image_mb = 25
otp_auto_clear_secs = 60

[input]
remote_input_enabled = true
target_polling_hz = 240
pointer_sensitivity = 1.5
paste_long_text = true

[logging]
level = "debug"
color = true
show_targets = false
"#,
        )
        .unwrap();

        let cfg = load_or_create(&dir.config()).unwrap();
        assert!(!dir.corrupt().exists());
        assert_eq!(cfg.device.id, "0123456789abcdef0123456789abcdef");
        assert!(!cfg.clipboard.receive_enabled);
        assert_eq!(cfg.input.pointer_sensitivity, 1.5);
        assert!(!cfg.input.type_slower);
        assert_eq!(cfg.files, FilesConfig::default());
        assert!(cfg.files.receive_enabled);
    }

    /// A34 (Decision 25): a file from a version with a size cap on received files still loads,
    /// keeping its other settings.
    #[test]
    fn a_config_with_the_old_file_size_cap_still_loads() {
        let dir = TempDir::new("max-file");
        fs::write(
            dir.config(),
            "[files]\nreceive_enabled = false\nmax_file_mb = 4096\n",
        )
        .unwrap();
        let cfg = load_or_create(&dir.config()).unwrap();
        assert!(!dir.corrupt().exists());
        assert!(!cfg.files.receive_enabled);
    }

    #[test]
    fn sparse_config_fills_missing_sections_and_fields() {
        let dir = TempDir::new("sparse");
        fs::write(dir.config(), "[logging]\nlevel = \"warn\"\n").unwrap();
        let cfg = load_or_create(&dir.config()).unwrap();
        assert_eq!(cfg.logging.level, "warn");
        assert_eq!(cfg.clipboard.max_image_mb, 25);
        assert_ne!(cfg.device.id, "");
        assert!(!dir.corrupt().exists());
        assert_eq!(
            load_or_create(&dir.config()).unwrap().device.id,
            cfg.device.id
        );
    }

    #[test]
    fn image_size_bounds_are_one_to_thirty_two() {
        let mut cfg = SynkConfig::default();
        for bad in [0, 33, 100] {
            cfg.clipboard.max_image_mb = bad;
            assert!(validate(&cfg).is_err(), "{bad} must fail");
        }
        for good in [1, 25, 32] {
            cfg.clipboard.max_image_mb = good;
            assert!(validate(&cfg).is_ok(), "{good} must pass");
        }
    }

    #[test]
    fn failed_update_leaves_current_config_and_file_untouched() {
        let dir = TempDir::new("update");
        let current = load_or_create(&dir.config()).unwrap();
        let before = fs::read(dir.config()).unwrap();

        let err = update(&dir.config(), &current, |c| {
            c.input.pointer_sensitivity = 2.0;
            c.clipboard.max_image_mb = 0;
        });
        assert!(err.is_err());
        assert_eq!(current, load_or_create(&dir.config()).unwrap());
        assert_eq!(fs::read(dir.config()).unwrap(), before);
        assert_eq!(current.input.pointer_sensitivity, 1.0);

        let next = update(&dir.config(), &current, |c| {
            c.input.pointer_sensitivity = 2.0;
        })
        .unwrap();
        assert_eq!(next.input.pointer_sensitivity, 2.0);
        assert_eq!(load_or_create(&dir.config()).unwrap(), next);
    }

    #[test]
    fn save_leaves_no_temp_files_behind() {
        let dir = TempDir::new("atomic");
        let cfg = SynkConfig::default();
        save(&dir.config(), &cfg).unwrap();
        save(&dir.config(), &cfg).unwrap();
        let names: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["config.toml"]);
    }
}
