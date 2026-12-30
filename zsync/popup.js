const BRIDGE = "http://127.0.0.1:41740";
const dot = document.getElementById("dot");
const statusText = document.getElementById("statusText");
const logEl = document.getElementById("log");
const siteHostEl = document.getElementById("siteHost");
const syncAllBtn = document.getElementById("syncAllBtn");
const syncSiteBtn = document.getElementById("syncSiteBtn");
const syncBookmarksBtn = document.getElementById("syncBookmarksBtn");

let currentTabUrl = "";

function setBusy(busy) {
  syncAllBtn.disabled = busy;
  syncSiteBtn.disabled = busy;
  syncBookmarksBtn.disabled = busy;
}

function setLog(msg) {
  logEl.textContent = msg;
}

async function checkBridge() {
  try {
    const res = await fetch(`${BRIDGE}/health`, { cache: "no-store" });
    if (res.ok) {
      dot.className = "dot ok";
      statusText.textContent = "ZCode активен";
      return true;
    }
  } catch {}
  dot.className = "dot err";
  statusText.textContent = "Открой ZCode.exe";
  return false;
}

async function detectCurrentTab() {
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (tab && tab.url && /^https?:\/\//i.test(tab.url)) {
      currentTabUrl = tab.url;
      const host = new URL(tab.url).hostname.replace(/^www\./, "");
      siteHostEl.textContent = host.slice(0, 18);
    } else {
      siteHostEl.textContent = "нет сайта";
      syncSiteBtn.disabled = true;
    }
  } catch {
    siteHostEl.textContent = "—";
  }
}

function mapCookies(list) {
  return list
    .filter((c) => c && c.name && c.domain)
    .map((c) => ({
      name: c.name,
      value: c.value || "",
      domain: c.domain,
      path: c.path || "/",
      secure: Boolean(c.secure),
      httpOnly: Boolean(c.httpOnly),
      expirationDate: typeof c.expirationDate === "number" ? c.expirationDate : null,
    }));
}

function flattenBookmarks(nodes, out = []) {
  for (const n of nodes) {
    if (n.url && /^https?:\/\//i.test(n.url)) {
      out.push({
        title: (n.title || n.url).trim(),
        url: n.url,
      });
    }
    if (Array.isArray(n.children)) {
      flattenBookmarks(n.children, out);
    }
  }
  return out;
}

async function collectBookmarks() {
  const tree = await chrome.bookmarks.getTree();
  // Prefer the Bookmarks Bar (usually root.children[0]) first, then any remaining bookmarks
  const root = tree[0];
  const bar = root && Array.isArray(root.children) ? root.children[0] : null;
  const barItems = bar && bar.children ? flattenBookmarks(bar.children) : [];
  if (barItems.length > 0) {
    return barItems.slice(0, 40);
  }
  return flattenBookmarks(tree).slice(0, 40);
}

async function postJson(path, payload) {
  const res = await fetch(`${BRIDGE}${path}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status}`);
  }
  return res.json();
}

syncAllBtn.addEventListener("click", async () => {
  setBusy(true);
  setLog("Собираю все куки и закладки Chrome...");
  try {
    const alive = await checkBridge();
    if (!alive) {
      setLog("ZCode.exe не запущен. Открой ZCode.exe и повтори.");
      return;
    }
    const [allCookies, bookmarks] = await Promise.all([
      chrome.cookies.getAll({}),
      collectBookmarks(),
    ]);
    const mapped = mapCookies(allCookies);
    const [cRes, bRes] = await Promise.all([
      postJson("/sync-cookies", { cookies: mapped }),
      postJson("/sync-bookmarks", { bookmarks }),
    ]);
    setLog(
      `Готово!\n• Куки отправлены: ${cRes.accepted ?? mapped.length}\n• Закладки на панели: ${bRes.count ?? bookmarks.length}`,
    );
  } catch (err) {
    setLog("Ошибка синхронизации: " + String(err));
  } finally {
    setBusy(false);
  }
});

syncSiteBtn.addEventListener("click", async () => {
  if (!currentTabUrl) return;
  setBusy(true);
  setLog("Собираю куки текущей вкладки...");
  try {
    const alive = await checkBridge();
    if (!alive) {
      setLog("ZCode.exe не запущен. Открой ZCode.exe и повтори.");
      return;
    }
    const list = await chrome.cookies.getAll({ url: currentTabUrl });
    const mapped = mapCookies(list);
    const cRes = await postJson("/sync-cookies", { cookies: mapped });
    setLog(`Готово! Перенесено ${cRes.accepted ?? mapped.length} куки для ${siteHostEl.textContent}.`);
  } catch (err) {
    setLog("Ошибка: " + String(err));
  } finally {
    setBusy(false);
  }
});

syncBookmarksBtn.addEventListener("click", async () => {
  setBusy(true);
  setLog("Переношу панель закладок Chrome...");
  try {
    const alive = await checkBridge();
    if (!alive) {
      setLog("ZCode.exe не запущен. Открой ZCode.exe и повтори.");
      return;
    }
    const bookmarks = await collectBookmarks();
    const bRes = await postJson("/sync-bookmarks", { bookmarks });
    setLog(`Готово! Перенесено закладок на панель: ${bRes.count ?? bookmarks.length}.`);
  } catch (err) {
    setLog("Ошибка: " + String(err));
  } finally {
    setBusy(false);
  }
});

void checkBridge();
void detectCurrentTab();
