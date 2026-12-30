#![forbid(unsafe_code)]

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::Mutex,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message as WsMessage,
};

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error(
        "Chromium/Headless Shell binary not found. Set ZCODE_BROWSER_BIN or place browser/ next to the executable."
    )]
    BinaryNotFound,
    #[error("Failed to launch browser: {0}")]
    Launch(String),
    #[error("CDP connection error: {0}")]
    Cdp(String),
    #[error("Browser command timed out")]
    Timeout,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserStatus {
    pub available: bool,
    pub running: bool,
    pub binary_path: Option<String>,
    pub current_url: String,
    pub title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InteractiveElement {
    pub index: usize,
    pub tag: String,
    pub text: String,
    pub selector: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DomSnapshot {
    pub url: String,
    pub title: String,
    pub text: String,
    pub elements: Vec<InteractiveElement>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserTab {
    pub target_id: String,
    pub url: String,
    pub title: String,
    pub active: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserCookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub secure: Option<bool>,
    #[serde(default, alias = "httpOnly")]
    pub http_only: Option<bool>,
    #[serde(default, alias = "expirationDate")]
    pub expires: Option<f64>,
}

pub fn discover_browser_binary(extra_roots: &[PathBuf]) -> Option<PathBuf> {
    if let Ok(explicit) = env::var("ZCODE_BROWSER_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    let names: &[&str] = if cfg!(windows) {
        &["chrome-headless-shell.exe", "chrome.exe", "msedge.exe"]
    } else {
        &[
            "chrome-headless-shell",
            "chrome",
            "chromium",
            "chromium-browser",
            "google-chrome",
        ]
    };

    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for name in names {
            candidates.push(dir.join("browser").join(name));
            candidates.push(
                dir.join("browser")
                    .join("chrome-headless-shell-win64")
                    .join(name),
            );
            candidates.push(
                dir.join("browser")
                    .join("chrome-headless-shell-linux64")
                    .join(name),
            );
        }
    }

    for root in extra_roots {
        for name in names {
            candidates.push(root.join("browser").join(name));
            candidates.push(
                root.join("browser")
                    .join("linux64")
                    .join("chrome-headless-shell-linux64")
                    .join(name),
            );
            candidates.push(
                root.join("browser")
                    .join("win64")
                    .join("chrome-headless-shell-win64")
                    .join(name),
            );
            candidates.push(
                root.join(".toolchain")
                    .join("browser")
                    .join("linux64")
                    .join("chrome-headless-shell-linux64")
                    .join(name),
            );
            candidates.push(
                root.join(".toolchain")
                    .join("browser")
                    .join("win64")
                    .join("chrome-headless-shell-win64")
                    .join(name),
            );
        }
    }

    #[cfg(windows)]
    {
        candidates.push(PathBuf::from(
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        ));
        candidates.push(PathBuf::from(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ));
    }

    #[cfg(unix)]
    {
        for p in [
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/google-chrome",
        ] {
            candidates.push(PathBuf::from(p));
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

struct TabHandle {
    target_id: String,
    session_id: String,
    url: String,
    title: String,
}

struct ActiveSession {
    child: Child,
    profile_dir: PathBuf,
    persistent: bool,
    ws: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    session_id: String,
    active_target_id: String,
    tabs: Vec<TabHandle>,
    next_id: u64,
    current_url: String,
    title: String,
    viewport_width: u32,
    viewport_height: u32,
}

impl ActiveSession {
    async fn launch(binary: &Path, persistent_dir: Option<&Path>) -> Result<Self, BrowserError> {
        let (profile_dir, persistent) = match persistent_dir {
            Some(dir) => (dir.to_path_buf(), true),
            None => {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                (env::temp_dir().join(format!("zcode-browser-profile-{stamp}")), false)
            }
        };
        tokio::fs::create_dir_all(&profile_dir).await?;

        let mut cmd = Command::new(binary);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW for console-based headless shells
        cmd.arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-gpu")
            .arg("--disable-dev-shm-usage")
            .arg("--window-size=1280,800")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            cmd.arg("--no-sandbox");
        }

        if binary
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| !n.contains("headless-shell"))
        {
            cmd.arg("--headless=new");
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| BrowserError::Launch(format!("spawn {}: {e}", binary.display())))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| BrowserError::Launch("Missing stderr pipe".into()))?;
        let mut reader = BufReader::new(stderr).lines();

        let ws_url = tokio::time::timeout(Duration::from_secs(20), async {
            while let Ok(Some(line)) = reader.next_line().await {
                if let Some(pos) = line.find("ws://") {
                    return Ok(line[pos..].trim().to_string());
                }
            }
            Err(BrowserError::Launch(
                "Browser exited before reporting DevTools WebSocket URL".into(),
            ))
        })
        .await
        .map_err(|_| BrowserError::Timeout)??;

        // Keep draining stderr in background so child never blocks on pipe buffer
        tokio::spawn(async move { while let Ok(Some(_)) = reader.next_line().await {} });

        let (ws, _) = connect_async(&ws_url)
            .await
            .map_err(|e| BrowserError::Cdp(format!("connect {ws_url}: {e}")))?;

        let mut session = Self {
            child,
            profile_dir,
            persistent,
            ws,
            session_id: String::new(),
            active_target_id: String::new(),
            tabs: Vec::new(),
            next_id: 1,
            current_url: "about:blank".into(),
            title: String::new(),
            viewport_width: 1280,
            viewport_height: 800,
        };

        session.open_and_activate_tab("about:blank").await?;
        Ok(session)
    }

    async fn open_and_activate_tab(&mut self, url: &str) -> Result<BrowserTab, BrowserError> {
        let created = self
            .call_raw(None, "Target.createTarget", json!({ "url": url }))
            .await?;
        let target_id = created
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Cdp("Target.createTarget missing targetId".into()))?
            .to_string();

        let attached = self
            .call_raw(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await?;
        let sid = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Cdp("Target.attachToTarget missing sessionId".into()))?
            .to_string();

        self.session_id = sid.clone();
        self.active_target_id = target_id.clone();
        let _ = self.call_page("Page.enable", json!({})).await;
        let _ = self.call_page("Runtime.enable", json!({})).await;
        let _ = self.call_page("Network.enable", json!({})).await;
        let _ = self
            .call_page(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": self.viewport_width,
                    "height": self.viewport_height,
                    "deviceScaleFactor": 1,
                    "mobile": false
                }),
            )
            .await;
        self.current_url = url.to_string();
        self.title = String::new();
        self.tabs.push(TabHandle {
            target_id: target_id.clone(),
            session_id: sid,
            url: url.to_string(),
            title: String::new(),
        });
        Ok(BrowserTab {
            target_id,
            url: url.to_string(),
            title: String::new(),
            active: true,
        })
    }

    async fn call_raw(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, BrowserError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = Value::String(sid.to_string());
        }
        self.ws
            .send(WsMessage::Text(msg.to_string().into()))
            .await
            .map_err(|e| BrowserError::Cdp(e.to_string()))?;

        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(frame) = self.ws.next().await {
                let frame = frame.map_err(|e| BrowserError::Cdp(e.to_string()))?;
                if let WsMessage::Text(text) = frame {
                    let Ok(val) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if val.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = val.get("error") {
                            return Err(BrowserError::Cdp(err.to_string()));
                        }
                        return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
            }
            Err(BrowserError::Cdp("WebSocket closed unexpectedly".into()))
        })
        .await
        .map_err(|_| BrowserError::Timeout)?
    }

    async fn call_page(&mut self, method: &str, params: Value) -> Result<Value, BrowserError> {
        let sid = self.session_id.clone();
        self.call_raw(Some(&sid), method, params).await
    }

    async fn shutdown(&mut self) {
        let _ = self.ws.close(None).await;
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if !self.persistent {
            let _ = tokio::fs::remove_dir_all(&self.profile_dir).await;
        }
    }
}

#[derive(Clone)]
pub struct BrowserController {
    search_roots: Arc<Vec<PathBuf>>,
    profile_dir: Option<PathBuf>,
    session: Arc<Mutex<Option<ActiveSession>>>,
}

impl BrowserController {
    pub fn new(search_roots: Vec<PathBuf>) -> Self {
        Self {
            search_roots: Arc::new(search_roots),
            profile_dir: None,
            session: Arc::new(Mutex::new(None)),
        }
    }

    /// Configures a persistent Chromium `--user-data-dir` so cookies & logins survive restarts.
    pub fn with_profile_dir(mut self, dir: PathBuf) -> Self {
        self.profile_dir = Some(dir);
        self
    }

    pub fn profile_dir(&self) -> Option<&Path> {
        self.profile_dir.as_deref()
    }

    pub async fn status(&self) -> BrowserStatus {
        let binary = discover_browser_binary(&self.search_roots);
        let guard = self.session.lock().await;
        match guard.as_ref() {
            Some(s) => BrowserStatus {
                available: true,
                running: true,
                binary_path: binary.map(|p| p.display().to_string()),
                current_url: s.current_url.clone(),
                title: s.title.clone(),
            },
            None => BrowserStatus {
                available: binary.is_some(),
                running: false,
                binary_path: binary.map(|p| p.display().to_string()),
                current_url: String::new(),
                title: String::new(),
            },
        }
    }

    async fn ensure_session<'a>(
        &self,
        guard: &'a mut Option<ActiveSession>,
    ) -> Result<&'a mut ActiveSession, BrowserError> {
        if guard.is_none() {
            let binary =
                discover_browser_binary(&self.search_roots).ok_or(BrowserError::BinaryNotFound)?;
            let launched = ActiveSession::launch(&binary, self.profile_dir.as_deref()).await?;
            *guard = Some(launched);
        }
        Ok(guard.as_mut().expect("session initialized"))
    }

    pub async fn navigate(&self, url: &str) -> Result<DomSnapshot, BrowserError> {
        let clean = url.trim();
        if !(clean.starts_with("http://")
            || clean.starts_with("https://")
            || clean.starts_with("data:")
            || clean == "about:blank")
        {
            return Err(BrowserError::Cdp(
                "Only http://, https://, data:, and about:blank URLs are allowed".into(),
            ));
        }
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let nav = sess
            .call_page("Page.navigate", json!({ "url": clean }))
            .await?;
        if let Some(err) = nav.get("errorText").and_then(Value::as_str) {
            return Err(BrowserError::Cdp(format!("Navigation failed: {err}")));
        }
        // Wait briefly for DOM readyState complete
        for _ in 0..25 {
            let res = sess
                .call_page(
                    "Runtime.evaluate",
                    json!({ "expression": "document.readyState", "returnByValue": true }),
                )
                .await;
            if let Ok(v) = res
                && v.pointer("/result/value").and_then(Value::as_str) == Some("complete")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let snap = Self::extract_snapshot(sess).await?;
        sess.current_url = snap.url.clone();
        sess.title = snap.title.clone();
        if let Some(tab) = sess.tabs.iter_mut().find(|t| t.target_id == sess.active_target_id) {
            tab.url = snap.url.clone();
            tab.title = snap.title.clone();
        }
        Ok(snap)
    }

    pub async fn snapshot(&self) -> Result<DomSnapshot, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let snap = Self::extract_snapshot(sess).await?;
        sess.current_url = snap.url.clone();
        sess.title = snap.title.clone();
        if let Some(tab) = sess.tabs.iter_mut().find(|t| t.target_id == sess.active_target_id) {
            tab.url = snap.url.clone();
            tab.title = snap.title.clone();
        }
        Ok(snap)
    }

    async fn extract_snapshot(sess: &mut ActiveSession) -> Result<DomSnapshot, BrowserError> {
        let script = r#"(() => {
            const text = (document.body && document.body.innerText ? document.body.innerText : '').trim().slice(0, 8000);
            const nodes = Array.from(document.querySelectorAll('a,button,input,textarea,select,[role="button"]')).slice(0, 60);
            const elements = nodes.map((el, i) => {
                const tag = el.tagName.toLowerCase();
                const label = (el.innerText || el.getAttribute('aria-label') || el.getAttribute('placeholder') || el.getAttribute('name') || el.getAttribute('href') || '').trim().slice(0, 80);
                let sel = tag;
                if (el.id) sel = '#' + CSS.escape(el.id);
                else if (el.getAttribute('name')) sel = tag + '[name="' + el.getAttribute('name').replace(/"/g, '\\"') + '"]';
                else sel = tag + ':nth-of-type(' + (Array.from(el.parentElement ? el.parentElement.children : []).filter(c => c.tagName === el.tagName).indexOf(el) + 1) + ')';
                return { index: i + 1, tag, text: label, selector: sel };
            });
            return { url: location.href, title: document.title || '', text, elements };
        })()"#;

        let res = sess
            .call_page(
                "Runtime.evaluate",
                json!({ "expression": script, "returnByValue": true }),
            )
            .await?;
        let val = res.pointer("/result/value").cloned().unwrap_or(Value::Null);
        serde_json::from_value(val)
            .map_err(|e| BrowserError::Cdp(format!("Invalid DOM snapshot: {e}")))
    }

    pub async fn screenshot_png(&self) -> Result<Vec<u8>, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let res = sess
            .call_page("Page.captureScreenshot", json!({ "format": "png" }))
            .await?;
        let b64 = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Cdp("Missing screenshot data".into()))?;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| BrowserError::Cdp(format!("Base64 decode failed: {e}")))
    }

    pub async fn click(&self, selector: &str) -> Result<String, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
        let expr = format!(
            "(() => {{ const el = document.querySelector({sel_json}); if (!el) return 'NOT_FOUND'; el.scrollIntoView({{block:'center'}}); el.click(); return 'CLICKED:' + (el.innerText || el.tagName).trim().slice(0, 80); }})()"
        );
        let res = sess
            .call_page(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
            )
            .await?;
        Ok(res
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or("OK")
            .to_string())
    }

    pub async fn type_text(&self, selector: &str, text: &str) -> Result<String, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
        let txt_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
        let expr = format!(
            "(() => {{ const el = document.querySelector({sel_json}); if (!el) return 'NOT_FOUND'; el.focus(); el.value = {txt_json}; el.dispatchEvent(new Event('input', {{bubbles:true}})); el.dispatchEvent(new Event('change', {{bubbles:true}})); return 'TYPED'; }})()"
        );
        let res = sess
            .call_page(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
            )
            .await?;
        Ok(res
            .pointer("/result/value")
            .and_then(Value::as_str)
            .unwrap_or("OK")
            .to_string())
    }

    pub async fn eval(&self, expression: &str) -> Result<Value, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let res = sess
            .call_page(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
            )
            .await?;
        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    pub async fn screenshot_jpeg(&self, quality: u8) -> Result<Vec<u8>, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let res = sess
            .call_page(
                "Page.captureScreenshot",
                json!({ "format": "jpeg", "quality": quality.clamp(30, 95) }),
            )
            .await?;
        let b64 = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| BrowserError::Cdp("Missing screenshot data".into()))?;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| BrowserError::Cdp(format!("Base64 decode failed: {e}")))
    }

    pub async fn list_tabs(&self) -> Result<Vec<BrowserTab>, BrowserError> {
        let guard = self.session.lock().await;
        let Some(sess) = guard.as_ref() else {
            return Ok(Vec::new());
        };
        Ok(sess
            .tabs
            .iter()
            .map(|t| BrowserTab {
                target_id: t.target_id.clone(),
                url: t.url.clone(),
                title: t.title.clone(),
                active: t.target_id == sess.active_target_id,
            })
            .collect())
    }

    pub async fn new_tab(&self, url: &str) -> Result<BrowserTab, BrowserError> {
        let clean = sanitize_url(url)?;
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let mut tab = sess.open_and_activate_tab(&clean).await?;
        if clean != "about:blank" {
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Ok(snap) = Self::extract_snapshot(sess).await {
                sess.current_url = snap.url.clone();
                sess.title = snap.title.clone();
                tab.url = snap.url.clone();
                tab.title = snap.title.clone();
                if let Some(t) = sess.tabs.iter_mut().find(|t| t.target_id == tab.target_id) {
                    t.url = snap.url;
                    t.title = snap.title;
                }
            }
        }
        Ok(tab)
    }

    pub async fn activate_tab(&self, target_id: &str) -> Result<BrowserTab, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let Some(found) = sess.tabs.iter().find(|t| t.target_id == target_id) else {
            return Err(BrowserError::Cdp(format!("Tab not found: {target_id}")));
        };
        let sid = found.session_id.clone();
        let tid = found.target_id.clone();
        sess.session_id = sid;
        sess.active_target_id = tid.clone();
        let _ = sess
            .call_raw(None, "Target.activateTarget", json!({ "targetId": tid }))
            .await;
        let snap = Self::extract_snapshot(sess).await.ok();
        let (url, title) = match snap {
            Some(s) => (s.url, s.title),
            None => (sess.current_url.clone(), sess.title.clone()),
        };
        sess.current_url = url.clone();
        sess.title = title.clone();
        if let Some(t) = sess.tabs.iter_mut().find(|t| t.target_id == tid) {
            t.url = url.clone();
            t.title = title.clone();
        }
        Ok(BrowserTab {
            target_id: tid,
            url,
            title,
            active: true,
        })
    }

    pub async fn close_tab(&self, target_id: &str) -> Result<Vec<BrowserTab>, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let _ = sess
            .call_raw(None, "Target.closeTarget", json!({ "targetId": target_id }))
            .await;
        sess.tabs.retain(|t| t.target_id != target_id);
        if sess.tabs.is_empty() {
            let _ = sess.open_and_activate_tab("about:blank").await?;
        } else if sess.active_target_id == target_id
            && let Some(first) = sess.tabs.first()
        {
            sess.active_target_id = first.target_id.clone();
            sess.session_id = first.session_id.clone();
            sess.current_url = first.url.clone();
            sess.title = first.title.clone();
        }
        Ok(sess
            .tabs
            .iter()
            .map(|t| BrowserTab {
                target_id: t.target_id.clone(),
                url: t.url.clone(),
                title: t.title.clone(),
                active: t.target_id == sess.active_target_id,
            })
            .collect())
    }

    pub async fn go_back(&self) -> Result<DomSnapshot, BrowserError> {
        self.navigate_history(-1).await
    }

    pub async fn go_forward(&self) -> Result<DomSnapshot, BrowserError> {
        self.navigate_history(1).await
    }

    async fn navigate_history(&self, delta: isize) -> Result<DomSnapshot, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let hist = sess.call_page("Page.getNavigationHistory", json!({})).await?;
        let idx = hist.get("currentIndex").and_then(Value::as_i64).unwrap_or(0) as isize;
        let entries = hist
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let target_idx = idx + delta;
        if target_idx >= 0
            && (target_idx as usize) < entries.len()
            && let Some(entry_id) = entries[target_idx as usize].get("id").and_then(Value::as_i64)
        {
            let _ = sess
                .call_page("Page.navigateToHistoryEntry", json!({ "entryId": entry_id }))
                .await;
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        let snap = Self::extract_snapshot(sess).await?;
        sess.current_url = snap.url.clone();
        sess.title = snap.title.clone();
        Ok(snap)
    }

    pub async fn reload(&self) -> Result<DomSnapshot, BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let _ = sess.call_page("Page.reload", json!({})).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let snap = Self::extract_snapshot(sess).await?;
        sess.current_url = snap.url.clone();
        sess.title = snap.title.clone();
        Ok(snap)
    }

    pub async fn click_point(&self, x: f64, y: f64, button: &str) -> Result<(), BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let btn = match button {
            "right" => "right",
            "middle" => "middle",
            _ => "left",
        };
        let _ = sess
            .call_page(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": x, "y": y }),
            )
            .await;
        let _ = sess
            .call_page(
                "Input.dispatchMouseEvent",
                json!({ "type": "mousePressed", "x": x, "y": y, "button": btn, "clickCount": 1 }),
            )
            .await?;
        let _ = sess
            .call_page(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseReleased", "x": x, "y": y, "button": btn, "clickCount": 1 }),
            )
            .await?;
        Ok(())
    }

    pub async fn scroll_wheel(
        &self,
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
    ) -> Result<(), BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let _ = sess
            .call_page(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn send_text(&self, text: &str) -> Result<(), BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let _ = sess
            .call_page("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    pub async fn send_key(&self, key: &str) -> Result<(), BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let (code, vk) = match key {
            "Enter" => ("Enter", 13),
            "Backspace" => ("Backspace", 8),
            "Tab" => ("Tab", 9),
            "Escape" => ("Escape", 27),
            "ArrowUp" => ("ArrowUp", 38),
            "ArrowDown" => ("ArrowDown", 40),
            "ArrowLeft" => ("ArrowLeft", 37),
            "ArrowRight" => ("ArrowRight", 39),
            "Space" | " " => ("Space", 32),
            other => (other, 0),
        };
        let _ = sess
            .call_page(
                "Input.dispatchKeyEvent",
                json!({ "type": "rawKeyDown", "key": key, "code": code, "windowsVirtualKeyCode": vk }),
            )
            .await?;
        if key == "Enter" {
            let _ = sess
                .call_page(
                    "Input.dispatchKeyEvent",
                    json!({ "type": "char", "text": "
" }),
                )
                .await;
        }
        let _ = sess
            .call_page(
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": vk }),
            )
            .await?;
        Ok(())
    }

    pub async fn set_viewport(&self, width: u32, height: u32) -> Result<(), BrowserError> {
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let w = width.clamp(320, 2560);
        let h = height.clamp(240, 1600);
        sess.viewport_width = w;
        sess.viewport_height = h;
        let _ = sess
            .call_page(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": w,
                    "height": h,
                    "deviceScaleFactor": 1,
                    "mobile": false
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn import_cookies_raw(&self, raw: &str) -> Result<usize, BrowserError> {
        let cookies = parse_cookies_input(raw)?;
        if cookies.is_empty() {
            return Ok(0);
        }
        let mut guard = self.session.lock().await;
        let sess = self.ensure_session(&mut guard).await?;
        let cdp_cookies: Vec<Value> = cookies
            .iter()
            .map(|c| {
                let mut obj = json!({
                    "name": c.name,
                    "value": c.value,
                    "path": c.path.as_deref().unwrap_or("/"),
                });
                if let Some(d) = &c.domain {
                    obj["domain"] = json!(d);
                }
                if let Some(u) = &c.url {
                    obj["url"] = json!(u);
                }
                if let Some(s) = c.secure {
                    obj["secure"] = json!(s);
                }
                if let Some(h) = c.http_only {
                    obj["httpOnly"] = json!(h);
                }
                if let Some(exp) = c.expires
                    && exp > 0.0
                {
                    obj["expires"] = json!(exp);
                }
                obj
            })
            .collect();
        let count = cdp_cookies.len();
        let _ = sess
            .call_page("Network.setCookies", json!({ "cookies": cdp_cookies }))
            .await?;
        Ok(count)
    }

    pub async fn cookie_count(&self) -> Result<usize, BrowserError> {
        let guard = self.session.lock().await;
        let Some(_) = guard.as_ref() else {
            return Ok(0);
        };
        drop(guard);
        let mut guard = self.session.lock().await;
        let Some(sess) = guard.as_mut() else {
            return Ok(0);
        };
        let res = sess.call_page("Network.getAllCookies", json!({})).await?;
        Ok(res
            .get("cookies")
            .and_then(Value::as_array)
            .map_or(0, Vec::len))
    }

    pub async fn close(&self) {
        let mut guard = self.session.lock().await;
        if let Some(mut sess) = guard.take() {
            sess.shutdown().await;
        }
    }
}

fn sanitize_url(url: &str) -> Result<String, BrowserError> {
    let clean = url.trim();
    if clean.is_empty() || clean == "about:blank" {
        return Ok("about:blank".to_string());
    }
    if clean.starts_with("http://") || clean.starts_with("https://") || clean.starts_with("data:") {
        return Ok(clean.to_string());
    }
    if clean.contains('.') && !clean.contains(' ') {
        return Ok(format!("https://{clean}"));
    }
    Err(BrowserError::Cdp(
        "Only http://, https://, data:, and about:blank URLs are allowed".into(),
    ))
}

/// Parses either a JSON array of cookies (Cookie-Editor / EditThisCookie format)
/// or a Netscape `cookies.txt` file into `Vec<BrowserCookie>`.
pub fn parse_cookies_input(raw: &str) -> Result<Vec<BrowserCookie>, BrowserError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        if let Ok(list) = serde_json::from_str::<Vec<BrowserCookie>>(trimmed) {
            return Ok(list);
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && let Some(arr) = val.get("cookies")
            && let Ok(list) = serde_json::from_value::<Vec<BrowserCookie>>(arr.clone())
        {
            return Ok(list);
        }
        return Err(BrowserError::Cdp("Invalid JSON cookies format".into()));
    }
    let mut out = Vec::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() || (l.starts_with('#') && !l.starts_with("#HttpOnly_")) {
            continue;
        }
        let (http_only, body) = match l.strip_prefix("#HttpOnly_") {
            Some(rest) => (true, rest),
            None => (false, l),
        };
        let cols: Vec<&str> = body.split('\t').collect();
        if cols.len() >= 7 {
            out.push(BrowserCookie {
                domain: Some(cols[0].to_string()),
                path: Some(cols[2].to_string()),
                secure: Some(cols[3].eq_ignore_ascii_case("TRUE")),
                expires: cols[4].parse::<f64>().ok(),
                name: cols[5].to_string(),
                value: cols[6].to_string(),
                url: None,
                http_only: Some(http_only),
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn live_headless_chromium_navigate_click_and_screenshot() {
        let roots = vec![
            PathBuf::from("/root/zcode-rust-prewier"),
            env::current_dir().unwrap_or_default(),
        ];
        let ctrl = BrowserController::new(roots);
        let status = ctrl.status().await;
        if !status.available {
            return;
        }

        let html = "data:text/html;charset=utf-8,%3C!doctype%20html%3E%3Ctitle%3EZCode%20Browser%20Test%3C%2Ftitle%3E%3Cbody%3E%3Ch1%20id%3D%22h%22%3EInitial%3C%2Fh1%3E%3Cbutton%20id%3D%22btn%22%20onclick%3D%22document.getElementById('h').textContent%3D'Clicked!'%22%3EGo%3C%2Fbutton%3E%3C%2Fbody%3E";
        let snap = ctrl.navigate(html).await.expect("navigate");
        assert_eq!(snap.title, "ZCode Browser Test");
        assert!(snap.text.contains("Initial"), "text={}", snap.text);
        assert!(snap.elements.iter().any(|e| e.selector == "#btn"));

        let click_res = ctrl.click("#btn").await.expect("click");
        assert!(click_res.starts_with("CLICKED"), "click_res={click_res}");

        let snap2 = ctrl.snapshot().await.expect("snapshot after click");
        assert!(snap2.text.contains("Clicked!"), "text={}", snap2.text);

        let png = ctrl.screenshot_png().await.expect("screenshot");
        assert!(png.len() > 500, "png len={}", png.len());
        assert_eq!(&png[..4], b"\x89PNG");

        ctrl.close().await;
    }

    #[test]
    fn parses_json_and_netscape_cookies() {
        let json_raw = r#"[{"name":"SID","value":"abc123","domain":".youtube.com","path":"/","secure":true,"httpOnly":true}]"#;
        let parsed = parse_cookies_input(json_raw).expect("json cookies");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "SID");
        assert_eq!(parsed[0].domain.as_deref(), Some(".youtube.com"));

        let netscape = "# Netscape HTTP Cookie File\n#HttpOnly_.github.com\tTRUE\t/\tTRUE\t1800000000\tuser_session\txyz789\n";
        let parsed2 = parse_cookies_input(netscape).expect("netscape cookies");
        assert_eq!(parsed2.len(), 1);
        assert_eq!(parsed2[0].name, "user_session");
        assert_eq!(parsed2[0].http_only, Some(true));
    }
}
