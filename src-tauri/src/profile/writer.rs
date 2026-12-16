use anyhow::Result;
use chrono::Utc;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use tracing::{debug, info, warn};

use super::types::{FilamentProfile, ProfileMetadata};

/// Write a filament profile to disk atomically.
///
/// Uses a temporary file in the same directory as `target_path`, writes
/// the JSON content, then atomically renames the temp file to the target.
/// This guarantees that an interrupted write never leaves a partial file.
pub fn write_profile_atomic(profile: &FilamentProfile, target_path: &Path) -> Result<()> {
    let json = profile.to_json_4space()?;

    let parent = target_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Target path has no parent directory: {:?}", target_path))?;

    // Ensure the parent directory exists
    std::fs::create_dir_all(parent)?;

    // Create temp file in the same directory (same filesystem for atomic rename)
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(json.as_bytes())?;
    temp.flush()?;

    // Atomic rename
    temp.persist(target_path)?;

    info!("Wrote profile to {:?}", target_path);
    Ok(())
}

/// Write profile metadata (.info file) to disk atomically.
///
/// Same atomic-write pattern: temp file in same directory, then rename.
pub fn write_profile_metadata_atomic(metadata: &ProfileMetadata, target_path: &Path) -> Result<()> {
    let content = metadata.to_info_string();

    let parent = target_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Target path has no parent directory: {:?}", target_path))?;

    std::fs::create_dir_all(parent)?;

    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(content.as_bytes())?;
    temp.flush()?;

    temp.persist(target_path)?;

    info!("Wrote profile metadata to {:?}", target_path);
    Ok(())
}

/// Write a profile and its companion metadata file atomically.
///
/// The metadata file path is derived from `json_path` by changing the
/// extension to `.info`. The JSON is written first. If the metadata write
/// then fails, the JSON is kept (a valid profile with stale metadata is
/// better than no profile) but the failure is returned as an error: the
/// `.info` decides whether Bambu Studio uploads the preset, so callers must
/// not report success, or record the preset as written new, without it.
pub fn write_profile_with_metadata(
    profile: &FilamentProfile,
    json_path: &Path,
    metadata: &ProfileMetadata,
) -> Result<()> {
    // Write the profile JSON first
    write_profile_atomic(profile, json_path)?;

    let info_path = json_path.with_extension("info");
    write_profile_metadata_atomic(metadata, &info_path).map_err(|e| {
        warn!(
            "Failed to write metadata to {:?}: {}. Profile JSON was written.",
            info_path, e
        );
        e.context(format!(
            "profile JSON was written, but its .info could not be ({})",
            info_path.display()
        ))
    })
}

/// Create a timestamped backup of a profile before modification.
/// Returns the backup path on success.
///
/// The backup is stored in a `.backups` subdirectory alongside the profile.
/// Example: `/path/to/profile.json` -> `/path/to/.backups/profile_20260101_120000.json`
pub fn backup_profile(profile_path: &Path) -> Result<PathBuf> {
    let timestamp = Utc::now().format("%Y%m%d_%H%M%S");
    let stem = profile_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("Invalid profile path: {:?}", profile_path))?;

    // Create .backups directory alongside profile
    let backup_dir = profile_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("No parent directory for: {:?}", profile_path))?
        .join(".backups");
    std::fs::create_dir_all(&backup_dir)?;

    // Two backups can be made within a second; neither replaces the other.
    // The later one sorts last, which is how the newest is found.
    let mut original = std::fs::File::open(profile_path)?;
    let mut n = 1;
    let (backup_path, mut copy) = loop {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!("_{n:02}")
        };
        let path = backup_dir.join(format!("{stem}_{timestamp}{suffix}.json"));
        match std::fs::File::create_new(&path) {
            Ok(file) => break (path, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e.into()),
        }
    };
    if let Err(e) = std::io::copy(&mut original, &mut copy) {
        let _ = std::fs::remove_file(&backup_path);
        return Err(e.into());
    }

    info!("Created backup at {:?}", backup_path);
    Ok(backup_path)
}

/// Whether the file `name` is one [`backup_profile`] made of the preset
/// `stem`: "Red_Fast" starts like "Red" and is another preset.
pub fn is_backup_of(stem: &str, name: &str) -> bool {
    let rest = name.strip_prefix(stem).and_then(|n| n.strip_prefix('_'));
    let Some(time) = rest.and_then(|n| n.strip_suffix(".json")) else {
        return false;
    };
    let parts: Vec<&str> = time.split('_').collect();
    let digits = |p: &&str| p.bytes().all(|b| b.is_ascii_digit());
    matches!(parts.as_slice(), [day, time] | [day, time, _] if day.len() == 8 && time.len() == 6)
        && parts.iter().all(digits)
}

/// Restore a profile from a backup file.
///
/// Reads the backup profile and writes it to the target profile path. A
/// revert is an edit, so it goes through `sync::write_profile_edit`, which
/// marks the preset for upload. That covers the history revert, the agent's
/// `bm_rollback` and its auto-restore after a rejected write. The outcome is
/// returned for the caller to pass to `history::ledger::note_new_preset_write`.
pub fn restore_from_backup(
    backup_path: &Path,
    profile_path: &Path,
) -> Result<super::sync::NewPresetWrite> {
    let backup_profile = super::reader::read_profile(backup_path)?;
    let outcome = super::sync::write_profile_edit(&backup_profile, profile_path)?;
    info!("Restored profile from {:?}", backup_path);
    Ok(outcome)
}

/// Moves a preset out of its folder into the same `.backups` folder
/// [`backup_profile`] uses: the JSON is copied there first, its `.info`
/// beside it, and only then are the originals removed. Returns the JSON's
/// backup path.
///
/// Fails, with the preset still in place, when the backup can't be made or
/// the JSON can't be removed. A `.info` left behind after the JSON is gone
/// is only logged: without its JSON, Bambu Studio has no preset to show.
pub fn retire_profile(profile_path: &Path) -> Result<PathBuf> {
    let backup = backup_profile(profile_path)?;
    let info = profile_path.with_extension("info");
    let had_info = info.is_file();
    if had_info {
        std::fs::copy(&info, backup.with_extension("info"))?;
    }
    std::fs::remove_file(profile_path)
        .map_err(|e| anyhow::anyhow!("couldn't remove {}: {e}", profile_path.display()))?;
    if had_info {
        if let Err(e) = std::fs::remove_file(&info) {
            warn!("Removed {:?} but not its .info: {}", profile_path, e);
        }
    }
    info!("Retired profile {:?} to {:?}", profile_path, backup);
    Ok(backup)
}

/// Takes a filament name out of BambuStudio.conf's "filaments" array, the
/// reverse of [`register_filament_in_conf`]. A missing conf, or a name it
/// doesn't list, is not an error.
pub fn unregister_filament_in_conf(config_root: &Path, profile_name: &str) -> Result<()> {
    let conf_path = config_root.join("BambuStudio.conf");
    if !conf_path.exists() {
        return Ok(());
    }
    let content = std::fs::read_to_string(&conf_path)?;
    let mut conf: serde_json::Value = serde_json::from_str(strip_md5_checksum(&content))
        .map_err(|e| anyhow::anyhow!("Failed to parse BambuStudio.conf as JSON: {}", e))?;
    let Some(filaments) = conf
        .get_mut("filaments")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return Ok(());
    };
    let before = filaments.len();
    filaments.retain(|v| v.as_str() != Some(profile_name));
    if filaments.len() == before {
        return Ok(());
    }
    write_conf(config_root, &conf_path, &conf)?;
    info!(
        "Unregistered profile '{}' from BambuStudio.conf filaments section",
        profile_name
    );
    Ok(())
}

/// Writes `conf` to `conf_path` atomically, as Bambu Studio writes it (with
/// its MD5 line on Windows).
fn write_conf(config_root: &Path, conf_path: &Path, conf: &serde_json::Value) -> Result<()> {
    // serde_json::to_string_pretty uses 2-space indentation
    let output = serde_json::to_string_pretty(conf)?;
    let mut temp = NamedTempFile::new_in(config_root)?;
    temp.write_all(output.as_bytes())?;
    temp.write_all(b"\n")?;

    // On Windows, BambuStudio expects an MD5 checksum appended after the JSON
    #[cfg(target_os = "windows")]
    {
        let md5_line = compute_md5_checksum_line(&output);
        temp.write_all(md5_line.as_bytes())?;
    }

    temp.flush()?;
    temp.persist(conf_path)?;
    Ok(())
}

/// Register a filament profile name in BambuStudio.conf's "filaments" array.
///
/// BambuStudio.conf is a JSON file that contains a "filaments" section which is
/// a JSON array of filament preset names (file stems without .json extension).
/// When a profile is added to this array, Bambu Studio will show it as
/// visible/available in the filament selection UI.
///
/// This function:
/// 1. Reads BambuStudio.conf
/// 2. Strips any trailing MD5 checksum line (Windows format)
/// 3. Adds the profile name to the "filaments" array if not already present
/// 4. Writes the file back with proper formatting
///
/// If BambuStudio.conf doesn't exist or can't be parsed, this is a non-fatal
/// warning (the profile file itself is already installed and BS will discover it
/// on next full rescan).
pub fn register_filament_in_conf(config_root: &Path, profile_name: &str) -> Result<()> {
    let conf_path = config_root.join("BambuStudio.conf");

    if !conf_path.exists() {
        warn!(
            "BambuStudio.conf not found at {:?}, skipping filament registration",
            conf_path
        );
        return Ok(());
    }

    // Read the conf file
    let content = std::fs::read_to_string(&conf_path)?;

    // BambuStudio on Windows appends an MD5 checksum line after the JSON.
    // We need to strip it before parsing.
    let json_content = strip_md5_checksum(&content);

    // Parse as JSON
    let mut conf: serde_json::Value = serde_json::from_str(json_content)
        .map_err(|e| anyhow::anyhow!("Failed to parse BambuStudio.conf as JSON: {}", e))?;

    // Get or create the "filaments" array
    let filaments = conf
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("BambuStudio.conf root is not a JSON object"))?
        .entry("filaments")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));

    let filaments_arr = filaments
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("BambuStudio.conf 'filaments' section is not an array"))?;

    // Check if the profile name is already registered
    let name_value = serde_json::Value::String(profile_name.to_string());
    if filaments_arr.contains(&name_value) {
        debug!(
            "Profile '{}' already registered in BambuStudio.conf filaments section",
            profile_name
        );
        return Ok(());
    }

    // Add the profile name to the filaments array
    filaments_arr.push(name_value);
    info!(
        "Registered profile '{}' in BambuStudio.conf filaments section",
        profile_name
    );

    // Safety net: keep a one-time `.conf.bak` alongside the conf so users can
    // recover if a future write ever corrupts it. Only created if missing.
    let backup_path = conf_path.with_extension("conf.bak");
    if !backup_path.exists() {
        if let Err(e) = std::fs::copy(&conf_path, &backup_path) {
            warn!("Failed to create BambuStudio.conf.bak safety backup: {}", e);
        }
    }

    // Write back atomically.
    write_conf(config_root, &conf_path, &conf)?;

    info!("Updated BambuStudio.conf at {:?}", conf_path);
    Ok(())
}

/// Strip the MD5 checksum comment line that BambuStudio appends on Windows.
///
/// Bambu Studio writes this line under `#ifdef WIN32` only (see
/// `AppConfig::save` in the Bambu Studio source), so on macOS and Linux the
/// conf is plain JSON and this is a no-op. It is still applied on every
/// platform because a config file may have been copied across machines.
///
/// The checksum line starts with `# MD5 checksum ` and appears on its own
/// line after the JSON. Using `rfind('}')` was unsafe: any `}` inside a
/// filament name or URL would truncate the JSON. This version scans lines
/// and cuts before the first checksum line, preserving the entire JSON.
pub fn strip_md5_checksum(content: &str) -> &str {
    // Scan for a line that starts with the marker (only whitespace before it
    // on that line). Iterating over line boundaries avoids false positives
    // when the marker text appears inside a JSON string.
    const MARKER: &str = "# MD5 checksum";
    let bytes = content.as_bytes();
    let mut line_start = 0usize;
    for i in 0..=bytes.len() {
        let at_line_break = i == bytes.len() || bytes[i] == b'\n';
        if !at_line_break {
            continue;
        }
        let line = &content[line_start..i];
        if line.trim_start().starts_with(MARKER) {
            // Cut before the newline that begins this line (if any).
            let cut = if line_start > 0 {
                line_start - 1
            } else {
                line_start
            };
            return &content[..cut];
        }
        line_start = i + 1;
    }
    content
}

/// Compute the MD5 checksum line that BambuStudio expects on Windows.
#[cfg(target_os = "windows")]
fn compute_md5_checksum_line(json_content: &str) -> String {
    let digest = md5::compute(json_content.as_bytes());
    format!("# MD5 checksum {:X}\n", digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_profile_file(dir: &Path, name: &str) -> PathBuf {
        let profile_path = dir.join(name);
        std::fs::write(
            &profile_path,
            r#"{"filament_id": "test123", "name": "Test PLA"}"#,
        )
        .unwrap();
        profile_path
    }

    #[test]
    fn test_backup_profile_creates_backup() {
        let dir = TempDir::new().unwrap();
        let profile_path = create_test_profile_file(dir.path(), "my_profile.json");

        let backup_path = backup_profile(&profile_path).unwrap();

        // Verify backup file exists
        assert!(backup_path.exists());

        // Verify backup is in .backups directory
        assert!(backup_path.to_str().unwrap().contains(".backups"));

        // Verify backup filename contains original stem
        let backup_name = backup_path.file_name().unwrap().to_str().unwrap();
        assert!(backup_name.starts_with("my_profile_"));
        assert!(backup_name.ends_with(".json"));

        // Verify backup content matches original
        let original = std::fs::read_to_string(&profile_path).unwrap();
        let backup = std::fs::read_to_string(&backup_path).unwrap();
        assert_eq!(original, backup);
    }

    #[test]
    fn backups_made_at_the_same_moment_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Preset.json");
        let mut made = Vec::new();
        for text in ["one", "two", "three"] {
            std::fs::write(&path, text).unwrap();
            made.push(backup_profile(&path).unwrap());
        }
        let kept: Vec<_> = made
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect();
        assert_eq!(kept, ["one", "two", "three"]);
        assert!(made.is_sorted(), "{made:?}");
        for backup in &made {
            let name = backup.file_name().unwrap().to_str().unwrap();
            assert!(is_backup_of("Preset", name), "{name}");
            assert!(!is_backup_of("Pre", name));
        }
        assert!(!is_backup_of("Red", "Red_Fast_20251216_120000.json"));
        assert!(!is_backup_of("Red", "Red_2_20251216_120000.json"));
    }

    #[test]
    fn test_backup_profile_creates_backups_dir() {
        let dir = TempDir::new().unwrap();
        let profile_path = create_test_profile_file(dir.path(), "profile.json");

        let backups_dir = dir.path().join(".backups");
        assert!(!backups_dir.exists());

        backup_profile(&profile_path).unwrap();

        assert!(backups_dir.exists());
        assert!(backups_dir.is_dir());
    }

    #[test]
    fn test_restore_from_backup() {
        let dir = TempDir::new().unwrap();
        let profile_path = create_test_profile_file(dir.path(), "profile.json");

        // Create backup
        let backup_path = backup_profile(&profile_path).unwrap();

        // Modify original
        std::fs::write(
            &profile_path,
            r#"{"filament_id": "modified", "name": "Modified PLA"}"#,
        )
        .unwrap();

        // Restore from backup
        restore_from_backup(&backup_path, &profile_path).unwrap();

        // Verify restored content matches backup
        let restored = std::fs::read_to_string(&profile_path).unwrap();
        assert!(restored.contains("test123"));
    }

    #[test]
    fn test_strip_md5_checksum_removes_trailing_line() {
        let input = "{\n  \"filaments\": []\n}\n# MD5 checksum abcdef0123456789\n";
        let stripped = strip_md5_checksum(input);
        assert!(stripped.ends_with("}"));
        assert!(!stripped.contains("MD5"));
        // Must be valid JSON after stripping.
        let _: serde_json::Value = serde_json::from_str(stripped).unwrap();
    }

    #[test]
    fn test_strip_md5_checksum_preserves_braces_in_strings() {
        // A filament name containing "}" must not confuse the stripper.
        let input = "{\n  \"filaments\": [\"PLA }experimental\"]\n}\n# MD5 checksum deadbeef\n";
        let stripped = strip_md5_checksum(input);
        let parsed: serde_json::Value = serde_json::from_str(stripped).unwrap();
        assert_eq!(parsed["filaments"][0], "PLA }experimental");
    }

    #[test]
    fn test_strip_md5_checksum_noop_when_absent() {
        let input = "{\n  \"filaments\": [\"PLA\"]\n}";
        assert_eq!(strip_md5_checksum(input), input);
    }

    #[test]
    fn test_strip_md5_checksum_ignores_marker_inside_json() {
        // If the marker appears mid-string it should be ignored (not at line-start).
        let input = "{\n  \"notes\": \"# MD5 checksum inside string\"\n}\n# MD5 checksum realone\n";
        let stripped = strip_md5_checksum(input);
        // The real MD5 line should be gone, but the JSON must still parse.
        let parsed: serde_json::Value = serde_json::from_str(stripped).unwrap();
        assert_eq!(parsed["notes"], "# MD5 checksum inside string");
    }

    #[test]
    fn test_register_filament_in_conf_roundtrip() {
        let dir = TempDir::new().unwrap();
        let conf_path = dir.path().join("BambuStudio.conf");
        let original = "{\n  \"filaments\": [\"Existing PLA\"]\n}\n";
        std::fs::write(&conf_path, original).unwrap();

        register_filament_in_conf(dir.path(), "New Filament").unwrap();

        // Backup file should now exist.
        assert!(dir.path().join("BambuStudio.conf.bak").exists());

        // Re-read and verify the JSON portion.
        let content = std::fs::read_to_string(&conf_path).unwrap();
        let json_slice = strip_md5_checksum(&content);
        let parsed: serde_json::Value = serde_json::from_str(json_slice).unwrap();
        let names: Vec<String> = parsed["filaments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"Existing PLA".to_string()));
        assert!(names.contains(&"New Filament".to_string()));
    }

    #[test]
    fn test_register_filament_in_conf_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let conf_path = dir.path().join("BambuStudio.conf");
        std::fs::write(&conf_path, "{\n  \"filaments\": []\n}\n").unwrap();

        register_filament_in_conf(dir.path(), "Same Name").unwrap();
        register_filament_in_conf(dir.path(), "Same Name").unwrap();

        let content = std::fs::read_to_string(&conf_path).unwrap();
        let json_slice = strip_md5_checksum(&content);
        let parsed: serde_json::Value = serde_json::from_str(json_slice).unwrap();
        assert_eq!(parsed["filaments"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn restore_from_backup_marks_the_preset_for_upload() {
        let dir = TempDir::new().unwrap();
        let base = dir
            .path()
            .join("user")
            .join("1881310893")
            .join("filament")
            .join("base");
        std::fs::create_dir_all(&base).unwrap();
        let profile_path = create_test_profile_file(&base, "profile.json");
        let synced = ProfileMetadata {
            sync_info: String::new(),
            user_id: "1881310893".into(),
            setting_id: "PFUS0123456789abcd".into(),
            base_id: String::new(),
            updated_time: 1_700_000_000,
        };
        write_profile_metadata_atomic(&synced, &profile_path.with_extension("info")).unwrap();
        let backup_path = backup_profile(&profile_path).unwrap();

        restore_from_backup(&backup_path, &profile_path).unwrap();

        let meta = crate::profile::reader::read_profile_metadata(&profile_path)
            .unwrap()
            .unwrap();
        assert_eq!(
            meta.sync_info, "update",
            "a revert is an edit Bambu Studio must push"
        );
        assert_eq!(meta.setting_id, "PFUS0123456789abcd");
    }

    #[test]
    fn unregistering_a_filament_takes_only_its_name_out_of_the_conf() {
        let dir = TempDir::new().unwrap();
        let conf_path = dir.path().join("BambuStudio.conf");
        std::fs::write(
            &conf_path,
            "{\n  \"filaments\": [\"Keep\", \"Gone\"],\n  \"app\": {\"x\": \"1\"}\n}\n",
        )
        .unwrap();
        unregister_filament_in_conf(dir.path(), "Gone").unwrap();
        unregister_filament_in_conf(dir.path(), "Never there").unwrap();
        let content = std::fs::read_to_string(&conf_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(strip_md5_checksum(&content)).unwrap();
        assert_eq!(parsed["filaments"], serde_json::json!(["Keep"]));
        assert_eq!(parsed["app"]["x"], serde_json::json!("1"));
        // No conf at all is not an error.
        unregister_filament_in_conf(&dir.path().join("nowhere"), "Gone").unwrap();
    }

    #[test]
    fn retiring_a_preset_moves_its_json_and_info_into_backups() {
        let dir = TempDir::new().unwrap();
        let profile_path = create_test_profile_file(dir.path(), "Copy.json");
        let info = profile_path.with_extension("info");
        std::fs::write(&info, "sync_info = \nuser_id = 1\n").unwrap();
        let json_before = std::fs::read_to_string(&profile_path).unwrap();

        let backup = retire_profile(&profile_path).unwrap();

        assert!(!profile_path.exists() && !info.exists());
        assert_eq!(backup.parent().unwrap(), dir.path().join(".backups"));
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), json_before);
        assert_eq!(
            std::fs::read_to_string(backup.with_extension("info")).unwrap(),
            "sync_info = \nuser_id = 1\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn retiring_a_preset_that_cant_be_removed_fails_and_keeps_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let folder = dir.path().join("base");
        std::fs::create_dir_all(folder.join(".backups")).unwrap();
        let profile_path = create_test_profile_file(&folder, "Copy.json");
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = retire_profile(&profile_path);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        assert!(profile_path.is_file(), "the preset is still there");
    }
}
