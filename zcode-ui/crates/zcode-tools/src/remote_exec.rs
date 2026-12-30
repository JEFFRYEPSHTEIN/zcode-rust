use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use zcode_core::devices::{DeviceRecord, DeviceTransport};

pub const MAX_EXEC_OUTPUT_BYTES: usize = 128 * 1024;
const DEFAULT_IO_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ExecTarget {
    Local {
        cwd: PathBuf,
    },
    Ssh {
        host: String,
        port: u16,
        user: String,
        key_path: Option<String>,
        cwd: String,
    },
    Wsl {
        distro: Option<String>,
        user: Option<String>,
        cwd: String,
    },
    Docker {
        container: String,
        cwd: String,
    },
}

impl ExecTarget {
    /// Convert a `DeviceRecord` from `zcode-core` into an executable target.
    pub fn from_device(rec: &DeviceRecord, cwd_override: Option<&str>) -> Self {
        let cwd = cwd_override
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| rec.default_dir.clone());
        match rec.transport {
            DeviceTransport::Ssh => Self::Ssh {
                host: rec.host.clone(),
                port: rec.port,
                user: rec.user.clone(),
                key_path: (!rec.identity_file.trim().is_empty())
                    .then(|| rec.identity_file.clone()),
                cwd,
            },
            DeviceTransport::Wsl => Self::Wsl {
                distro: (!rec.host.trim().is_empty()).then(|| rec.host.clone()),
                user: (!rec.user.trim().is_empty()).then(|| rec.user.clone()),
                cwd,
            },
            DeviceTransport::Docker => Self::Docker {
                container: rec.host.clone(),
                cwd,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub timed_out: bool,
}

/// Safe POSIX single-argument shell escaping.
pub fn shell_escape(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    let is_safe = arg.bytes().all(|b| {
        matches!(
            b,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'_'
                | b'-'
                | b'.'
                | b'/'
                | b':'
                | b'@'
                | b'+'
                | b'='
        )
    });
    if is_safe {
        return arg.to_string();
    }
    let mut escaped = String::with_capacity(arg.len() + 8);
    escaped.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            escaped.push_str("'\\''");
        } else {
            escaped.push(ch);
        }
    }
    escaped.push('\'');
    escaped
}

#[derive(Debug, Clone)]
pub struct RemoteExecutor {
    max_output_bytes: usize,
    file_io_timeout: Duration,
}

impl Default for RemoteExecutor {
    fn default() -> Self {
        Self {
            max_output_bytes: MAX_EXEC_OUTPUT_BYTES,
            file_io_timeout: Duration::from_secs(DEFAULT_IO_TIMEOUT_SECS),
        }
    }
}

impl RemoteExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_io_timeout(mut self, timeout: Duration) -> Self {
        self.file_io_timeout = timeout;
        self
    }

    pub async fn exec_shell(
        &self,
        target: &ExecTarget,
        cmd: &str,
        timeout: Duration,
    ) -> Result<ExecOutput, String> {
        let mut command = Self::build_command(target, cmd)?;
        let raw = self
            .run_command(&mut command, None, timeout, self.max_output_bytes)
            .await?;
        Ok(ExecOutput {
            stdout: String::from_utf8_lossy(&raw.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&raw.stderr).into_owned(),
            exit_code: raw.exit_code,
            timed_out: raw.timed_out,
        })
    }

    pub async fn read_file(
        &self,
        target: &ExecTarget,
        path: &str,
        max_bytes: usize,
    ) -> Result<String, String> {
        match target {
            ExecTarget::Local { cwd } => {
                let full_path = resolve_local_path(cwd, path);
                let file = tokio::fs::File::open(&full_path).await.map_err(|e| {
                    format!("Failed to open local file '{}': {e}", full_path.display())
                })?;
                let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
                file.take(max_bytes as u64)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|e| {
                        format!("Failed to read local file '{}': {e}", full_path.display())
                    })?;
                Ok(String::from_utf8_lossy(&buf).into_owned())
            }
            _ => {
                let escaped_path = shell_escape(path);
                let read_cmd = if max_bytes == 0 {
                    format!("test -r -- {escaped_path}")
                } else {
                    format!("head -c {max_bytes} -- {escaped_path}")
                };
                let mut command = Self::build_command(target, &read_cmd)?;
                let raw = self
                    .run_command(
                        &mut command,
                        None,
                        self.file_io_timeout,
                        max_bytes.max(1024),
                    )
                    .await?;
                if raw.timed_out {
                    return Err(format!(
                        "Timed out reading remote file '{path}' after {:?}",
                        self.file_io_timeout
                    ));
                }
                if raw.exit_code != 0 {
                    let err_text = String::from_utf8_lossy(&raw.stderr);
                    return Err(format!(
                        "Remote read_file failed for '{path}' (exit {}): {}",
                        raw.exit_code,
                        err_text.trim()
                    ));
                }
                if raw.stdout.len() > max_bytes {
                    return Ok(String::from_utf8_lossy(&raw.stdout[..max_bytes]).into_owned());
                }
                Ok(String::from_utf8_lossy(&raw.stdout).into_owned())
            }
        }
    }

    pub async fn write_file(
        &self,
        target: &ExecTarget,
        path: &str,
        content: &str,
    ) -> Result<(), String> {
        match target {
            ExecTarget::Local { cwd } => {
                let full_path = resolve_local_path(cwd, path);
                if let Some(parent) = full_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        tokio::fs::create_dir_all(parent).await.map_err(|e| {
                            format!(
                                "Failed to create parent directory '{}': {e}",
                                parent.display()
                            )
                        })?;
                    }
                }
                tokio::fs::write(&full_path, content.as_bytes())
                    .await
                    .map_err(|e| {
                        format!("Failed to write local file '{}': {e}", full_path.display())
                    })
            }
            _ => {
                let escaped_path = shell_escape(path);
                let remote_script = format!(
                    "mkdir -p -- \"$(dirname -- {escaped_path})\" && cat > {escaped_path}"
                );
                let mut command = Self::build_command(target, &remote_script)?;
                let raw = self
                    .run_command(
                        &mut command,
                        Some(content.as_bytes()),
                        self.file_io_timeout,
                        self.max_output_bytes,
                    )
                    .await?;
                if raw.timed_out {
                    return Err(format!(
                        "Timed out writing remote file '{path}' after {:?}",
                        self.file_io_timeout
                    ));
                }
                if raw.exit_code != 0 {
                    let err_text = String::from_utf8_lossy(&raw.stderr);
                    return Err(format!(
                        "Remote write_file failed for '{path}' (exit {}): {}",
                        raw.exit_code,
                        err_text.trim()
                    ));
                }
                Ok(())
            }
        }
    }

    pub(crate) fn build_command(target: &ExecTarget, script: &str) -> Result<Command, String> {
        match target {
            ExecTarget::Local { cwd } => {
                let mut cmd = if cfg!(windows) {
                    let mut c = crate::background_command("cmd");
                    c.arg("/C").arg(script);
                    c
                } else {
                    let mut c = crate::background_command("sh");
                    c.arg("-c").arg(script);
                    c
                };
                cmd.current_dir(cwd);
                Ok(cmd)
            }
            ExecTarget::Ssh {
                host,
                port,
                user,
                key_path,
                cwd,
            } => {
                if host.trim().is_empty() || user.trim().is_empty() {
                    return Err("SSH target requires non-empty host and user".to_string());
                }
                let remote_wrapped = wrap_cd_and_script(cwd, script);
                let ssh_remote_cmd = format!("sh -c {}", shell_escape(&remote_wrapped));
                let mut cmd = crate::background_command("ssh");
                cmd.arg("-o")
                    .arg("BatchMode=yes")
                    .arg("-o")
                    .arg("StrictHostKeyChecking=accept-new")
                    .arg("-p")
                    .arg(port.to_string());
                if let Some(key) = key_path {
                    if !key.trim().is_empty() {
                        cmd.arg("-i").arg(key);
                    }
                }
                cmd.arg(format!("{user}@{host}")).arg(ssh_remote_cmd);
                Ok(cmd)
            }
            ExecTarget::Wsl { distro, user, cwd } => {
                let mut cmd = crate::background_command("wsl");
                if let Some(d) = distro {
                    if !d.trim().is_empty() {
                        cmd.arg("-d").arg(d);
                    }
                }
                if let Some(u) = user {
                    if !u.trim().is_empty() {
                        cmd.arg("-u").arg(u);
                    }
                }
                if !cwd.trim().is_empty() {
                    cmd.arg("--cd").arg(cwd);
                }
                cmd.arg("--").arg("sh").arg("-c").arg(script);
                Ok(cmd)
            }
            ExecTarget::Docker { container, cwd } => {
                if container.trim().is_empty() {
                    return Err("Docker target requires non-empty container name/id".to_string());
                }
                let mut cmd = crate::background_command("docker");
                cmd.arg("exec").arg("-i");
                if !cwd.trim().is_empty() {
                    cmd.arg("-w").arg(cwd);
                }
                cmd.arg(container).arg("sh").arg("-c").arg(script);
                Ok(cmd)
            }
        }
    }

    async fn run_command(
        &self,
        command: &mut Command,
        stdin_payload: Option<&[u8]>,
        timeout: Duration,
        cap_bytes: usize,
    ) -> Result<RawExecBytes, String> {
        command
            .stdin(if stdin_payload.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command
            .spawn()
            .map_err(|e| format!("Failed to spawn executor process: {e}"))?;

        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to capture process stdout".to_string())?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| "Failed to capture process stderr".to_string())?;

        let stdout_task = tokio::spawn(read_capped_stream(stdout_pipe, cap_bytes));
        let stderr_task = tokio::spawn(read_capped_stream(stderr_pipe, cap_bytes));

        let stdin_data = stdin_payload.map(|b| b.to_vec());
        let mut child_stdin = child.stdin.take();
        let stdin_task = tokio::spawn(async move {
            if let (Some(mut pipe), Some(bytes)) = (child_stdin.take(), stdin_data) {
                let _ = pipe.write_all(&bytes).await;
                let _ = pipe.shutdown().await;
            }
        });

        let wait_outcome = tokio::time::timeout(timeout, async {
            let _ = stdin_task.await;
            child.wait().await
        })
        .await;

        let (exit_code, timed_out) = match wait_outcome {
            Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
            Ok(Err(e)) => return Err(format!("Failed waiting for child process: {e}")),
            Err(_) => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                (-1, true)
            }
        };

        let stdout = match tokio::time::timeout(Duration::from_secs(1), stdout_task).await {
            Ok(Ok(buf)) => buf,
            _ => Vec::new(),
        };
        let stderr = match tokio::time::timeout(Duration::from_secs(1), stderr_task).await {
            Ok(Ok(buf)) => buf,
            _ => Vec::new(),
        };

        Ok(RawExecBytes {
            stdout,
            stderr,
            exit_code,
            timed_out,
        })
    }
}

struct RawExecBytes {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: i32,
    timed_out: bool,
}

fn resolve_local_path(cwd: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    }
}

fn wrap_cd_and_script(cwd: &str, script: &str) -> String {
    if cwd.trim().is_empty() {
        script.to_string()
    } else {
        format!("cd -- {} && {{ {}; }}", shell_escape(cwd), script)
    }
}

/// Drains stream to EOF while keeping at most `max_bytes` in memory so child pipes never block.
async fn read_capped_stream<R>(mut reader: R, max_bytes: usize) -> Vec<u8>
where
    R: AsyncRead + Unpin,
{
    let mut collected = Vec::with_capacity(max_bytes.min(8192));
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if collected.len() < max_bytes {
                    let remaining = max_bytes - collected.len();
                    let to_take = remaining.min(n);
                    collected.extend_from_slice(&chunk[..to_take]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    collected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("zcode_exec_test_{label}_{nanos}"))
    }

    #[test]
    fn shell_escape_handles_special_chars_and_quotes() {
        assert_eq!(shell_escape(""), "''");
        assert_eq!(shell_escape("src/main.rs"), "src/main.rs");
        assert_eq!(
            shell_escape("hello 'world' $HOME id"),
            "'hello '\\''world'\\'' $HOME id'"
        );
    }

    #[test]
    fn command_builders_produce_expected_arguments() {
        let ssh_target = ExecTarget::Ssh {
            host: "10.0.0.5".to_string(),
            port: 2222,
            user: "dev".to_string(),
            key_path: Some("/home/dev/.ssh/id_ed25519".to_string()),
            cwd: "/workspace/my app".to_string(),
        };
        let ssh_cmd = RemoteExecutor::build_command(&ssh_target, "cargo test");
        assert!(ssh_cmd.is_ok());
        if let Ok(cmd) = ssh_cmd {
            let std_cmd = cmd.as_std();
            assert_eq!(std_cmd.get_program(), "ssh");
            let args: Vec<String> = std_cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(args.contains(&"2222".to_string()));
            assert!(args.contains(&"dev@10.0.0.5".to_string()));
            assert!(args.contains(&"/home/dev/.ssh/id_ed25519".to_string()));
        }

        let docker_target = ExecTarget::Docker {
            container: "zcode-sandbox".to_string(),
            cwd: "/app".to_string(),
        };
        let docker_cmd = RemoteExecutor::build_command(&docker_target, "ls -la");
        assert!(docker_cmd.is_ok());
        if let Ok(cmd) = docker_cmd {
            let std_cmd = cmd.as_std();
            assert_eq!(std_cmd.get_program(), "docker");
            let args: Vec<String> = std_cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                args,
                vec!["exec", "-i", "-w", "/app", "zcode-sandbox", "sh", "-c", "ls -la"]
            );
        }
    }

    #[tokio::test]
    async fn local_read_write_and_exec_shell() {
        let dir = unique_temp_dir("local");
        let _ = tokio::fs::create_dir_all(&dir).await;
        let executor = RemoteExecutor::new();
        let target = ExecTarget::Local { cwd: dir.clone() };
        let tricky_content = "fn main() {\n    println!(\"quotes 'single' backticks $VAR\");\n}\n";
        let write_res = executor
            .write_file(&target, "nested/dir/main.rs", tricky_content)
            .await;
        assert!(write_res.is_ok());
        let read_full = executor
            .read_file(&target, "nested/dir/main.rs", 4096)
            .await;
        assert_eq!(read_full.ok().as_deref(), Some(tricky_content));
        let read_capped = executor.read_file(&target, "nested/dir/main.rs", 7).await;
        assert_eq!(read_capped.ok().as_deref(), Some("fn main"));
        let out = executor
            .exec_shell(&target, "echo hello_zcode", Duration::from_secs(3))
            .await;
        assert!(out.is_ok());
        if let Ok(exec_out) = out {
            assert_eq!(exec_out.exit_code, 0);
            assert!(!exec_out.timed_out);
            assert_eq!(exec_out.stdout.trim(), "hello_zcode");
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_shell_enforces_128kb_cap_and_timeout() {
        let dir = unique_temp_dir("limits");
        let _ = tokio::fs::create_dir_all(&dir).await;
        let executor = RemoteExecutor::new();
        let target = ExecTarget::Local { cwd: dir.clone() };
        let big = executor
            .exec_shell(
                &target,
                "head -c 307200 /dev/zero | tr '\\0' 'A'",
                Duration::from_secs(5),
            )
            .await;
        assert!(big.is_ok());
        if let Ok(out) = big {
            assert_eq!(out.exit_code, 0);
            assert!(!out.timed_out);
            assert_eq!(out.stdout.len(), MAX_EXEC_OUTPUT_BYTES);
        }
        let slow = executor
            .exec_shell(&target, "sleep 10", Duration::from_millis(80))
            .await;
        assert!(slow.is_ok());
        if let Ok(out) = slow {
            assert!(out.timed_out);
            assert_eq!(out.exit_code, -1);
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
