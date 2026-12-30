//! 应用自动发现与手动路径存储。
//!
//! - 自动扫描默认应用目录（`/Applications`、`~/Applications`、内置默认路径所在目录、配置 `scan_dirs`），
//!   通过 `Contents/Info.plist` 中的 `CFBundleIdentifier` / 应用文件名别名匹配目标客户端；
//! - 手动选择的应用路径持久化到状态目录 `app_paths.json`（原子写入 + 文件锁），
//!   优先级：手动选择 > 配置文件 `app_path` > 自动扫描 > 内置默认路径。

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::config::Config;
use crate::model::{AppSource, AppSpec};

/// 从 `.app/Contents/Info.plist` 读取到的元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleInfo {
    pub bundle_id: Option<String>,
    pub executable: Option<String>,
    pub name: Option<String>,
    pub display_name: Option<String>,
}

/// 自动扫描得到的应用位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredApp {
    pub path: PathBuf,
    pub binary_path: PathBuf,
    pub bundle_id: String,
}

/// 默认扫描目录：配置 `scan_dirs`（显式配置优先）、`/Applications`、`~/Applications`。
/// 不自动扫描 `/Volumes/*` 等外接卷，避免触发 macOS 可移除卷隐私授权弹窗；
/// 应用装在外接卷时可通过配置 `scan_dirs` 或手动选择指定。
pub fn default_scan_dirs(config: &Config) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    for dir in &config.scan_dirs {
        push(expand_tilde(dir));
    }
    push(PathBuf::from("/Applications"));
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            push(PathBuf::from(home).join("Applications"));
        }
    }
    dirs
}

fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(input)
}

/// 扫描给定目录，按 Bundle ID（优先）或应用名别名匹配各 `spec`，返回 key -> 位置。
pub fn scan(dirs: &[PathBuf], specs: &[AppSpec]) -> HashMap<String, DiscoveredApp> {
    let mut candidates: Vec<(PathBuf, BundleInfo)> = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| is_app_bundle_name(p))
            .collect();
        paths.sort();
        for path in paths {
            if !path.is_dir() {
                continue;
            }
            let Some(info) = read_bundle_info(&path) else {
                continue;
            };
            let runnable = info
                .executable
                .as_deref()
                .filter(|s| !s.is_empty())
                .is_some_and(|exe| is_executable_file(&path.join("Contents/MacOS").join(exe)));
            if runnable {
                candidates.push((path, info));
            }
        }
    }

    let mut found = HashMap::new();
    for spec in specs {
        let by_id = candidates.iter().find(|(_, info)| {
            info.bundle_id.as_deref().is_some_and(|id| {
                spec.bundle_ids
                    .iter()
                    .any(|want| want.eq_ignore_ascii_case(id))
            })
        });
        let by_alias = || {
            candidates.iter().find(|(path, info)| {
                // 已明确属于其他应用的 Bundle 不参与别名匹配，避免误配。
                if let Some(id) = info.bundle_id.as_deref() {
                    let claimed_by_other = specs.iter().any(|other| {
                        other.key != spec.key
                            && other
                                .bundle_ids
                                .iter()
                                .any(|b| b.eq_ignore_ascii_case(id))
                    });
                    if claimed_by_other {
                        return false;
                    }
                }
                alias_matches(path, info, spec)
            })
        };
        let Some((path, info)) = by_id.or_else(by_alias) else {
            continue;
        };
        let binary_path = match info.executable.as_deref().filter(|s| !s.is_empty()) {
            Some(exe) => path.join("Contents/MacOS").join(exe),
            None => path.join("Contents/MacOS/Electron"),
        };
        found.insert(
            spec.key.clone(),
            DiscoveredApp {
                path: path.clone(),
                binary_path,
                bundle_id: info.bundle_id.clone().unwrap_or_default(),
            },
        );
    }
    found
}

fn is_app_bundle_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".app"))
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// 按应用文件名 / `CFBundleName` / `CFBundleDisplayName` 别名匹配。
fn alias_matches(path: &Path, info: &BundleInfo, spec: &AppSpec) -> bool {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let matches = |candidate: &str| {
        spec.aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(candidate))
    };
    matches(stem)
        || info.name.as_deref().is_some_and(matches)
        || info.display_name.as_deref().is_some_and(matches)
}

/// 读取 `.app/Contents/Info.plist`；XML plist 直接解析，二进制 plist 回退到 `plutil`。
pub fn read_bundle_info(app_path: &Path) -> Option<BundleInfo> {
    let plist = app_path.join("Contents/Info.plist");
    let bytes = fs::read(&plist).ok()?;
    if bytes.starts_with(b"bplist") {
        let out = Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(&plist)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let value: Value = serde_json::from_slice(&out.stdout).ok()?;
        let field = |name: &str| {
            value
                .get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Some(BundleInfo {
            bundle_id: field("CFBundleIdentifier"),
            executable: field("CFBundleExecutable"),
            name: field("CFBundleName"),
            display_name: field("CFBundleDisplayName"),
        })
    } else {
        let text = String::from_utf8_lossy(&bytes);
        let field = |name: &str| plist_xml_string(&text, name);
        Some(BundleInfo {
            bundle_id: field("CFBundleIdentifier"),
            executable: field("CFBundleExecutable"),
            name: field("CFBundleName"),
            display_name: field("CFBundleDisplayName"),
        })
    }
}

fn plist_xml_string(text: &str, key: &str) -> Option<String> {
    let marker = format!("<key>{key}</key>");
    let start = text.find(&marker)? + marker.len();
    let rest = text[start..].trim_start();
    let body = rest.strip_prefix("<string>")?;
    let end = body.find("</string>")?;
    let raw = body[..end].trim();
    Some(xml_unescape(raw))
}

fn xml_unescape(input: &str) -> String {
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// 根据应用包推导可执行文件路径（读取 `CFBundleExecutable`），失败时回退到 `fallback`。
pub fn binary_path_for_app(app_path: &Path, fallback: &str) -> String {
    if let Some(info) = read_bundle_info(app_path) {
        if let Some(exe) = info.executable.filter(|s| !s.is_empty()) {
            return app_path
                .join("Contents/MacOS")
                .join(exe)
                .to_string_lossy()
                .into_owned();
        }
    }
    fallback.to_string()
}

/// 按优先级解析全部应用的最终路径，返回每个应用的路径来源与实际使用的扫描目录。
///
/// 优先级：手动选择（存在且有效）> 配置文件 `app_path`（存在时；不存在则回退扫描）
/// > 自动扫描 > 内置默认路径。
pub fn resolve_app_paths(
    specs: &mut [AppSpec],
    default_specs: &[AppSpec],
    config: &Config,
    manual: &HashMap<String, String>,
) -> (HashMap<String, AppSource>, Vec<PathBuf>) {
    let scan_dirs = default_scan_dirs(config);
    let discovered = if config.auto_discover {
        scan(&scan_dirs, specs)
    } else {
        HashMap::new()
    };

    let mut sources = HashMap::new();
    for spec in specs.iter_mut() {
        let key = spec.key.clone();
        let default_spec = default_specs.iter().find(|s| s.key == key);
        let ov = config.apps.get(&key);

        let default_path = default_spec
            .map(|s| s.app_path.clone())
            .unwrap_or_default();

        let manual_path = manual.get(&key).map(PathBuf::from).filter(|p| {
            match validate_app_for_spec(p, spec) {
                Ok(_) => true,
                Err(e) => {
                    crate::log::warn(
                        "discovery",
                        &format!("[{key}] 手动选择的应用路径未通过校验，已忽略: {e}"),
                    );
                    false
                }
            }
        });

        let (app_path, source) = if let Some(path) = manual_path {
            (path, AppSource::Manual)
        } else if let Some(configured) = ov.and_then(|o| o.app_path.clone()) {
            let path = PathBuf::from(&configured);
            if path.exists() {
                match validate_app_for_spec(&path, spec) {
                    Ok(_) => (path, AppSource::Config),
                    Err(e) => {
                        crate::log::warn(
                            "discovery",
                            &format!("[{key}] 配置的应用路径未通过校验，已忽略: {e}"),
                        );
                        if let Some(found) = discovered.get(&key) {
                            (found.path.clone(), AppSource::Scanned)
                        } else {
                            (PathBuf::from(&default_path), AppSource::Default)
                        }
                    }
                }
            } else if let Some(found) = discovered.get(&key) {
                crate::log::info(
                    "discovery",
                    &format!(
                        "[{key}] 配置路径不存在，改用自动扫描结果: {}",
                        found.path.display()
                    ),
                );
                (found.path.clone(), AppSource::Scanned)
            } else {
                // 保留配置路径用于展示“未安装客户端”的具体位置。
                (path, AppSource::Config)
            }
        } else if let Some(found) = discovered.get(&key) {
            (found.path.clone(), AppSource::Scanned)
        } else {
            (PathBuf::from(&default_path), AppSource::Default)
        };

        let binary_path = if let Some(configured) = ov.and_then(|o| o.binary_path.clone()) {
            configured
        } else if source == AppSource::Scanned {
            discovered
                .get(&key)
                .map(|d| d.binary_path.to_string_lossy().into_owned())
                .unwrap_or_else(|| spec.binary_path.clone())
        } else {
            let fallback = default_spec
                .map(|s| s.binary_path.clone())
                .unwrap_or_else(|| spec.binary_path.clone());
            if app_path.exists() {
                binary_path_for_app(&app_path, &fallback)
            } else {
                fallback
            }
        };

        spec.app_path = app_path.to_string_lossy().into_owned();
        spec.binary_path = binary_path;
        sources.insert(key, source);
    }

    (sources, scan_dirs)
}

/// 手动选择的应用路径存储（`<state_dir>/app_paths.json`），原子写入 + 文件锁。
pub struct AppPathsStore {
    path: PathBuf,
    lock_path: PathBuf,
}

impl AppPathsStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("app_paths.json"),
            lock_path: state_dir.join("app_paths.json.lock"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 读取全部手动选择项；文件不存在或损坏时返回空表。
    pub fn load(&self) -> HashMap<String, String> {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return HashMap::new();
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            crate::log::warn("discovery", &format!("忽略损坏的路径配置: {}", self.path.display()));
            return HashMap::new();
        };
        value
            .as_object()
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 保存某个应用的手动选择路径。
    pub fn set(&self, key: &str, app_path: &str) -> Result<(), String> {
        self.update(|map| {
            map.insert(key.to_string(), Value::String(app_path.to_string()));
        })
    }

    /// 清除某个应用的手动选择路径（恢复自动检测）。
    pub fn remove(&self, key: &str) -> Result<(), String> {
        self.update(|map| {
            map.remove(key);
        })
    }

    fn update(&self, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> Result<(), String> {
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir)
            .map_err(|e| format!("创建状态目录失败 {}: {e}", dir.display()))?;
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&self.lock_path)
            .map_err(|e| format!("打开路径配置锁失败: {e}"))?;
        loop {
            let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(format!("锁定路径配置失败: {err}"));
            }
        }
        let mut map = fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        edit(&mut map);
        let text = serde_json::to_string_pretty(&Value::Object(map))
            .map_err(|e| format!("序列化路径配置失败: {e}"))?;
        let tmp = dir.join(format!(".app_paths.{}.tmp", std::process::id()));
        fs::write(&tmp, text).map_err(|e| format!("写入路径配置失败: {e}"))?;
        fs::rename(&tmp, &self.path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("保存路径配置失败: {e}")
        })?;
        unsafe {
            libc::flock(lock.as_raw_fd(), libc::LOCK_UN);
        }
        Ok(())
    }
}

/// 校验一个应用包的基本完整性：`.app` 目录、可解析的 `Info.plist`、存在且可执行的
/// `CFBundleExecutable`。返回读取到的 Bundle 元数据。
pub fn validate_app_bundle(path: &Path) -> Result<BundleInfo, String> {
    if !path.exists() {
        return Err(format!("路径不存在: {}", path.display()));
    }
    if !path.is_dir() || !is_app_bundle_name(path) {
        return Err(format!("请选择 .app 应用包: {}", path.display()));
    }
    let plist = path.join("Contents/Info.plist");
    if !plist.is_file() {
        return Err(format!(
            "不是有效的 macOS 应用（缺少 Contents/Info.plist）: {}",
            path.display()
        ));
    }
    let Some(info) = read_bundle_info(path) else {
        return Err(format!(
            "无法解析应用信息（Info.plist 读取失败）: {}",
            path.display()
        ));
    };
    if info.bundle_id.is_none()
        && info.executable.is_none()
        && info.name.is_none()
        && info.display_name.is_none()
    {
        return Err(format!(
            "无法解析应用信息（Info.plist 缺少必要字段）: {}",
            path.display()
        ));
    }
    let Some(exe) = info.executable.as_deref().filter(|s| !s.is_empty()) else {
        return Err(format!("应用未声明 CFBundleExecutable: {}", path.display()));
    };
    let exe_path = path.join("Contents/MacOS").join(exe);
    if !is_executable_file(&exe_path) {
        return Err(format!(
            "应用缺少可执行文件或不可执行: {}",
            exe_path.display()
        ));
    }
    Ok(info)
}

/// 校验手动选择的应用是否与目标应用（`spec`）匹配，通过后返回规范化路径。
///
/// 校验内容：应用包完整性（`Info.plist`、可执行文件）以及身份匹配——
/// 优先要求 `CFBundleIdentifier` 命中目标应用的 Bundle ID；若应用未声明 Bundle ID
/// 或目标未登记 Bundle ID，则按应用名别名匹配。
pub fn validate_app_for_spec(path: &Path, spec: &AppSpec) -> Result<String, String> {
    let info = validate_app_bundle(path)?;
    let bundle_id = info.bundle_id.as_deref().unwrap_or("");
    let matched = if !bundle_id.is_empty() && !spec.bundle_ids.is_empty() {
        spec.bundle_ids
            .iter()
            .any(|want| want.eq_ignore_ascii_case(bundle_id))
    } else {
        alias_matches(path, &info, spec)
    };
    if !matched {
        let expected = if spec.bundle_ids.is_empty() {
            spec.aliases.join(" / ")
        } else {
            spec.bundle_ids.join(" / ")
        };
        let actual = if bundle_id.is_empty() {
            "未知"
        } else {
            bundle_id
        };
        return Err(format!(
            "所选应用与「{}」不匹配（Bundle ID: {actual}，期望: {expected}）；请选择正确的应用包",
            spec.name
        ));
    }
    Ok(path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AppSpec;

    fn spec(key: &str, bundle_ids: &[&str], aliases: &[&str]) -> AppSpec {
        AppSpec {
            key: key.into(),
            name: key.into(),
            app_path: format!("/nonexistent/{key}.app"),
            binary_path: format!("/nonexistent/{key}.app/Contents/MacOS/Electron"),
            port: 19000,
            url_keywords: vec![],
            bundle_ids: bundle_ids.iter().map(|s| s.to_string()).collect(),
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "agent-checkin-discovery-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_app(dir: &Path, name: &str, bundle_id: &str, executable: &str) -> PathBuf {
        let app = dir.join(format!("{name}.app"));
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleExecutable</key>
    <string>{executable}</string>
    <key>CFBundleName</key>
    <string>{name}</string>
</dict>
</plist>"#
        );
        fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        let exe_path = app.join("Contents/MacOS").join(executable);
        fs::write(&exe_path, b"#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755)).unwrap();
        app
    }

    #[test]
    fn scans_by_bundle_id_even_when_app_renamed() {
        let dir = temp_dir("bundle");
        let renamed = fake_app(&dir, "WorkBuddy 副本", "com.tencent.workbuddy.mac", "Electron");
        let specs = vec![spec("workbuddy", &["com.tencent.workbuddy.mac"], &["WorkBuddy"])];
        let found = scan(&[dir.clone()], &specs);
        let hit = found.get("workbuddy").expect("should match by bundle id");
        assert_eq!(hit.path, renamed);
        assert_eq!(hit.binary_path, renamed.join("Contents/MacOS/Electron"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scans_by_alias_when_bundle_id_unknown() {
        let dir = temp_dir("alias");
        let app = fake_app(&dir, "WorkBuddy AI", "unknown.bundle.id", "Electron");
        let specs = vec![
            spec("workbuddy", &["com.tencent.workbuddy.mac"], &["WorkBuddy"]),
            spec("workbuddy_intl", &[], &["WorkBuddy AI"]),
        ];
        let found = scan(&[dir.clone()], &specs);
        assert_eq!(found.get("workbuddy_intl").unwrap().path, app);
        assert!(!found.contains_key("workbuddy"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn alias_does_not_steal_other_spec_bundle_id() {
        let dir = temp_dir("no-steal");
        fake_app(&dir, "WorkBuddy", "com.tencent.workbuddy.mac", "Electron");
        let specs = vec![
            spec("workbuddy", &["com.tencent.workbuddy.mac"], &[]),
            spec("workbuddy_intl", &[], &["WorkBuddy"]),
        ];
        let found = scan(&[dir.clone()], &specs);
        assert!(found.contains_key("workbuddy"));
        assert!(!found.contains_key("workbuddy_intl"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_prefers_manual_then_config_then_scan_then_default() {
        let dir = temp_dir("resolve");
        let scan_dir = dir.join("Applications");
        fs::create_dir_all(&scan_dir).unwrap();
        let scanned = fake_app(&scan_dir, "TestTrae", "test.trae.bundle", "Electron");
        let manual_app = fake_app(&dir, "TestQoderManual", "test.qoder.manual", "Qoder");
        let config_app = fake_app(&dir, "TestWBConfig", "test.wb.config", "Electron");

        let defaults = vec![
            spec("workbuddy", &["test.wb.config"], &["TestWB"]),
            spec("trae_cn", &["test.trae.bundle"], &["TestTrae"]),
            spec("qoder_intl", &["test.qoder.manual"], &["TestQoderManual"]),
            spec("qoder_cn", &["test.qoder.missing"], &["TestQoderMissing"]),
        ];
        let mut specs = defaults.clone();
        let cfg = crate::config::parse(&format!(
            r#"{{"auto_discover": true, "scan_dirs": ["{}"], "apps": {{"workbuddy": {{"app_path": "{}"}}}}}}"#,
            scan_dir.display(),
            config_app.display()
        ))
        .unwrap();
        let mut manual = HashMap::new();
        manual.insert(
            "qoder_intl".to_string(),
            manual_app.to_string_lossy().into_owned(),
        );

        let (sources, _dirs) = resolve_app_paths(&mut specs, &defaults, &cfg, &manual);
        let by_key = |k: &str| specs.iter().find(|s| s.key == k).unwrap();

        assert_eq!(sources["workbuddy"], AppSource::Config);
        assert_eq!(by_key("workbuddy").app_path, config_app.to_string_lossy());
        assert_eq!(sources["trae_cn"], AppSource::Scanned);
        assert_eq!(by_key("trae_cn").app_path, scanned.to_string_lossy());
        assert_eq!(sources["qoder_intl"], AppSource::Manual);
        assert_eq!(by_key("qoder_intl").app_path, manual_app.to_string_lossy());
        assert_eq!(
            by_key("qoder_intl").binary_path,
            manual_app.join("Contents/MacOS/Qoder").to_string_lossy()
        );
        assert_eq!(sources["qoder_cn"], AppSource::Default);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_config_path_falls_back_to_scan_when_enabled() {
        let dir = temp_dir("fallback");
        let scan_dir = dir.join("Applications");
        fs::create_dir_all(&scan_dir).unwrap();
        let scanned = fake_app(&scan_dir, "TestWBFallback", "test.wb.fallback", "Electron");
        let defaults = vec![spec(
            "workbuddy",
            &["test.wb.fallback"],
            &["TestWBFallback"],
        )];
        let mut specs = defaults.clone();
        let cfg = crate::config::parse(&format!(
            r#"{{"scan_dirs": ["{}"], "apps": {{"workbuddy": {{"app_path": "/missing/TestWBFallback.app"}}}}}}"#,
            scan_dir.display()
        ))
        .unwrap();
        let (sources, _) = resolve_app_paths(&mut specs, &defaults, &cfg, &HashMap::new());
        assert_eq!(sources["workbuddy"], AppSource::Scanned);
        assert_eq!(specs[0].app_path, scanned.to_string_lossy());

        // 关闭自动发现时保留配置路径（视为未安装）。
        let mut specs = defaults.clone();
        let cfg = crate::config::parse(
            r#"{"auto_discover": false, "apps": {"workbuddy": {"app_path": "/missing/TestWBFallback.app"}}}"#,
        )
        .unwrap();
        let (sources, _) = resolve_app_paths(&mut specs, &defaults, &cfg, &HashMap::new());
        assert_eq!(sources["workbuddy"], AppSource::Config);
        assert_eq!(specs[0].app_path, "/missing/TestWBFallback.app");
    }

    #[test]
    fn manual_store_roundtrip_and_atomic_file() {
        let dir = temp_dir("store");
        let store = AppPathsStore::new(&dir);
        store.set("workbuddy", "/Applications/WorkBuddy.app").unwrap();
        store.set("trae_cn", "/Applications/Trae CN.app").unwrap();
        let loaded = store.load();
        assert_eq!(loaded.get("workbuddy").unwrap(), "/Applications/WorkBuddy.app");
        assert_eq!(loaded.get("trae_cn").unwrap(), "/Applications/Trae CN.app");

        store.remove("trae_cn").unwrap();
        let loaded = store.load();
        assert!(loaded.contains_key("workbuddy"));
        assert!(!loaded.contains_key("trae_cn"));
        assert!(store.path().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_rejects_invalid_or_mismatched_apps() {
        let dir = temp_dir("validate");
        let file = dir.join("plain.txt");
        fs::write(&file, "x").unwrap();
        assert!(validate_app_for_spec(&file, &spec("workbuddy", &["test.wb"], &["WorkBuddy"])).is_err());
        assert!(validate_app_for_spec(&dir, &spec("workbuddy", &["test.wb"], &["WorkBuddy"])).is_err());
        assert!(validate_app_for_spec(Path::new("/missing.app"), &spec("workbuddy", &["test.wb"], &["WorkBuddy"])).is_err());

        let good = fake_app(&dir, "WorkBuddy", "test.wb", "Electron");
        let target = spec("workbuddy", &["test.wb"], &["WorkBuddy"]);
        assert!(validate_app_for_spec(&good, &target).is_ok());

        // 选错应用：Bundle ID 不匹配，即使文件名相近也拒绝。
        let wrong = fake_app(&dir, "WorkBuddy Fake", "com.other.app", "Electron");
        let err = validate_app_for_spec(&wrong, &target).unwrap_err();
        assert!(err.contains("不匹配"), "err: {err}");
        assert!(err.contains("test.wb"));
        assert!(err.contains("com.other.app"));

        // 缺少可执行文件或不可执行时拒绝。
        let broken = fake_app(&dir, "WorkBuddy Broken", "test.wb", "Electron");
        fs::remove_file(broken.join("Contents/MacOS/Electron")).unwrap();
        let err = validate_app_for_spec(&broken, &target).unwrap_err();
        assert!(err.contains("可执行文件"), "err: {err}");

        let not_exec = fake_app(&dir, "WorkBuddy NoExec", "test.wb", "Electron");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            not_exec.join("Contents/MacOS/Electron"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(validate_app_for_spec(&not_exec, &target).is_err());

        // 目标未登记 Bundle ID 时按别名匹配。
        let alias_target = spec("intl", &[], &["WorkBuddy AI"]);
        let alias_app = fake_app(&dir, "WorkBuddy AI", "some.bundle", "Electron");
        assert!(validate_app_for_spec(&alias_app, &alias_target).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
