use auto_launch::{AutoLaunch, AutoLaunchBuilder};
#[cfg(target_os = "linux")]
use auto_launch::LinuxLaunchMode;
#[cfg(target_os = "macos")]
use auto_launch::MacOSLaunchMode;
#[cfg(target_os = "windows")]
use auto_launch::WindowsEnableMode;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub const AUTOSTART_ARG: &str = "--autostart";

#[cfg(target_os = "macos")]
const AUTOSTART_APP_NAME: &str = "io.github.vibebar.desktop";
#[cfg(not(target_os = "macos"))]
const AUTOSTART_APP_NAME: &str = "VibeBar";

#[cfg(target_os = "macos")]
const MACOS_BUNDLE_ID: &str = "io.github.vibebar.desktop";
#[cfg(target_os = "macos")]
const MACOS_LAUNCH_AGENT_EXTRA: &str = "<key>ProcessType</key>\n  <string>Interactive</string>";

#[allow(dead_code)]
fn resolve_linux_appimage_or_exe(appimage_env: Option<&OsStr>, current_exe: PathBuf) -> PathBuf {
    if let Some(raw) = appimage_env {
        if !raw.is_empty() {
            let candidate = PathBuf::from(raw);
            if candidate.is_absolute() && candidate.exists() {
                return candidate;
            }
        }
    }
    current_exe
}

fn resolve_launch_executable_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Failed to resolve current executable path: {e}"))?;

    #[cfg(target_os = "macos")]
    {
        Ok(exe.canonicalize().unwrap_or(exe))
    }

    #[cfg(target_os = "linux")]
    {
        let appimage = std::env::var_os("APPIMAGE");
        Ok(resolve_linux_appimage_or_exe(appimage.as_deref(), exe))
    }

    #[cfg(target_os = "windows")]
    {
        Ok(exe)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(exe)
    }
}

pub fn has_autostart_arg<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().any(|arg| arg.as_ref() == AUTOSTART_ARG)
}

fn build_auto_launch() -> Result<AutoLaunch, String> {
    let exe_path = resolve_launch_executable_path()?;
    let exe_str = exe_path.to_str().ok_or_else(|| {
        format!(
            "Executable path is not valid UTF-8: {}",
            exe_path.display()
        )
    })?;

    let mut builder = AutoLaunchBuilder::new();
    builder.set_app_name(AUTOSTART_APP_NAME);
    builder.set_app_path(exe_str);
    builder.set_args(&[AUTOSTART_ARG]);

    #[cfg(target_os = "macos")]
    {
        builder.set_macos_launch_mode(MacOSLaunchMode::LaunchAgent);
        builder.set_bundle_identifiers(&[MACOS_BUNDLE_ID]);
        builder.set_agent_extra_config(MACOS_LAUNCH_AGENT_EXTRA);
    }

    #[cfg(target_os = "windows")]
    {
        builder.set_windows_enable_mode(WindowsEnableMode::CurrentUser);
    }

    #[cfg(target_os = "linux")]
    {
        builder.set_linux_launch_mode(LinuxLaunchMode::XdgAutostart);
    }

    builder
        .build()
        .map_err(|e| format!("Failed to initialize autostart manager: {e}"))
}

#[cfg(target_os = "macos")]
fn ensure_macos_launch_agents_dir() -> Result<(), String> {
    if let Some(home) = dirs::home_dir() {
        let dir = home.join("Library").join("LaunchAgents");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to prepare LaunchAgents directory: {e}"))?;
    }
    Ok(())
}

pub fn is_enabled() -> Result<bool, String> {
    let auto = build_auto_launch()?;
    auto.is_enabled()
        .map_err(|e| format!("Failed to query autostart status: {e}"))
}

pub fn is_enabled_or_false() -> bool {
    is_enabled().unwrap_or(false)
}

pub fn set_enabled(enabled: bool) -> Result<bool, String> {
    let auto = build_auto_launch()?;
    if enabled {
        #[cfg(target_os = "macos")]
        ensure_macos_launch_agents_dir()?;
        auto.enable()
            .map_err(|e| format!("Failed to enable launch at login: {e}"))?;
    } else {
        auto.disable()
            .map_err(|e| format!("Failed to disable launch at login: {e}"))?;
    }
    let actual = auto
        .is_enabled()
        .map_err(|e| format!("Failed to verify launch at login status: {e}"))?;
    if actual != enabled {
        return Err(if enabled {
            "OS did not confirm launch at login was enabled".to_string()
        } else {
            "OS did not confirm launch at login was disabled".to_string()
        });
    }
    Ok(actual)
}

#[allow(dead_code)]
fn unescape_xml_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[allow(dead_code)]
fn extract_macos_plist_program_path(plist_xml: &str) -> Option<String> {
    let key_idx = plist_xml.find("<key>ProgramArguments</key>")?;
    let after_key = &plist_xml[key_idx..];
    let array_start = after_key.find("<array>")?;
    let after_array = &after_key[array_start + "<array>".len()..];
    let array_end = after_array.find("</array>")?;
    let array_body = &after_array[..array_end];
    let str_start = array_body.find("<string>")?;
    let after_str = &array_body[str_start + "<string>".len()..];
    let str_end = after_str.find("</string>")?;
    let raw = after_str[..str_end].trim();
    if raw.is_empty() {
        None
    } else {
        Some(unescape_xml_entities(raw))
    }
}

#[allow(dead_code)]
fn extract_xdg_exec_path(desktop_entry: &str) -> Option<String> {
    for line in desktop_entry.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("Exec=") else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() {
            return None;
        }
        if let Some(after_open) = rest.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = after_open.chars();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                } else if ch == '"' {
                    break;
                } else {
                    out.push(ch);
                }
            }
            return if out.is_empty() { None } else { Some(out) };
        }
        let first = rest.split_whitespace().next()?;
        return Some(first.replace("%%", "%"));
    }
    None
}

#[allow(dead_code)]
fn should_reconcile_registered_path(registered: &Path, current_exe: &Path) -> bool {
    registered != current_exe && !registered.exists()
}

/// If a release binary starts up with autostart already enabled, but the registered
/// executable path was moved or deleted (e.g. dragged from ~/Downloads to /Applications,
/// or a Linux AppImage was replaced with a newer filename), refresh the entry so login
/// launch keeps working without overwriting valid alternate installs or dev builds.
#[cfg(not(debug_assertions))]
pub fn reconcile_stale_entry_if_needed() {
    let Ok(true) = is_enabled() else {
        return;
    };
    let Ok(current_exe) = resolve_launch_executable_path() else {
        return;
    };

    #[cfg(target_os = "macos")]
    {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let plist_path = home
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{AUTOSTART_APP_NAME}.plist"));
        let Ok(xml) = std::fs::read_to_string(&plist_path) else {
            return;
        };
        if let Some(registered) = extract_macos_plist_program_path(&xml) {
            if should_reconcile_registered_path(Path::new(&registered), &current_exe) {
                let _ = set_enabled(true);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let Some(config_dir) = dirs::config_dir() else {
            return;
        };
        let desktop_path = config_dir
            .join("autostart")
            .join(format!("{AUTOSTART_APP_NAME}.desktop"));
        let Ok(content) = std::fs::read_to_string(&desktop_path) else {
            return;
        };
        if let Some(registered) = extract_xdg_exec_path(&content) {
            if should_reconcile_registered_path(Path::new(&registered), &current_exe) {
                let _ = set_enabled(true);
            }
        }
    }
}

#[cfg(debug_assertions)]
pub fn reconcile_stale_entry_if_needed() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_macos_plist_program_path_with_xml_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
  <dict>
    <key>Label</key>
    <string>io.github.vibebar.desktop</string>
    <key>ProgramArguments</key>
    <array><string>/Applications/VibeBar &amp; Co.app/Contents/MacOS/vibebar</string></array>
    <key>RunAtLoad</key>
    <true/>
  </dict>
</plist>"#;
        assert_eq!(
            extract_macos_plist_program_path(xml).as_deref(),
            Some("/Applications/VibeBar & Co.app/Contents/MacOS/vibebar")
        );
    }

    #[test]
    fn extracts_xdg_exec_path_quoted_and_unquoted() {
        let unquoted = "[Desktop Entry]\nName=VibeBar\nExec=/usr/bin/vibebar \n";
        assert_eq!(
            extract_xdg_exec_path(unquoted).as_deref(),
            Some("/usr/bin/vibebar")
        );

        let quoted =
            "[Desktop Entry]\nName=VibeBar\nExec=\"/home/user/My Apps/VibeBar.AppImage\" \n";
        assert_eq!(
            extract_xdg_exec_path(quoted).as_deref(),
            Some("/home/user/My Apps/VibeBar.AppImage")
        );
    }

    #[test]
    fn linux_appimage_env_only_overrides_when_absolute_and_existing() {
        let fallback = PathBuf::from("/usr/bin/vibebar");
        let missing = OsStr::new("/nonexistent/VibeBar.AppImage");
        assert_eq!(resolve_linux_appimage_or_exe(Some(missing), fallback.clone()), fallback);
        assert_eq!(resolve_linux_appimage_or_exe(None, fallback.clone()), fallback);

        let current = std::env::current_exe().unwrap();
        assert_eq!(
            resolve_linux_appimage_or_exe(Some(current.as_os_str()), fallback),
            current
        );
    }

    #[test]
    fn reconciles_only_when_registered_path_is_different_and_missing() {
        let current = std::env::current_exe().unwrap();
        assert!(!should_reconcile_registered_path(&current, &current));
        let missing = PathBuf::from("/definitely/missing/VibeBar.app/Contents/MacOS/vibebar");
        assert!(should_reconcile_registered_path(&missing, &current));
    }

    #[test]
    fn builds_auto_launch_instance_for_current_process() {
        let auto = build_auto_launch().expect("AutoLaunch builder should succeed");
        assert_eq!(auto.get_app_name(), AUTOSTART_APP_NAME);
        assert!(!auto.get_app_path().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_launch_agent_enable_validate_and_disable_roundtrip() {
        let exe = resolve_launch_executable_path().expect("resolve exe");
        let exe_str = exe.to_str().expect("utf8 exe path");
        let test_label = format!("io.github.vibebar.desktop.test.{}", std::process::id());
        let plist_path = dirs::home_dir()
            .expect("home dir")
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{test_label}.plist"));

        struct PlistCleanup(PathBuf);
        impl Drop for PlistCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = PlistCleanup(plist_path.clone());

        ensure_macos_launch_agents_dir().expect("create LaunchAgents dir");
        let auto = AutoLaunchBuilder::new()
            .set_app_name(&test_label)
            .set_app_path(exe_str)
            .set_args(&[AUTOSTART_ARG])
            .set_macos_launch_mode(MacOSLaunchMode::LaunchAgent)
            .set_bundle_identifiers(&[MACOS_BUNDLE_ID])
            .set_agent_extra_config(MACOS_LAUNCH_AGENT_EXTRA)
            .build()
            .expect("build test AutoLaunch");

        assert!(!auto.is_enabled().expect("initial is_enabled"));
        auto.enable().expect("enable test launch agent");
        assert!(auto.is_enabled().expect("enabled is_enabled"));
        assert!(plist_path.is_file(), "plist should exist on disk");

        let xml = std::fs::read_to_string(&plist_path).expect("read plist");
        assert_eq!(
            extract_macos_plist_program_path(&xml).as_deref(),
            Some(exe_str)
        );
        assert!(xml.contains(AUTOSTART_ARG));
        assert!(xml.contains(MACOS_BUNDLE_ID));
        assert!(xml.contains("<key>ProcessType</key>"));
        assert!(xml.contains("<string>Interactive</string>"));

        let lint = std::process::Command::new("/usr/bin/plutil")
            .args(["-lint", "-s"])
            .arg(&plist_path)
            .status()
            .expect("invoke plutil");
        assert!(lint.success(), "generated LaunchAgent plist failed plutil -lint");

        auto.disable().expect("disable test launch agent");
        assert!(!auto.is_enabled().expect("disabled is_enabled"));
        assert!(!plist_path.exists(), "plist should be removed on disable");
    }

    #[test]
    fn detects_autostart_cli_flag() {
        assert!(!has_autostart_arg(["vibebar"]));
        assert!(has_autostart_arg(["vibebar", AUTOSTART_ARG]));
        assert!(!has_autostart_arg(["vibebar", "--autostart=false"]));
    }
}
