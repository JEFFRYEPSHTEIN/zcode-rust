use crate::state::now;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceTransport {
    #[default]
    Ssh,
    Wsl,
    Docker,
}

impl DeviceTransport {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ssh => "SSH",
            Self::Wsl => "WSL",
            Self::Docker => "Docker",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceStatus {
    #[default]
    Offline,
    Connected,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub transport: DeviceTransport,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub identity_file: String,
    #[serde(default)]
    pub default_dir: String,
    #[serde(default)]
    pub status: DeviceStatus,
    #[serde(default)]
    pub remote_info: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub last_online: u64,
    #[serde(default)]
    pub cli_installed: bool,
    #[serde(default)]
    pub cli_version: String,
    #[serde(default)]
    pub logs: Vec<String>,
}

fn default_ssh_port() -> u16 {
    22
}

impl DeviceRecord {
    pub fn validate(&self) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err("Invalid device id".into());
        }
        if self.name.trim().is_empty() || self.name.chars().count() > 96 {
            return Err("Device name is required".into());
        }
        if self.host.trim().is_empty()
            || self.host.chars().count() > 180
            || self.host.chars().any(char::is_whitespace)
        {
            return Err("Host/distro/container name is required without spaces".into());
        }
        if self.port == 0 {
            return Err("Port must be between 1 and 65535".into());
        }
        Ok(())
    }

    pub fn push_log(&mut self, line: String) {
        let secs = now() % 86_400;
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        self.logs.push(format!("{h:02}:{m:02}:{s:02} {line}"));
        if self.logs.len() > 30 {
            let drain = self.logs.len() - 30;
            self.logs.drain(..drain);
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DeviceRegistry {
    #[serde(default)]
    pub auto_reconnect: bool,
    #[serde(default)]
    pub devices: Vec<DeviceRecord>,
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let mut opts = fs::File::options();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub struct DeviceStore {
    path: PathBuf,
    data: DeviceRegistry,
}

impl DeviceStore {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path = dir.join("devices.json");
        let data = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => DeviceRegistry::default(),
            Err(e) => return Err(e),
        };
        Ok(Self { path, data })
    }

    pub fn registry(&self) -> &DeviceRegistry {
        &self.data
    }

    pub fn find(&self, id: &str) -> Option<&DeviceRecord> {
        self.data.devices.iter().find(|d| d.id == id)
    }

    pub fn upsert(&mut self, mut rec: DeviceRecord) -> Result<DeviceRecord, String> {
        rec.id = rec.id.trim().to_string();
        rec.name = rec.name.trim().to_string();
        rec.host = rec.host.trim().to_string();
        rec.user = rec.user.trim().to_string();
        rec.identity_file = rec.identity_file.trim().to_string();
        rec.default_dir = rec.default_dir.trim().to_string();
        rec.validate()?;

        if let Some(existing) = self.data.devices.iter_mut().find(|d| d.id == rec.id) {
            rec.status = existing.status;
            rec.remote_info = existing.remote_info.clone();
            rec.last_error = existing.last_error.clone();
            rec.last_online = existing.last_online;
            rec.cli_installed = existing.cli_installed;
            rec.cli_version = existing.cli_version.clone();
            rec.logs = existing.logs.clone();
            *existing = rec.clone();
        } else {
            self.data.devices.push(rec.clone());
        }
        self.save().map_err(|e| e.to_string())?;
        Ok(rec)
    }

    pub fn record_probe_result(
        &mut self,
        id: &str,
        ok: bool,
        info: String,
        err: String,
    ) -> Result<DeviceRecord, String> {
        self.record_probe_with_cli(id, ok, info, err, None)
    }

    pub fn record_probe_with_cli(
        &mut self,
        id: &str,
        ok: bool,
        info: String,
        err: String,
        cli_version: Option<Option<String>>,
    ) -> Result<DeviceRecord, String> {
        let dev = self
            .data
            .devices
            .iter_mut()
            .find(|d| d.id == id)
            .ok_or_else(|| "Device not found".to_string())?;
        dev.push_log("Checking the remote device".into());
        if ok {
            dev.status = DeviceStatus::Connected;
            dev.remote_info = info.clone();
            dev.last_error.clear();
            dev.last_online = now();
            if let Some(cli) = cli_version {
                match cli {
                    Some(ver) => {
                        dev.cli_installed = true;
                        dev.cli_version = ver.clone();
                        dev.push_log(format!("Connected: {info} ({ver})"));
                    }
                    None => {
                        dev.cli_installed = false;
                        dev.cli_version.clear();
                        dev.push_log(format!("Connected: {info} · remote CLI not installed"));
                    }
                }
            } else {
                dev.push_log(format!("Connected: {info}"));
            }
        } else {
            dev.status = DeviceStatus::Failed;
            dev.last_error = err.clone();
            dev.push_log(format!("Connection failed: {err}"));
        }
        let cloned = dev.clone();
        self.save().map_err(|e| e.to_string())?;
        Ok(cloned)
    }

    pub fn record_cli_install(
        &mut self,
        id: &str,
        ok: bool,
        cli_version: String,
        err: String,
    ) -> Result<DeviceRecord, String> {
        let dev = self
            .data
            .devices
            .iter_mut()
            .find(|d| d.id == id)
            .ok_or_else(|| "Device not found".to_string())?;
        dev.push_log("Installing zcode-remote CLI on remote host".into());
        if ok {
            dev.status = DeviceStatus::Connected;
            dev.cli_installed = true;
            dev.cli_version = cli_version.clone();
            dev.last_error.clear();
            dev.last_online = now();
            dev.push_log(format!("CLI installed: {cli_version}"));
        } else {
            dev.last_error = err.clone();
            dev.push_log(format!("CLI install failed: {err}"));
        }
        let cloned = dev.clone();
        self.save().map_err(|e| e.to_string())?;
        Ok(cloned)
    }

    pub fn disconnect(&mut self, id: &str) -> Result<DeviceRecord, String> {
        let dev = self
            .data
            .devices
            .iter_mut()
            .find(|d| d.id == id)
            .ok_or_else(|| "Device not found".to_string())?;
        dev.status = DeviceStatus::Offline;
        dev.last_error.clear();
        dev.push_log("Disconnected by user".into());
        let cloned = dev.clone();
        self.save().map_err(|e| e.to_string())?;
        Ok(cloned)
    }

    pub fn remove(&mut self, id: &str) -> Result<bool, String> {
        let before = self.data.devices.len();
        self.data.devices.retain(|d| d.id != id);
        let changed = self.data.devices.len() != before;
        if changed {
            self.save().map_err(|e| e.to_string())?;
        }
        Ok(changed)
    }

    pub fn set_auto_reconnect(&mut self, enabled: bool) -> Result<(), String> {
        self.data.auto_reconnect = enabled;
        self.save().map_err(|e| e.to_string())
    }

    fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.data).map_err(io::Error::other)?;
        write_file_atomic(&self.path, &bytes)
    }
}
