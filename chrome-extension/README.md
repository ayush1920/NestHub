# NestHub Unified Grabber (Chrome MV3 Extension)

Chrome, Edge, Brave, and Arc-compatible Manifest V3 extension companion for **NestHub**.

## Features
- Native `"world": "MAIN"` `fetch` / `XMLHttpRequest` / anti-popup hooks (works even on strict CSP pages)
- Passive `chrome.webRequest` stream detection across cross-origin iframes
- Automatic **HLS** (`.m3u8` / `#EXTM3U`), **MP4/WebM**, **Abyss/Hydrax** (`480p`/`720p`/`1080p`), and **BitTorrent/Magnet** detection
- Smart Health Filter and Popup/Overlay Shield
- Neutral Carbon toolbar popup with live stream-count badge, editable filenames, quality pills, and one-click client triggers to NestHub
- Optional in-page floating pill (off by default on desktop Chrome to avoid overlapping site player controls)
- Automatic Bearer token sync when signing in on your NestHub dashboard origin

## Install (Load Unpacked)
1. Download `nesthub-chrome-extension.zip` from your NestHub dashboard (`/extensions/`) and extract it to a permanent folder.
2. Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`).
3. Enable **Developer mode** in the top-right corner.
4. Click **Load unpacked** and select the extracted folder containing `manifest.json`.
5. Sign in to your NestHub dashboard — the extension syncs your token automatically.

If you downloaded the ZIP directly from NestHub, `server_config.json` is already pre-configured for your server URL. Otherwise, open the extension **Config** page to set your server origin.
