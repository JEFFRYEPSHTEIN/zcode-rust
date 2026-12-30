use std::{env, io, path::PathBuf};
use tokio::net::TcpListener;
use zcode_ui::app;

#[tokio::main(worker_threads = 2)]
async fn main() -> io::Result<()> {
    let root = match env::var_os("ZCODE_UI_ROOT") {
        Some(root) => PathBuf::from(root),
        None => {
            let executable = env::current_exe()?;
            let beside_exe = executable
                .parent()
                .ok_or_else(|| io::Error::other("Executable has no parent directory"))?;
            if beside_exe.join("zcode-ui").is_dir() {
                beside_exe.to_path_buf()
            } else {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .ok_or_else(|| io::Error::other("Cargo manifest has no workspace parent"))?
                    .to_path_buf()
            }
        }
    };
    let port = env::var("ZCODE_UI_PORT")
        .unwrap_or_else(|_| "4173".into())
        .parse::<u16>()
        .map_err(|_| io::Error::other("ZCODE_UI_PORT must be a TCP port number"))?;
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("ZCode Rust server listening on http://127.0.0.1:{port}");
    axum::serve(listener, app::router_with_runtime(&root)?)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
}
