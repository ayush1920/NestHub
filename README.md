# NestHub

[![Release](https://img.shields.io/badge/release-v0.2.0-10A37F?style=flat-square)](https://github.com/ayush1920/NestHub/releases/tag/v0.2.0)
[![Rust](https://img.shields.io/badge/rust-2021%20edition-orange?style=flat-square&logo=rust)](https://www.rust-lang.org/)
[![Axum](https://img.shields.io/badge/axum-0.8-2E7D32?style=flat-square)](https://github.com/tokio-rs/axum)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](./LICENSE)
[![Localhost](https://img.shields.io/badge/bind-127.0.0.1%3A8090-1F1F1F?style=flat-square)](#quick-start-localhost)

**NestHub** is a fast, self-hosted Rust (`Axum`) HLS & media workbench built for reliable multi-connection downloading on `localhost`. It pairs a lightweight dark-mode web dashboard with a custom playback-frontier HLS scheduler, optional `aria2c` & `ffmpeg` pipelines, crash-safe resume, per-segment CRC32/SHA-256 verification, and an installable browser userscript companion.

---

## Features

- **Three Download Engines (`Auto`, `Parallel HLS`, `FFmpeg`, `Aria2`)**
  - **Parallel HLS Engine:** Downloads VOD `.m3u8` segments across `1–32` concurrent connections in near-playback sequential order (a **180-second lookahead buffer** ahead of the active frontier), strips disguised PNG/image wrappers from MPEG-TS chunks, handles `#EXT-X-MAP`, `#EXT-X-BYTERANGE`, `#EXT-X-GAP`, and AES-128 keys, and remuxes cleanly into `.mp4` via `ffmpeg`.
  - **`Aria2` Direct Engine:** Multi-connection JSON-RPC transfers (`aria2.addUri` with `continue=true`) for `.mp4` and direct media files, with stale-GID collision purging.
  - **`FFmpeg` Direct Engine:** Streams live/ongoing HLS manifests with automatic reconnect support (`-reconnect 1`).
- **Live Concurrency Scaling (`1x–32x`)**
  - Change active connection counts dynamically mid-download (`Downloading`, `Paused`, or `Failed`) from any queue card without restarting the transfer.
- **Pause, Resume & Explicit Fresh Retry**
  - **Pause / Resume / Stop** works across Parallel HLS, `aria2`, and `ffmpeg`.
  - Partial segments are written atomically via `.part` renames alongside `resume_meta.json` (segment sizes, CRC32s, duration, encryption state) and preserved on failure—so failed or interrupted jobs stay ready for **Resume** (including **Update URL** to swap expired signed CDN tokens without losing downloaded segments).
  - **Retry** explicitly clears that job's saved temporary data and restarts cleanly from segment/byte `0` (never silently wiping partial progress on a failed resume).
- **End-to-End Integrity & Container Verification**
  - Enforces exact uncompressed HTTP `Content-Length` and HTTP `Range` byte bounds, re-checks cached segments with `CRC32` during resume, runs a pre-merge `0..N` audit before muxing, validates output tracks and duration via `ffprobe`, and records final `CRC32` + `SHA-256` checksums on every completed download.
- **Real-Time Dark Dashboard & Media Library**
  - Live Server-Sent Events (`/api/events`) updating Active Transfers, Throughput, Storage, and Segment Health every 2 seconds, plus inline `<video>` streaming with HTTP `206 Partial Content` range seeking and separate **Remove** (queue list only) vs **Delete File** actions.
- **Content-Based Detection, Health Probing & Popup-Shielded Userscript**
  - Detects `#EXTM3U` playlists and container magic (`ftyp`/MP4, WebM, MPEG-TS, PNG-wrapped TS) by actual response content (even when disguised as `.txt` playlists or `.woff2` segments), samples segment health (`healthy` / `degraded` / `broken`) during inspection, and includes an upgraded browser userscript at [`userscript/nesthub-hls.user.js`](./userscript/nesthub-hls.user.js) (served at `/api/userscript`) featuring generic content probing, **Smart Filtering** (auto-hiding broken/decoy mirrors & `<2 MB` preview clips), and an anti-popup/overlay **Shield** so Play/Pause clicks work cleanly.
- **Security Built In**
  - HMAC-SHA256 `HttpOnly` session cookies and Bearer tokens, stretched salted SHA-256 credential storage, SSRF protection blocking loopback/private/reserved IPs across redirects, header sanitization, and automatic `curl` fallback when origins block rustls TLS fingerprints.

---

## Prerequisites

| Dependency | Purpose | Required |
|---|---|---|
| **Rust & Cargo** (`1.70+`) | Compile NestHub from source | Yes (to build) |
| **`ffmpeg` & `ffprobe`** | HLS remuxing, live streams, container probe | Yes |
| **`aria2c`** | Direct multi-connection `.mp4`/file transfers (`aria2c --enable-rpc`) | Optional |
| **`curl`** | TLS-fingerprint fallback when CDNs reject rustls (`401`/`403`) | Recommended |

---

## Build Instructions

Clone the repository and build the optimized release binary:

```bash
git clone https://github.com/ayush1920/NestHub.git
cd NestHub
cargo build --release
```

The compiled executable will be at:
- **Linux / macOS:** `./target/release/nesthub`
- **Windows:** `.\target\release\nesthub.exe`

### Cached & Optimized Builds (Windows & Linux)

NestHub ships portable Cargo profiles (`Cargo.toml`), a safe `.cargo/config.toml` (bundled `rust-lld.exe` on Windows MSVC; Rust's default linker on Linux so fresh checkouts never break), and helper scripts that auto-enable optional build caches without touching `RUSTFLAGS`:

```bash
# Linux / macOS (auto-uses sccache and mold -run if installed)
./scripts/build.sh --release
./scripts/build.sh --release --small    # smallest binary (opt-level="z", cgu=1)
./scripts/build.sh --release --low-mem  # 1-job build for low-RAM VPS hosts
./scripts/build.sh --test
```

```powershell
# Windows (auto-uses sccache if installed)
.\scripts\build.ps1 -Release
.\scripts\build.ps1 -Release -Small
.\scripts\build.ps1 -Release -LowMem
.\scripts\build.ps1 -Test
```

- **Dev profile tuning:** Dependencies compile once with `opt-level = 2` and `debug = false`, while your crate uses `debug = "line-tables-only"` — keeping backtraces intact while shrinking `target/debug` and cutting link time on both Windows and Linux.
- **Release profiles:** `--release` uses `opt-level = 2`, `lto = "thin"`, `codegen-units = 4`, `panic = "abort"`, and `strip = true` for fast builds and runtime throughput. Use `--profile release-small` (or `--small` / `-Small`) for minimum binary size (`opt-level = "z"`, `codegen-units = 1`).
- **Compiler cache:** Install [`sccache`](https://github.com/mozilla/sccache) to share compiled dependencies across clean builds and extension crates. The scripts auto-detect it (or set `RUSTC_WRAPPER=sccache`).
- **Low-memory VPS builds:** `CARGO_BUILD_JOBS=1 cargo build --release` (or `--low-mem` / `-LowMem`).
- **Optional CPU tuning:** Pass `--native-cpu` / `-NativeCpu` only when running on the same CPU you build on (non-portable binary).

Run the unit test suite:

```bash
cargo test
```

---

## Quick Start (Localhost)

Start NestHub locally on `http://127.0.0.1:8090`:

```bash
./target/release/nesthub
```

*(Or on Windows: `.\target\release\nesthub.exe`, or directly via `cargo run --release`.)*

### First-Time Login & Credentials

On **first run** (when `./data/credentials.json` does not exist and `NESTHUB_PASS` is unset):
- If running in an **interactive terminal**, NestHub prompts for an operator username and password. Pressing **Enter** accepts the built-in defaults:
  - **Username:** `root`
  - **Password:** `Password@1234`
- If started **non-interactively** (background script, service, container, or `NESTHUB_NO_PROMPT=1`), NestHub initializes `root` / `Password@1234` automatically without blocking.
- You can reconfigure credentials anytime by running:

```bash
./target/release/nesthub --setup
```

Open **[http://127.0.0.1:8090](http://127.0.0.1:8090)** in your browser and sign in.

### Optional: Start `aria2c` for Direct `.mp4` Multi-Connection Downloads

If you want `Auto` / `Aria2` mode to accelerate direct `.mp4` and binary URLs, start `aria2c` in another terminal:

```bash
aria2c --enable-rpc --rpc-listen-port=6800 --continue=true --split=16 --max-connection-per-server=16
```

*(If you run `aria2c` with `--rpc-secret=YOUR_SECRET`, set `ARIA2_RPC_SECRET=YOUR_SECRET` when starting `nesthub`.)*

---

## Configuration

NestHub runs cleanly on `localhost` with zero reverse-proxy configuration required. Customize behavior via environment variables:

| Variable | Default | Description |
|---|---|---|
| `NESTHUB_BIND` | `127.0.0.1:8090` | HTTP bind address and port |
| `NESTHUB_USER` | `root` | Override operator username |
| `NESTHUB_PASS` | `Password@1234` | Override operator password (bypasses `credentials.json`) |
| `NESTHUB_DOWNLOAD_DIR` | `./downloads` | Directory where verified output files are saved |
| `NESTHUB_DATA_DIR` | `./data` | Stores `jobs.json`, `secret.key`, and `credentials.json` |
| `NESTHUB_TEMP_DIR` | `<OS temp>/nesthub` | Temporary directory for in-progress HLS segments |
| `NESTHUB_SECRET` | Auto-generated in `secret.key` | HMAC secret key (`>= 32` bytes) for session tokens |
| `ARIA2_RPC_URL` | `http://127.0.0.1:6800/jsonrpc` | `aria2c` JSON-RPC URL |
| `ARIA2_RPC_SECRET` | *(empty)* | Optional `aria2c` RPC secret token |

*(Legacy `HLS_BIND`, `HLS_USER`, `HLS_PASS`, `HLS_DOWNLOAD_DIR`, `HLS_DATA_DIR`, and `HLS_TEMP_DIR` aliases are also accepted.)*

---

## Browser Userscript Setup

1. Install a Safari/Chrome/Firefox userscript manager (e.g., **Userscripts** on iOS Safari or **Tampermonkey** / **Violentmonkey** on desktop).
2. Download `/api/userscript` from the NestHub header or import [`userscript/nesthub-hls.user.js`](./userscript/nesthub-hls.user.js).
3. Sign in at `http://127.0.0.1:8090/login` — the script syncs your auth token automatically and detects `.m3u8` / `.mp4` streams on any page you visit.

---

## Extensions Interface

NestHub exposes a library crate (`nesthub::run_server`, `nesthub::init_app_state`, `nesthub::build_router`) and a generic `nesthub::ext::DownloadExtension` trait (`src/ext.rs`) so optional download engines and UI tabs can be plugged in without modifying core code:

- **Backend:** Implement `DownloadExtension` to contribute startup initialization (`init`), auth-wrapped HTTP routes (`routes`), input auto-matching (`matches_input`), job enqueue/resume hooks (`prepare_job`, `prepare_resume`), and execution (`run_job`).
- **Frontend:** Optionally supply `style.css`, `view.html`, and `app.js` via `ExtUiBundle`. The dashboard loads registered extensions from `GET /api/extensions` and mounts them dynamically through `window.NestHubHost` (served behind auth at `/ext/{id}/{asset}`).
- **Local extensions:** The `./extensions/` folder is gitignored on `main`. Drop any external extension crate there pointing its `Cargo.toml` at `nesthub = { path = "../.." }` and launch it with:

```bash
cargo run --manifest-path extensions/<name>/Cargo.toml
```

---

## API Overview

| Method & Path | Description |
|---|---|
| `POST /api/login` / `POST /api/logout` | Sign in (sets `HttpOnly` cookie + returns Bearer token) / sign out |
| `GET /api/extensions` | List registered extensions and their UI/connection metadata |
| `GET /ext/{id}/{asset}` | Serve an extension's `style.css`, `view.html`, or `app.js` (auth-protected) |
| `POST /api/inspect` | Inspect HLS master/media variants, segment count, duration, and estimated size |
| `GET /api/stats` | Live telemetry snapshot (active jobs, speed history, storage, health) |
| `GET /api/downloads` / `POST /api/downloads` | List jobs + completed files + stats, or enqueue a download |
| `POST /api/downloads/{id}/pause` | Pause an active job |
| `POST /api/downloads/{id}/resume` | Resume a paused or failed job (optionally with updated `url` / `headers`) |
| `POST /api/downloads/{id}/retry` | Delete partial temp state for `{id}` and restart from `0` |
| `POST /api/downloads/{id}/connections` | Update concurrency (`1..=32`, or extension max) dynamically |
| `POST /api/downloads/{id}/cancel` | Cancel and clean temporary files |
| `DELETE /api/downloads/{id}?delete_file=true\|false` | Remove queue entry and optionally delete output file |
| `GET\|DELETE /api/files/{name}` | Stream (with `Range` 206 support), download (`?dl=1`), or delete a completed file |
| `GET /api/events` | Real-time SSE stream (`job`, `stats`, `deleted`, `files_changed`) |
| `GET /api/userscript` | Serve [`nesthub-hls.user.js`](./userscript/nesthub-hls.user.js) |

---

## License

Licensed under the [MIT License](./LICENSE).
