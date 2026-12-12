# SillyTavern-RS

A Rust server for the SillyTavern 1.19.0 web interface, with an optional WebAssembly accelerator and support for Chat Completions and Responses. The server runs without Node.js.

A new profile starts with an empty character library. Import your own cards and lorebooks locally. The repository includes interface assets, factory presets, a generic avatar and a transparent background.

## Build a fresh checkout on Windows

Use Rust stable with the MSVC build tools, CMake and Node.js 20+ with npm. Node is only needed to build the browser library and run the HTTP tests. Run these commands from the repository root.

```powershell
npm --prefix tools/ui ci --ignore-scripts --no-audit --no-fund
npm --prefix tools/ui run build
rustup target add wasm32-unknown-unknown
cargo build --locked --release --target wasm32-unknown-unknown --manifest-path crates/st-wasm/Cargo.toml
New-Item -ItemType Directory -Force public/wasm | Out-Null
Copy-Item crates/st-wasm/target/wasm32-unknown-unknown/release/st_wasm.wasm public/wasm/
cargo build --locked --release --bin sillytavern-rs
Copy-Item target/release/sillytavern-rs.exe ./
node tests/responses.mjs
```

The UI build creates `dist/_webpack/rs/output/lib.js` from `public/lib.js`. A fresh install needs this file to serve the UI. The test starts a temporary server and a loopback mock provider with synthetic messages. It uses a separate data directory and requires no API key.

## Run

Double-click `Start.bat` or run `sillytavern-rs.exe` directly inside the SillyTavern folder:

```bat
Start.bat
```

Or invoke the compiled binary with any standard SillyTavern CLI flags:

```powershell
.\sillytavern-rs.exe --port 8000
```

For an alternate port:

```powershell
$env:CLAUDE_SUBSCRIPTION_PORT = "18901"
.\sillytavern-rs.exe --port 18080 --listen false --browserLaunchEnabled false
```

## OpenAI Responses

In **API Connections → Chat Completion**, choose **OpenAI** or **Custom** and enable **Use Responses API**. Each source saves its own switch. Enter the provider's API base URL (usually ending in `/v1`) for Custom or an OpenAI reverse proxy. A URL ending in `/responses` also selects Responses directly. Model discovery uses the sibling `/models` route. Use **Test Message** to check the connection.

The Rust server translates the current message history, image inputs, function calls and JSON schemas to the [Responses API](https://developers.openai.com/api/docs/guides/migrate-to-responses/). It translates JSON and streaming replies back to the chat format used by the UI. Requests set `store: false` and send the supplied history to the selected provider. Custom body overrides use Responses field names. The server controls `store` and `stream`. Each generation produces one reply. Chat-only settings such as multi-swipe, stop strings and logit bias are omitted.

## Local data and updates

First launch creates local `config.yaml` and `data/` from the factory defaults. Keep runtime profiles, chats, backups, credentials, personal presets, installed third-party extensions and executables outside Git. Only the factory configuration and starter settings in `default/` belong in the repository. Review the staged file list before committing.

Startup launches the local executable. It runs no Git pull or package install. Extension and server-plugin auto-updates default to off. Existing installations retain their local configuration, so set both `extensions.autoUpdate` and `enableServerPluginsAutoUpdate` to `false` there as well. Updates and rebuilds are manual.

## Workspace Crates

- `crates/st-core` — CLI/YAML/env config, `node-persist` SHA-256 storage, `scrypt` NFC password hashing, `cookie-session`/`keygrip` HMAC-SHA1 cookies, secrets store, HTTP client/proxy/SSRF filter, `StBody`/multipart extractors.
- `crates/st-storage` — Rayon-parallel seek-based PNG/CHARX/BYAF character card loader + cache, JSONL chats with integrity check & throttled backups, groups, worldinfo, settings & snapshots, secrets, presets, themes, quick-replies, moving-ui, avatars, backgrounds, sprites, thumbnails, images, image-metadata, assets, files, backups, data-maid, stats, content-manager, git extensions.
- `crates/st-tools` — Native tokenizers (`tiktoken-rs`, HuggingFace `tokenizers` JSON + downloadable `.json.gz`, pure-Rust SentencePiece `.model` Viterbi/BPE), Vectra-compatible `LocalIndex` vectors + native `jsonwebtoken` RS256 Vertex signing + pure-Rust `tract-onnx` local ML inference (`/api/extra/classify`, `/api/extra/caption`, `/api/speech/{recognize,synthesize}`, and `transformers` embeddings).
- `crates/st-backends` — All 26 chat-completion providers, custom Gemini 4 Argon/Carbon/Neon & Vertex `all` failover patches, resumable phone-safe generation middleware & `/api/backends/resumable/*`, text-completions (15 types + Ollama SSE), Kobold, OpenAI/Google/Anthropic/OpenRouter/NanoGPT/NovelAI/Horde aux routes, Stable Diffusion/ComfyUI/hosted image & video generators, speech/Azure/MiniMax/Volcengine, translate, search.
- `crates/st-plugins` — Native Rust ports of `SillyTavern-ClaudeSubscription` (host `/api/plugins/claude-subscription/*` + standalone `127.0.0.1:8901` OpenAI proxy invoking local `claude` CLI directly + OAuth refresh/quota) and `SillyTavern-MCP-Server` (all 11 REST routes + `stdio`, legacy `sse`, and `streamableHttp` outbound MCP transports).
- `crates/st-server` — `sillytavern-rs` binary: exact middleware stack (Helmet, fast compression, Basic auth, IP/CIDR whitelist, host whitelist, access log, signed cookie sessions, CSRF), native `rustls` HTTPS/TLS (`ssl.enabled: true`), `GET /lib.js` compiled bundle server, user data mounts, 50 legacy 308 redirects, all 49 routers, dual IPv4/IPv6 listen, heartbeat, graceful shutdown.
- `crates/st-wasm` — Pure-Rust `wasm32-unknown-unknown` frontend accelerator (`public/wasm/st_wasm.wasm` + `public/scripts/st-wasm-bridge.js`) exposing `window.SillyTavernWasm` (`scanWorldInfo`, `fuzzySearch`, `parsePngCard`, `parseJsonl`, `substituteMacros`, `sha256Hex`, `estimateTokens`).

## Build & Test

```powershell
cargo check --workspace
cargo test --workspace
cargo build --release --bin sillytavern-rs
cargo test --manifest-path crates/st-wasm/Cargo.toml
cargo build --release --target wasm32-unknown-unknown --manifest-path crates/st-wasm/Cargo.toml
```
