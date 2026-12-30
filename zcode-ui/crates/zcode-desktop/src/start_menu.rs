use std::{
    env, fs, io,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize, IPersistFile,
        },
        UI::Shell::{
            FOLDERID_LocalAppData, FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT,
            SHGetKnownFolderPath, ShellLink,
        },
    },
    core::{GUID, HSTRING, Interface},
};

pub fn register_on_first_launch() {
    // Keep Shell COM off the WebView thread. A broken profile must not prevent startup.
    let _ = std::thread::Builder::new()
        .name("start-menu".into())
        .spawn(|| {
            if let Err(err) = register() {
                eprintln!("ZCode Start menu: {err}");
            }
        });
}

fn known_folder(id: &GUID) -> io::Result<PathBuf> {
    // SAFETY: the successful call returns a terminated string owned by the caller.
    unsafe {
        let ptr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).map_err(io::Error::other)?;
        let path = PathBuf::from(std::ffi::OsString::from_wide(ptr.as_wide()));
        CoTaskMemFree(Some(ptr.0.cast()));
        Ok(path)
    }
}

fn register() -> io::Result<()> {
    let marker = known_folder(&FOLDERID_LocalAppData)?.join("ZCode/start-menu-v1");
    let link = known_folder(&FOLDERID_Programs)?.join("ZCode.lnk");
    ensure(&env::current_exe()?, &link, &marker)
}

fn ensure(exe: &Path, link: &Path, marker: &Path) -> io::Result<()> {
    if marker.try_exists()? {
        return Ok(());
    }
    if !link.try_exists()? {
        fs::create_dir_all(link.parent().unwrap())?;
        save_link(exe, link).map_err(io::Error::other)?;
    }
    fs::create_dir_all(marker.parent().unwrap())?;
    fs::write(marker, b"1")
}

fn save_link(exe: &Path, path: &Path) -> windows::core::Result<()> {
    // SAFETY: all COM objects are created, used and dropped in this apartment.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| {
            let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let target = HSTRING::from(exe);
            shell.SetPath(&target)?;
            shell.SetWorkingDirectory(&HSTRING::from(exe.parent().unwrap()))?;
            shell.SetIconLocation(&target, 0)?;
            shell
                .cast::<IPersistFile>()?
                .Save(&HSTRING::from(path), true)
        })();
        CoUninitialize();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_launch_preserves_custom_links_and_manual_removal() -> io::Result<()> {
        let dir = env::temp_dir().join(format!("ZCode-Ярлык-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let marker = dir.join("profile/registered");
        let link = dir.join("Programs/ZCode.lnk");
        let exe = env::current_exe()?;
        fs::write(dir.join("Programs"), b"blocked")?;
        assert!(ensure(&exe, &link, &marker).is_err());
        assert!(!marker.exists());
        fs::remove_file(dir.join("Programs"))?;
        ensure(&exe, &link, &marker)?;
        assert!(fs::metadata(&link)?.len() > 76);
        assert!(marker.exists());
        fs::remove_file(&link)?;
        ensure(&exe, &link, &marker)?;
        assert!(!link.exists());
        fs::remove_file(&marker)?;
        fs::write(&link, b"custom")?;
        ensure(&exe, &link, &marker)?;
        assert_eq!(fs::read(&link)?, b"custom");
        fs::remove_dir_all(dir)
    }
}
