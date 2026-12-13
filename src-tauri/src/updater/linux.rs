//! Keep installation tied to the format of the running bundle. Only polkit
//! may request authorization for a Debian package.
use super::InstallOutcome;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use tauri::utils::{config::BundleType, platform::bundle_type};
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_updater::Update;

const PKEXEC: &str = "/usr/bin/pkexec";
const DPKG: &str = "/usr/bin/dpkg";

pub(super) enum Target {
    Deb,
    AppImage,
}

pub(super) fn install_target<R: Runtime>(app: &AppHandle<R>) -> Option<Target> {
    match bundle_type()? {
        BundleType::Deb if Path::new(PKEXEC).is_file() && Path::new(DPKG).is_file() => {
            Some(Target::Deb)
        }
        BundleType::AppImage => {
            let env = app.env();
            let root = Path::new(env.appdir.as_ref()?);
            let exe = std::env::current_exe().ok()?;
            valid_image(root, &exe, env.appimage.as_deref().map(Path::new))
                .then_some(Target::AppImage)
        }
        _ => None,
    }
}

fn valid_image(root: &Path, exe: &Path, image: Option<&Path>) -> bool {
    // Without APPIMAGE, the updater would replace usr/bin/vibebar inside
    // an extracted AppDir with the entire image.
    crate::linux_env::is_bundle_executable(root, exe)
        && image.is_some_and(|p| p.is_absolute() && !p.starts_with(root) && p.is_file())
}

pub(super) async fn install(
    target: Target,
    update: Update,
    bytes: Vec<u8>,
) -> Result<InstallOutcome, String> {
    tauri::async_runtime::spawn_blocking(move || match target {
        Target::AppImage => update
            .install(&bytes)
            .map(|()| InstallOutcome::Installed)
            .map_err(|e| e.to_string()),
        Target::Deb => {
            // Retain the plugin's signature and signed-version checks even
            // though we bypass its password / sudo fallback chain.
            update.verify(&bytes).map_err(|e| e.to_string())?;
            install_deb(&bytes, Command::status)
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

fn install_deb(
    bytes: &[u8],
    run: impl FnOnce(&mut Command) -> io::Result<ExitStatus>,
) -> Result<InstallOutcome, String> {
    if !infer::archive::is_deb(bytes) {
        return Err("The update is not a Debian package.".into());
    }
    let mut package = tempfile::Builder::new()
        .prefix("vibebar-")
        .suffix(".deb")
        .tempfile()
        .map_err(|e| e.to_string())?;
    package.write_all(bytes).map_err(|e| e.to_string())?;
    let mut command = Command::new(PKEXEC);
    command
        .args(["--disable-internal-agent", DPKG, "-i"])
        .arg(package.path())
        .stdin(Stdio::null());
    // A dismissed dialog (126) is final. All other failures are final too.
    let status = run(&mut command).map_err(|e| e.to_string())?;
    match status.code() {
        Some(0) => Ok(InstallOutcome::Installed),
        Some(126) => Ok(InstallOutcome::Cancelled),
        _ => Err(format!(
            "Debian update failed ({status}). Please install the release manually."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn only_external_appimage_files_can_be_update_targets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("squashfs-root");
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        let exe = root.join("usr/bin/vibebar");
        let image = dir.path().join("VibeBar.AppImage");
        std::fs::write(&exe, []).unwrap();
        assert!(!valid_image(&root, &exe, None));
        assert!(!valid_image(&root, &exe, Some(&exe)));
        assert!(!valid_image(&root, &exe, Some(&image)));
        std::fs::write(&image, []).unwrap();
        assert!(valid_image(&root, &exe, Some(&image)));
        assert!(!valid_image(
            &root,
            Path::new("/usr/bin/vibebar"),
            Some(&image)
        ));
    }

    #[test]
    fn deb_authorization_is_single_attempt_and_cleans_up_on_every_exit() {
        let bytes = b"!<arch>\ndebian-binary   ";
        for code in [0, 126, 127, 1] {
            let mut path = None;
            let result = install_deb(bytes, |cmd| {
                assert_eq!(cmd.get_program(), PKEXEC);
                let mut args: Vec<_> = cmd.get_args().collect();
                let file = Path::new(args.pop().unwrap());
                assert_eq!(args, ["--disable-internal-agent", DPKG, "-i"]);
                assert_eq!(std::fs::read(file).unwrap(), bytes);
                path = Some(file.to_owned());
                Ok(ExitStatus::from_raw(code << 8))
            });
            assert!(!path.unwrap().exists());
            match code {
                0 => assert!(matches!(result, Ok(InstallOutcome::Installed))),
                126 => assert!(matches!(result, Ok(InstallOutcome::Cancelled))),
                _ => assert!(result.is_err()),
            }
        }
        assert!(install_deb(b"invalid", |_| panic!("unexpected authorization")).is_err());
    }
}
