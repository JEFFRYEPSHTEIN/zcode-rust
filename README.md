# ZCode Rust — Desktop, Rust Host & ZCode Planet Sync (`zsync`)

Open-source Rust desktop client (Windows WebView2 + Native DWM Glass Mode), cross-platform Axum/VQL backend, multi-provider LLM agent runtime (MCP, Skills v2, OAuth PKCE / Device Flow, subagents, structured logs), and Chromium sync extension (`zsync`).

## Repository Structure

| Path | Description |
| --- | --- |
| `zcode-ui/` | Rust workspace (`zcode-ui`, `zcode-core`, `zcode-llm`, `zcode-runtime`, `zcode-tools`, `zcode-browser`, `zcode-desktop`) |
| `zcode-ui/crates/zcode-desktop/` | Native Windows WebView2 shell, Planet Mode & DWM Transparent Glass |
| `zcode-ui/.zcode-src/` | TypeScript / React / Vite web UI (`@zcode/ui`, `@zcode/web`) and `THIRD-PARTY-NOTICES.md` |
| `zsync/` | **ZCode Planet Sync** Chromium extension (cookies & bookmarks sync over `127.0.0.1:41740`) |

## Key Features

- **Native Windows Desktop (`zcode-desktop`)**: WebView2 host with Planet Mode multi-tab browser, Native DWM Transparent Glass (60–120 FPS, 0% CPU capture), flush edge-to-edge layout, `Ctrl +/-/0` zoom, and idle tab suspension (`TrySuspend`).
- **Multi-Provider LLM & Agent Runtime (`zcode-llm`, `zcode-runtime`)**: Streaming SSE TTFT health probes (`BoltState`), Round-Robin key pool with `Retry-After` cooldown, parallel read-only tool batches, subagents with failover, 3-tier proactive context compaction, custom system prompts, and structured JSONL agent logs.
- **Live MCP & Skills v2 (`zcode-tools`, `mcp_rpc.rs`, `capabilities_rpc.rs`)**: Diff-reloaded stdio/HTTP MCP servers, 4-tier skill priority (`Workspace` → `~/.zcode/skills` → `~/.agents/skills` → `~/.claude/skills`), Copy-on-Write protection, Progressive Disclosure, and GitHub skill installer.
- **OAuth & Encrypted Vault (`oauth_rpc.rs`)**: Cross-platform `AES-256-GCM` token vault (`ring::aead`), OpenRouter PKCE with automatic `:free` model discovery, GitHub Device Flow, and remote VPS cloud sync.

## Build Instructions

### Prerequisites
- Rust `1.90+` (`rustup`, MSVC Build Tools + Windows SDK on Windows)
- Node.js `24+` and `pnpm 10.33+`
- Microsoft Edge WebView2 Runtime (for `zcode-desktop` on Windows)

### 1. Build Frontend (`dist`)
```powershell
Set-Location zcode-ui/.zcode-src
pnpm install --ignore-scripts
$env:NODE_OPTIONS = "--experimental-strip-types"
pnpm --filter @zcode/web run build
```

### 2. Build Desktop Client (Windows)
```powershell
Set-Location zcode-ui
cargo build --locked --release -p zcode-desktop
# Output: zcode-ui/target/release/zcode-desktop.exe
```

### 3. Run Headless Web Server (Windows / Linux)
```bash
cd zcode-ui
cargo run --locked --release -p zcode-ui
# Opens on http://127.0.0.1:4173/
```

### 4. Install `zsync` (ZCode Planet Sync Extension)
1. Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`).
2. Enable **Developer mode**.
3. Click **Load unpacked** and select the `zsync/` folder.

## Security & Privacy

- All local services bind strictly to loopback (`127.0.0.1`).
- Never commit `.state/`, `planet-webview2/`, `oauth_tokens.*`, API keys, or cookies (already excluded in `.gitignore`).

## Licenses

This project is dual-licensed for open-source use under your choice of:

- **Apache License, Version 2.0** ([LICENSE](LICENSE))
- **MIT License** ([LICENSE-MIT](LICENSE-MIT))

Attribution and third-party open-source component notices are included in [NOTICE](NOTICE) and [zcode-ui/.zcode-src/THIRD-PARTY-NOTICES.md](zcode-ui/.zcode-src/THIRD-PARTY-NOTICES.md).
