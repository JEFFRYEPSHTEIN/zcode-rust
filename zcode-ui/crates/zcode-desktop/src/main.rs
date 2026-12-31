#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::{env, io, net::SocketAddr, path::PathBuf};

#[cfg(windows)]
mod folder_picker;
#[cfg(windows)]
mod native_planet;
#[cfg(windows)]
mod planet_idle;
#[cfg(windows)]
mod start_menu;
#[cfg(windows)]
mod sync_bridge;
#[cfg(windows)]
mod webview_com;
#[cfg(windows)]
mod window_chrome;

fn resolve_root() -> io::Result<PathBuf> {
    if let Some(root) = env::var_os("ZCODE_UI_ROOT") {
        return Ok(PathBuf::from(root));
    }
    let exe = env::current_exe()?;
    if let Some(dir) = exe.parent() {
        if dir.join("zcode-ui").is_dir() {
            return Ok(dir.to_path_buf());
        }
        return Ok(dir.to_path_buf());
    }
    env::current_dir()
}

fn resolve_state_dir(root: &std::path::Path) -> PathBuf {
    if root.join("zcode-ui").is_dir() {
        root.join("zcode-ui").join(".state")
    } else {
        root.join(".state")
    }
}

fn spawn_backend(root: PathBuf, port: u16) -> io::Result<SocketAddr> {
    let (tx, rx) = std::sync::mpsc::channel::<io::Result<SocketAddr>>();
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = tx.send(Err(e));
                return;
            }
        };
        rt.block_on(async move {
            let app = match zcode_ui::app::router_desktop(&root) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                Ok(l) => l,
                Err(_) if port != 0 => match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                },
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            let addr = match listener.local_addr() {
                Ok(a) => a,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            let _ = tx.send(Ok(addr));
            let _ = axum::serve(listener, app).await;
        });
    });
    rx.recv()
        .map_err(|_| io::Error::other("Backend thread terminated before binding"))?
}

fn main() -> io::Result<()> {
    let headless = env::args().any(|a| a == "--headless" || a == "--server");
    let root = resolve_root()?;
    // If ZCode was installed into a dedicated folder containing `.zcode/`, bind
    // global skills/commands/MCP/memory to that folder automatically.
    if env::var_os("ZCODE_HOME").is_none() {
        let local_zcode = root.join(".zcode");
        if local_zcode.is_dir() {
            // SAFETY: invoked at process startup before spawning any worker threads.
            unsafe { env::set_var("ZCODE_HOME", &local_zcode) };
        }
    }
    let state_dir = resolve_state_dir(&root);
    let port = env::var("ZCODE_UI_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(if headless { 4173 } else { 41739 });

    let addr = spawn_backend(root, port)?;
    let url = format!("http://{addr}/");

    #[cfg(windows)]
    if !headless {
        return native_planet::run_native_window(&url, &state_dir);
    }

    println!("ZCode Desktop server running at {url} (headless mode; Ctrl+C to stop)");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let _ = tokio::signal::ctrl_c().await;
    });
    Ok(())
}
