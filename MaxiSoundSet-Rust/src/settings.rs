use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(default = "default_hotkeys")]
    pub hotkeys: Vec<HotkeyBinding>,
    pub target: i32,
    pub default_volume: i32,
    pub boost_db: i32,
    pub speed: i32,
    pub intensity: i32,
    pub mode: i32,
    pub profile: i32,
    pub last_profile: i32,
    pub leveling: bool,
    pub treble_smoothing: bool,
    pub eq_bands: [f32; 10],
    pub startup: bool,
    pub startup_active: bool,
    pub was_running: bool,
    pub output_id: String,
    pub source_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_stable_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_stable_id: Option<String>,
    pub auto_route: bool,
    pub last_physical_output_id: String,
    pub debug_log: bool,
    pub english: bool,
    pub app_update_auto_check: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dismissed_app_update_versions: Vec<String>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            hotkeys: default_hotkeys(),
            target: 50,
            default_volume: 50,
            boost_db: 24,
            speed: 1,
            intensity: 1,
            mode: 0,
            profile: 1,
            last_profile: 1,
            leveling: true,
            treble_smoothing: true,
            eq_bands: [0.; 10],
            startup: true,
            startup_active: false,
            was_running: false,
            output_id: String::new(),
            source_id: String::new(),
            output_stable_id: None,
            source_stable_id: None,
            auto_route: true,
            last_physical_output_id: String::new(),
            debug_log: false,
            english: false,
            app_update_auto_check: true,
            dismissed_app_update_versions: Vec::new(),
        }
    }
}

/// A persisted Win32 virtual-key chord. Modifier bits use the MOD_* values from
/// Windows; keeping this independent of UI types makes settings backward compatible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyBinding {
    pub enabled: bool,
    pub modifiers: u32,
    pub virtual_key: u32,
}

pub const HOTKEY_ACTION_COUNT: usize = 14;
pub fn default_hotkeys() -> Vec<HotkeyBinding> {
    const ALT: u32 = 0x0001;
    const CTRL: u32 = 0x0002;
    const SHIFT: u32 = 0x0004;
    let chords = [
        (ALT, 0x21), // PageUp: target up
        (ALT, 0x22), // PageDown: target down
        (ALT, 0x23), // End: mute
        (ALT, 0x2D), // Insert: run
        (ALT, 0x24), // Home: pause/resume
        (ALT, 0x2E), // Delete: stop
        (CTRL | ALT, b'L' as u32),
        (CTRL | SHIFT, b'L' as u32),
        (CTRL | ALT, b'E' as u32),
        (CTRL | SHIFT, b'E' as u32),
        (CTRL | ALT, b'T' as u32),
        (0, 0xAF), // VK_VOLUME_UP
        (0, 0xAE), // VK_VOLUME_DOWN
        (0, 0xAD), // VK_VOLUME_MUTE
    ];
    chords.into_iter().map(|(modifiers, virtual_key)| HotkeyBinding {
        enabled: true, modifiers, virtual_key,
    }).collect()
}
// A normal JSON map keeps only the last occurrence. Reject duplicates before
// interpreting device evidence or merging a user's extension fields.
pub(crate) fn checked_json(bytes: &[u8]) -> Result<serde_json::Value> {
    use serde::de::{Error, MapAccess, SeqAccess, Visitor};
    struct Checked(serde_json::Value);
    struct Reader;
    impl<'de> Deserialize<'de> for Checked {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(Reader)
        }
    }
    impl<'de> Visitor<'de> for Reader {
        type Value = Checked;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("JSON with unique object keys")
        }
        fn visit_unit<E>(self) -> Result<Checked, E> { Ok(Checked(serde_json::Value::Null)) }
        fn visit_bool<E>(self, v: bool) -> Result<Checked, E> { Ok(Checked(v.into())) }
        fn visit_i64<E>(self, v: i64) -> Result<Checked, E> { Ok(Checked(v.into())) }
        fn visit_u64<E>(self, v: u64) -> Result<Checked, E> { Ok(Checked(v.into())) }
        fn visit_f64<E>(self, v: f64) -> Result<Checked, E> { Ok(Checked(v.into())) }
        fn visit_str<E>(self, v: &str) -> Result<Checked, E> { Ok(Checked(v.into())) }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Checked, A::Error> {
            let mut rows = Vec::new();
            while let Some(Checked(value)) = seq.next_element()? { rows.push(value); }
            Ok(Checked(serde_json::Value::Array(rows)))
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Checked, A::Error> {
            let mut fields = serde_json::Map::new();
            while let Some(key) = map.next_key::<String>()? {
                if fields.contains_key(&key) { return Err(A::Error::custom("Duplicate JSON key")); }
                fields.insert(key, map.next_value::<Checked>()?.0);
            }
            Ok(Checked(serde_json::Value::Object(fields)))
        }
    }
    Ok(serde_json::from_slice::<Checked>(bytes)?.0)
}

const OPTIONAL_FIELDS: [&str; 3] = ["output_stable_id", "source_stable_id", "dismissed_app_update_versions"];

impl Settings {
    fn read_document(data: &Path) -> Result<Option<(Self, serde_json::Value)>> {
        let bytes = match fs::read(data.join("settings.json")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            result => result.context("Cannot read settings.json. Check file access and retry.")?,
        };
        let document = checked_json(&bytes)
            .context("Invalid settings.json. Restore a valid backup and retry.")?;
        let fields = document.as_object().context("Expected an object in settings.json")?;
        // All released preference files through 1.0.5 are unversioned.
        for key in ["schema", "schema_version", "schemaVersion", "settings_version", "settingsVersion", "version"] {
            anyhow::ensure!(document.get(key).is_none(),
                "Unsupported settings.json version. Open it with the version that saved it.");
        }
        let known = serde_json::to_value(Self::default())?;
        anyhow::ensure!(fields.is_empty() || fields.keys().any(|key|
            known.get(key).is_some() || OPTIONAL_FIELDS.contains(&key.as_str())),
            "Unrecognized settings.json format");
        let settings = Self::deserialize(&document).context("Invalid settings.json fields")?;
        anyhow::ensure!(settings.hotkeys.len() == HOTKEY_ACTION_COUNT,
            "Unsupported shortcut list in settings.json. Restore a compatible backup.");
        Ok(Some((settings, document)))
    }

    pub fn load(data: &Path) -> Result<Self> {
        let Some((mut s, _)) = Self::read_document(data)? else { return Ok(Self::default()) };
        s.mode = s.mode.clamp(0, 1);
        s.target = s.target.clamp(0, if s.mode == 0 { 100 } else { 200 });
        s.default_volume = s.default_volume.clamp(0, 100);
        for gain in &mut s.eq_bands {
            *gain = if gain.is_finite() {
                gain.clamp(-12., 12.)
            } else {
                0.
            };
        }
        s.boost_db = s.boost_db.clamp(0, 36);
        s.speed = s.speed.clamp(0, 2);
        s.intensity = s.intensity.clamp(0, 2);
        s.mode = s.mode.clamp(0, 1);
        s.profile = s.profile.clamp(0, 7);
        s.last_profile = s.last_profile.clamp(1, 7);
        Ok(s)
    }
    pub fn save(&self, data: &Path) -> Result<()> {
        // Recheck the file at save time too. An asynchronous save may have
        // been requested before an incompatible file appeared on disk.
        let mut next = serde_json::to_value(self)?;
        if let Some((_, mut old)) = Self::read_document(data)? {
            let fields = old.as_object_mut().unwrap();
            for key in OPTIONAL_FIELDS {
                fields.remove(key);
            }
            if let Some(previous) = fields.get("hotkeys").and_then(|v| v.as_array()) {
                for (binding, original) in next["hotkeys"].as_array_mut().unwrap().iter_mut().zip(previous) {
                    if let Some(extra) = original.as_object() {
                        for (key, value) in extra {
                            binding.as_object_mut().unwrap().entry(key).or_insert_with(|| value.clone());
                        }
                    }
                }
            }
            fields.append(next.as_object_mut().unwrap());
            next = old;
        }
        write_json(&data.join("settings.json"), &next)
    }
}
pub fn data_directory() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("Executable directory unavailable")?
        .join("Data"))
}
pub fn write_json<T: Serialize>(file: &Path, value: &T) -> Result<()> {
    fs::create_dir_all(file.parent().context("Invalid data path")?)?;
    let temporary = file.with_extension("json.tmp");
    {
        let mut f = fs::File::create(&temporary)?;
        f.write_all(&serde_json::to_vec_pretty(value)?)?;
        f.sync_all()?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            core::PCWSTR,
            Win32::Storage::FileSystem::{
                MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
            },
        };
        let from: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<u16> = file.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            MoveFileExW(
                PCWSTR(from.as_ptr()),
                PCWSTR(to.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )?;
        }
    }
    #[cfg(not(windows))]
    fs::rename(temporary, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("rel-rec-02-{}-{name}", std::process::id()));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn rel_rec_02_refuses_overwriting_unreadable_or_future_preferences() {
        let data = fixture("invalid");
        let file = data.join("settings.json");
        for bytes in [r#"{"target":"#, r#"{"target":"wrong"}"#, "null", "[]",
                      r#"{"schema_version":99,"target":55}"#, r#"{"schema_version":null}"#,
                      r#"{"target":20,"schema":99}"#, r#"{"future_only":true}"#,
                      r#"{"target":40,"extra":{"a":1,"a":2}}"#, r#"{"hotkeys":[]}"#] {
            fs::write(&file, bytes).unwrap();
            assert!(Settings::load(&data).is_err());
            assert!(Settings::default().save(&data).is_err(), "{bytes}");
            assert_eq!(fs::read(&file).unwrap(), bytes.as_bytes());
        }
        fs::remove_file(file).unwrap();
        fs::remove_dir(data).unwrap();
    }

    #[test]
    fn rel_rec_02_keeps_extensions_without_reviving_cleared_values() {
        let data = fixture("extensions");
        let file = data.join("settings.json");
        let mut old = serde_json::to_value(Settings::default()).unwrap();
        old["custom"] = serde_json::json!({"label":"آزمون","levels":[1,2]});
        old["hotkeys"][2]["label"] = serde_json::json!("custom");
        old["hotkeys"][2]["enabled"] = serde_json::json!(false);
        old["output_stable_id"] = serde_json::json!("old");
        old["dismissed_app_update_versions"] = serde_json::json!(["1.0.6"]);
        fs::write(&file, serde_json::to_vec(&old).unwrap()).unwrap();
        let mut current = Settings::load(&data).unwrap();
        current.output_stable_id = None;
        current.dismissed_app_update_versions.clear();
        current.target = 64;
        current.save(&data).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved["custom"], old["custom"]);
        assert_eq!(saved["hotkeys"], old["hotkeys"]);
        assert_eq!(saved["target"], 64);
        assert!(saved.get("output_stable_id").is_none());
        assert!(saved.get("dismissed_app_update_versions").is_none());
        fs::remove_file(file).unwrap();
        fs::remove_dir(data).unwrap();
    }

    #[test]
    fn update_preferences_migrate_and_round_trip() {
        let mut old: Settings = serde_json::from_str(r#"{"target":44}"#).unwrap();
        assert!(old.app_update_auto_check);
        assert!(old.dismissed_app_update_versions.is_empty());
        old.app_update_auto_check = false;
        old.dismissed_app_update_versions = vec!["1.0.6".into(), "1.0.7".into()];
        let restored: Settings = serde_json::from_slice(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(!restored.app_update_auto_check);
        assert_eq!(restored.dismissed_app_update_versions, old.dismissed_app_update_versions);
        assert_eq!(restored.target, 44);
    }

    #[test]
    fn verified_output_hint_migrates_and_persists_without_changing_user_selection() {
        let mut settings: Settings = serde_json::from_str(r#"{"output_id":"","source_id":"chosen-cable","auto_route":false}"#).unwrap();
        assert!(settings.last_physical_output_id.is_empty());
        settings.last_physical_output_id = "verified-endpoint".into();
        let reloaded: Settings = serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap();
        assert_eq!(reloaded.last_physical_output_id, "verified-endpoint");
        assert_eq!(reloaded.source_id, "chosen-cable");
        assert!(reloaded.output_id.is_empty() && !reloaded.auto_route);
    }

    #[test]
    fn windows_target_is_capped_while_full_boost_and_custom_eq_survive_reload() {
        let data = std::env::temp_dir().join(format!("maxi-eq-settings-{}", std::process::id()));
        let s = Settings {
            target: 200,
            mode: 0,
            profile: 7,
            last_profile: 7,
            eq_bands: [15.; 10],
            ..Settings::default()
        };
        s.save(&data).unwrap();
        let loaded = Settings::load(&data).unwrap();
        assert_eq!(loaded.target, 100);
        assert_eq!(loaded.default_volume, 50);
        assert_eq!(loaded.profile, 7);
        assert_eq!(loaded.eq_bands, [12.; 10]);
        let s = Settings {
            mode: 1,
            eq_bands: [-4.5; 10],
            ..s
        };
        s.save(&data).unwrap();
        let loaded = Settings::load(&data).unwrap();
        assert_eq!(loaded.target, 200);
        assert_eq!(loaded.eq_bands, [-4.5; 10]);
        std::fs::remove_file(data.join("settings.json")).unwrap();
        std::fs::remove_dir(data).unwrap();
    }

    #[test]
    fn existing_settings_get_gentle_profile_and_explicit_bypass_persists() {
        let old: Settings =
            serde_json::from_str(r#"{"target":123,"mode":1,"boost_db":25}"#).unwrap();
        assert_eq!(
            (
                old.target,
                old.mode,
                old.boost_db,
                old.profile,
                old.intensity,
                old.treble_smoothing,
                old.startup_active,
                old.was_running,
            ),
            (123, 1, 25, 1, 1, true, false, false)
        );
        let bypass = Settings { profile: 0, ..old };
        let saved = serde_json::to_string(&bypass).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&saved).unwrap().profile, 0);
        let old_without_hotkeys: Settings = serde_json::from_str(r#"{"target":44}"#).unwrap();
        assert_eq!(old_without_hotkeys.hotkeys, default_hotkeys());
    }

    #[test]
    fn global_hotkey_defaults_are_stable_and_round_trip() {
        let defaults = default_hotkeys();
        assert_eq!(defaults.len(), HOTKEY_ACTION_COUNT);
        assert_eq!((defaults[0].modifiers, defaults[0].virtual_key), (1, 0x21));
        assert_eq!((defaults[10].modifiers, defaults[10].virtual_key), (3, b'T' as u32));
        assert_eq!((defaults[11].modifiers, defaults[11].virtual_key), (0, 0xAF));
        let settings = Settings { hotkeys: defaults.clone(), ..Settings::default() };
        let restored: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.hotkeys, defaults);
    }

    #[test]
    fn default_volume_is_independent_clamped_and_persisted() {
        let data = std::env::temp_dir().join(format!("maxi-default-volume-{}", std::process::id()));
        let s = Settings { target: 20, default_volume: 20, ..Settings::default() };
        s.save(&data).unwrap();
        let loaded = Settings::load(&data).unwrap();
        assert_eq!(loaded.target, 20);
        assert_eq!(loaded.default_volume, 20);

        let invalid = Settings { default_volume: 150, ..loaded };
        invalid.save(&data).unwrap();
        assert_eq!(Settings::load(&data).unwrap().default_volume, 100);
        std::fs::remove_file(data.join("settings.json")).unwrap();
        std::fs::remove_dir(data).unwrap();
    }
}
