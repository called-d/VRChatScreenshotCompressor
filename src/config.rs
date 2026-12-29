use crate::types::{AppConfig, AppError, AppResult};
use std::ffi::OsString;
use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppDataLow, FOLDERID_Pictures, FOLDERID_RoamingAppData, KF_FLAG_DEFAULT,
    SHGetKnownFolderPath,
};
use windows_sys::core::GUID;

const CONFIG_FILE_NAME: &str = "config.json";
const APP_DIR_NAME: &str = "VRChatScreenshotCompressor";

/// 設定の読み書きに使うパス。exe と同じフォルダの `config.json` があればそれを優先する。
pub fn active_config_path() -> PathBuf {
    let exe = std::env::current_exe().ok();
    let app_data = known_folder(&FOLDERID_RoamingAppData)
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from));
    resolve_config_path(exe.as_deref().and_then(Path::parent), app_data.as_deref())
}

/// 設定ファイルが無い、または壊れている場合は既定値を返す。
pub fn load_config() -> AppConfig {
    load_config_from(&active_config_path())
}

pub fn save_config(config: &AppConfig) -> AppResult<()> {
    save_config_to(&active_config_path(), config)
}

/// 手動指定を考慮せずに VRChat のスクリーンショットフォルダを検出する。
///
/// VRChat の設定で指定されたフォルダは実在する場合だけ採用する。
/// 既定の `Pictures\VRChat` は実在しなくても返すので、使う側が `is_dir()` で確認すること。
/// `None` になるのは、ピクチャフォルダの場所を取得できない場合に限られる。
pub fn detect_auto_vrc_screenshot_dir() -> Option<PathBuf> {
    resolve_auto_dir(
        known_folder(&FOLDERID_LocalAppDataLow).as_deref(),
        known_folder(&FOLDERID_Pictures).as_deref(),
    )
}

/// 有効な手動指定があればそのフォルダを、無ければ自動検出の結果を返す。
pub fn detect_vrc_screenshot_dir(config: &AppConfig) -> Option<PathBuf> {
    valid_override(config).or_else(detect_auto_vrc_screenshot_dir)
}

fn valid_override(config: &AppConfig) -> Option<PathBuf> {
    config
        .vrc_dir_override
        .as_ref()
        .filter(|p| p.is_dir())
        .cloned()
}

fn resolve_config_path(exe_dir: Option<&Path>, app_data: Option<&Path>) -> PathBuf {
    if let Some(dir) = exe_dir {
        let portable = dir.join(CONFIG_FILE_NAME);
        if portable.is_file() {
            return portable;
        }
    }
    match (app_data, exe_dir) {
        (Some(dir), _) => dir.join(APP_DIR_NAME).join(CONFIG_FILE_NAME),
        (None, Some(dir)) => dir.join(CONFIG_FILE_NAME),
        (None, None) => PathBuf::from(CONFIG_FILE_NAME),
    }
}

fn resolve_auto_dir(local_low: Option<&Path>, pictures: Option<&Path>) -> Option<PathBuf> {
    local_low
        .map(|dir| dir.join("VRChat").join("VRChat").join("config.json"))
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|json| parse_picture_output_folder(&json))
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .or_else(|| pictures.map(|dir| dir.join("VRChat")))
}

fn parse_picture_output_folder(json: &str) -> Option<PathBuf> {
    let value: serde_json::Value = serde_json::from_str(strip_bom(json)).ok()?;
    let folder = value.get("picture_output_folder")?.as_str()?.trim();
    (!folder.is_empty()).then(|| PathBuf::from(folder))
}

fn load_config_from(path: &Path) -> AppConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|json| serde_json::from_str::<AppConfig>(strip_bom(&json)).ok())
        .map(sanitize)
        .unwrap_or_default()
}

/// 手で編集された設定の範囲外の値を、エンコーダが受け付ける範囲に収める。
fn sanitize(mut config: AppConfig) -> AppConfig {
    config.webp_lossy_quality = config.webp_lossy_quality.clamp(1, 100);
    config.jxl_lossy_distance = if config.jxl_lossy_distance.is_finite() {
        config.jxl_lossy_distance.clamp(0.1, 15.0)
    } else {
        AppConfig::default().jxl_lossy_distance
    };
    config.vrc_dir_override = config
        .vrc_dir_override
        .filter(|p| !p.as_os_str().is_empty());
    config
}

fn save_config_to(path: &Path, config: &AppConfig) -> AppResult<()> {
    let json = serde_json::to_string_pretty(config).map_err(|e| AppError::Config(e.to_string()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!("{CONFIG_FILE_NAME}.{}.tmp", std::process::id()));
    let result = write_synced(&tmp, json.as_bytes()).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(AppError::from)
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn known_folder(id: &GUID) -> Option<PathBuf> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: raw は失敗時も含めて CoTaskMemFree で解放し、成功時だけ NUL 終端文字列として読む。
    unsafe {
        let hr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as u32, std::ptr::null_mut(), &mut raw);
        let path = (hr >= 0 && !raw.is_null()).then(|| {
            let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(raw, len)))
        });
        CoTaskMemFree(raw.cast());
        path.filter(|p| !p.as_os_str().is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OutputFormat;

    fn write_vrchat_config(local_low: &Path, json: &str) {
        let dir = local_low.join("VRChat").join("VRChat");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), json).unwrap();
    }

    #[test]
    fn portable_config_takes_priority_only_when_it_exists() {
        let exe_dir = tempfile::tempdir().unwrap();
        let app_data = tempfile::tempdir().unwrap();
        let standard = app_data.path().join(APP_DIR_NAME).join(CONFIG_FILE_NAME);

        assert_eq!(
            resolve_config_path(Some(exe_dir.path()), Some(app_data.path())),
            standard
        );

        let portable = exe_dir.path().join(CONFIG_FILE_NAME);
        std::fs::write(&portable, "{}").unwrap();
        assert_eq!(
            resolve_config_path(Some(exe_dir.path()), Some(app_data.path())),
            portable
        );
    }

    #[test]
    fn config_path_falls_back_to_exe_dir_without_app_data() {
        let exe_dir = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_config_path(Some(exe_dir.path()), None),
            exe_dir.path().join(CONFIG_FILE_NAME)
        );
    }

    #[test]
    fn save_creates_parent_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(CONFIG_FILE_NAME);
        let config = AppConfig {
            output_format: OutputFormat::Jxl,
            webp_lossy_quality: 75,
            jxl_lossy_distance: 0.5,
            vrc_dir_override: Some(PathBuf::from(r"D:\写真\VRChat")),
            always_on_top: true,
            window_position: Some((-1200, 40)),
            ..AppConfig::default()
        };
        save_config_to(&path, &AppConfig::default()).unwrap();
        save_config_to(&path, &config).unwrap();

        assert_eq!(load_config_from(&path), config);
        let entries = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(entries, 1, "一時ファイルが残らない");
    }

    #[test]
    fn missing_or_broken_config_becomes_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE_NAME);
        assert_eq!(load_config_from(&path), AppConfig::default());
        std::fs::write(&path, "{ broken").unwrap();
        assert_eq!(load_config_from(&path), AppConfig::default());
    }

    #[test]
    fn partial_config_with_bom_is_accepted_and_clamped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE_NAME);
        std::fs::write(
            &path,
            "\u{feff}{\"output_format\":\"jxl\",\"webp_lossy_quality\":0,\"jxl_lossy_distance\":99.0,\"vrc_dir_override\":\"\"}",
        )
        .unwrap();
        let config = load_config_from(&path);
        assert_eq!(config.output_format, OutputFormat::Jxl);
        assert_eq!(config.webp_lossy_quality, 1);
        assert_eq!(config.jxl_lossy_distance, 15.0);
        assert_eq!(config.vrc_dir_override, None);
        assert!(config.write_metadata_jsonl);
    }

    #[test]
    fn picture_output_folder_is_parsed() {
        assert_eq!(
            parse_picture_output_folder(r#"{"picture_output_folder":"D:\\VRC Photos"}"#),
            Some(PathBuf::from(r"D:\VRC Photos"))
        );
        for json in [
            r#"{"picture_output_folder":"  "}"#,
            r#"{"picture_output_folder":12}"#,
            r#"{"cache_directory":"D:\\x"}"#,
            "not json",
        ] {
            assert_eq!(parse_picture_output_folder(json), None, "{json}");
        }
    }

    #[test]
    fn auto_detection_prefers_existing_vrchat_output_folder() {
        let local_low = tempfile::tempdir().unwrap();
        let pictures = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let fallback = pictures.path().join("VRChat");
        let detect = || resolve_auto_dir(Some(local_low.path()), Some(pictures.path()));

        assert_eq!(detect(), Some(fallback.clone()));

        let json = serde_json::json!({ "picture_output_folder": output.path() }).to_string();
        write_vrchat_config(local_low.path(), &json);
        assert_eq!(detect(), Some(output.path().to_path_buf()));

        let missing = output.path().join("missing");
        let json = serde_json::json!({ "picture_output_folder": missing }).to_string();
        write_vrchat_config(local_low.path(), &json);
        assert_eq!(detect(), Some(fallback));
    }

    #[test]
    fn override_is_used_only_when_it_is_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = AppConfig {
            vrc_dir_override: Some(dir.path().to_path_buf()),
            ..AppConfig::default()
        };
        assert_eq!(
            detect_vrc_screenshot_dir(&config),
            Some(dir.path().to_path_buf())
        );
        config.vrc_dir_override = Some(dir.path().join("missing"));
        assert_eq!(
            detect_vrc_screenshot_dir(&config),
            detect_auto_vrc_screenshot_dir()
        );
    }

    #[test]
    fn known_folder_resolves_pictures() {
        assert!(known_folder(&FOLDERID_Pictures).is_some_and(|p| p.is_absolute()));
    }
}
