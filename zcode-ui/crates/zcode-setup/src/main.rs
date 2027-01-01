#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use flate2::{Compression, read::GzDecoder, write::GzEncoder};

const PAYLOAD_BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.zpak"));
const ZPAK_MAGIC: &[u8; 4] = b"ZPK1";

const DEFAULT_MCP_JSON: &str = "{\n  \"mcpServers\": {}\n}\n";
const DEFAULT_AGENTS_MD: &str = "\
# ZCode Workspace Instructions\n\n\
- Пиши кратко и по делу.\n\
- Все скиллы этого рабочего пространства лежат в `.zcode/skills/<name>/SKILL.md`.\n\
- Конфигурация MCP-серверов: `.zcode/mcp.json`.\n\
";
const DEFAULT_MEMORY_MD: &str = "\
# Memory Index\n\n\
Сюда агент может записывать краткий индекс решений, путей и настроек проекта.\n\
";
const DEFAULT_SKILLS_README: &str = "\
# ZCode Skills\n\n\
Кладите сюда папки со скиллами в формате `<skill-name>/SKILL.md`.\n\
ZCode автоматически подхватывает эту папку при запуске из текущей директории установки.\n\
";

fn read_u32_le<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64_le<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

fn collect_files(root: &Path, cur: &Path, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(cur)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(io::Error::other)?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

fn pack_zpak(stage_dir: &Path, out_file: &Path) -> io::Result<usize> {
    let mut files = Vec::new();
    collect_files(stage_dir, stage_dir, &mut files)?;
    if let Some(parent) = out_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(out_file)?;
    let mut gz = GzEncoder::new(file, Compression::default());
    gz.write_all(ZPAK_MAGIC)?;
    gz.write_all(&(files.len() as u32).to_le_bytes())?;
    for (rel, path) in &files {
        let rel_bytes = rel.as_bytes();
        let meta = fs::metadata(path)?;
        gz.write_all(&(rel_bytes.len() as u32).to_le_bytes())?;
        gz.write_all(rel_bytes)?;
        gz.write_all(&meta.len().to_le_bytes())?;
        let mut src = File::open(path)?;
        io::copy(&mut src, &mut gz)?;
    }
    gz.finish()?;
    Ok(files.len())
}

fn sanitize_rel_path(rel: &str) -> io::Result<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Unsafe archive entry path: {rel}"),
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Empty archive entry path",
        ));
    }
    Ok(clean)
}

fn unpack_zpak<F>(bytes: &[u8], target_dir: &Path, mut on_progress: F) -> io::Result<usize>
where
    F: FnMut(usize, usize, &str),
{
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Установщик собран без встроенного пакета payload.zpak",
        ));
    }
    fs::create_dir_all(target_dir)?;
    let mut gz = GzDecoder::new(bytes);
    let mut magic = [0u8; 4];
    gz.read_exact(&mut magic)?;
    if &magic != ZPAK_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Повреждённый заголовок пакета ZCode",
        ));
    }
    let total = read_u32_le(&mut gz)? as usize;
    let mut buf = vec![0u8; 64 * 1024];

    for idx in 0..total {
        let path_len = read_u32_le(&mut gz)? as usize;
        let mut path_bytes = vec![0u8; path_len];
        gz.read_exact(&mut path_bytes)?;
        let rel = String::from_utf8(path_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 path"))?;
        let file_len = read_u64_le(&mut gz)?;
        let dest = target_dir.join(sanitize_rel_path(&rel)?);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        on_progress(idx, total, &rel);
        let mut out = File::create(&dest)?;
        let mut remaining = file_len;
        while remaining > 0 {
            let chunk = (remaining as usize).min(buf.len());
            gz.read_exact(&mut buf[..chunk])?;
            out.write_all(&buf[..chunk])?;
            remaining -= chunk as u64;
        }
    }
    Ok(total)
}

fn write_if_missing(path: &Path, content: &str) -> io::Result<()> {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
    }
    Ok(())
}

fn init_workspace_dirs(target_dir: &Path) -> io::Result<()> {
    let zcode_dir = target_dir.join(".zcode");
    fs::create_dir_all(zcode_dir.join("skills"))?;
    fs::create_dir_all(zcode_dir.join("commands"))?;
    fs::create_dir_all(target_dir.join("zcode-ui").join(".state"))?;

    write_if_missing(&zcode_dir.join("mcp.json"), DEFAULT_MCP_JSON)?;
    write_if_missing(&zcode_dir.join("AGENTS.md"), DEFAULT_AGENTS_MD)?;
    write_if_missing(&zcode_dir.join("MEMORY.md"), DEFAULT_MEMORY_MD)?;
    write_if_missing(
        &zcode_dir.join("skills").join("README.md"),
        DEFAULT_SKILLS_README,
    )?;
    Ok(())
}

#[cfg(windows)]
mod win_setup {
    use std::{
        env, fs, io,
        os::windows::{ffi::OsStringExt, process::CommandExt},
        path::{Path, PathBuf},
        process::Command,
    };

    use serde::Deserialize;
    use tao::{
        dpi::LogicalSize,
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        platform::windows::WindowExtWindows,
        window::{Icon, Window, WindowBuilder},
    };
    use windows::{
        Win32::{
            Foundation::{ERROR_CANCELLED, HWND},
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize, IPersistFile,
            },
            UI::Shell::{
                FOLDERID_Desktop, FOLDERID_LocalAppData, FOLDERID_Programs, FOS_FORCEFILESYSTEM,
                FOS_NOCHANGEDIR, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellLinkW,
                KF_FLAG_DEFAULT, SHGetKnownFolderPath, SIGDN_FILESYSPATH, ShellLink,
            },
        },
        core::{GUID, HSTRING, Interface},
    };
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use wry::{WebContext, WebViewBuilder};

    use super::{PAYLOAD_BYTES, init_workspace_dirs, unpack_zpak};

    const ICON_RGBA: &[u8] = include_bytes!("../../zcode-desktop/assets/app_icon_64x64.rgba");
    const UI_HTML: &str = include_str!("ui.html");

    #[derive(Debug)]
    enum SetupEvent {
        Ipc(String),
        Progress(u8, String),
        Done(String, bool),
        Error(String),
    }

    #[derive(Deserialize)]
    #[serde(tag = "cmd", rename_all = "snake_case")]
    enum UiCommand {
        Ready,
        Browse,
        Install {
            dir: String,
            #[serde(rename = "startMenu")]
            start_menu: bool,
            desktop: bool,
            launch: bool,
        },
        OpenFolder {
            dir: String,
        },
        LaunchAndClose {
            dir: String,
        },
        Close,
    }

    fn known_folder(id: &GUID) -> io::Result<PathBuf> {
        unsafe {
            let ptr =
                SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).map_err(io::Error::other)?;
            let path = PathBuf::from(std::ffi::OsString::from_wide(ptr.as_wide()));
            CoTaskMemFree(Some(ptr.0.cast()));
            Ok(path)
        }
    }

    pub fn default_install_dir() -> PathBuf {
        known_folder(&FOLDERID_LocalAppData)
            .unwrap_or_else(|_| PathBuf::from(r"C:\"))
            .join("Programs")
            .join("ZCode")
    }

    pub fn normalize_install_dir(raw: &Path) -> PathBuf {
        // Protect against installing directly into a drive root (e.g. D:\ or C:\)
        let is_root = raw.parent().is_none()
            || raw
                .components()
                .all(|c| matches!(c, std::path::Component::Prefix(_) | std::path::Component::RootDir));
        if is_root {
            raw.join("ZCode")
        } else {
            raw.to_path_buf()
        }
    }

    fn save_shortcut(exe: &Path, lnk_path: &Path) -> io::Result<()> {
        if let Some(parent) = lnk_path.parent() {
            fs::create_dir_all(parent)?;
        }
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .map_err(io::Error::other)?;
            let res = (|| -> windows::core::Result<()> {
                let shell: IShellLinkW =
                    CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                let target = HSTRING::from(exe);
                shell.SetPath(&target)?;
                if let Some(parent) = exe.parent() {
                    shell.SetWorkingDirectory(&HSTRING::from(parent))?;
                }
                shell.SetIconLocation(&target, 0)?;
                shell.SetDescription(&HSTRING::from("ZCode Desktop"))?;
                shell
                    .cast::<IPersistFile>()?
                    .Save(&HSTRING::from(lnk_path), true)
            })();
            CoUninitialize();
            res.map_err(io::Error::other)
        }
    }

    fn create_shortcuts(target_dir: &Path, start_menu: bool, desktop: bool) -> io::Result<()> {
        let exe = target_dir.join("ZCode.exe");
        if start_menu {
            let lnk = known_folder(&FOLDERID_Programs)?.join("ZCode.lnk");
            save_shortcut(&exe, &lnk)?;
        }
        if desktop {
            let lnk = known_folder(&FOLDERID_Desktop)?.join("ZCode.lnk");
            save_shortcut(&exe, &lnk)?;
        }
        Ok(())
    }

    fn stop_running_in_target(target_dir: &Path) {
        let exe = target_dir.join("ZCode.exe");
        if !exe.exists() {
            return;
        }
        let escaped = exe.to_string_lossy().replace('\'', "''");
        let ps = format!(
            "Get-Process ZCode -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -eq '{escaped}' }} | Stop-Process -Force"
        );
        let _ = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
            .creation_flags(0x0800_0000)
            .status();
        std::thread::sleep(std::time::Duration::from_millis(450));
    }

    pub fn install_headless(target_dir: &Path, start_menu: bool, desktop: bool) -> io::Result<()> {
        stop_running_in_target(target_dir);
        unpack_zpak(PAYLOAD_BYTES, target_dir, |_, _, _| {})?;
        init_workspace_dirs(target_dir)?;
        create_shortcuts(target_dir, start_menu, desktop)?;
        Ok(())
    }

    fn pick_folder(owner: &Window) -> Option<String> {
        unsafe {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let flags = dialog.GetOptions().ok()?
                | FOS_PICKFOLDERS
                | FOS_FORCEFILESYSTEM
                | FOS_NOCHANGEDIR;
            dialog.SetOptions(flags).ok()?;
            dialog
                .SetTitle(&HSTRING::from("Выберите папку для установки ZCode Desktop"))
                .ok()?;
            if let Err(err) = dialog.Show(Some(HWND(owner.hwnd() as _))) {
                if err.code() == ERROR_CANCELLED.to_hresult() {
                    return None;
                }
                return None;
            }
            let item = dialog.GetResult().ok()?;
            let ptr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = ptr.to_string().ok();
            CoTaskMemFree(Some(ptr.0.cast()));
            path
        }
    }

    fn launch_zcode(target_dir: &Path) {
        let exe = target_dir.join("ZCode.exe");
        let _ = Command::new(&exe).current_dir(target_dir).spawn();
    }

    fn open_in_explorer(target_dir: &Path) {
        let _ = Command::new("explorer.exe").arg(target_dir).spawn();
    }

    fn enable_dark_titlebar(window: &Window) {
        let hwnd = window.hwnd() as windows_sys::Win32::Foundation::HWND;
        let dark: i32 = 1;
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                (&dark as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }

    pub fn run_gui() -> io::Result<()> {
        let event_loop = EventLoopBuilder::<SetupEvent>::with_user_event().build();
        let proxy = event_loop.create_proxy();

        let icon = Icon::from_rgba(ICON_RGBA.to_vec(), 64, 64).ok();
        let window = WindowBuilder::new()
            .with_title("Установка ZCode Desktop")
            .with_inner_size(LogicalSize::new(580.0, 565.0))
            .with_resizable(false)
            .with_window_icon(icon)
            .build(&event_loop)
            .map_err(io::Error::other)?;

        enable_dark_titlebar(&window);

        let webview_dir = env::temp_dir().join("zcode-setup-wv2");
        let _ = fs::create_dir_all(&webview_dir);
        let mut web_context = WebContext::new(Some(webview_dir));

        let ipc_proxy = proxy.clone();
        let webview = WebViewBuilder::new_with_web_context(&mut web_context)
            .with_html(UI_HTML)
            .with_background_color((20, 20, 20, 255))
            .with_ipc_handler(move |req| {
                let _ = ipc_proxy.send_event(SetupEvent::Ipc(req.body().to_string()));
            })
            .build(&window)
            .map_err(io::Error::other)?;

        let default_dir = default_install_dir();
        let payload_mb = format!("{:.1} МБ", PAYLOAD_BYTES.len() as f64 / (1024.0 * 1024.0));

        event_loop.run(move |event, _, control_flow| {
            *control_flow = ControlFlow::Wait;
            match event {
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested,
                    ..
                } => {
                    *control_flow = ControlFlow::Exit;
                }
                Event::UserEvent(SetupEvent::Progress(pct, text)) => {
                    let js = format!(
                        "window.__setupProgress({}, {})",
                        pct,
                        serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".into())
                    );
                    let _ = webview.evaluate_script(&js);
                }
                Event::UserEvent(SetupEvent::Done(dir, auto_launch)) => {
                    if auto_launch {
                        launch_zcode(Path::new(&dir));
                    }
                    let js = format!(
                        "window.__setupDone({})",
                        serde_json::to_string(&dir).unwrap_or_else(|_| "\"\"".into())
                    );
                    let _ = webview.evaluate_script(&js);
                }
                Event::UserEvent(SetupEvent::Error(err)) => {
                    let js = format!(
                        "window.__setupError({})",
                        serde_json::to_string(&err).unwrap_or_else(|_| "\"Ошибка\"".into())
                    );
                    let _ = webview.evaluate_script(&js);
                }
                Event::UserEvent(SetupEvent::Ipc(raw)) => {
                    let Ok(cmd) = serde_json::from_str::<UiCommand>(&raw) else {
                        return;
                    };
                    match cmd {
                        UiCommand::Ready => {
                            let init = serde_json::json!({
                                "defaultDir": default_dir.to_string_lossy(),
                                "exists": default_dir.join("ZCode.exe").exists(),
                                "payloadSizeMb": payload_mb,
                            });
                            let _ = webview.evaluate_script(&format!("window.__setupInit({init})"));
                        }
                        UiCommand::Browse => {
                            if let Some(picked) = pick_folder(&window) {
                                let p = PathBuf::from(&picked);
                                // If user selected a parent folder like D:\Apps, append \ZCode unless it's already a ZCode folder or empty ZCode folder.
                                let final_path = if p.join("ZCode.exe").exists()
                                    || p.file_name()
                                        .and_then(|n| n.to_str())
                                        .is_some_and(|n| n.eq_ignore_ascii_case("zcode"))
                                {
                                    p
                                } else {
                                    p.join("ZCode")
                                };
                                let exists = final_path.join("ZCode.exe").exists();
                                let js = format!(
                                    "window.__setupFolderPicked({}, {})",
                                    serde_json::to_string(&final_path.to_string_lossy())
                                        .unwrap_or_else(|_| "\"\"".into()),
                                    exists
                                );
                                let _ = webview.evaluate_script(&js);
                            }
                        }
                        UiCommand::Install {
                            dir,
                            start_menu,
                            desktop,
                            launch,
                        } => {
                            let bg_proxy = proxy.clone();
                            std::thread::spawn(move || {
                                let target = normalize_install_dir(Path::new(dir.trim()));
                                let _ = bg_proxy.send_event(SetupEvent::Progress(
                                    3,
                                    "Подготовка папки установки...".into(),
                                ));
                                stop_running_in_target(&target);

                                let res = unpack_zpak(
                                    PAYLOAD_BYTES,
                                    &target,
                                    |idx, total, rel| {
                                        let pct = 5 + ((idx * 85) / total.max(1)) as u8;
                                        if idx % 3 == 0 || idx + 1 == total {
                                            let _ = bg_proxy.send_event(SetupEvent::Progress(
                                                pct,
                                                format!("Распаковка: {rel}"),
                                            ));
                                        }
                                    },
                                )
                                .and_then(|_| {
                                    let _ = bg_proxy.send_event(SetupEvent::Progress(
                                        92,
                                        "Создание .zcode\\skills, mcp.json, AGENTS.md...".into(),
                                    ));
                                    init_workspace_dirs(&target)
                                })
                                .and_then(|_| {
                                    let _ = bg_proxy.send_event(SetupEvent::Progress(
                                        97,
                                        "Создание ярлыков...".into(),
                                    ));
                                    create_shortcuts(&target, start_menu, desktop)
                                });

                                match res {
                                    Ok(()) => {
                                        let _ = bg_proxy.send_event(SetupEvent::Done(
                                            target.to_string_lossy().into_owned(),
                                            launch,
                                        ));
                                    }
                                    Err(err) => {
                                        let _ = bg_proxy
                                            .send_event(SetupEvent::Error(err.to_string()));
                                    }
                                }
                            });
                        }
                        UiCommand::OpenFolder { dir } => {
                            open_in_explorer(Path::new(&dir));
                        }
                        UiCommand::LaunchAndClose { dir } => {
                            launch_zcode(Path::new(&dir));
                            *control_flow = ControlFlow::Exit;
                        }
                        UiCommand::Close => {
                            *control_flow = ControlFlow::Exit;
                        }
                    }
                }
                _ => {}
            }
        });
    }
}

fn pack_default_release() -> io::Result<usize> {
    let cwd = env::current_dir()?;
    let exe_src = if cwd.join("target").join("release").join("zcode-desktop.exe").exists() {
        cwd.join("target").join("release").join("zcode-desktop.exe")
    } else {
        cwd.parent().unwrap_or(&cwd).join("ZCode.exe")
    };
    let dist_src = cwd
        .join(".zcode-src")
        .join("packages")
        .join("web")
        .join("dist");
    let stage = env::temp_dir().join(format!("zcode-setup-stage-{}", std::process::id()));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(stage.join("zcode-ui").join(".zcode-src").join("packages").join("web"))?;
    fs::copy(&exe_src, stage.join("ZCode.exe"))?;
    copy_dir_clean(&dist_src, &stage.join("zcode-ui").join(".zcode-src").join("packages").join("web").join("dist"))?;
    let out_zpak = cwd.join("crates").join("zcode-setup").join("payload.zpak");
    let count = pack_zpak(&stage, &out_zpak)?;
    let _ = fs::remove_dir_all(&stage);
    Ok(count)
}

fn copy_dir_clean(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_clean(&entry.path(), &target)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() == 2 && args[1] == "--pack" {
        let count = pack_default_release()?;
        println!("Packed {count} files into crates/zcode-setup/payload.zpak");
        return Ok(());
    }
    if args.len() == 4 && args[1] == "--pack" {
        let count = pack_zpak(Path::new(&args[2]), Path::new(&args[3]))?;
        println!("Packed {count} files into {}", args[3]);
        return Ok(());
    }
    #[cfg(windows)]
    {
        if args.iter().any(|a| a == "--silent") {
            let no_shortcuts = args.iter().any(|a| a == "--no-shortcuts");
            let dir_arg = args
                .windows(2)
                .find(|w| w[0] == "--dir")
                .map(|w| PathBuf::from(&w[1]))
                .or_else(|| {
                    args.windows(2)
                        .find(|w| w[0] == "--silent" && !w[1].starts_with("--"))
                        .map(|w| PathBuf::from(&w[1]))
                })
                .unwrap_or_else(win_setup::default_install_dir);
            let target = win_setup::normalize_install_dir(&dir_arg);
            win_setup::install_headless(&target, !no_shortcuts, !no_shortcuts)?;
            return Ok(());
        }
        return win_setup::run_gui();
    }
    #[cfg(not(windows))]
    {
        Err(io::Error::other("zcode-setup GUI is supported on Windows only"))
    }
}
