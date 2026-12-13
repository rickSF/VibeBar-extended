//! Desktop launches don't source shell profiles. Keep the session's PATH first and
//! use only known installation roots as fallbacks, without running a login shell.
use portable_pty::CommandBuilder;
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn prepare_desktop_path() {
    let Some(home) = dirs::home_dir() else { return };
    let inherited = env::var_os("PATH").unwrap_or_default();
    let path = desktop_path(&home, &inherited, |key| env::var_os(key).map(PathBuf::from));
    // Called at process startup, before Tauri or the refresh workers start threads.
    if path != inherited {
        env::set_var("PATH", path);
    }
}

fn desktop_path(home: &Path, inherited: &OsStr, var: impl Fn(&str) -> Option<PathBuf>) -> OsString {
    let mut paths = Vec::new();
    for dir in env::split_paths(inherited).filter(|dir| dir.is_absolute()) {
        if !paths.contains(&dir) {
            paths.push(dir);
        }
    }
    let mut append = |dir: PathBuf| {
        if dir.is_absolute()
            && env::join_paths([&dir]).is_ok()
            && !paths.contains(&dir)
            && dir.is_dir()
        {
            paths.push(dir);
        }
    };
    for dir in ["/usr/local/bin", "/usr/bin", "/bin"] {
        append(dir.into());
    }
    let root =
        |key: &str, fallback: PathBuf| var(key).filter(|p| p.is_absolute()).unwrap_or(fallback);
    let data = root("XDG_DATA_HOME", home.join(".local/share"));
    for key in ["NPM_CONFIG_PREFIX", "npm_config_prefix"] {
        if let Some(prefix) = var(key) {
            append(prefix.join("bin"));
        }
    }
    append(root("PNPM_HOME", data.join("pnpm")));
    append(root("MISE_DATA_DIR", data.join("mise")).join("shims"));
    for rel in [
        ".local/bin",
        ".npm-global/bin",
        ".volta/bin",
        ".bun/bin",
        ".cargo/bin",
        ".asdf/shims",
    ] {
        append(home.join(rel));
    }
    let fnm = root("FNM_DIR", data.join("fnm"));
    append(fnm.join("aliases/default/bin"));
    for (base, suffix) in [
        (fnm.join("node-versions"), "installation/bin"),
        (
            root("NVM_DIR", home.join(".nvm")).join("versions/node"),
            "bin",
        ),
    ] {
        let Ok(entries) = base.read_dir() else {
            continue;
        };
        let mut versions = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Ok(version) =
                semver::Version::parse(name.to_string_lossy().trim_start_matches('v'))
            {
                versions.push((version, entry.path().join(suffix)));
            }
        }
        versions.sort_unstable_by(|a, b| b.cmp(a));
        for (_, bin) in versions {
            append(bin);
        }
    }
    env::join_paths(paths).unwrap_or_else(|_| inherited.to_owned())
}

// AppImage's AppRun injects its own binaries and shared libraries. Keep those
// inside VibeBar/WebKit, never in a host CLI, browser or file manager.
fn host_overrides(path: Option<&OsStr>) -> Vec<(&'static str, Option<OsString>)> {
    let Some(root) = env::var_os("APPDIR").map(PathBuf::from) else {
        return Vec::new();
    };
    // A manually extracted AppRun sets APPDIR alone. Never strip host paths
    // just because a parent launcher happened to export its own APPDIR.
    if !env::current_exe().is_ok_and(|exe| is_bundle_executable(&root, &exe)) {
        return Vec::new();
    }
    appimage_overrides(&root, |key| {
        path.filter(|_| key == "PATH")
            .map(OsStr::to_owned)
            .or_else(|| env::var_os(key))
    })
}

pub(crate) fn is_bundle_executable(root: &Path, exe: &Path) -> bool {
    root.is_absolute() && root.parent().is_some() && exe.starts_with(root.join("usr/bin"))
}

fn appimage_overrides(
    root: &Path,
    get: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, Option<OsString>)> {
    let mut changes = vec![("APPDIR", None), ("APPIMAGE", None)];
    for key in [
        "PATH",
        "LD_LIBRARY_PATH",
        "PYTHONHOME",
        "PYTHONPATH",
        "PERLLIB",
        "QT_PLUGIN_PATH",
        "GST_PLUGIN_SYSTEM_PATH",
        "GST_PLUGIN_PATH",
        "XDG_DATA_DIRS",
        "GTK_PATH",
        "GTK_DATA_PREFIX",
        "GTK_EXE_PREFIX",
        "GTK_IM_MODULE_FILE",
        "GI_TYPELIB_PATH",
        "GIO_MODULE_DIR",
        "GIO_EXTRA_MODULES",
        "GSETTINGS_SCHEMA_DIR",
        "GDK_PIXBUF_MODULE_FILE",
        "GDK_PIXBUF_MODULEDIR",
        "GST_PLUGIN_SYSTEM_PATH_1_0",
        "GST_PLUGIN_PATH_1_0",
        "GST_PLUGIN_SCANNER_1_0",
        "GST_PTP_HELPER_1_0",
        "WEBKIT_EXEC_PATH",
    ] {
        let Some(value) = get(key) else { continue };
        let mut dirs: Vec<_> = env::split_paths(&value).collect();
        if dirs.iter().any(|dir| dir.starts_with(root)) {
            dirs.retain(|dir| !dir.starts_with(root) && !dir.as_os_str().is_empty());
            let filtered = env::join_paths(dirs).ok().filter(|value| !value.is_empty());
            changes.push((key, filtered));
        }
    }
    changes
}

pub(crate) fn host_command(name: &str) -> Command {
    let mut cmd = Command::new(name);
    prepare_command(&mut cmd);
    cmd
}

pub(crate) fn prepare_command(cmd: &mut Command) {
    let path = cmd
        .get_envs()
        .find(|(key, _)| *key == "PATH")
        .and_then(|(_, value)| value);
    for (key, value) in host_overrides(path) {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
}

pub(crate) fn prepare_pty(cmd: &mut CommandBuilder) {
    for (key, value) in host_overrides(cmd.get_env("PATH")) {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_path_fills_missing_tools_after_inherited_search_dirs() {
        let home = env::temp_dir().join(format!("vibebar-linux-path-{}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        let bins = [
            "npm/bin",
            "data/pnpm",
            "data/mise/shims",
            ".local/bin",
            "data/fnm/node-versions/v22.1.0/installation/bin",
            "data/fnm/node-versions/v9.0.0/installation/bin",
            ".nvm/versions/node/v20.0.0/bin",
        ]
        .map(|bin| home.join(bin));
        for dir in &bins {
            std::fs::create_dir_all(dir).unwrap();
        }
        let path = desktop_path(
            &home,
            OsStr::new("/opt/custom:/usr/bin::.:/opt/custom"),
            |key| match key {
                "NPM_CONFIG_PREFIX" => Some(home.join("npm")),
                "XDG_DATA_HOME" => Some(home.join("data")),
                "PNPM_HOME" => Some("relative".into()),
                _ => None,
            },
        );
        std::fs::remove_dir_all(&home).unwrap();
        let paths: Vec<_> = env::split_paths(&path).collect();
        assert_eq!(
            &paths[..2],
            &[PathBuf::from("/opt/custom"), PathBuf::from("/usr/bin")]
        );
        assert!(paths.iter().all(|path| path.is_absolute()));
        assert_eq!(
            paths
                .iter()
                .filter(|p| p.starts_with("/opt/custom"))
                .count(),
            1
        );
        assert!(paths.ends_with(&bins));
    }

    #[test]
    fn extracted_apprun_is_identified_without_an_image_file() {
        let root = Path::new("/home/test/squashfs-root");
        assert!(is_bundle_executable(root, &root.join("usr/bin/vibebar")));
        assert!(!is_bundle_executable(root, Path::new("/usr/bin/vibebar")));
        assert!(!is_bundle_executable(
            Path::new("/"),
            Path::new("/usr/bin/vibebar")
        ));
    }

    #[test]
    fn appimage_filters_its_mount_only_and_removes_bundle_only_settings() {
        let changes = appimage_overrides(Path::new("/tmp/.mount_app"), |key| match key {
            "PATH" => Some("/opt/node:/tmp/.mount_app/usr/bin:/usr/bin".into()),
            "GTK_DATA_PREFIX" => Some("/tmp/.mount_app".into()),
            "GIO_MODULE_DIR" => Some("/tmp/.mount_app/usr/lib/gio/modules".into()),
            "LD_LIBRARY_PATH" => Some("/tmp/.mount_app/usr/lib:".into()),
            "PYTHONHOME" => Some("/tmp/.mount_app/usr/".into()),
            "PYTHONPATH" => Some("/tmp/.mount_app/usr/share/pyshared/:/opt/python:".into()),
            "PERLLIB" => Some("/tmp/.mount_app/usr/share/perl5/:".into()),
            "QT_PLUGIN_PATH" => Some("/tmp/.mount_app/usr/lib/qt5/plugins/:/opt/qt".into()),
            "GST_PLUGIN_SYSTEM_PATH" => Some("/tmp/.mount_app/usr/lib/gstreamer:".into()),
            "XDG_DATA_DIRS" => Some("/tmp/.mount_app-other/share:/usr/share".into()),
            "GST_PLUGIN_PATH_1_0" => Some("/usr/lib/gstreamer-1.0".into()),
            _ => None,
        });
        assert_eq!(
            changes,
            [
                ("APPDIR", None),
                ("APPIMAGE", None),
                ("PATH", Some("/opt/node:/usr/bin".into())),
                ("LD_LIBRARY_PATH", None),
                ("PYTHONHOME", None),
                ("PYTHONPATH", Some("/opt/python".into())),
                ("PERLLIB", None),
                ("QT_PLUGIN_PATH", Some("/opt/qt".into())),
                ("GST_PLUGIN_SYSTEM_PATH", None),
                ("GTK_DATA_PREFIX", None),
                ("GIO_MODULE_DIR", None),
            ]
        );
    }
}
