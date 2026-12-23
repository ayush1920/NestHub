// ==UserScript==
// @name         NestHub HLS Grabber
// @namespace    http://127.0.0.1:8090/
// @version      0.4.0
// @description  Generic content-based HLS/Video detector (including disguised .txt/.woff2/PNG streams), Smart Health Filter, and anti-popup Play/Pause shield for your local NestHub instance.
// @match        *://*/*
// @grant        GM_getValue
// @grant        GM.xmlHttpRequest
// @grant        GM.getValue
// @grant        GM.setValue
// @grant        GM.deleteValue
// @connect      127.0.0.1
// @connect      localhost
// @connect      *
// @run-at       document-start
// ==/UserScript==

(async function () {
  "use strict";

  const DEFAULT_SERVER_ORIGIN = "http://127.0.0.1:8090";
  const hasSyncGm = typeof GM_getValue === "function";
  const SERVER_ORIGIN = String(
    (hasSyncGm
      ? GM_getValue("nesthub_server_origin", DEFAULT_SERVER_ORIGIN)
      : await GM.getValue("nesthub_server_origin", DEFAULT_SERVER_ORIGIN)) || DEFAULT_SERVER_ORIGIN
  ).replace(/\/+$/, "");
  const TOKEN_KEY = "nesthub_auth_token";
  const SHIELD_KEY = "nesthub_popup_shield";
  const SMART_KEY = "nesthub_smart_filter";
  const MSG_FOUND = "__nesthub_hls_frame_found__";
  const MSG_MANIFEST = "__nesthub_hls_frame_manifest__";
  const MSG_TOUCH = "__nesthub_hls_touchend__";
  const MSG_FETCH_REQ = "__nesthub_hls_fetch_req__";
  const MSG_FETCH_RES = "__nesthub_hls_fetch_res__";
  const MSG_POPUP = "__nesthub_hls_popup_blocked__";
  const MSG_SHIELD = "__nesthub_hls_shield_toggle__";
  const FRAME_ID = Math.random().toString(36).slice(2) + Date.now().toString(36);
  const parsedServer = (() => {
    try { return new URL(SERVER_ORIGIN); } catch { return new URL(DEFAULT_SERVER_ORIGIN); }
  })();
  const isLocalServerHost =
    ["127.0.0.1", "localhost"].includes(location.hostname) &&
    (location.port || (location.protocol === "https:" ? "443" : "80")) ===
      (parsedServer.port || (parsedServer.protocol === "https:" ? "443" : "80"));
  const isDashboardHost = location.origin === SERVER_ORIGIN || isLocalServerHost;
  const isTopFrame = window.top === window.self;

  function gmRequest(opts) {
    return new Promise((resolve, reject) => {
      GM.xmlHttpRequest({
        ...opts,
        onload: (res) => resolve(res),
        onerror: (err) => reject(err),
        ontimeout: () => reject(new Error("Request timed out")),
      });
    });
  }

  function escHtml(s) {
    return String(s ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function deriveOrigin(rawUrl) {
    try {
      const u = new URL(rawUrl);
      if (u.protocol === "http:" || u.protocol === "https:") return u.origin;
    } catch (_) {}
    return "";
  }

  // 1. Auth token bridge on the NestHub dashboard origin
  if (isDashboardHost) {
    window.addEventListener("hls-auth-token", async (ev) => {
      if (ev.detail) await GM.setValue(TOKEN_KEY, String(ev.detail));
    });
    window.addEventListener("hls-auth-logout", async () => {
      await GM.deleteValue(TOKEN_KEY);
    });

    async function syncTokenFromSession() {
      try {
        const res = await fetch("/api/auth/token", { credentials: "same-origin" });
        if (res.ok) {
          const data = await res.json();
          if (data && data.token) {
            await GM.setValue(TOKEN_KEY, data.token);
            return;
          }
        }
        if (res.status === 401) {
          await GM.deleteValue(TOKEN_KEY);
        }
      } catch (_) {}
    }

    if (document.readyState === "loading") {
      document.addEventListener("DOMContentLoaded", syncTokenFromSession, { once: true });
    } else {
      syncTokenFromSession();
    }
    return;
  }

  // 2. Auth gate + persisted shield/filter preferences (sync read when GM_getValue is available so @run-at document-start wins the race)
  let authToken = hasSyncGm ? String(GM_getValue(TOKEN_KEY, "") || "") : "";
  let shieldEnabled = hasSyncGm ? GM_getValue(SHIELD_KEY, true) !== false : true;
  let smartFilterEnabled = hasSyncGm ? GM_getValue(SMART_KEY, true) !== false : true;

  let detectorStarted = false;
  const detectedUrls = new Map();
  const localDetectedHere = new Set();
  const manifestCache = new Map();
  const probedCandidateUrls = new Set();
  const pendingFetchCallbacks = new Map();
  const autoInspectDone = new Set();
  const inspectQueue = [];
  let inspectWorkers = 0;
  let adBlockedCount = 0;
  let popupsBlockedCount = 0;
  let showFilteredItems = false;
  let nameDialogState = null;
  let uiDirtyDuringDialog = false;

  function formatBytesJs(n) {
    if (!Number.isFinite(n) || n <= 0) return "";
    const units = ["B", "KB", "MB", "GB", "TB"];
    let i = 0;
    let v = n;
    while (v >= 1024 && i < units.length - 1) {
      v /= 1024;
      i++;
    }
    return `${v >= 100 || i === 0 ? v.toFixed(0) : v.toFixed(1)} ${units[i]}`;
  }

  function formatDurJs(secs) {
    if (!Number.isFinite(secs) || secs <= 0) return "";
    const s = Math.round(secs);
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const rem = s % 60;
    if (h > 0) return `${h}:${String(m).padStart(2, "0")}:${String(rem).padStart(2, "0")}`;
    return `${String(m).padStart(2, "0")}:${String(rem).padStart(2, "0")}`;
  }

  function isLikelyAdUrl(absUrl) {
    try {
      const u = new URL(absUrl);
      const host = u.hostname.toLowerCase();
      const pathAndQuery = (u.pathname + u.search).toLowerCase();
      const adHosts = [
        "doubleclick.net", "googlesyndication.com", "googleadservices.com",
        "imasdk.googleapis.com", "adnxs.com", "rubiconproject.com",
        "pubmatic.com", "openx.net", "taboola.com", "outbrain.com",
        "criteo.com", "exoclick.com", "realsrv.com", "tsyndicate.com",
        "trafficjunky.", "juicyads.com", "popads.net", "propellerads.",
        "adsterra.", "springserve.com", "spotxchange.com", "innovid.com",
        "connatix.com", "teads.tv", "adform.net", "moatads.com"
      ];
      if (adHosts.some((h) => host === h || host.endsWith("." + h) || host.includes(h))) {
        return true;
      }
      if (/\/(vast|vpaid|preroll|midroll|postroll|adserver|ad_break|pixel)(\/|\.|_|\?|$)/i.test(pathAndQuery)) {
        return true;
      }
      return false;
    } catch (_) {
      return false;
    }
  }

  function isLikelySegmentNoiseUrl(absUrl) {
    try {
      const p = new URL(absUrl).pathname.toLowerCase();
      if (/\.(ts|m4s|aac|vtt|srt|css|woff2?|ttf|otf|svg|ico)(\?|#|$)/i.test(p)) return true;
      if (/\/(seg|chunk|frag|segment)[-_]?\d+/i.test(p)) return true;
    } catch (_) {}
    return false;
  }

  function resolveAbsUrl(raw) {
    if (!raw || typeof raw !== "string") return "";
    const trimmed = raw.trim();
    if (!trimmed || trimmed.startsWith("blob:") || trimmed.startsWith("data:") || trimmed.startsWith("javascript:")) return "";
    if (/^magnet:\?/i.test(trimmed)) return trimmed;
    try {
      const abs = new URL(trimmed, location.href).href;
      if (abs === location.href) return "";
      if (!abs.startsWith("http://") && !abs.startsWith("https://")) return "";
      return abs;
    } catch (_) {
      return "";
    }
  }

  function sniffBytesContent(bytes, contentType = "") {
    const ct = String(contentType || "").toLowerCase();
    if (bytes && bytes.length) {
      // Skip leading ASCII whitespace for text detection
      let start = 0;
      while (start < bytes.length && start < 64 && bytes[start] <= 32) start++;
      if (
        bytes.length - start >= 7 &&
        bytes[start] === 0x23 && bytes[start + 1] === 0x45 && bytes[start + 2] === 0x58 &&
        bytes[start + 3] === 0x54 && bytes[start + 4] === 0x4d && bytes[start + 5] === 0x33 &&
        bytes[start + 6] === 0x55
      ) {
        return { kind: "hls", format: "hls" };
      }

      // Check pure image / HTML / JSON rejection
      const isPng = bytes.length >= 8 && bytes[0] === 0x89 && bytes[1] === 0x50 && bytes[2] === 0x4e && bytes[3] === 0x47;
      const isGif = bytes.length >= 4 && bytes[0] === 0x47 && bytes[1] === 0x49 && bytes[2] === 0x46 && bytes[3] === 0x38;
      const isJpg = bytes.length >= 3 && bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff;
      if (isPng || isGif || isJpg) {
        const lim = Math.min(bytes.length - 189, 2048);
        for (let off = 0; off < lim; off++) {
          if (bytes[off] === 0x47 && bytes[off + 188] === 0x47) {
            return { kind: "ts-image", format: "mpegts-in-image" };
          }
        }
        return { kind: "image", format: "image" };
      }

      if (bytes.length >= 8 && bytes[4] === 0x66 && bytes[5] === 0x74 && bytes[6] === 0x79 && bytes[7] === 0x70) {
        return { kind: "mp4", format: "mp4" };
      }
      if (bytes.length >= 4 && bytes[0] === 0x1a && bytes[1] === 0x45 && bytes[2] === 0xdf && bytes[3] === 0xa3) {
        return { kind: "mp4", format: "webm" };
      }
      if (bytes.length >= 4 && bytes[0] === 0x46 && bytes[1] === 0x4c && bytes[2] === 0x56 && bytes[3] === 0x01) {
        return { kind: "mp4", format: "flv" };
      }
      if (bytes.length >= 189 && bytes[0] === 0x47 && bytes[188] === 0x47) {
        return { kind: "ts", format: "mpegts" };
      }
      const headTxt = new TextDecoder("utf-8", { fatal: false }).decode(bytes.subarray(start, Math.min(bytes.length, start + 32))).toLowerCase();
      if (headTxt.startsWith("<!doctype html") || headTxt.startsWith("<html") || headTxt.startsWith("<head")) {
        return { kind: "html", format: "html" };
      }
      if ((headTxt.startsWith("{") || headTxt.startsWith("[")) && (headTxt.includes("error") || headTxt.includes("code"))) {
        return { kind: "json", format: "json" };
      }
    }
    if (/mpegurl|x-mpegurl/i.test(ct)) return { kind: "hls", format: "hls" };
    if (/^video\/mp4/i.test(ct)) return { kind: "mp4", format: "mp4" };
    if (/^video\/webm/i.test(ct)) return { kind: "mp4", format: "webm" };
    if (/^video\//i.test(ct)) return { kind: "mp4", format: "video" };
    return null;
  }

  function classifyMediaUrl(absUrl) {
    if (!absUrl) return null;
    if (/^magnet:\?/i.test(absUrl) || /\.(torrent|metalink|meta4)(\?|#|$)/i.test(absUrl)) {
      return "torrent";
    }
    if (/\.m3u8(\?|#|$)/i.test(absUrl) || /\/playlist\.m3u8/i.test(absUrl) || /format=m3u8/i.test(absUrl)) {
      return "hls";
    }
    if (/\.(mp4|webm|mov|m4v)(\?|#|$)/i.test(absUrl)) {
      return "mp4";
    }
    return null;
  }

  function cleanTitleCandidate(raw, pageHost = "") {
    let s = String(raw ?? "")
      .replace(/[\r\n\t\0]+/g, " ")
      .replace(/\s+/g, " ")
      .trim()
      .replace(/^[|\-:._\s]+|[|\-:._\s]+$/g, "")
      .trim();
    if (!s) return "";
    if (pageHost) {
      const bareHost = pageHost.replace(/^www\./i, "").toLowerCase();
      const rootLabel = bareHost.split(".")[0];
      const parts = s.split(/\s+(?:\||-|–|—|·|::)\s+/);
      if (parts.length > 1) {
        const tail = parts[parts.length - 1].trim().toLowerCase();
        if (tail === bareHost || tail === rootLabel || /^(watch online|full video|hd video)$/i.test(tail)) {
          parts.pop();
          s = parts.join(" - ").trim();
        }
      }
    }
    return s;
  }

  function stripKnownMediaExtJs(raw) {
    return String(raw ?? "").trim().replace(/\.(m3u8|m3u|mp4|m4v|mkv|webm|mov|ts|mpd|woff2|png|txt)$/i, "");
  }

  function isGenericTitle(raw, pageHost = "") {
    const cleaned = cleanTitleCandidate(raw, pageHost);
    const norm = stripKnownMediaExtJs(cleaned)
      .replace(/^[|\-:._\s]+|[|\-:._\s]+$/g, "")
      .toLowerCase();
    if (!norm || norm.length < 2) return true;
    const genericWords = new Set([
      "embed", "player", "video", "stream", "watch", "iframe", "frame", "index",
      "master", "playlist", "chunklist", "media", "clip", "untitled", "default",
      "about:blank", "loading", "redirect", "home", "main", "error", "403", "404",
      "just a moment", "attention required", "checking your browser", "jw player",
      "plyr", "video player", "embed video", "hls", "hls2", "hls3", "v", "e",
      "index-v1-a1", "index-v1", "index-a1"
    ]);
    if (genericWords.has(norm)) return true;
    if (/^(index-v|chunklist|seg_|segment|embed\s*\d*$)/i.test(norm)) return true;
    if (/^[\d_-]+$/.test(norm)) return true;
    if (pageHost) {
      const bareHost = pageHost.replace(/^www\./i, "").toLowerCase();
      if (norm === bareHost || norm === bareHost.split(".")[0]) return true;
    }
    const stem = norm.replace(/_[nhlx]$/i, "");
    if (!/[\s.\-]/.test(stem) && stem.length >= 9 && /^[a-z0-9]+$/i.test(stem)) {
      if (/^[0-9a-f]+$/i.test(stem) || (/[a-z]/i.test(stem) && /\d/.test(stem))) {
        return true;
      }
    }
    if (/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(norm)) {
      return true;
    }
    return false;
  }

  function deriveTitleFromUrl(rawUrl, isMediaUrl = false) {
    try {
      const u = new URL(rawUrl);
      for (const k of ["filename", "file", "title", "name", "dn"]) {
        const val = u.searchParams.get(k);
        if (val) {
          const rawStem = stripKnownMediaExtJs(val);
          if (!isGenericTitle(rawStem, u.hostname)) {
            const cand = cleanTitleCandidate(rawStem.replace(/_/g, " "), u.hostname);
            if (!isGenericTitle(cand, u.hostname)) return cand;
          }
        }
      }
      const segs = u.pathname.split("/").filter(Boolean);
      for (let i = segs.length - 1; i >= 0; i--) {
        let seg = segs[i];
        try { seg = decodeURIComponent(seg); } catch (_) {}
        const stripped = isMediaUrl
          ? stripKnownMediaExtJs(seg)
          : seg.replace(/\.(html?|php|aspx?|jsp)$/i, "");
        if (isGenericTitle(stripped, u.hostname)) continue;
        const cand = cleanTitleCandidate(stripped.replace(/_/g, " "), u.hostname);
        if (!isGenericTitle(cand, u.hostname)) return cand;
      }
    } catch (_) {}
    return "";
  }

  function extractManifestTitleText(m3u8Text) {
    if (!m3u8Text) return "";
    const lines = String(m3u8Text).split(/\r?\n/);
    for (const rawLine of lines) {
      const line = rawLine.trim();
      if (!line.startsWith("#EXT-X-SESSION-DATA:")) continue;
      const idM = line.match(/DATA-ID="([^"]+)"/i);
      const valM = line.match(/VALUE="([^"]+)"/i);
      if (idM && valM && /(title|name)/i.test(idM[1])) {
        const cand = cleanTitleCandidate(valM[1]);
        if (!isGenericTitle(cand)) return cand;
      }
    }
    return "";
  }

  function collectDomTitleCandidates(targetDoc, matchFrameSrc = "") {
    const out = [];
    if (!targetDoc) return out;
    let host = "";
    try { host = targetDoc.location?.hostname || ""; } catch (_) {}
    const push = (source, raw) => {
      const cand = cleanTitleCandidate(raw, host);
      if (!isGenericTitle(cand, host)) out.push({ source, name: cand });
    };
    try {
      if (matchFrameSrc) {
        const targetNoHash = matchFrameSrc.split("#")[0];
        for (const fr of targetDoc.querySelectorAll("iframe")) {
          const src = fr.currentSrc || fr.src || fr.getAttribute("data-src") || "";
          if (src && (src === matchFrameSrc || src.split("#")[0] === targetNoHash)) {
            push("Iframe title", fr.getAttribute("title") || fr.getAttribute("aria-label") || fr.getAttribute("data-title"));
          }
        }
      }
      for (const sel of ['meta[property="og:title"]', 'meta[name="twitter:title"]', 'meta[name="title"]']) {
        const el = targetDoc.querySelector(sel);
        if (el?.content) push("Page meta", el.content);
      }
      for (const v of targetDoc.querySelectorAll("video[title], video[data-title], [itemprop='name']")) {
        const txt = v.getAttribute("title") || v.getAttribute("data-title") || v.getAttribute("content") || v.textContent;
        if (txt && txt.length <= 140) push("Video metadata", txt);
      }
      const h1 = targetDoc.querySelector("h1");
      if (h1?.innerText && h1.innerText.trim().length <= 140) {
        push("Heading", h1.innerText);
      }
      if (targetDoc.title) push("Page title", targetDoc.title);
      if (targetDoc.location?.href) {
        const slug = deriveTitleFromUrl(targetDoc.location.href, false);
        if (slug) out.push({ source: "Page URL", name: slug });
      }
    } catch (_) {}
    return out;
  }

  function getFrameTitleContext() {
    const out = [];
    const seen = new Set();
    const pushList = (arr) => {
      for (const c of arr) {
        const k = c.name.toLowerCase();
        if (!seen.has(k)) {
          seen.add(k);
          out.push(c);
        }
      }
    };
    try {
      if (window.top && window.top.document && window.top !== window.self) {
        pushList(collectDomTitleCandidates(window.top.document, location.href));
      }
    } catch (_) {}
    pushList(collectDomTitleCandidates(document));
    return out.slice(0, 5);
  }

  function collectStreamNameCandidates(item, targetUrl = "") {
    const out = [];
    const seen = new Set();
    const push = (source, raw, hostHint = "") => {
      const cand = cleanTitleCandidate(raw, hostHint);
      if (!cand || isGenericTitle(cand, hostHint)) return;
      const key = cand.toLowerCase();
      if (!seen.has(key)) {
        seen.add(key);
        out.push({ source, name: cand });
      }
    };

    if (item?.customName) {
      const custom = cleanTitleCandidate(item.customName);
      if (custom) {
        seen.add(custom.toLowerCase());
        out.push({ source: "Custom", name: custom });
      }
    }
    if (item?.inspectMeta?.suggested_name) {
      push("Stream metadata", item.inspectMeta.suggested_name);
    }
    const cachedM3u8 = manifestCache.get(targetUrl || item?.url) || manifestCache.get(item?.url);
    if (cachedM3u8?.text) {
      push("Manifest", extractManifestTitleText(cachedM3u8.text));
    }
    const effectiveUrl = targetUrl || item?.url || "";
    if (effectiveUrl) {
      push("Stream URL", deriveTitleFromUrl(effectiveUrl, true));
    }
    if (isTopFrame) {
      for (const c of collectDomTitleCandidates(document, item?.pageSrc || "")) {
        push(c.source, c.name, location.hostname);
      }
    }
    if (Array.isArray(item?.frameCandidates)) {
      for (const c of item.frameCandidates) {
        push(c.source || "Player frame", c.name);
      }
    }
    if (item?.frameTitle) push("Player frame", item.frameTitle);
    if (item?.title) push("Detected title", item.title);
    if (item?.pageSrc) push("Frame URL", deriveTitleFromUrl(item.pageSrc, false));
    return out;
  }

  function resolveBestStreamTitle(item, targetUrl = "") {
    const cands = collectStreamNameCandidates(item, targetUrl);
    if (cands.length) return cands[0].name.slice(0, 120);
    if (isTopFrame) {
      const hostSlug = (location.hostname || "video").replace(/^www\./i, "").split(".")[0] || "video";
      return `video_${hostSlug}`.slice(0, 120);
    }
    return "video";
  }

  function cacheManifest(url, finalUrl, text, pageSrc) {
    if (!url || !text || !String(text).trimStart().startsWith("#EXTM3U")) return;
    const payload = {
      url,
      finalUrl: finalUrl || url,
      text: String(text),
      pageSrc: pageSrc || location.href,
    };
    if (isTopFrame) {
      manifestCache.set(url, payload);
      if (finalUrl && finalUrl !== url) manifestCache.set(finalUrl, payload);
    } else {
      try {
        window.top.postMessage({ action: MSG_MANIFEST, manifest: payload }, "*");
      } catch (_) {}
    }
  }

  function reportPopupBlocked(reason) {
    if (isTopFrame) {
      popupsBlockedCount++;
      requestRenderUi();
    } else {
      try {
        window.top.postMessage({ action: MSG_POPUP, reason: reason || "popup" }, "*");
      } catch (_) {}
    }
  }

  function reportStream(rawUrl, source, forcedKind = null, meta = null) {
    if (!authToken) return;
    const abs = resolveAbsUrl(rawUrl);
    if (!abs) return;
    const kind = forcedKind || classifyMediaUrl(abs);
    if (!kind) return;
    if (isLikelyAdUrl(abs)) {
      if (isTopFrame) adBlockedCount++;
      return;
    }
    if (kind === "mp4" && isLikelySegmentNoiseUrl(abs) && !(meta && meta.fromContentSniff)) {
      return;
    }

    localDetectedHere.add(abs);
    const frameCandidates = getFrameTitleContext();
    const framePrimaryTitle = frameCandidates.length ? frameCandidates[0].name : "";
    const entry = {
      url: abs,
      kind,
      source: isTopFrame ? source : `iframe:${source}`,
      pageSrc: location.href,
      origin: deriveOrigin(location.href),
      frameId: FRAME_ID,
      frameTitle: framePrimaryTitle,
      frameCandidates,
      title: framePrimaryTitle,
      customName: "",
      seenAt: Date.now(),
      selectedConns: "8",
      variants: null,
      selectedVariantIdx: null,
      inspectMeta: meta && meta.contentFormat ? { content_format: meta.contentFormat } : null,
      fileSize: meta && meta.contentLength > 0 ? meta.contentLength : null,
      contentFormat: meta && meta.contentFormat ? meta.contentFormat : null,
      dismissed: false,
      infoMsg: "",
    };
    if (isTopFrame) {
      entry.title = resolveBestStreamTitle(entry);
    }

    if (isTopFrame) {
      const existing = detectedUrls.get(abs);
      if (!existing) {
        detectedUrls.set(abs, entry);
        if (kind !== "torrent") scheduleSmartInspect(entry);
        requestRenderUi();
      } else if (meta) {
        if (meta.contentLength > 0 && !existing.fileSize) existing.fileSize = meta.contentLength;
        if (meta.contentFormat && !existing.contentFormat) existing.contentFormat = meta.contentFormat;
      }
    } else {
      try {
        window.top.postMessage({ action: MSG_FOUND, entry }, "*");
      } catch (_) {}
    }
  }

  // Generic safe Dean Edwards p,a,c,k,e,d unpacker (pure regex/radix conversion, zero eval())
  function unpackPackedScripts(srcText) {
    const outputs = [];
    if (!srcText || !srcText.includes("eval(function(p,a,c,k,e,")) return outputs;
    const re = /eval\(function\(p,a,c,k,e,[dr]\)\{[\s\S]*?\}\(\s*(['"])((?:\\.|(?!\1)[^\\])*)\1\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*(['"])((?:\\.|(?!\5)[^\\])*)\5\.split\(['"]\|['"]\)/g;
    let m;
    while ((m = re.exec(srcText)) !== null) {
      try {
        const unesc = (str, q) =>
          str.replace(/\\\\/g, "\u0000").replace(new RegExp("\\\\" + q, "g"), q).replace(/\\n/g, "\n").replace(/\u0000/g, "\\");
        const payload = unesc(m[2], m[1]);
        const radix = Math.max(2, Math.min(62, parseInt(m[3], 10) || 36));
        const count = parseInt(m[4], 10) || 0;
        const dict = unesc(m[6], m[5]).split("|");
        const digits = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        const encode = (num) => {
          if (num === 0) return "0";
          let n = num;
          let out = "";
          while (n > 0) {
            out = digits[n % radix] + out;
            n = Math.floor(n / radix);
          }
          return out;
        };
        const sym = Object.create(null);
        for (let i = 0; i < count && i < dict.length; i++) {
          if (dict[i]) sym[encode(i)] = dict[i];
        }
        const unpacked = payload.replace(/\b[0-9a-zA-Z]+\b/g, (tok) => (tok in sym ? sym[tok] : tok));
        outputs.push(unpacked);
      } catch (_) {}
    }
    return outputs;
  }

  function extractCandidateUrlsFromText(text) {
    const out = new Set();
    if (!text) return out;
    const normalized = text.replace(/\\\//g, "/").replace(/\\u0026/gi, "&").replace(/&amp;/gi, "&");
    const absRe = /https?:\/\/[^\s"'<>\\`)]+/gi;
    let m;
    while ((m = absRe.exec(normalized)) !== null) {
      out.add(m[0].replace(/[,;)\]]+$/, ""));
    }
    const relRe = /["'](\/[a-zA-Z0-9_~./?=&%-]{4,350})["']/g;
    while ((m = relRe.exec(normalized)) !== null) {
      out.add(m[1]);
    }
    return out;
  }

  function looksLikeProbeCandidate(absUrl) {
    try {
      const u = new URL(absUrl);
      const low = (u.pathname + u.search).toLowerCase();
      if (isLikelyAdUrl(absUrl)) return false;
      if (/\.(js|css|png|jpe?g|gif|webp|avif|svg|ico|woff2?|ttf|otf|vtt|srt|xml|rss)(\?|#|$)/i.test(u.pathname)) {
        return false;
      }
      if (/\/(embed|e|v)\/[a-z0-9_-]+$/i.test(u.pathname)) return false;
      if (classifyMediaUrl(absUrl)) return true;
      return /\.(txt|php|ashx)(\?|#|$)|\/(hls\d*|stream|master|playlist|manifest|index|video|media|play)\b|format=(hls|m3u8|mp4)/i.test(low);
    } catch (_) {
      return false;
    }
  }

  async function probeCandidateContentUrl(absUrl) {
    if (probedCandidateUrls.has(absUrl)) return;
    probedCandidateUrls.add(absUrl);
    if (!authToken || isLikelyAdUrl(absUrl)) return;

    // 1) Try same-origin / CORS fetch inspecting actual bytes (avoid cross-origin Range preflight!)
    const isSameOrig = deriveOrigin(absUrl) === location.origin;
    for (const creds of ["include", "omit"]) {
      try {
        const res = await fetch(absUrl, {
          method: "GET",
          credentials: creds,
          mode: "cors",
          headers: isSameOrig ? { Range: "bytes=0-4095" } : undefined,
        });
        if (!res.ok) continue;
        const ct = (res.headers.get("content-type") || "").toLowerCase();
        const cr = res.headers.get("content-range") || "";
        const crMatch = cr.match(/\/(\d+)\s*$/);
        const totalSize = crMatch ? Number(crMatch[1]) : (Number(res.headers.get("content-length") || "0") || 0);
        if (!res.body || !res.body.getReader) continue;
        const reader = res.body.getReader();
        let bytes = new Uint8Array(0);
        while (bytes.length < 4096) {
          const { value, done } = await reader.read();
          if (value && value.length) {
            const next = new Uint8Array(bytes.length + value.length);
            next.set(bytes, 0);
            next.set(value, bytes.length);
            bytes = next;
          }
          if (done || bytes.length >= 2048) break;
        }
        const sniff = sniffBytesContent(bytes, ct);
        if (sniff && sniff.kind === "hls") {
          let fullChunks = [bytes];
          let totalRead = bytes.length;
          while (totalRead < 1500000) {
            const { value, done } = await reader.read();
            if (value && value.length) {
              fullChunks.push(value);
              totalRead += value.length;
            }
            if (done) break;
          }
          const combined = new Uint8Array(totalRead);
          let pos = 0;
          for (const ch of fullChunks) {
            combined.set(ch, pos);
            pos += ch.length;
          }
          const fullText = new TextDecoder("utf-8", { fatal: false }).decode(combined);
          if (fullText.trimStart().startsWith("#EXTM3U")) {
            const finalUrl = res.url || absUrl;
            cacheManifest(absUrl, finalUrl, fullText, location.href);
            reportStream(absUrl, "content-scan", "hls", { contentFormat: "hls" });
          }
          return;
        }
        try { await reader.cancel(); } catch (_) {}
        if (sniff && sniff.kind === "mp4") {
          reportStream(absUrl, "content-scan", "mp4", {
            contentLength: totalSize,
            contentFormat: sniff.format,
            fromContentSniff: true,
          });
        }
        return;
      } catch (_) {}
    }

    // 2) Fallback: cross-origin GM.xmlHttpRequest Range content sniff
    try {
      const gm = await gmRequest({
        method: "GET",
        url: absUrl,
        headers: {
          Range: "bytes=0-4095",
          Referer: location.href,
          Origin: location.origin,
        },
        responseType: "arraybuffer",
        timeout: 8000,
      });
      if (gm.status >= 200 && gm.status < 300) {
        const bytes = gm.response ? new Uint8Array(gm.response) : new Uint8Array(0);
        const hdrs = String(gm.responseHeaders || "");
        const ctM = hdrs.match(/^content-type:\s*([^\r\n]+)/im);
        const crM = hdrs.match(/^content-range:\s*bytes\s+\d+-\d+\/(\d+)/im);
        const clM = hdrs.match(/^content-length:\s*(\d+)/im);
        const ct = ctM ? ctM[1].toLowerCase() : "";
        const totalSize = crM ? Number(crM[1]) : (clM ? Number(clM[1]) : 0);
        const sniff = sniffBytesContent(bytes, ct);
        if (sniff && sniff.kind === "hls") {
          // Fetch full playlist text if it didn't honor range or was truncated at 4096
          let text = new TextDecoder("utf-8", { fatal: false }).decode(bytes);
          if (gm.status === 206 || bytes.length >= 4096) {
            try {
              const fullRes = await gmRequest({
                method: "GET",
                url: absUrl,
                headers: { Referer: location.href, Origin: location.origin },
                timeout: 12000,
              });
              if (fullRes.status >= 200 && fullRes.status < 300 && fullRes.responseText) {
                text = fullRes.responseText;
              }
            } catch (_) {}
          }
          if (text.trimStart().startsWith("#EXTM3U")) {
            cacheManifest(absUrl, gm.finalUrl || absUrl, text, location.href);
            reportStream(absUrl, "content-scan", "hls", { contentFormat: "hls" });
          }
        } else if (sniff && sniff.kind === "mp4") {
          reportStream(absUrl, "content-scan", "mp4", {
            contentLength: totalSize,
            contentFormat: sniff.format,
            fromContentSniff: true,
          });
        }
      }
    } catch (_) {}
  }

  let candidateScanRunning = false;
  async function scanInlineCandidates() {
    if (!authToken || candidateScanRunning) return;
    candidateScanRunning = true;
    try {
      const candidates = [];
      const seen = new Set();
      const addCand = (raw) => {
        const abs = resolveAbsUrl(raw);
        if (!abs || seen.has(abs) || localDetectedHere.has(abs) || probedCandidateUrls.has(abs)) return;
        if (!looksLikeProbeCandidate(abs)) return;
        seen.add(abs);
        candidates.push(abs);
      };

      try {
        document.querySelectorAll("[data-src],[data-file],[data-url],[data-hls],[data-stream]").forEach((el) => {
          ["data-src", "data-file", "data-url", "data-hls", "data-stream"].forEach((attr) => {
            const v = el.getAttribute(attr);
            if (v) addCand(v);
          });
        });
      } catch (_) {}

      try {
        document.querySelectorAll("script:not([src]), script[type*='json']").forEach((s) => {
          const txt = s.textContent || "";
          if (!txt || txt.length > 500000) return;
          extractCandidateUrlsFromText(txt).forEach(addCand);
          unpackPackedScripts(txt).forEach((unpacked) => {
            extractCandidateUrlsFromText(unpacked).forEach(addCand);
          });
        });
      } catch (_) {}

      // Prioritize explicitly media/manifest URLs and cap per scan pass
      candidates.sort((a, b) => {
        const am = /master|playlist|m3u8|hls/i.test(a) ? 0 : 1;
        const bm = /master|playlist|m3u8|hls/i.test(b) ? 0 : 1;
        return am - bm;
      });
      const slice = candidates.slice(0, 12);
      for (let i = 0; i < slice.length; i += 3) {
        await Promise.all(slice.slice(i, i + 3).map((u) => probeCandidateContentUrl(u)));
      }
    } finally {
      candidateScanRunning = false;
    }
  }

  // Generic overlay click-hijack detector shared between MAIN world & userscript DOM
  function isHijackOverlayNode(el) {
    if (!el || el.nodeType !== 1) return false;
    if (el.id === "ayush-hls-host" || (el.closest && el.closest("#ayush-hls-host"))) return false;
    const tag = el.tagName;
    if (!tag || /^(HTML|BODY|VIDEO|AUDIO|IFRAME|INPUT|SELECT|TEXTAREA|OPTION|BUTTON|PATH|SVG|CANVAS|IMG)$/i.test(tag)) return false;
    const cls = typeof el.className === "string" ? el.className : "";
    if (/contract-trigger|expand-trigger|resize-sensor|jw-icon|jw-slider|jw-knob|jw-progress|jw-menu|jw-controlbar|vjs-control|plyr__control/i.test(cls)) return false;
    if (el.closest && el.closest("button, [role='button'], [role='slider'], .jw-controlbar, .vjs-control-bar, .plyr__controls")) return false;

    const cs = getComputedStyle(el);
    if (cs.pointerEvents === "none" || cs.display === "none" || cs.visibility === "hidden") return false;
    if (cs.position !== "fixed" && cs.position !== "absolute") return false;

    const rect = el.getBoundingClientRect();
    if (rect.width < 160 || rect.height < 100) return false;

    const vw = window.innerWidth || 1000;
    const vh = window.innerHeight || 700;
    const coversViewport = rect.width >= vw * 0.45 && rect.height >= vh * 0.45;
    let coversMedia = false;
    if (!coversViewport) {
      const players = document.querySelectorAll("video, iframe, .jwplayer, .video-js, .plyr, [id*='player']");
      for (const pl of players) {
        const pr = pl.getBoundingClientRect();
        if (pr.width < 120 || pr.height < 80) continue;
        const ix = Math.max(0, Math.min(rect.right, pr.right) - Math.max(rect.left, pr.left));
        const iy = Math.max(0, Math.min(rect.bottom, pr.bottom) - Math.max(rect.top, pr.top));
        if (ix * iy >= pr.width * pr.height * 0.45) {
          coversMedia = true;
          break;
        }
      }
    }
    if (!coversViewport && !coversMedia) return false;

    if (el.querySelector && el.querySelector("video, audio, iframe, img, svg, canvas, input, select, button, [role='button'], [role='slider']")) return false;
    if ((cs.backgroundImage || "none") !== "none") return false;
    const textLen = (el.innerText || "").trim().length;
    const zi = parseInt(cs.zIndex || "0", 10) || 0;
    const op = parseFloat(cs.opacity || "1");
    if (op === 0 && zi < 50) return false;
    const bg = cs.backgroundColor || "";
    const alphaMatch = bg.match(/^rgba\(\s*[\d.]+\s*,\s*[\d.]+\s*,\s*[\d.]+\s*,\s*([\d.]+)\s*\)$/i);
    const isTransparentBg = !bg || bg === "transparent" || bg === "rgba(0, 0, 0, 0)" || (alphaMatch ? parseFloat(alphaMatch[1]) <= 0.15 : false);

    if (tag === "A" && textLen <= 4 && (coversViewport || coversMedia)) return true;
    if (textLen > 2) return false;
    const decoyLook = (op > 0 && op <= 0.65) || isTransparentBg || cs.cursor === "pointer";
    if (!decoyLook) return false;
    const parentZi = el.parentElement ? (parseInt(getComputedStyle(el.parentElement).zIndex || "0", 10) || 0) : 0;
    return zi >= 50 || parentZi >= 50 || (op > 0 && op <= 0.65) || (cs.cursor === "pointer" && isTransparentBg) || (el.parentElement === document.body && isTransparentBg);
  }

  function sweepHijackOverlaysDom() {
    if (!shieldEnabled || !document.body) return 0;
    let newlyBlocked = 0;
    try {
      const nodes = document.querySelectorAll("div, a, span, ins, section");
      for (const el of nodes) {
        const already = Boolean(el.getAttribute && el.getAttribute("data-nesthub-shielded"));
        if (already && el.style.display === "none" && el.style.pointerEvents === "none") continue;
        if (isHijackOverlayNode(el)) {
          if (!already) {
            el.setAttribute("data-nesthub-shielded", "1");
            newlyBlocked++;
          }
          el.style.setProperty("pointer-events", "none", "important");
          el.style.setProperty("display", "none", "important");
        }
      }
    } catch (_) {}
    if (newlyBlocked > 0) reportPopupBlocked("overlay");
    return newlyBlocked;
  }

  // Function injected verbatim into page MAIN world (no nested backtick fragility!)
  function pageWorldHookBootstrap(cfg) {
    if (window.__ayushHlsHooked) return;
    window.__ayushHlsHooked = true;
    window.__ayushShieldOn = cfg.shieldOn !== false;

    let allowOpenUntil = 0;
    let allowRealNavUntil = 0;
    let lastPlayerClickAt = 0;
    let lastPopupBlockAt = 0;
    let forwardingClick = false;
    const isTop = Boolean(cfg.isTopFrame);
    const serverOrig = cfg.serverOrigin || "";

    const emit = (u, src, meta) => {
      try {
        window.dispatchEvent(new CustomEvent("__ayush_hls_url", { detail: { url: String(u || ""), src, meta: meta || null } }));
      } catch (_) {}
    };
    const emitManifest = (u, finalUrl, text) => {
      try {
        if (text && text.trimStart().startsWith("#EXTM3U")) {
          window.dispatchEvent(new CustomEvent("__ayush_hls_manifest", {
            detail: { url: String(u || ""), finalUrl: String(finalUrl || u || ""), text: String(text) },
          }));
        }
      } catch (_) {}
    };
    const emitPopup = (reason) => {
      lastPopupBlockAt = Date.now();
      try {
        window.dispatchEvent(new CustomEvent("__ayush_hls_popup", { detail: { reason } }));
      } catch (_) {}
    };

    window.addEventListener("__ayush_shield_set", (ev) => {
      window.__ayushShieldOn = Boolean(ev.detail);
    });
    window.addEventListener("__ayush_allow_open_once", () => {
      allowOpenUntil = Date.now() + 1500;
    });

    const isLikelyPlayerEl = (target) => {
      if (!target || target.nodeType !== 1) return false;
      if (target.closest && target.closest("#ayush-hls-host")) return false;
      if (target.tagName === "VIDEO" || target.tagName === "IFRAME") return true;
      return Boolean(target.closest && target.closest("video, .jwplayer, .jw-wrapper, [class*='jw-'], .video-js, [class*='vjs-'], .plyr, .dplayer, [id*='player'], [class*='player']"));
    };
    const hasMediaPageContext = () => {
      if (!isTop) return true;
      return Boolean(document.querySelector("video, .jwplayer, .video-js, .plyr, [id*='player']"));
    };
    const isTransparentBg = (bgStr) => {
      if (!bgStr || bgStr === "transparent" || bgStr === "rgba(0, 0, 0, 0)") return true;
      const m = bgStr.match(/^rgba\(\s*[\d.]+\s*,\s*[\d.]+\s*,\s*[\d.]+\s*,\s*([\d.]+)\s*\)$/i);
      return m ? parseFloat(m[1]) <= 0.15 : false;
    };

    const looksOverlayHijack = (el) => {
      if (!el || el.nodeType !== 1) return false;
      if (el.id === "ayush-hls-host" || (el.closest && el.closest("#ayush-hls-host"))) return false;
      const tag = el.tagName;
      if (!tag || /^(HTML|BODY|VIDEO|AUDIO|IFRAME|INPUT|SELECT|TEXTAREA|OPTION|BUTTON|PATH|SVG|CANVAS|IMG)$/i.test(tag)) return false;
      const cls = typeof el.className === "string" ? el.className : "";
      if (/contract-trigger|expand-trigger|resize-sensor|jw-icon|jw-slider|jw-knob|jw-progress|jw-menu|jw-controlbar|vjs-control|plyr__control/i.test(cls)) return false;
      if (el.closest && el.closest("button, [role='button'], [role='slider'], .jw-controlbar, .vjs-control-bar, .plyr__controls")) return false;
      const cs = getComputedStyle(el);
      if (cs.pointerEvents === "none" || cs.display === "none" || cs.visibility === "hidden") return false;
      if (cs.position !== "fixed" && cs.position !== "absolute") return false;
      const rect = el.getBoundingClientRect();
      if (rect.width < 160 || rect.height < 100) return false;
      const vw = window.innerWidth || 1000;
      const vh = window.innerHeight || 700;
      const big = rect.width >= vw * 0.45 && rect.height >= vh * 0.45;
      let overVideo = false;
      if (!big) {
        const players = document.querySelectorAll("video, iframe, .jwplayer, .video-js, .plyr, [id*='player']");
        for (const pl of players) {
          const pr = pl.getBoundingClientRect();
          if (pr.width < 120 || pr.height < 80) continue;
          const ix = Math.max(0, Math.min(rect.right, pr.right) - Math.max(rect.left, pr.left));
          const iy = Math.max(0, Math.min(rect.bottom, pr.bottom) - Math.max(rect.top, pr.top));
          if (ix * iy >= pr.width * pr.height * 0.45) {
            overVideo = true;
            break;
          }
        }
      }
      if (!big && !overVideo) return false;
      if (el.querySelector && el.querySelector("video, audio, iframe, img, svg, canvas, input, select, button, [role='button'], [role='slider']")) return false;
      if ((cs.backgroundImage || "none") !== "none") return false;
      const txtLen = (el.innerText || "").trim().length;
      const zi = parseInt(cs.zIndex || "0", 10) || 0;
      const op = parseFloat(cs.opacity || "1");
      if (op === 0 && zi < 50) return false;
      const transparentBg = isTransparentBg(cs.backgroundColor);
      if (tag === "A" && txtLen <= 4) return true;
      if (txtLen > 2) return false;
      const decoyLook = (op > 0 && op <= 0.65) || transparentBg || cs.cursor === "pointer";
      if (!decoyLook) return false;
      const parentZi = el.parentElement ? (parseInt(getComputedStyle(el.parentElement).zIndex || "0", 10) || 0) : 0;
      return zi >= 50 || parentZi >= 50 || (op > 0 && op <= 0.65) || (cs.cursor === "pointer" && transparentBg) || (el.parentElement === document.body && transparentBg);
    };

    const hideSuspectEl = (el) => {
      try {
        el.setAttribute("data-nesthub-shielded", "1");
        el.style.setProperty("pointer-events", "none", "important");
        el.style.setProperty("display", "none", "important");
      } catch (_) {}
    };

    // 1) Popup / Popunder / Tabunder Shields (main window + same-origin/about:blank iframe realms + Navigation API)
    const stubWindow = {
      closed: false,
      opener: null,
      focus() {},
      blur() {},
      close() { this.closed = true; },
      postMessage() {},
      location: { href: "", assign() {}, replace() {} },
    };

    const shouldBlockOpen = (win, url, target, features) => {
      const uStr = String(url || "");
      if (!window.__ayushShieldOn || Date.now() < allowOpenUntil || (serverOrig && uStr.startsWith(serverOrig))) {
        return false;
      }
      if (win !== window) return true;
      const recentClick = Date.now() - lastPlayerClickAt < 4000;
      const popupFeatures = Boolean(features && String(features).trim());
      const tLow = String(target || "").toLowerCase();
      const newWindowTarget = !tLow || (tLow !== "_self" && tLow !== "_parent" && tLow !== "_top");
      return !isTop || recentClick || popupFeatures || (hasMediaPageContext() && newWindowTarget);
    };

    try {
      if ("navigation" in window && window.navigation && window.navigation.addEventListener) {
        window.navigation.addEventListener("navigate", (ev) => {
          if (!window.__ayushShieldOn || !ev || !ev.cancelable) return;
          const dest = ev.destination && ev.destination.url ? ev.destination.url : "";
          if (!dest || (serverOrig && dest.startsWith(serverOrig))) return;
          let crossOrigin = false;
          try { crossOrigin = new URL(dest, location.href).origin !== location.origin; } catch (_) {}
          if (!crossOrigin || Date.now() < allowRealNavUntil) return;
          const recentActivity = (Date.now() - lastPlayerClickAt < 4500) || (Date.now() - lastPopupBlockAt < 4500);
          if (!isTop || recentActivity || (hasMediaPageContext() && ev.navigationType === "replace")) {
            ev.preventDefault();
            emitPopup("tabunder");
          }
        });
      }
    } catch (_) {}

    const patchWindowRealm = (win) => {
      try {
        if (!win || !win.Object || win.__ayushRealmPatched) return;
        win.__ayushRealmPatched = true;
      } catch (_) { return; }

      try {
        const origOpen = win.open;
        if (origOpen) {
          const guardedOpen = function (url, target, features) {
            if (shouldBlockOpen(win, url, target, features)) {
              emitPopup(win === window ? "window.open" : "iframe.open");
              const uStr = String(url || "");
              if (!("navigation" in window) && (uStr === "" || uStr === location.href || !isTop)) {
                throw new Error("Popup blocked");
              }
              return Object.create(stubWindow);
            }
            return origOpen.apply(this, arguments);
          };
          try { win.open = guardedOpen; } catch (_) {}
          try { if (win.Window && win.Window.prototype) win.Window.prototype.open = guardedOpen; } catch (_) {}
        }
      } catch (_) {}

      try {
        if (win.HTMLAnchorElement && win.HTMLAnchorElement.prototype) {
          const origAnchorClick = win.HTMLAnchorElement.prototype.click;
          win.HTMLAnchorElement.prototype.click = function () {
            if (window.__ayushShieldOn && !(this.closest && this.closest("#ayush-hls-host"))) {
              const rect = this.getBoundingClientRect ? this.getBoundingClientRect() : { width: 0, height: 0 };
              const hiddenOrDetached = !this.isConnected || rect.width === 0 || rect.height === 0;
              const tLow = String(this.target || "").toLowerCase();
              const newTabTarget = tLow && tLow !== "_self";
              const recentClick = Date.now() - lastPlayerClickAt < 4000;
              let cross = false;
              try { cross = this.href && new URL(this.href, location.href).origin !== location.origin; } catch (_) {}
              if (win !== window || hiddenOrDetached || ((newTabTarget || cross) && (!isTop || hasMediaPageContext() || recentClick))) {
                emitPopup("anchor.click");
                return;
              }
            }
            return origAnchorClick.apply(this, arguments);
          };
        }
      } catch (_) {}

      try {
        if (win.HTMLFormElement && win.HTMLFormElement.prototype) {
          const origSubmit = win.HTMLFormElement.prototype.submit;
          win.HTMLFormElement.prototype.submit = function () {
            if (window.__ayushShieldOn) {
              const tLow = String(this.target || "").toLowerCase();
              if (win !== window || (tLow && tLow !== "_self" && (hasMediaPageContext() || !isTop))) {
                emitPopup("form.submit");
                return;
              }
            }
            return origSubmit.apply(this, arguments);
          };
        }
      } catch (_) {}

      try {
        if (win.EventTarget && win.EventTarget.prototype) {
          const origDispatch = win.EventTarget.prototype.dispatchEvent;
          win.EventTarget.prototype.dispatchEvent = function (ev) {
            if (window.__ayushShieldOn && ev && !ev.isTrusted &&
                /^(click|dblclick|mousedown|mouseup|pointerdown|pointerup|auxclick)$/i.test(ev.type || "")) {
              if (this && this.tagName === "A") {
                const tLow = String(this.target || "").toLowerCase();
                if (win !== window || !this.isConnected || (tLow && tLow !== "_self")) {
                  emitPopup("synthetic-anchor");
                  return false;
                }
              } else if (win !== window) {
                emitPopup("iframe.dispatch");
                return false;
              }
            }
            return origDispatch.apply(this, arguments);
          };
        }
      } catch (_) {}

      try {
        const cwDesc = Object.getOwnPropertyDescriptor(win.HTMLIFrameElement.prototype, "contentWindow");
        if (cwDesc && cwDesc.get && cwDesc.configurable) {
          Object.defineProperty(win.HTMLIFrameElement.prototype, "contentWindow", {
            configurable: true,
            get() {
              const cw = cwDesc.get.call(this);
              if (cw) try { patchWindowRealm(cw); } catch (_) {}
              return cw;
            },
          });
        }
      } catch (_) {}

      const checkNodeTree = (node) => {
        if (!node || node.nodeType !== 1) return;
        if (node.tagName === "IFRAME") {
          try { patchWindowRealm(node.contentWindow); } catch (_) {}
          try { node.addEventListener("load", () => { try { patchWindowRealm(node.contentWindow); } catch (_) {} }, true); } catch (_) {}
        } else if (node.querySelectorAll) {
          try {
            node.querySelectorAll("iframe").forEach((ifr) => {
              try { patchWindowRealm(ifr.contentWindow); } catch (_) {}
              try { ifr.addEventListener("load", () => { try { patchWindowRealm(ifr.contentWindow); } catch (_) {} }, true); } catch (_) {}
            });
          } catch (_) {}
        }
      };

      try {
        for (const fnName of ["appendChild", "insertBefore", "replaceChild"]) {
          const origFn = win.Node.prototype[fnName];
          if (origFn) {
            win.Node.prototype[fnName] = function () {
              const res = origFn.apply(this, arguments);
              if (arguments[0]) checkNodeTree(arguments[0]);
              return res;
            };
          }
        }
        for (const fnName of ["append", "prepend", "after", "before", "replaceWith"]) {
          const origFn = win.Element.prototype[fnName];
          if (origFn) {
            win.Element.prototype[fnName] = function () {
              const res = origFn.apply(this, arguments);
              for (let i = 0; i < arguments.length; i++) checkNodeTree(arguments[i]);
              return res;
            };
          }
        }
      } catch (_) {}
    };

    patchWindowRealm(window);

    const peelOverlaysAt = (cx, cy, firstTarget) => {
      let hid = 0;
      let cur = firstTarget && firstTarget.nodeType === 1 ? firstTarget : null;
      for (let i = 0; i < 4 && cur && cur !== document.body; i++, cur = cur.parentElement) {
        if (looksOverlayHijack(cur)) {
          hideSuspectEl(cur);
          hid++;
        }
      }
      if (typeof cx === "number" && typeof cy === "number" && document.elementFromPoint) {
        for (let step = 0; step < 8; step++) {
          const topEl = document.elementFromPoint(cx, cy);
          if (!topEl || topEl === document.body || topEl === document.documentElement) break;
          let stepHid = false;
          let c2 = topEl;
          for (let j = 0; j < 4 && c2 && c2 !== document.body; j++, c2 = c2.parentElement) {
            if (looksOverlayHijack(c2)) {
              hideSuspectEl(c2);
              hid++;
              stepHid = true;
              break;
            }
          }
          if (!stepHid) break;
        }
      }
      return hid;
    };

    const captureGuard = (ev) => {
      if ((forwardingClick && !ev.isTrusted) || !window.__ayushShieldOn) return;
      const path = ev.composedPath ? ev.composedPath() : [];
      if (path.some((n) => n && n.id === "ayush-hls-host")) return;
      const tgt = ev.target;
      if (!ev.isTrusted && tgt && tgt.closest && tgt.closest("a[target]")) {
        const a = tgt.closest("a[target]");
        const tLow = String(a.target || "").toLowerCase();
        if (tLow && tLow !== "_self") {
          ev.preventDefault();
          ev.stopPropagation();
          ev.stopImmediatePropagation();
          emitPopup("synthetic-anchor");
          return;
        }
      }
      if (ev.isTrusted && tgt && tgt.closest) {
        const realAnc = tgt.closest("a[href]");
        if (realAnc && !isLikelyPlayerEl(realAnc) && !looksOverlayHijack(realAnc) &&
            (((realAnc.innerText || "").trim().length > 2) || realAnc.querySelector("img[src]"))) {
          allowRealNavUntil = Date.now() + 2000;
        }
      }
      if (isLikelyPlayerEl(tgt) || hasMediaPageContext()) {
        lastPlayerClickAt = Date.now();
      }
      const cx = ev.clientX ?? (ev.changedTouches && ev.changedTouches[0] && ev.changedTouches[0].clientX);
      const cy = ev.clientY ?? (ev.changedTouches && ev.changedTouches[0] && ev.changedTouches[0].clientY);
      let hid = peelOverlaysAt(cx, cy, tgt);
      if (!hid && tgt && tgt.closest && hasMediaPageContext()) {
        const anc = tgt.closest("a[target]");
        if (anc) {
          const tLow = String(anc.target || "").toLowerCase();
          if (tLow && tLow !== "_self" && (anc.innerText || "").trim().length === 0 && !anc.querySelector("img[src]")) {
            hideSuspectEl(anc);
            hid++;
          }
        }
      }
      if (hid > 0) {
        ev.preventDefault();
        ev.stopPropagation();
        ev.stopImmediatePropagation();
        emitPopup("overlay");
        lastPlayerClickAt = Date.now();

        if (ev.type === "click" || ev.type === "touchend") {
          if (typeof cx === "number" && typeof cy === "number") {
            const under = document.elementFromPoint(cx, cy);
            if (under && isLikelyPlayerEl(under)) {
              if (under.tagName === "VIDEO" && (!ev.detail || ev.detail <= 1)) {
                try { under.paused ? under.play() : under.pause(); } catch (_) {}
              } else {
                forwardingClick = true;
                try { under.click(); } catch (_) {}
                finally { forwardingClick = false; }
              }
            }
          }
        }
      }
    };
    ["pointerdown", "mousedown", "pointerup", "mouseup", "touchstart", "touchend", "click", "dblclick", "auxclick"].forEach((evName) => {
      window.addEventListener(evName, captureGuard, true);
    });

    // 2) Generic content sniffing for fetch & XHR
    const sniffBuffer = (bytes, ct) => {
      const cLow = String(ct || "").toLowerCase();
      if (bytes && bytes.length) {
        let s = 0;
        while (s < bytes.length && s < 64 && bytes[s] <= 32) s++;
        if (bytes.length - s >= 7 &&
            bytes[s] === 0x23 && bytes[s + 1] === 0x45 && bytes[s + 2] === 0x58 &&
            bytes[s + 3] === 0x54 && bytes[s + 4] === 0x4d && bytes[s + 5] === 0x33 && bytes[s + 6] === 0x55) {
          return { kind: "hls", format: "hls" };
        }
        if (bytes.length >= 8 && bytes[4] === 0x66 && bytes[5] === 0x74 && bytes[6] === 0x79 && bytes[7] === 0x70) {
          return { kind: "mp4", format: "mp4" };
        }
        if (bytes.length >= 4 && bytes[0] === 0x1a && bytes[1] === 0x45 && bytes[2] === 0xdf && bytes[3] === 0xa3) {
          return { kind: "mp4", format: "webm" };
        }
        if (bytes.length >= 4 && bytes[0] === 0x46 && bytes[1] === 0x4c && bytes[2] === 0x56 && bytes[3] === 0x01) {
          return { kind: "mp4", format: "flv" };
        }
      }
      if (/mpegurl|x-mpegurl/i.test(cLow)) return { kind: "hls", format: "hls" };
      if (/^video\/(mp4|webm|quicktime|x-m4v)/i.test(cLow)) return { kind: "mp4", format: cLow.split("/")[1] };
      return null;
    };

    const looksM3u8Url = (u, ct) => /\.m3u8(\?|#|$)/i.test(u || "") || /mpegurl|x-mpegurl/i.test(ct || "");

    const origFetch = window.fetch;
    if (origFetch) {
      window.fetch = function (input) {
        let reqUrl = "";
        try {
          reqUrl = typeof input === "string" ? input : (input && input.url) || "";
          if (reqUrl) emit(reqUrl, "fetch");
        } catch (_) {}
        const p = origFetch.apply(this, arguments);
        try {
          p.then(async (res) => {
            if (!res || !res.ok) return;
            const finalUrl = res.url || reqUrl;
            const ct = (res.headers && res.headers.get && res.headers.get("content-type")) || "";
            const cl = Number((res.headers && res.headers.get && res.headers.get("content-length")) || "0") || 0;
            if (/^(image|font)\//i.test(ct) || /text\/css|javascript|ecmascript/i.test(ct)) return;

            if (/^video\/(mp4|webm|quicktime|x-m4v)/i.test(ct) && (!cl || cl >= 65536)) {
              emit(finalUrl, "fetch", { contentLength: cl, contentType: ct, contentFormat: ct.split("/")[1], fromContentSniff: true });
              return;
            }
            if (looksM3u8Url(finalUrl, ct)) {
              emit(finalUrl, "fetch", { contentLength: cl, contentType: ct, detectedKind: "hls" });
              try {
                const txt = await res.clone().text();
                if (txt && txt.length < 2000000) emitManifest(reqUrl || finalUrl, finalUrl, txt);
              } catch (_) {}
              return;
            }
            // Content sniff first chunk of ambiguous fetch responses (.txt, .php, octet-stream, etc.)
            if (res.body && res.body.getReader && (!cl || cl < 2500000 || /octet-stream/i.test(ct))) {
              try {
                const reader = res.clone().body.getReader();
                const first = await reader.read();
                const val = first && first.value ? first.value : new Uint8Array(0);
                const sniff = sniffBuffer(val, ct);
                if (sniff && sniff.kind === "hls") {
                  let totalLen = val.length;
                  const chunks = [val];
                  while (!first.done && totalLen < 1500000) {
                    const nxt = await reader.read();
                    if (nxt.value && nxt.value.length) {
                      chunks.push(nxt.value);
                      totalLen += nxt.value.length;
                    }
                    if (nxt.done) break;
                  }
                  const joined = new Uint8Array(totalLen);
                  let off = 0;
                  chunks.forEach((c) => { joined.set(c, off); off += c.length; });
                  const txt = new TextDecoder("utf-8", { fatal: false }).decode(joined);
                  if (txt && txt.trimStart().startsWith("#EXTM3U")) {
                    emit(finalUrl || reqUrl, "fetch-sniff", { detectedKind: "hls", contentFormat: "hls" });
                    emitManifest(reqUrl || finalUrl, finalUrl, txt);
                  }
                } else {
                  try { await reader.cancel(); } catch (_) {}
                  if (sniff && sniff.kind === "mp4" && (!cl || cl >= 65536)) {
                    emit(finalUrl, "fetch-sniff", { detectedKind: "mp4", contentFormat: sniff.format, contentLength: cl, fromContentSniff: true });
                  }
                }
              } catch (_) {}
            }
          }).catch(() => {});
        } catch (_) {}
        return p;
      };
    }

    const origOpenXhr = XMLHttpRequest.prototype.open;
    const origSendXhr = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url) {
      try {
        if (url) {
          const abs = new URL(url, location.href).href;
          this.__ayushUrl = abs;
          emit(abs, "xhr");
        }
      } catch (_) {}
      return origOpenXhr.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function () {
      try {
        if (!this.__ayushLoadHooked) {
          this.__ayushLoadHooked = true;
          this.addEventListener("load", () => {
            try {
              if (this.status < 200 || this.status >= 300) return;
              const finalUrl = this.responseURL || this.__ayushUrl || "";
              const ct = this.getResponseHeader ? (this.getResponseHeader("content-type") || "") : "";
              const cl = Number(this.getResponseHeader ? (this.getResponseHeader("content-length") || "0") : "0") || 0;
              if ((!this.responseType || this.responseType === "text") && typeof this.responseText === "string") {
                if (looksM3u8Url(finalUrl, ct) || this.responseText.trimStart().startsWith("#EXTM3U")) {
                  emit(finalUrl || this.__ayushUrl, "xhr", { detectedKind: "hls", contentFormat: "hls" });
                  emitManifest(this.__ayushUrl || finalUrl, finalUrl, this.responseText);
                  return;
                }
              }
              if (/^video\/(mp4|webm|quicktime|x-m4v)/i.test(ct) && (!cl || cl >= 65536)) {
                emit(finalUrl, "xhr", { detectedKind: "mp4", contentFormat: ct.split("/")[1], contentLength: cl, fromContentSniff: true });
              }
            } catch (_) {}
          });
        }
      } catch (_) {}
      return origSendXhr.apply(this, arguments);
    };

    const origCreateElement = document.createElement;
    document.createElement = function (tag) {
      const el = origCreateElement.apply(this, arguments);
      if (typeof tag === "string" && tag.toLowerCase() === "video") {
        try {
          const watch = () => {
            if (el.currentSrc || el.src) emit(el.currentSrc || el.src, "createVideo");
            el.querySelectorAll("source").forEach((srcEl) => {
              if (srcEl.src) emit(srcEl.src, "createSource");
            });
          };
          new MutationObserver(watch).observe(el, { attributes: true, attributeFilter: ["src"], childList: true, subtree: true });
          el.addEventListener("loadedmetadata", watch);
        } catch (_) {}
      }
      return el;
    };
    document.createElement.toString = () => "function () { [native code] }";
  }

  function injectPageHooks() {
    try {
      const s = document.createElement("script");
      s.textContent = `(${pageWorldHookBootstrap.toString()})(${JSON.stringify({
        shieldOn: shieldEnabled,
        serverOrigin: SERVER_ORIGIN,
        isTopFrame,
      })});`;
      (document.head || document.documentElement).appendChild(s);
      s.remove();
    } catch (_) {}
  }

  function observeVideoElement(videoEl) {
    if (!videoEl || videoEl.__ayushObserved) return;
    videoEl.__ayushObserved = true;

    const inspectVideo = () => {
      if (!authToken) return;
      const direct = videoEl.currentSrc || videoEl.src || videoEl.getAttribute("src");
      if (direct) {
        const k = classifyMediaUrl(resolveAbsUrl(direct));
        if (k) reportStream(direct, "videoTag", k);
      }
      videoEl.querySelectorAll("source").forEach((srcEl) => {
        const s = srcEl.src || srcEl.getAttribute("src");
        if (s) reportStream(s, "sourceTag");
      });
    };

    try {
      new MutationObserver(inspectVideo).observe(videoEl, {
        attributes: true,
        attributeFilter: ["src"],
        childList: true,
        subtree: true,
      });
      videoEl.addEventListener("loadedmetadata", inspectVideo);
    } catch (_) {}
    inspectVideo();
  }

  function scanFrame() {
    if (!authToken) return;
    if (shieldEnabled) sweepHijackOverlaysDom();
    try {
      document.querySelectorAll("video").forEach(observeVideoElement);
      document.querySelectorAll("video source, audio source").forEach((el) => {
        const s = el.src || el.getAttribute("src");
        if (s) reportStream(s, "sourceTag");
      });
      document.querySelectorAll('a[href^="magnet:"], a[href*=".torrent"], a[href*=".metalink"], a[href*=".meta4"]').forEach((a) => {
        const href = a.getAttribute("href") || a.href;
        if (href && classifyMediaUrl(resolveAbsUrl(href)) === "torrent") {
          reportStream(href, "link", "torrent", { contentFormat: /^magnet:/i.test(href) ? "magnet" : "torrent" });
        }
      });
    } catch (_) {}
    try {
      performance.getEntriesByType("resource").forEach((entry) => {
        reportStream(entry.name, entry.initiatorType || "perf");
      });
    } catch (_) {}
    scanInlineCandidates();
  }

  let burstTimer = null;
  let burstStopTimer = null;
  function startBurstScan(durationMs = 20000) {
    if (!authToken) return;
    scanFrame();
    if (burstTimer) clearInterval(burstTimer);
    if (burstStopTimer) clearTimeout(burstStopTimer);
    burstTimer = setInterval(scanFrame, 1200);
    burstStopTimer = setTimeout(() => {
      if (burstTimer) clearInterval(burstTimer);
      burstTimer = null;
    }, durationMs);
  }

  async function browserFetchText(url) {
    for (const creds of ["include", "omit"]) {
      try {
        const r = await fetch(url, { credentials: creds, mode: "cors" });
        if (r.ok) {
          const text = await r.text();
          if (text && text.trimStart().startsWith("#EXTM3U")) {
            return { finalUrl: r.url || url, text };
          }
        }
      } catch (_) {}
    }
    return null;
  }

  // Client-side Range probe fallback for IP-locked HLS playlists when VM1 gets 403
  async function probeClientSegmentsHealth(playlistUrl, playlistText, encrypted, headers) {
    const segUrls = [];
    const base = playlistUrl;
    for (const raw of String(playlistText || "").split(/\r?\n/)) {
      const line = raw.trim();
      if (!line || line.startsWith("#")) continue;
      try { segUrls.push(new URL(line, base).href); } catch (_) {}
    }
    if (!segUrls.length) return null;
    const n = segUrls.length;
    const idxs = [...new Set([0, 1, 2, Math.floor(n / 4), Math.floor(n / 2)].filter((i) => i < n))];
    let probed = 0, healthy = 0, broken = 0;
    const sizes = [];
    let detectedFmt = null;
    await Promise.all(idxs.map(async (i) => {
      const u = segUrls[i];
      let st = 0;
      let bytes = new Uint8Array(0);
      let reportedSize = 0;
      try {
        const sameOrigSeg = deriveOrigin(u) === location.origin;
        const res = await fetch(u, {
          method: "GET",
          mode: "cors",
          headers: sameOrigSeg ? { Range: "bytes=0-4095" } : undefined,
        });
        st = res.status;
        if (res.ok && res.body && res.body.getReader) {
          const cr = res.headers.get("content-range") || "";
          const cm = cr.match(/\/(\d+)\s*$/);
          reportedSize = cm ? Number(cm[1]) : (Number(res.headers.get("content-length") || "0") || 0);
          const rd = res.body.getReader();
          while (bytes.length < 4096) {
            const { value, done } = await rd.read();
            if (value && value.length) {
              const nxt = new Uint8Array(bytes.length + value.length);
              nxt.set(bytes, 0);
              nxt.set(value, bytes.length);
              bytes = nxt;
            }
            if (done || bytes.length >= 2048) break;
          }
          try { await rd.cancel(); } catch (_) {}
        }
      } catch (_) {
        try {
          const gm = await gmRequest({ method: "GET", url: u, headers: { ...headers, Range: "bytes=0-4095" }, responseType: "arraybuffer", timeout: 8000 });
          st = gm.status;
          if (gm.status >= 200 && gm.status < 300) {
            bytes = gm.response ? new Uint8Array(gm.response) : new Uint8Array(0);
            const hdrs = String(gm.responseHeaders || "");
            const cm = hdrs.match(/^content-range:\s*bytes\s+\d+-\d+\/(\d+)/im);
            const clm = hdrs.match(/^content-length:\s*(\d+)/im);
            reportedSize = cm ? Number(cm[1]) : (clm ? Number(clm[1]) : 0);
          }
        } catch (_) {}
      }
      if (!st) return;
      probed++;
      if (st < 200 || st >= 300) {
        broken++;
        return;
      }
      const sniff = sniffBytesContent(bytes);
      const sz = reportedSize || bytes.length;
      if (encrypted) {
        if ((sniff && ["html", "json", "image"].includes(sniff.kind)) || sz <= 256) {
          broken++;
        } else {
          healthy++;
          detectedFmt = "hls-aes128";
          if (sz > 256) sizes.push(sz);
        }
      } else if (sniff && ["image", "html", "json"].includes(sniff.kind)) {
        broken++;
      } else if (bytes.length <= 256 || sz <= 256) {
        broken++;
      } else {
        healthy++;
        if (sniff && sniff.format) detectedFmt = sniff.format;
        if (sz > 256) sizes.push(sz);
      }
    }));

    if (probed === 0) return null;
    let health_status = "healthy";
    let health_note = `${healthy}/${probed} segments verified (browser)`;
    if (healthy === 0 || broken * 3 >= probed) {
      health_status = "broken";
      health_note = `${broken}/${probed} segments broken`;
    } else if (broken > 0) {
      health_status = "degraded";
      health_note = `${healthy}/${probed} healthy, ${broken} broken`;
    }
    const estimated_bytes = sizes.length ? Math.round((sizes.reduce((a, b) => a + b, 0) / sizes.length) * n) : null;
    return {
      estimated_bytes,
      content_format: detectedFmt,
      health_status,
      health_note,
      segments_probed: probed,
      segments_healthy: healthy,
      segments_broken: broken,
    };
  }

  function startDetector() {
    if (detectorStarted || !authToken) return;
    detectorStarted = true;

    injectPageHooks();
    window.addEventListener("__ayush_hls_url", (ev) => {
      if (ev.detail && ev.detail.url) {
        const m = ev.detail.meta || null;
        reportStream(ev.detail.url, ev.detail.src || "net", m && m.detectedKind ? m.detectedKind : null, m);
      }
    });
    window.addEventListener("__ayush_hls_manifest", (ev) => {
      if (ev.detail && ev.detail.url && ev.detail.text) {
        const abs = resolveAbsUrl(ev.detail.url);
        const absFinal = resolveAbsUrl(ev.detail.finalUrl || ev.detail.url) || abs;
        if (abs) {
          reportStream(abs, "manifest", "hls", { contentFormat: "hls" });
          cacheManifest(abs, absFinal, ev.detail.text, location.href);
        }
      }
    });
    window.addEventListener("__ayush_hls_popup", (ev) => {
      reportPopupBlocked(ev.detail && ev.detail.reason);
    });

    if ("PerformanceObserver" in window) {
      try {
        const po = new PerformanceObserver((list) => {
          for (const e of list.getEntries()) {
            reportStream(e.name, e.initiatorType || "perf");
          }
        });
        po.observe({ entryTypes: ["resource"] });
      } catch (_) {}
    }

    const onReady = () => {
      try {
        new MutationObserver((mutations) => {
          let sawNewNodes = false;
          for (const m of mutations) {
            for (const node of m.addedNodes) {
              if (node && node.nodeType === 1) {
                sawNewNodes = true;
                if (node.tagName === "VIDEO") observeVideoElement(node);
                else if (node.querySelectorAll) node.querySelectorAll("video").forEach(observeVideoElement);
              }
            }
          }
          if (sawNewNodes && shieldEnabled) sweepHijackOverlaysDom();
        }).observe(document.documentElement, { childList: true, subtree: true });
      } catch (_) {}

      startBurstScan(20000);
      setInterval(() => {
        if (shieldEnabled) sweepHijackOverlaysDom();
      }, 1200);
    };

    window.addEventListener(
      "touchend",
      () => {
        setTimeout(() => {
          startBurstScan(15000);
          if (!isTopFrame) {
            try { window.top.postMessage({ action: MSG_TOUCH }, "*"); } catch (_) {}
          }
        }, 120);
      },
      { passive: true, capture: true }
    );

    if (document.readyState === "loading") {
      document.addEventListener("DOMContentLoaded", onReady, { once: true });
    } else {
      onReady();
    }
  }

  // Message bridge between frames
  if (isTopFrame) {
    window.addEventListener("message", (ev) => {
      if (!ev.data) return;
      if (ev.data.action === MSG_FOUND && ev.data.entry && authToken) {
        const e = ev.data.entry;
        if (e.url) {
          const existing = detectedUrls.get(e.url);
          if (!existing) {
            e.title = resolveBestStreamTitle(e);
            detectedUrls.set(e.url, e);
            if (e.kind !== "torrent") scheduleSmartInspect(e);
            requestRenderUi();
          } else {
            if (e.fileSize && !existing.fileSize) existing.fileSize = e.fileSize;
            if (!existing.customName && (!existing.title || isGenericTitle(existing.title))) {
              existing.title = resolveBestStreamTitle(existing);
            }
          }
        }
      } else if (ev.data.action === MSG_MANIFEST && ev.data.manifest && authToken) {
        const m = ev.data.manifest;
        if (m.url && m.text) {
          manifestCache.set(m.url, m);
          if (m.finalUrl && m.finalUrl !== m.url) manifestCache.set(m.finalUrl, m);
        }
      } else if (ev.data.action === MSG_POPUP) {
        popupsBlockedCount++;
        requestRenderUi();
      } else if (ev.data.action === MSG_TOUCH && authToken) {
        startBurstScan(15000);
      } else if (ev.data.action === MSG_FETCH_RES && ev.data.reqId) {
        const cb = pendingFetchCallbacks.get(ev.data.reqId);
        if (cb) {
          pendingFetchCallbacks.delete(ev.data.reqId);
          cb(ev.data.payload || null);
        }
      }
    });
  } else {
    window.addEventListener("message", async (ev) => {
      if (!ev.data || !authToken) return;
      if (ev.data.action === MSG_TOUCH) {
        startBurstScan(15000);
      } else if (ev.data.action === MSG_SHIELD) {
        shieldEnabled = Boolean(ev.data.enabled);
        window.dispatchEvent(new CustomEvent("__ayush_shield_set", { detail: shieldEnabled }));
      } else if (ev.data.action === MSG_FETCH_REQ && ev.data.reqId && ev.data.url) {
        if (ev.data.targetFrameId && ev.data.targetFrameId !== FRAME_ID) return;
        if (!localDetectedHere.has(ev.data.url)) return;
        const fetched = await browserFetchText(ev.data.url);
        try {
          window.top.postMessage({ action: MSG_FETCH_RES, reqId: ev.data.reqId, payload: fetched }, "*");
        } catch (_) {}
      }
    });
  }

  if (authToken) {
    startDetector();
  }

  if (!hasSyncGm || !authToken) {
    const [t, sh, sm] = await Promise.all([
      GM.getValue(TOKEN_KEY, ""),
      GM.getValue(SHIELD_KEY, true),
      GM.getValue(SMART_KEY, true),
    ]);
    authToken = String(t || "");
    shieldEnabled = sh !== false;
    smartFilterEnabled = sm !== false;
    window.dispatchEvent(new CustomEvent("__ayush_shield_set", { detail: shieldEnabled }));
    if (authToken && !detectorStarted) {
      startDetector();
    }
  }

  // 3. Top-frame floating Shadow-DOM UI
  if (!isTopFrame) return;

  let panelOpen = false;
  let streamFilter = "all"; // "all" | "hls" | "mp4"
  let hostEl = null;
  let shadow = null;

  function openExternalSafely(url) {
    try { window.dispatchEvent(new CustomEvent("__ayush_allow_open_once")); } catch (_) {}
    window.open(url, "_blank");
  }

  function ensureUi() {
    if (hostEl || !document.body) return;
    hostEl = document.createElement("div");
    hostEl.id = "ayush-hls-host";
    hostEl.style.cssText =
      "position:fixed;bottom:calc(18px + env(safe-area-inset-bottom, 0px));right:16px;z-index:2147483647;font-family:-apple-system,BlinkMacSystemFont,'SF Pro Text','Segoe UI',sans-serif;-webkit-font-smoothing:antialiased;";
    shadow = hostEl.attachShadow({ mode: "open" });
    document.body.appendChild(hostEl);

    let startX = 0, startY = 0, origLeft = 0, origTop = 0, dragging = false;
    hostEl.addEventListener("touchstart", (e) => {
      if (panelOpen || !e.touches.length) return;
      const r = hostEl.getBoundingClientRect();
      startX = e.touches[0].clientX;
      startY = e.touches[0].clientY;
      origLeft = r.left;
      origTop = r.top;
      dragging = false;
    }, { passive: true });
    hostEl.addEventListener("touchmove", (e) => {
      if (panelOpen || !e.touches.length) return;
      const dx = e.touches[0].clientX - startX;
      const dy = e.touches[0].clientY - startY;
      if (Math.abs(dx) > 6 || Math.abs(dy) > 6) {
        dragging = true;
        hostEl.style.right = "auto";
        hostEl.style.bottom = "auto";
        hostEl.style.left = `${Math.max(8, Math.min(window.innerWidth - 110, origLeft + dx))}px`;
        hostEl.style.top = `${Math.max(8, Math.min(window.innerHeight - 48, origTop + dy))}px`;
      }
    }, { passive: true });
    hostEl.addEventListener("touchend", () => {
      if (dragging) setTimeout(() => { dragging = false; }, 50);
    }, { passive: true });

    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && nameDialogState) {
        e.preventDefault();
        e.stopPropagation();
        nameDialogState = null;
        uiDirtyDuringDialog = false;
        renderUi();
        return;
      }
      if (panelOpen && e.key === "Escape") {
        panelOpen = false;
        renderUi();
      }
    });
  }

  function buildUpstreamHeaders(item) {
    const refUrl = item.pageSrc || location.href;
    const hdrs = {
      Referer: refUrl,
      "User-Agent": navigator.userAgent,
    };
    const orig = item.origin || deriveOrigin(refUrl);
    if (orig) hdrs.Origin = orig;
    return hdrs;
  }

  async function apiCall(path, method = "GET", body = null) {
    const token = await GM.getValue(TOKEN_KEY, "");
    if (!token) throw new Error("NOT_LOGGED_IN");
    const res = await gmRequest({
      method,
      url: `${SERVER_ORIGIN}${path}`,
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${token}`,
      },
      data: body ? JSON.stringify(body) : undefined,
      timeout: 30000,
    });
    if (res.status === 401) {
      await GM.deleteValue(TOKEN_KEY);
      authToken = "";
      renderUi();
      throw new Error("NOT_LOGGED_IN");
    }
    let parsed = {};
    try { parsed = JSON.parse(res.responseText || "{}"); } catch (_) {}
    if (res.status < 200 || res.status >= 300) {
      throw new Error(parsed.error || `Server HTTP ${res.status}`);
    }
    return parsed;
  }

  function parseM3u8ClientSide(baseUrl, text) {
    const lines = String(text || "").split(/\r?\n/).map((l) => l.trim());
    if (text.includes("#EXT-X-STREAM-INF")) {
      const variants = [];
      for (let i = 0; i < lines.length; i++) {
        if (!lines[i].startsWith("#EXT-X-STREAM-INF:")) continue;
        const attrs = lines[i].slice("#EXT-X-STREAM-INF:".length);
        const bwMatch = attrs.match(/BANDWIDTH=(\d+)/);
        const resMatch = attrs.match(/RESOLUTION=(\d+x\d+)/i);
        const codecsMatch = attrs.match(/CODECS="([^"]+)"/i);
        const bw = bwMatch ? Number(bwMatch[1]) : 0;
        const resolution = resMatch ? resMatch[1] : null;
        const codecs = codecsMatch ? codecsMatch[1] : null;
        let nextUri = "";
        for (let j = i + 1; j < lines.length; j++) {
          if (lines[j] && !lines[j].startsWith("#")) {
            nextUri = lines[j];
            break;
          }
        }
        if (nextUri) {
          try {
            const abs = new URL(nextUri, baseUrl).href;
            const kbps = Math.round(bw / 1000);
            const label = resolution && kbps > 0
              ? `${resolution} (${kbps} kbps)`
              : resolution || (kbps > 0 ? `${kbps} kbps` : "Stream");
            variants.push({ url: abs, bandwidth: bw, resolution, codecs, label, estimated_bytes: null });
          } catch (_) {}
        }
      }
      variants.sort((a, b) => (b.bandwidth || 0) - (a.bandwidth || 0));
      return { kind: "master", variants, segment_count: null, duration_secs: null, encrypted: false, is_live: false };
    }

    let segs = 0;
    let duration = 0;
    let byteRangeSum = 0;
    let hasByteranges = false;
    let encrypted = false;
    let hasEndlist = false;
    for (const line of lines) {
      if (line.startsWith("#EXTINF:")) {
        segs++;
        const d = parseFloat(line.slice("#EXTINF:".length).split(",")[0]);
        if (Number.isFinite(d)) duration += d;
      } else if (line.startsWith("#EXT-X-BYTERANGE:")) {
        const lenPart = line.slice("#EXT-X-BYTERANGE:".length).split("@")[0].trim();
        const lenNum = parseInt(lenPart, 10);
        if (Number.isFinite(lenNum) && lenNum > 0) {
          byteRangeSum += lenNum;
          hasByteranges = true;
        }
      } else if (line.startsWith("#EXT-X-KEY:") && !line.includes("METHOD=NONE")) {
        encrypted = true;
      } else if (line === "#EXT-X-ENDLIST") {
        hasEndlist = true;
      }
    }
    return {
      kind: "media",
      variants: [],
      segment_count: segs,
      duration_secs: duration,
      estimated_bytes: hasByteranges && byteRangeSum > 0 ? byteRangeSum : null,
      encrypted,
      is_live: !hasEndlist,
    };
  }

  async function gmHeadSize(targetUrl, headers) {
    try {
      const res = await gmRequest({
        method: "HEAD",
        url: targetUrl,
        headers,
        timeout: 10000,
      });
      if (res.status >= 200 && res.status < 300) {
        const m = String(res.responseHeaders || "").match(/^content-length:\s*(\d+)/im);
        if (m) {
          const n = Number(m[1]);
          if (Number.isFinite(n) && n > 0) return n;
        }
      }
    } catch (_) {}
    return null;
  }

  async function fetchManifestTextClientSide(targetUrl, item) {
    const cached = manifestCache.get(targetUrl);
    if (cached && cached.text) return cached;

    if (targetUrl === item.url) {
      const fromFrame = await requestIframeFetch(item);
      if (fromFrame && fromFrame.text) {
        manifestCache.set(targetUrl, fromFrame);
        return fromFrame;
      }
    }

    const fromTop = await browserFetchText(targetUrl);
    if (fromTop && fromTop.text) {
      manifestCache.set(targetUrl, fromTop);
      return fromTop;
    }

    try {
      const gmRes = await gmRequest({
        method: "GET",
        url: targetUrl,
        headers: buildUpstreamHeaders(item),
        timeout: 15000,
      });
      if (gmRes.status >= 200 && gmRes.status < 300 && gmRes.responseText && gmRes.responseText.trimStart().startsWith("#EXTM3U")) {
        const payload = { text: gmRes.responseText, finalUrl: gmRes.finalUrl || targetUrl };
        manifestCache.set(targetUrl, payload);
        return payload;
      }
    } catch (_) {}

    return null;
  }

  async function enrichInspectSizes(info, item) {
    if (!info || info.kind !== "master" || !Array.isArray(info.variants) || !info.variants.length) return info;
    if (info.duration_secs && info.duration_secs > 0 && info.variants.every((v) => !v.bandwidth || v.estimated_bytes) && info.health_status) {
      return info;
    }
    try {
      const firstUrl = info.variants[0].url;
      let subParsed = null;
      const subCached = manifestCache.get(firstUrl);
      if (subCached && subCached.text) {
        subParsed = parseM3u8ClientSide(subCached.finalUrl || firstUrl, subCached.text);
      }
      if (!subParsed || !subParsed.health_status) {
        try {
          subParsed = await apiCall("/api/inspect", "POST", {
            url: firstUrl,
            headers: buildUpstreamHeaders(item),
          });
        } catch (_) {
          const clientSub = await fetchManifestTextClientSide(firstUrl, item);
          if (clientSub && clientSub.text) {
            subParsed = parseM3u8ClientSide(clientSub.finalUrl || firstUrl, clientSub.text);
            const hProbe = await probeClientSegmentsHealth(
              clientSub.finalUrl || firstUrl,
              clientSub.text,
              subParsed.encrypted,
              buildUpstreamHeaders(item)
            );
            if (hProbe) Object.assign(subParsed, hProbe);
          }
        }
      }
      if (subParsed && subParsed.kind === "media") {
        info.segment_count = info.segment_count ?? subParsed.segment_count;
        info.duration_secs = info.duration_secs ?? subParsed.duration_secs;
        info.encrypted = info.encrypted || Boolean(subParsed.encrypted);
        info.is_live = Boolean(subParsed.is_live);
        info.content_format = info.content_format || subParsed.content_format;
        info.health_status = info.health_status || subParsed.health_status;
        info.health_note = info.health_note || subParsed.health_note;
        info.segments_probed = info.segments_probed ?? subParsed.segments_probed;
        info.segments_healthy = info.segments_healthy ?? subParsed.segments_healthy;
        info.segments_broken = info.segments_broken ?? subParsed.segments_broken;
        if (info.duration_secs > 0 && !info.is_live) {
          for (const v of info.variants) {
            if (!v.estimated_bytes && v.bandwidth > 0) {
              v.estimated_bytes = Math.round((v.bandwidth * info.duration_secs) / 8);
            }
          }
          if (!info.estimated_bytes && info.variants[0].estimated_bytes) {
            info.estimated_bytes = info.variants[0].estimated_bytes;
          }
        } else if (!info.variants[0].estimated_bytes && subParsed.estimated_bytes) {
          info.variants[0].estimated_bytes = subParsed.estimated_bytes;
        }
      }
    } catch (_) {}
    return info;
  }

  function requestIframeFetch(item) {
    return new Promise((resolve) => {
      if (!item.frameId || item.frameId === FRAME_ID) {
        resolve(null);
        return;
      }
      const reqId = `f_${Date.now()}_${Math.random().toString(36).slice(2)}`;
      const timer = setTimeout(() => {
        pendingFetchCallbacks.delete(reqId);
        resolve(null);
      }, 4000);
      pendingFetchCallbacks.set(reqId, (payload) => {
        clearTimeout(timer);
        resolve(payload);
      });
      for (let i = 0; i < window.frames.length; i++) {
        try {
          window.frames[i].postMessage({
            action: MSG_FETCH_REQ,
            reqId,
            url: item.url,
            targetFrameId: item.frameId,
          }, "*");
        } catch (_) {}
      }
    });
  }

  async function inspectClientSide(item) {
    const res = await fetchManifestTextClientSide(item.url, item);
    if (res && res.text) {
      const parsed = parseM3u8ClientSide(res.finalUrl || item.url, res.text);
      const clientName = extractManifestTitleText(res.text) || deriveTitleFromUrl(res.finalUrl || item.url, true);
      if (clientName) parsed.suggested_name = clientName;
      if (parsed.kind === "media" && !parsed.is_live) {
        const probe = await probeClientSegmentsHealth(
          res.finalUrl || item.url,
          res.text,
          parsed.encrypted,
          buildUpstreamHeaders(item)
        );
        if (probe) Object.assign(parsed, probe);
      }
      return parsed;
    }
    return null;
  }

  async function runSmartInspectOnItem(item) {
    if (!item || !authToken) return;
    item.probing = true;
    try {
      if (item.kind === "mp4") {
        let sizeBytes = item.fileSize || null;
        let fmt = item.contentFormat || null;
        let hStatus = null;
        let hNote = null;
        let sName = item.inspectMeta?.suggested_name || null;
        try {
          const info = await apiCall("/api/inspect", "POST", {
            url: item.url,
            headers: buildUpstreamHeaders(item),
          });
          if (info) {
            if (info.estimated_bytes) sizeBytes = info.estimated_bytes;
            if (info.content_format) fmt = info.content_format;
            if (info.health_status) hStatus = info.health_status;
            if (info.health_note) hNote = info.health_note;
            if (info.suggested_name) sName = info.suggested_name;
          }
        } catch (_) {}
        if (!sizeBytes) {
          sizeBytes = await gmHeadSize(item.url, buildUpstreamHeaders(item));
        }
        if (sizeBytes) item.fileSize = sizeBytes;
        item.contentFormat = fmt || item.contentFormat;
        item.inspectMeta = {
          ...(item.inspectMeta || {}),
          kind: "direct",
          estimated_bytes: sizeBytes,
          content_format: fmt || item.contentFormat,
          health_status: hStatus,
          health_note: hNote,
          suggested_name: sName,
        };
        if (!item.customName) item.title = resolveBestStreamTitle(item);
        return;
      }

      let info = null;
      let serverErrMsg = "";
      try {
        info = await apiCall("/api/inspect", "POST", {
          url: item.url,
          headers: buildUpstreamHeaders(item),
        });
      } catch (serverErr) {
        if (serverErr.message === "NOT_LOGGED_IN") throw serverErr;
        serverErrMsg = serverErr.message || "";
        info = await inspectClientSide(item);
      }
      if (!info) return;

      info = await enrichInspectSizes(info, item);
      if (serverErrMsg && info.health_status !== "broken") {
        info.health_note = `${info.health_note ? info.health_note + " · " : ""}Server probe got ${serverErrMsg} (IP-locked?)`;
      }

      item.inspectMeta = {
        kind: info.kind,
        segment_count: info.segment_count || null,
        duration_secs: info.duration_secs || null,
        estimated_bytes: info.estimated_bytes || null,
        encrypted: Boolean(info.encrypted),
        is_live: Boolean(info.is_live),
        content_format: info.content_format || item.contentFormat || "hls",
        health_status: info.health_status || null,
        health_note: info.health_note || null,
        segments_probed: info.segments_probed ?? null,
        segments_healthy: info.segments_healthy ?? null,
        segments_broken: info.segments_broken ?? null,
        suggested_name: info.suggested_name || item.inspectMeta?.suggested_name || null,
      };
      if (info.kind === "master" && info.variants && info.variants.length) {
        item.variants = info.variants;
        if (item.selectedVariantIdx === null || item.selectedVariantIdx === undefined) {
          item.selectedVariantIdx = 0;
        }
      } else if (info.estimated_bytes) {
        item.fileSize = info.estimated_bytes;
      }
      if (!item.customName) item.title = resolveBestStreamTitle(item);
    } catch (_) {
    } finally {
      item.probing = false;
      if (panelOpen) requestRenderUi();
    }
  }

  function drainInspectQueue() {
    while (inspectWorkers < 2 && inspectQueue.length > 0) {
      const nextItem = inspectQueue.shift();
      if (!nextItem || nextItem.dismissed) continue;
      inspectWorkers++;
      runSmartInspectOnItem(nextItem).finally(() => {
        inspectWorkers--;
        drainInspectQueue();
      });
    }
  }

  function scheduleSmartInspect(item) {
    if (!item || !item.url || autoInspectDone.has(item.url) || !authToken) return;
    autoInspectDone.add(item.url);
    inspectQueue.push(item);
    drainInspectQueue();
  }

  function evaluateSmartBucket(item) {
    const meta = item.inspectMeta || {};
    const sz = item.fileSize || meta.estimated_bytes || 0;
    const lowUrl = item.url.toLowerCase();

    if (meta.health_status === "broken") {
      return { filtered: true, reason: meta.health_note || "Broken segments", tier: 3 };
    }
    if (item.kind === "mp4" && sz > 0 && sz < 2 * 1024 * 1024) {
      return { filtered: true, reason: `Small preview (${formatBytesJs(sz)})`, tier: 2 };
    }
    if (item.kind === "mp4" && /(heat[-_]?preview|thumb|poster|teaser|trailer)/i.test(lowUrl) && (!sz || sz < 10 * 1024 * 1024)) {
      return { filtered: true, reason: "Preview clip", tier: 2 };
    }
    if (item.kind === "hls" && meta.duration_secs > 0 && meta.duration_secs < 15 && !meta.is_live) {
      return { filtered: true, reason: `Short clip (${Math.round(meta.duration_secs)}s)`, tier: 2 };
    }
    if (meta.health_status === "healthy") {
      return { filtered: false, reason: meta.health_note || "Verified", tier: 0 };
    }
    return { filtered: false, reason: meta.health_note || "", tier: 1 };
  }

  function formatStreamSummary(rawUrl) {
    try {
      const u = new URL(rawUrl);
      const segs = u.pathname.split("/").filter(Boolean);
      const leaf = segs.length ? segs[segs.length - 1] : "/";
      return { host: u.host, leaf };
    } catch (_) {
      return { host: "stream", leaf: rawUrl };
    }
  }

  function getKnownItemBytes(item) {
    let best = Number(item?.fileSize || 0) || Number(item?.inspectMeta?.estimated_bytes || 0) || 0;
    const selectedIdx = Number.isInteger(item?.selectedVariantIdx) ? item.selectedVariantIdx : -1;
    if (Array.isArray(item?.variants)) {
      if (selectedIdx >= 0 && item.variants[selectedIdx]?.estimated_bytes) {
        best = Math.max(best, Number(item.variants[selectedIdx].estimated_bytes) || 0);
      }
      for (const v of item.variants) {
        best = Math.max(best, Number(v?.estimated_bytes || 0) || 0);
      }
    }
    return best;
  }

  function orderedStreams() {
    return [...detectedUrls.values()]
      .filter((item) => !item.dismissed)
      .sort((a, b) => {
        if (smartFilterEnabled) {
          const ba = evaluateSmartBucket(a);
          const bb = evaluateSmartBucket(b);
          const aFiltered = ba.filtered ? 1 : 0;
          const bFiltered = bb.filtered ? 1 : 0;
          if (aFiltered !== bFiltered) return aFiltered - bFiltered;
          if (ba.tier !== bb.tier && ba.filtered) return ba.tier - bb.tier;
        }
        const szA = getKnownItemBytes(a);
        const szB = getKnownItemBytes(b);
        if (szA !== szB) return szB - szA;
        if (smartFilterEnabled) {
          const sa = evaluateSmartBucket(a).tier;
          const sb = evaluateSmartBucket(b).tier;
          if (sa !== sb) return sa - sb;
        }
        const aManifest = manifestCache.has(a.url) ? 1 : 0;
        const bManifest = manifestCache.has(b.url) ? 1 : 0;
        if (aManifest !== bManifest) return bManifest - aManifest;
        if (a.kind !== b.kind) return a.kind === "hls" ? -1 : 1;
        return a.seenAt - b.seenAt;
      });
  }

  function bindScrollIsolation(scrimEl, panelEl) {
    if (scrimEl) {
      const stopScrimScroll = (e) => {
        e.preventDefault();
        e.stopPropagation();
      };
      scrimEl.addEventListener("wheel", stopScrimScroll, { passive: false });
      scrimEl.addEventListener("touchmove", stopScrimScroll, { passive: false });
    }
    if (!panelEl) return;
    const bodyEl = panelEl.querySelector(".body");
    panelEl.addEventListener(
      "wheel",
      (e) => {
        e.stopPropagation();
        const inBody = Boolean(bodyEl && e.target instanceof Node && bodyEl.contains(e.target));
        if (!inBody) {
          e.preventDefault();
          return;
        }
        const maxScroll = Math.max(0, bodyEl.scrollHeight - bodyEl.clientHeight);
        if (maxScroll <= 1) {
          e.preventDefault();
          return;
        }
        const dy = e.deltaY;
        if (dy < 0 && bodyEl.scrollTop <= 0) {
          e.preventDefault();
          return;
        }
        if (dy > 0 && bodyEl.scrollTop >= maxScroll - 1) {
          e.preventDefault();
          return;
        }
        if (e.deltaMode === 0 && dy !== 0) {
          if (dy < 0 && bodyEl.scrollTop + dy < 0) {
            bodyEl.scrollTop = 0;
            e.preventDefault();
          } else if (dy > 0 && bodyEl.scrollTop + dy > maxScroll) {
            bodyEl.scrollTop = maxScroll;
            e.preventDefault();
          }
        }
      },
      { passive: false }
    );
    let lastTouchY = 0;
    panelEl.addEventListener(
      "touchstart",
      (e) => {
        if (e.touches && e.touches.length) {
          lastTouchY = e.touches[0].clientY;
        }
      },
      { passive: true }
    );
    panelEl.addEventListener(
      "touchmove",
      (e) => {
        e.stopPropagation();
        const inBody = Boolean(bodyEl && e.target instanceof Node && bodyEl.contains(e.target));
        if (!inBody) {
          e.preventDefault();
          return;
        }
        const maxScroll = Math.max(0, bodyEl.scrollHeight - bodyEl.clientHeight);
        if (maxScroll <= 1) {
          e.preventDefault();
          return;
        }
        if (e.touches && e.touches.length) {
          const curY = e.touches[0].clientY;
          const dy = lastTouchY - curY;
          lastTouchY = curY;
          if ((dy < 0 && bodyEl.scrollTop <= 0) || (dy > 0 && bodyEl.scrollTop >= maxScroll - 1)) {
            e.preventDefault();
          }
        }
      },
      { passive: false }
    );
  }

  function requestRenderUi() {
    if (nameDialogState && panelOpen && shadow && shadow.getElementById("nameDialogInput")) {
      uiDirtyDuringDialog = true;
      return;
    }
    uiDirtyDuringDialog = false;
    renderUi();
  }

  function renderUi() {
    ensureUi();
    if (!shadow) return;
    const prevBodyScrollTop = shadow.querySelector(".body")?.scrollTop || 0;

    const allStreams = orderedStreams();
    const visibleBySmart = smartFilterEnabled && !showFilteredItems
      ? allStreams.filter((x) => !evaluateSmartBucket(x).filtered)
      : allStreams;
    const filteredCount = smartFilterEnabled
      ? allStreams.filter((x) => evaluateSmartBucket(x).filtered).length
      : 0;
    const allCount = visibleBySmart.length;
    const hlsCount = visibleBySmart.filter((x) => x.kind === "hls").length;
    const mp4Count = visibleBySmart.filter((x) => x.kind === "mp4").length;
    const torrentCount = visibleBySmart.filter((x) => x.kind === "torrent").length;
    const list = streamFilter === "all"
      ? visibleBySmart
      : visibleBySmart.filter((x) => x.kind === streamFilter);
    const healthyCount = allStreams.filter((x) => evaluateSmartBucket(x).tier === 0).length;
    const count = smartFilterEnabled ? allCount : allStreams.length;
    const hasVideoOrIframe = document.querySelector("video, iframe") !== null;

    if (!authToken && !hasVideoOrIframe && !panelOpen) {
      shadow.innerHTML = "";
      return;
    }

    const brandSvg = `<svg width="16" height="16" viewBox="0 0 20 20" fill="none" aria-hidden="true"><rect x="2.5" y="2.5" width="6" height="6" rx="1.2" stroke="#2D9CDB" stroke-width="1.6"/><rect x="11.5" y="2.5" width="6" height="6" rx="1.2" stroke="#EDF2F7" stroke-width="1.6"/><rect x="2.5" y="11.5" width="6" height="6" rx="1.2" stroke="#EDF2F7" stroke-width="1.6"/><path d="M11.5 14.5H17.5M14.5 11.5V17.5" stroke="#2D9CDB" stroke-width="1.6" stroke-linecap="round"/></svg>`;
    const scanSvg = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/></svg>`;
    const dashSvg = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" x2="21" y1="14" y2="3"/></svg>`;
    const closeSvg = `<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true"><line x1="18" x2="6" y1="6" y2="18"/><line x1="6" x2="18" y1="6" y2="18"/></svg>`;
    const dlSvg = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" x2="12" y1="15" y2="3"/></svg>`;
    const layersSvg = `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>`;
    const shieldSvg = `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>`;

    const style = `<style>
      *{box-sizing:border-box}
      button,select{font-family:inherit;-webkit-tap-highlight-color:transparent}
      .pill{display:inline-flex;align-items:center;gap:7px;min-height:42px;padding:0 14px;border-radius:999px;background:rgba(18,24,33,.92);-webkit-backdrop-filter:blur(12px);backdrop-filter:blur(12px);color:#EDF2F7;border:1px solid #36465C;box-shadow:0 10px 28px rgba(0,0,0,.45);font-size:12.5px;font-weight:600;cursor:pointer;touch-action:none;transition:transform .15s ease,border-color .15s ease,opacity .15s ease}
      .pill.quiet{opacity:.78}
      .pill.quiet:hover{opacity:1}
      .pill:hover{border-color:#2D9CDB}
      .pill:active{transform:scale(.97)}
      .pill-count{display:inline-flex;align-items:center;justify-content:center;min-width:20px;height:20px;padding:0 6px;border-radius:999px;background:#2D9CDB;color:#07131D;font-size:11px;font-weight:700;font-variant-numeric:tabular-nums}
      .pill-count.ok{background:#2EB872}
      .pill.locked{border-color:rgba(224,159,62,.6);color:#FFE2B5}
      .pill.locked .pill-dot{width:8px;height:8px;border-radius:999px;background:#E09F3E}
      .scrim{position:fixed;inset:0;background:rgba(7,10,15,.52);-webkit-backdrop-filter:blur(3px);backdrop-filter:blur(3px);z-index:1;overscroll-behavior:contain;touch-action:none;animation:fadeIn .14s ease-out}
      .panel{position:fixed;bottom:calc(16px + env(safe-area-inset-bottom,0px));right:16px;z-index:2;width:430px;max-width:calc(100vw - 24px);max-height:min(82dvh,720px);display:flex;flex-direction:column;background:#0B0F14;color:#EDF2F7;border:1px solid #263242;border-radius:14px;box-shadow:0 24px 60px rgba(0,0,0,.68);overflow:hidden;overscroll-behavior:contain;animation:slideUp .16s ease-out}
      @media(max-width:520px){.panel{left:10px;right:10px;width:auto;max-width:none;bottom:calc(10px + env(safe-area-inset-bottom,0px));max-height:82dvh}}
      @keyframes fadeIn{from{opacity:0}to{opacity:1}}
      @keyframes slideUp{from{opacity:0;transform:translateY(8px)}to{opacity:1;transform:translateY(0)}}
      .head{display:flex;align-items:center;justify-content:space-between;gap:10px;padding:11px 13px;background:#121821;border-bottom:1px solid #263242;flex-shrink:0}
      .head-brand{display:flex;align-items:center;gap:9px;min-width:0}
      .head-title{font-size:14px;font-weight:600;letter-spacing:-.01em;color:#EDF2F7;white-space:nowrap}
      .head-sub{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;color:#6C7A8E}
      .head-actions{display:flex;align-items:center;gap:6px;flex-shrink:0}
      .toolbar{display:flex;flex-direction:column;gap:6px;padding:8px 13px;background:#0E131A;border-bottom:1px solid #263242;flex-shrink:0}
      .toolbar-row{display:flex;align-items:center;justify-content:space-between;gap:6px;flex-wrap:wrap}
      .filter-tabs{display:inline-flex;align-items:center;gap:4px;padding:3px;border-radius:8px;background:#18202C;border:1px solid #263242}
      .ftab{min-height:26px;padding:0 9px;border:0;border-radius:6px;background:transparent;color:#9AA6B8;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;font-weight:500;cursor:pointer;transition:all .15s ease}
      .ftab:hover{color:#EDF2F7}
      .ftab.active{background:#1E2937;color:#EDF2F7;box-shadow:inset 0 0 0 1px #36465C}
      .toggles{display:inline-flex;align-items:center;gap:5px;flex-wrap:wrap}
      .tbtn{display:inline-flex;align-items:center;gap:4px;min-height:26px;padding:0 8px;border-radius:7px;background:#18202C;border:1px solid #263242;color:#9AA6B8;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;font-weight:600;cursor:pointer}
      .tbtn.on-blue{background:rgba(45,156,219,.16);border-color:rgba(45,156,219,.5);color:#8CCDEE}
      .tbtn.on-green{background:rgba(46,184,114,.15);border-color:rgba(46,184,114,.45);color:#6EE7B7}
      .toolbar-meta{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;color:#6C7A8E;display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap}
      .link-btn{background:none;border:0;padding:0;color:#8CCDEE;font-family:inherit;font-size:10.5px;cursor:pointer;text-decoration:underline}
      .body{padding:12px;overflow-y:auto;-webkit-overflow-scrolling:touch;overscroll-behavior:contain;touch-action:pan-y;display:flex;flex-direction:column;gap:10px}
      .foot{display:flex;align-items:center;justify-content:space-between;gap:10px;padding:9px 14px;background:#121821;border-top:1px solid #263242;flex-shrink:0}
      .wg-link{display:inline-flex;align-items:center;gap:6px;font-size:12px;font-weight:500;color:#8CCDEE;text-decoration:none;transition:color .15s ease}
      .wg-link:hover{color:#EDF2F7;text-decoration:underline}
      .btn{display:inline-flex;align-items:center;justify-content:center;gap:6px;height:38px;min-height:38px;margin:0;padding:0 12px;border-radius:8px;background:#2D9CDB;color:#07131D;border:1px solid transparent;font-size:12.5px;font-weight:600;line-height:1;cursor:pointer;text-decoration:none;white-space:nowrap;transition:background-color .15s ease,border-color .15s ease}
      .btn:hover{background:#2384BD}
      .btn.sec{background:#18202C;color:#EDF2F7;border-color:#263242}
      .btn.sec:hover{background:#1E2937;border-color:#36465C}
      .icon-btn{display:inline-flex;align-items:center;justify-content:center;gap:5px;min-width:34px;min-height:34px;padding:0 9px;border-radius:8px;background:#18202C;color:#9AA6B8;border:1px solid #263242;font-size:12px;font-weight:500;cursor:pointer;transition:color .15s ease,border-color .15s ease,background-color .15s ease}
      .icon-btn:hover{color:#EDF2F7;background:#1E2937;border-color:#36465C}
      .mini-btn{display:inline-flex;align-items:center;justify-content:center;min-height:24px;padding:0 7px;border-radius:6px;background:#18202C;color:#9AA6B8;border:1px solid #263242;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;cursor:pointer;transition:all .15s ease}
      .mini-btn:hover{color:#EDF2F7;border-color:#36465C}
      .card{background:#121821;border:1px solid #263242;border-radius:10px;padding:12px;display:flex;flex-direction:column;gap:9px}
      .card.is-filtered{opacity:.66;border-style:dashed}
      .card-top{display:flex;align-items:center;justify-content:space-between;gap:8px}
      .card-mini-actions{display:inline-flex;align-items:center;gap:5px;flex-shrink:0}
      .badges{display:flex;align-items:center;gap:5px;min-width:0;flex:1 1 auto;flex-wrap:wrap}
      .tag{display:inline-flex;align-items:center;padding:2px 7px;border-radius:999px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10px;font-weight:600;letter-spacing:.03em;background:rgba(45,156,219,.14);border:1px solid rgba(45,156,219,.4);color:#2D9CDB;flex-shrink:0}
      .tag.mp4{background:#10291D;border-color:rgba(46,184,114,.38);color:#2EB872}
      .tag.size{background:#18202C;border-color:#36465C;color:#CBD5E1}
      .tag.ok{background:rgba(46,184,114,.14);border-color:rgba(46,184,114,.45);color:#6EE7B7}
      .tag.warn{background:rgba(224,159,62,.15);border-color:rgba(224,159,62,.45);color:#FCD34D}
      .tag.bad{background:rgba(224,90,90,.16);border-color:rgba(224,90,90,.48);color:#FCA5A5}
      .src-tag{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;color:#6C7A8E;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
      .stream-title{font-size:13.5px;font-weight:700;color:#EDF2F7;line-height:1.35;overflow-wrap:anywhere;word-break:break-word}
      .stream-host{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11.5px;font-weight:500;color:#9AA6B8;overflow-wrap:anywhere;word-break:break-word}
      .stream-url{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;line-height:1.45;color:#CBD5E1;background:#18202C;border:1px solid #263242;border-radius:7px;padding:7px 9px;white-space:pre-wrap;overflow-wrap:anywhere;word-break:break-all;user-select:all;-webkit-user-select:all}
      .dlg-backdrop{position:absolute;inset:0;z-index:20;background:rgba(7,10,15,.78);-webkit-backdrop-filter:blur(4px);backdrop-filter:blur(4px);display:flex;align-items:center;justify-content:center;padding:14px;animation:fadeIn .12s ease-out}
      .dlg{width:100%;max-width:392px;background:#121821;border:1px solid #36465C;border-radius:12px;box-shadow:0 18px 46px rgba(0,0,0,.65);padding:14px;display:flex;flex-direction:column;gap:10px}
      .dlg-head{display:flex;align-items:center;justify-content:space-between;gap:8px}
      .dlg-title{font-size:14px;font-weight:700;color:#EDF2F7}
      .dlg-meta{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;color:#8CCDEE;line-height:1.35}
      .dlg-lbl{font-size:11.5px;font-weight:600;color:#CBD5E1}
      .dlg-input-wrap{display:flex;align-items:center;gap:6px}
      .dlg-input{flex:1 1 auto;min-width:0;height:38px;padding:0 10px;border-radius:8px;background:#18202C;color:#EDF2F7;border:1px solid #36465C;font-family:inherit;font-size:13px;outline:none;transition:border-color .15s ease}
      .dlg-input:focus{border-color:#2D9CDB;box-shadow:0 0 0 2px rgba(45,156,219,.22)}
      .dlg-ext{display:inline-flex;align-items:center;justify-content:center;height:38px;padding:0 10px;border-radius:8px;background:#18202C;border:1px solid #263242;color:#9AA6B8;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11.5px;font-weight:600;flex-shrink:0}
      .dlg-chips-hdr{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;color:#6C7A8E}
      .dlg-chips{display:flex;flex-wrap:wrap;gap:5px;max-height:102px;overflow-y:auto}
      .dlg-chip{display:inline-flex;align-items:center;gap:5px;max-width:100%;padding:4px 8px;border-radius:7px;background:#18202C;border:1px solid #263242;color:#CBD5E1;font-size:11px;cursor:pointer;text-align:left;transition:border-color .15s ease,background-color .15s ease}
      .dlg-chip:hover{border-color:#2D9CDB;background:#1E2937}
      .dlg-chip-src{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:9.5px;color:#8CCDEE;flex-shrink:0}
      .dlg-chip-txt{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
      .dlg-err{font-size:11.5px;color:#FCA5A5;min-height:0}
      .dlg-err:empty{display:none}
      .dlg-actions{display:flex;gap:8px;justify-content:flex-end;margin-top:2px}
      .dlg-actions .btn{flex:1 1 auto}
      .controls{display:flex;flex-wrap:wrap;gap:6px;align-items:stretch}
      .controls .btn{flex:1 1 auto}
      select{-webkit-appearance:none;appearance:none;height:38px;min-height:38px;margin:0;padding:0 28px 0 11px;border-radius:8px;background-color:#18202C;background-image:url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='12' height='12' viewBox='0 0 24 24' fill='none' stroke='%239AA6B8' stroke-width='2.2' stroke-linecap='round' stroke-linejoin='round'%3E%3Cpolyline points='6 9 12 15 18 9'/%3E%3C/svg%3E");background-repeat:no-repeat;background-position:right 9px center;color:#EDF2F7;border:1px solid #36465C;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12px;font-weight:600;line-height:1;flex:0 0 auto;cursor:pointer}
      .vgrid{display:flex;flex-wrap:wrap;gap:6px}
      .vgrid:empty{display:none}
      .vbtn{min-height:34px;padding:4px 10px;border-radius:7px;background:#18202C;color:#EDF2F7;border:1px solid #36465C;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11.5px;font-weight:500;cursor:pointer;transition:background-color .15s ease,border-color .15s ease,color .15s ease;display:inline-flex;align-items:center;gap:6px}
      .vbtn:hover{background:#1E2937;border-color:#2D9CDB;color:#8CCDEE}
      .vbtn.active{background:rgba(45,156,219,.18);border-color:#2D9CDB;color:#EDF2F7}
      .vbtn-size{color:#8CCDEE;font-weight:600}
      .selected-info{background:#18202C;border:1px solid #36465C;border-radius:8px;padding:8px 10px;display:flex;flex-direction:column;gap:4px;font-size:11.5px}
      .selected-info-row{display:flex;flex-wrap:wrap;justify-content:space-between;gap:6px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;color:#CBD5E1}
      .selected-info-url{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;color:#9AA6B8;overflow-wrap:anywhere;word-break:break-all;line-height:1.35}
      .msg{font-size:11.5px;line-height:1.4;color:#9AA6B8}
      .msg:empty{display:none}
      .msg.ok{color:#2EB872}
      .msg.err{color:#E05A5A}
      .auth-note{background:#18202C;border:1px solid #263242;border-radius:9px;padding:10px 12px;font-size:12.5px;line-height:1.5;color:#9AA6B8}
      .empty{padding:20px 12px;text-align:center;color:#9AA6B8;background:#121821;border:1px dashed #263242;border-radius:10px;font-size:12.5px}
    </style>`;

    if (!panelOpen) {
      if (!authToken) {
        shadow.innerHTML = `${style}<button class="pill locked" id="toggleBtn" type="button"><span class="pill-dot"></span><span>HLS Sign In</span></button>`;
        shadow.getElementById("toggleBtn").onclick = (e) => {
          e.stopPropagation();
          panelOpen = true;
          renderUi();
        };
        return;
      }

      const isQuiet = count === 0 && !hasVideoOrIframe;
      shadow.innerHTML = count > 0
        ? `${style}<button class="pill${isQuiet ? " quiet" : ""}" id="toggleBtn" type="button">${brandSvg}<span>HLS</span><span class="pill-count${healthyCount > 0 ? " ok" : ""}">${count}</span></button>`
        : `${style}<button class="pill${isQuiet ? " quiet" : ""}" id="toggleBtn" type="button">${brandSvg}<span>HLS</span></button>`;

      shadow.getElementById("toggleBtn").onclick = (e) => {
        e.stopPropagation();
        panelOpen = true;
        renderUi();
      };
      return;
    }

    if (!authToken) {
      shadow.innerHTML = `${style}
        <div class="scrim" id="scrim"></div>
        <div class="panel" id="panelBox" role="dialog" aria-label="NestHub Sign In">
          <div class="head">
            <div class="head-brand">${brandSvg}<div><div class="head-title">NestHub</div><div class="head-sub">${escHtml(parsedServer.host)}</div></div></div>
            <button class="icon-btn" id="closeBtn" type="button" aria-label="Close panel">${closeSvg}</button>
          </div>
          <div class="body">
            <div class="auth-note">Sign in at <strong style="color:#EDF2F7;">${escHtml(parsedServer.host)}/login</strong> to enable content-based stream detection and popup shield.</div>
            <div class="controls">
              <button class="btn" id="loginOpenBtn" type="button">Open Sign In</button>
              <button class="btn sec" id="recheckBtn" type="button">I Logged In</button>
            </div>
          </div>
          <div class="foot">
            <a class="wg-link" href="${SERVER_ORIGIN}" target="_blank" rel="noopener">${dashSvg}<span>Open NestHub Dashboard</span></a>
          </div>
        </div>`;
      const closePanel = () => {
      nameDialogState = null;
      uiDirtyDuringDialog = false;
      panelOpen = false;
      renderUi();
    };
      const scrimEl = shadow.getElementById("scrim");
      const panelEl = shadow.getElementById("panelBox");
      scrimEl.onclick = closePanel;
      shadow.getElementById("closeBtn").onclick = closePanel;
      panelEl.onclick = (e) => e.stopPropagation();
      bindScrollIsolation(scrimEl, panelEl);
      shadow.getElementById("loginOpenBtn").onclick = () => openExternalSafely(`${SERVER_ORIGIN}/login`);
      shadow.getElementById("recheckBtn").onclick = async () => {
        authToken = await GM.getValue(TOKEN_KEY, "");
        if (authToken) {
          startDetector();
          startBurstScan(15000);
        }
        renderUi();
      };
      return;
    }

    const buildSelectedInfoHtml = (item) => {
      if (!Array.isArray(item.variants) || item.selectedVariantIdx === null || item.selectedVariantIdx === undefined) {
        return "";
      }
      const v = item.variants[item.selectedVariantIdx];
      if (!v) return "";
      const meta = item.inspectMeta || {};
      const estSize = v.estimated_bytes ? `~${formatBytesJs(v.estimated_bytes)}` : "Size n/a";
      const rateStr = v.bandwidth
        ? (v.bandwidth >= 1000000 ? `${(v.bandwidth / 1000000).toFixed(1)} Mbps` : `${Math.round(v.bandwidth / 1000)} kbps`)
        : "";
      const durStr = meta.duration_secs ? formatDurJs(meta.duration_secs) : "";
      const segStr = meta.segment_count ? `${meta.segment_count} segs` : "";
      const encStr = meta.encrypted ? "AES-128" : "";
      const topLeft = [v.resolution || v.label, rateStr, v.codecs].filter(Boolean).join(" · ");
      const bottomMeta = [estSize, durStr, segStr, encStr].filter(Boolean).join(" · ");
      return `
        <div class="selected-info">
          <div class="selected-info-row">
            <strong>${escHtml(topLeft)}</strong>
            <span style="color:#6EE7B7;font-weight:600;">${escHtml(bottomMeta)}</span>
          </div>
          <div class="selected-info-url">${escHtml(v.url)}</div>
        </div>`;
    };

    const itemsHtml = list.map((item, idx) => {
      const smart = evaluateSmartBucket(item);
      const meta = item.inspectMeta || {};
      const varHtml = Array.isArray(item.variants) && item.variants.length
        ? item.variants.map((v, vi) => {
            const isSel = item.selectedVariantIdx === vi;
            const szTxt = v.estimated_bytes ? `<span class="vbtn-size">~${escHtml(formatBytesJs(v.estimated_bytes))}</span>` : "";
            const mainTxt = escHtml(v.resolution || v.label || `Stream ${vi + 1}`);
            return `<button class="vbtn ${isSel ? "active" : ""}" type="button" data-item="${idx}" data-v="${vi}"><span>${mainTxt}</span>${szTxt}</button>`;
          }).join("")
        : "";
      const selInfoHtml = buildSelectedInfoHtml(item);
      const selVariant = Array.isArray(item.variants) && item.selectedVariantIdx !== null ? item.variants[item.selectedVariantIdx] : null;
      let dlLabel = "Download";
      if (selVariant && selVariant.estimated_bytes) {
        dlLabel = `Download (~${formatBytesJs(selVariant.estimated_bytes)})`;
      } else if (selVariant && (selVariant.resolution || selVariant.bandwidth)) {
        dlLabel = `Download (${selVariant.resolution || `${Math.round(selVariant.bandwidth / 1000)}k`})`;
      } else if (item.fileSize) {
        dlLabel = `Download (${formatBytesJs(item.fileSize)})`;
      }
      const cVal = item.selectedConns || "8";
      const summary = formatStreamSummary(item.url);
      const knownBytes = item.fileSize || meta.estimated_bytes;
      const sizePill = knownBytes ? `<span class="tag size">~${escHtml(formatBytesJs(knownBytes))}</span>` : "";
      const extKind = item.kind === "torrent"
        ? (/^magnet:/i.test(item.url) ? "MAGNET" : "TORRENT")
        : (item.kind === "hls"
            ? (/\.m3u8(\?|#|$)/i.test(item.url) ? ".M3U8" : "HLS·CONTENT")
            : (meta.content_format ? meta.content_format.toUpperCase() : "VIDEO"));

      let healthPill = "";
      if (meta.health_status === "healthy") {
        const okTxt = meta.segments_probed ? `${meta.segments_healthy}/${meta.segments_probed} OK` : "Verified";
        healthPill = `<span class="tag ok">${escHtml(okTxt)}</span>`;
      } else if (meta.health_status === "degraded") {
        healthPill = `<span class="tag warn">${escHtml(`${meta.segments_healthy}/${meta.segments_probed} OK`)}</span>`;
      } else if (meta.health_status === "broken") {
        healthPill = `<span class="tag bad">BROKEN</span>`;
      } else if (smart.filtered) {
        healthPill = `<span class="tag warn">${escHtml(smart.reason)}</span>`;
      } else if (item.probing) {
        healthPill = `<span class="tag size">Probing...</span>`;
      }

      const inspectLabel = item.kind === "hls" ? "Qualities" : "File Size";
      const statusText = item.infoMsg || meta.health_note || (smart.filtered ? smart.reason : "");
      const statusCls = item.infoErr || meta.health_status === "broken"
        ? "err"
        : (item.infoOk || meta.health_status === "healthy" ? "ok" : "");

      const cardTitle = resolveBestStreamTitle(item, selVariant?.url || item.url);
      const controlsHtml = item.kind === "torrent"
        ? `<div class="controls">
             <button class="btn" type="button" data-aria2-send="${idx}" id="dl_btn_${idx}">${dlSvg}<span>Send to Aria2</span></button>
             <a class="btn sec" href="${SERVER_ORIGIN}/ariang/" target="_blank" rel="noopener">${dashSvg}<span>Aria2 UI</span></a>
           </div>`
        : `<div class="controls">
             <select id="conn_${idx}" aria-label="Download connections">
               <option value="4" ${cVal === "4" ? "selected" : ""}>4x</option>
               <option value="8" ${cVal === "8" ? "selected" : ""}>8x</option>
               <option value="16" ${cVal === "16" ? "selected" : ""}>16x</option>
               <option value="32" ${cVal === "32" ? "selected" : ""}>32x</option>
             </select>
             <button class="btn sec" type="button" data-inspect="${idx}">${layersSvg}<span>${inspectLabel}</span></button>
             <button class="btn" type="button" data-dl="${idx}" id="dl_btn_${idx}">${dlSvg}<span>${escHtml(dlLabel)}</span></button>
           </div>`;
      return `
      <div class="card${smart.filtered ? " is-filtered" : ""}">
        <div class="card-top">
          <div class="badges">
            <span class="tag ${item.kind === "mp4" || item.kind === "torrent" ? "mp4" : ""}">${escHtml(extKind)}</span>
            ${healthPill}
            ${sizePill}
            <span class="src-tag">${escHtml(summary.host)} · ${escHtml(item.source)}</span>
          </div>
          <div class="card-mini-actions">
            ${item.kind === "torrent" ? "" : `<button class="mini-btn" type="button" data-rename="${idx}" title="Rename video file">Rename</button>`}
            <button class="mini-btn" type="button" data-copy="${idx}" title="Copy full URL">Copy</button>
            <button class="mini-btn" type="button" data-dismiss="${idx}" title="Hide URL">&times;</button>
          </div>
        </div>
        <div class="stream-title" title="${escHtml(cardTitle)}">${escHtml(cardTitle)}</div>
        <div class="stream-host">${escHtml(summary.leaf)}</div>
        <div class="stream-url">${escHtml(item.url)}</div>
        ${controlsHtml}
        <div id="var_${idx}" class="vgrid">${varHtml}</div>
        <div id="sel_${idx}">${selInfoHtml}</div>
        <div id="msg_${idx}" class="msg ${statusCls}">${escHtml(statusText)}</div>
      </div>`;
    }).join("");

    const emptyMsg = allStreams.length === 0
      ? 'No streams detected yet. Start video playback and tap <strong>Scan</strong>.'
      : (filteredCount > 0 && !showFilteredItems
          ? `All ${filteredCount} detected item(s) were filtered (broken chunks / small preview). Tap <strong>Show hidden</strong> below.`
          : `No ${streamFilter === "hls" ? "HLS" : "Video"} streams match this filter.`);

    const hiddenToggleHtml = filteredCount > 0
      ? `<button class="link-btn" id="toggleHiddenBtn" type="button">${showFilteredItems ? `Hide filtered (${filteredCount})` : `Show hidden (${filteredCount})`}</button>`
      : "";

    let dlgHtml = "";
    if (nameDialogState) {
      const chipsHtml = Array.isArray(nameDialogState.candidates) && nameDialogState.candidates.length > 1
        ? `<div class="dlg-chips-hdr">Detected suggestions (tap to use):</div>
           <div class="dlg-chips">
             ${nameDialogState.candidates.map((c, ci) => `<button class="dlg-chip" type="button" data-pick-name="${ci}" title="${escHtml(c.name)}"><span class="dlg-chip-src">${escHtml(c.source)}</span><span class="dlg-chip-txt">${escHtml(c.name)}</span></button>`).join("")}
           </div>`
        : "";
      const dlgHeading = nameDialogState.renameOnly ? "Set Video Name" : "Name & Send Download";
      const submitTxt = nameDialogState.renameOnly ? "Save Name" : "Start Download";
      dlgHtml = `
        <div class="dlg-backdrop" id="nameDlgBackdrop">
          <form class="dlg" id="nameDlgForm">
            <div class="dlg-head">
              <div class="dlg-title">${dlgHeading}</div>
              <button class="icon-btn" type="button" id="nameDlgClose" aria-label="Cancel">${closeSvg}</button>
            </div>
            <div class="dlg-meta">${escHtml(nameDialogState.metaLine)}</div>
            <label class="dlg-lbl" for="nameDialogInput">Download file name</label>
            <div class="dlg-input-wrap">
              <input class="dlg-input" id="nameDialogInput" type="text" maxlength="120" value="${escHtml(nameDialogState.draftName)}" placeholder="Enter movie or video name" autocomplete="off" spellcheck="false" />
              <span class="dlg-ext">.mp4</span>
            </div>
            ${chipsHtml}
            <div class="dlg-err" id="nameDlgErr">${escHtml(nameDialogState.errMsg || "")}</div>
            <div class="dlg-actions">
              <button class="btn sec" type="button" id="nameDlgCancel">Cancel</button>
              <button class="btn" type="submit" id="nameDlgSubmit">${dlSvg}<span>${submitTxt}</span></button>
            </div>
          </form>
        </div>`;
    }

    shadow.innerHTML = `${style}
      <div class="scrim" id="scrim"></div>
      <div class="panel" id="panelBox" role="dialog" aria-label="NestHub Control Panel">
        ${dlgHtml}
        <div class="head">
          <div class="head-brand">
            ${brandSvg}
            <div>
              <div class="head-title">NestHub</div>
              <div class="head-sub">${escHtml(parsedServer.host)} · ${allCount} active</div>
            </div>
          </div>
          <div class="head-actions">
            <button class="icon-btn" id="rescanBtn" type="button" title="Content-scan streams">${scanSvg}<span>Scan</span></button>
            <button class="icon-btn" id="dashBtn" type="button" title="Open Web UI">${dashSvg}<span>UI</span></button>
            <button class="icon-btn" id="closeBtn" type="button" aria-label="Close panel">${closeSvg}</button>
          </div>
        </div>
        <div class="toolbar">
          <div class="toolbar-row">
            <div class="filter-tabs" role="tablist" aria-label="Filter stream kind">
              <button class="ftab ${streamFilter === "all" ? "active" : ""}" data-filter="all" type="button">All (${allCount})</button>
              <button class="ftab ${streamFilter === "hls" ? "active" : ""}" data-filter="hls" type="button">HLS (${hlsCount})</button>
              <button class="ftab ${streamFilter === "mp4" ? "active" : ""}" data-filter="mp4" type="button">Video (${mp4Count})</button>
              ${torrentCount > 0 ? `<button class="ftab ${streamFilter === "torrent" ? "active" : ""}" data-filter="torrent" type="button">BT (${torrentCount})</button>` : ""}
            </div>
            <div class="toggles">
              <button class="tbtn ${smartFilterEnabled ? "on-blue" : ""}" id="smartBtn" type="button" title="Filter broken & <2MB preview files by actual content">Smart ${smartFilterEnabled ? "ON" : "OFF"}</button>
              <button class="tbtn ${shieldEnabled ? "on-green" : ""}" id="shieldBtn" type="button" title="Block play/pause click popups & overlays">${shieldSvg}<span>Shield${popupsBlockedCount ? ` (${popupsBlockedCount})` : ""}</span></button>
            </div>
          </div>
          <div class="toolbar-meta">
            <span>${popupsBlockedCount} popups · ${adBlockedCount} ads blocked</span>
            ${hiddenToggleHtml}
          </div>
        </div>
        <div class="body">
          ${itemsHtml || `<div class="empty">${emptyMsg}</div>`}
        </div>
        <div class="foot">
          <a class="wg-link" href="${SERVER_ORIGIN}" target="_blank" rel="noopener">${dashSvg}<span>Open NestHub Dashboard</span></a>
        </div>
      </div>`;

    const closePanel = () => {
      nameDialogState = null;
      uiDirtyDuringDialog = false;
      panelOpen = false;
      renderUi();
    };
    const scrimEl = shadow.getElementById("scrim");
    const panelEl = shadow.getElementById("panelBox");
    scrimEl.onclick = closePanel;
    shadow.getElementById("closeBtn").onclick = closePanel;
    panelEl.onclick = (e) => e.stopPropagation();
    bindScrollIsolation(scrimEl, panelEl);
    const bodyEl = panelEl?.querySelector(".body");
    if (bodyEl && prevBodyScrollTop > 0) bodyEl.scrollTop = prevBodyScrollTop;
    shadow.getElementById("dashBtn").onclick = () => openExternalSafely(SERVER_ORIGIN);

    shadow.querySelectorAll("[data-filter]").forEach((fbtn) => {
      fbtn.onclick = () => {
        streamFilter = fbtn.getAttribute("data-filter") || "all";
        renderUi();
      };
    });

    shadow.getElementById("smartBtn").onclick = async () => {
      smartFilterEnabled = !smartFilterEnabled;
      await GM.setValue(SMART_KEY, smartFilterEnabled);
      renderUi();
    };
    shadow.getElementById("shieldBtn").onclick = async () => {
      shieldEnabled = !shieldEnabled;
      await GM.setValue(SHIELD_KEY, shieldEnabled);
      window.dispatchEvent(new CustomEvent("__ayush_shield_set", { detail: shieldEnabled }));
      try {
        for (let i = 0; i < window.frames.length; i++) {
          window.frames[i].postMessage({ action: MSG_SHIELD, enabled: shieldEnabled }, "*");
        }
      } catch (_) {}
      if (shieldEnabled) sweepHijackOverlaysDom();
      renderUi();
    };
    const hiddenBtn = shadow.getElementById("toggleHiddenBtn");
    if (hiddenBtn) {
      hiddenBtn.onclick = () => {
        showFilteredItems = !showFilteredItems;
        renderUi();
      };
    }

    shadow.getElementById("rescanBtn").onclick = () => {
      probedCandidateUrls.clear();
      startBurstScan(15000);
      try {
        for (let i = 0; i < window.frames.length; i++) {
          window.frames[i].postMessage({ action: MSG_TOUCH }, "*");
        }
      } catch (_) {}
    };

    shadow.querySelectorAll("[data-copy]").forEach((cbtn) => {
      cbtn.onclick = async () => {
        const idx = Number(cbtn.getAttribute("data-copy"));
        const item = list[idx];
        if (!item) return;
        const target = (Array.isArray(item.variants) && item.selectedVariantIdx !== null && item.variants[item.selectedVariantIdx])
          ? item.variants[item.selectedVariantIdx].url
          : item.url;
        try {
          await navigator.clipboard.writeText(target);
          cbtn.textContent = "Copied";
          setTimeout(() => { cbtn.textContent = "Copy"; }, 1200);
        } catch (_) {}
      };
    });

    shadow.querySelectorAll("[data-dismiss]").forEach((dbtn) => {
      dbtn.onclick = () => {
        const idx = Number(dbtn.getAttribute("data-dismiss"));
        const item = list[idx];
        if (item) {
          item.dismissed = true;
          renderUi();
        }
      };
    });

    list.forEach((item, idx) => {
      const sel = shadow.getElementById(`conn_${idx}`);
      if (sel) {
        sel.onchange = () => { item.selectedConns = sel.value; };
      }
    });

    const queueDownload = async (item, targetUrl, idx, mode, labelHint = "", chosenFilename = "") => {
      const msg = shadow.getElementById(`msg_${idx}`);
      const conns = Number(shadow.getElementById(`conn_${idx}`)?.value || item.selectedConns) || 8;
      const finalFilename = cleanTitleCandidate(chosenFilename || resolveBestStreamTitle(item, targetUrl)).slice(0, 120) || "video";
      item.infoErr = false;
      item.infoOk = false;
      item.infoMsg = labelHint ? `Queueing "${finalFilename}" (${labelHint})...` : `Queueing "${finalFilename}"...`;
      if (msg) {
        msg.className = "msg";
        msg.textContent = item.infoMsg;
      }
      try {
        await apiCall("/api/downloads", "POST", {
          url: targetUrl,
          filename: finalFilename,
          mode,
          connections: conns,
          headers: buildUpstreamHeaders(item),
        });
        item.infoOk = true;
        item.infoMsg = labelHint ? `Queued "${finalFilename}" · ${labelHint}` : `Queued "${finalFilename}"!`;
        if (msg) {
          msg.className = "msg ok";
          msg.textContent = item.infoMsg;
        }
      } catch (e) {
        item.infoErr = true;
        item.infoMsg = e.message === "NOT_LOGGED_IN" ? "Login expired — open Sign In" : `Error: ${e.message}`;
        if (msg) {
          msg.className = "msg err";
          msg.textContent = item.infoMsg;
        }
      }
    };

    const openNameDialog = (item, idx, renameOnly = false) => {
      if (!item) return;
      const selVar = Array.isArray(item.variants) && item.selectedVariantIdx !== null
        ? item.variants[item.selectedVariantIdx]
        : null;
      const targetUrl = selVar ? selVar.url : item.url;
      const mode = selVar ? "parallel" : "auto";
      const qSz = selVar?.estimated_bytes ? `~${formatBytesJs(selVar.estimated_bytes)}` : (item.fileSize ? formatBytesJs(item.fileSize) : "");
      const qLabel = selVar ? (selVar.resolution || selVar.label || "") : item.kind.toUpperCase();
      const conns = Number(shadow.getElementById(`conn_${idx}`)?.value || item.selectedConns) || 8;
      const labelHint = selVar ? [qLabel, qSz].filter(Boolean).join(" · ") : "";
      const candidates = collectStreamNameCandidates(item, targetUrl);
      const draftName = resolveBestStreamTitle(item, targetUrl);
      nameDialogState = {
        itemUrl: item.url,
        idx,
        targetUrl,
        mode,
        conns,
        labelHint,
        renameOnly,
        candidates,
        draftName,
        errMsg: "",
        metaLine: [qLabel || "Stream", qSz, `${conns}x`].filter(Boolean).join(" · "),
      };
      renderUi();
    };

    if (nameDialogState) {
      const dlgBackdrop = shadow.getElementById("nameDlgBackdrop");
      const dlgForm = shadow.getElementById("nameDlgForm");
      const dlgInput = shadow.getElementById("nameDialogInput");
      const dlgErr = shadow.getElementById("nameDlgErr");
      const dismissDialog = () => {
        nameDialogState = null;
        uiDirtyDuringDialog = false;
        renderUi();
      };
      if (dlgBackdrop) {
        dlgBackdrop.onclick = (e) => {
          e.stopPropagation();
          if (e.target === dlgBackdrop) dismissDialog();
        };
      }
      if (dlgForm) {
        for (const evtName of ["click", "mousedown", "pointerdown", "touchstart", "keydown", "keyup", "keypress"]) {
          dlgForm.addEventListener(evtName, (e) => e.stopPropagation());
        }
        dlgForm.onsubmit = (e) => {
          e.preventDefault();
          e.stopPropagation();
          const st = nameDialogState;
          const val = cleanTitleCandidate(dlgInput ? dlgInput.value : st.draftName);
          if (!val) {
            st.errMsg = "Please enter a name for the file.";
            if (dlgErr) dlgErr.textContent = st.errMsg;
            dlgInput?.focus();
            return;
          }
          const targetItem = detectedUrls.get(st.itemUrl);
          if (targetItem) {
            targetItem.customName = val.slice(0, 120);
            targetItem.title = targetItem.customName;
          }
          nameDialogState = null;
          uiDirtyDuringDialog = false;
          renderUi();
          if (!st.renameOnly && targetItem) {
            const curList = orderedStreams();
            const curIdx = curList.findIndex((x) => x.url === st.itemUrl);
            queueDownload(targetItem, st.targetUrl, curIdx >= 0 ? curIdx : st.idx, st.mode, st.labelHint, val);
          }
        };
      }
      shadow.getElementById("nameDlgClose")?.addEventListener("click", dismissDialog);
      shadow.getElementById("nameDlgCancel")?.addEventListener("click", dismissDialog);
      shadow.querySelectorAll("[data-pick-name]").forEach((chip) => {
        chip.onclick = (e) => {
          e.preventDefault();
          e.stopPropagation();
          const ci = Number(chip.getAttribute("data-pick-name"));
          const chosen = nameDialogState?.candidates?.[ci]?.name;
          if (chosen && dlgInput) {
            dlgInput.value = chosen;
            nameDialogState.draftName = chosen;
            nameDialogState.errMsg = "";
            if (dlgErr) dlgErr.textContent = "";
            dlgInput.focus();
          }
        };
      });
      if (dlgInput) {
        dlgInput.addEventListener("input", (e) => {
          e.stopPropagation();
          if (nameDialogState) {
            nameDialogState.draftName = dlgInput.value;
            nameDialogState.errMsg = "";
          }
          if (dlgErr) dlgErr.textContent = "";
        });
        dlgInput.addEventListener("keydown", (e) => {
          e.stopPropagation();
          if (e.key === "Escape") {
            e.preventDefault();
            dismissDialog();
          }
        });
        requestAnimationFrame(() => {
          dlgInput.focus();
          dlgInput.select();
        });
      }
    }

    shadow.querySelectorAll("[data-rename]").forEach((rbtn) => {
      rbtn.onclick = () => {
        const idx = Number(rbtn.getAttribute("data-rename"));
        openNameDialog(list[idx], idx, true);
      };
    });

    const bindVariantButtons = (item, idx) => {
      const vbox = shadow.getElementById(`var_${idx}`);
      const selBox = shadow.getElementById(`sel_${idx}`);
      const dlBtn = shadow.getElementById(`dl_btn_${idx}`);
      const msg = shadow.getElementById(`msg_${idx}`);
      if (!vbox || !Array.isArray(item.variants)) return;

      const selectVariant = (vi) => {
        const v = item.variants[vi];
        if (!v) return;
        item.selectedVariantIdx = vi;
        vbox.querySelectorAll("[data-v]").forEach((btn) => {
          btn.classList.toggle("active", Number(btn.getAttribute("data-v")) === vi);
        });
        if (selBox) selBox.innerHTML = buildSelectedInfoHtml(item);
        if (dlBtn) {
          let labelTxt = "Download";
          if (v.estimated_bytes) {
            labelTxt = `Download (~${formatBytesJs(v.estimated_bytes)})`;
          } else if (v.resolution || v.bandwidth) {
            labelTxt = `Download (${v.resolution || `${Math.round(v.bandwidth / 1000)}k`})`;
          }
          dlBtn.innerHTML = `${dlSvg}<span>${escHtml(labelTxt)}</span>`;
        }
        const meta = item.inspectMeta || {};
        const szTxt = v.estimated_bytes ? `~${formatBytesJs(v.estimated_bytes)}` : "";
        const durTxt = meta.duration_secs ? formatDurJs(meta.duration_secs) : "";
        item.infoOk = true;
        item.infoErr = false;
        item.infoMsg = [v.resolution || v.label, szTxt, durTxt, "ready — tap Download"].filter(Boolean).join(" · ");
        if (msg) {
          msg.className = "msg ok";
          msg.textContent = item.infoMsg;
        }
      };

      vbox.querySelectorAll("[data-v]").forEach((vb) => {
        vb.onclick = () => selectVariant(Number(vb.getAttribute("data-v")));
      });
    };

    list.forEach((item, idx) => {
      if (Array.isArray(item.variants) && item.variants.length) bindVariantButtons(item, idx);
    });

    shadow.querySelectorAll("[data-dl]").forEach((btn) => {
      btn.onclick = () => {
        const idx = Number(btn.getAttribute("data-dl"));
        openNameDialog(list[idx], idx, false);
      };
    });

    shadow.querySelectorAll("[data-aria2-send]").forEach((btn) => {
      btn.onclick = async () => {
        const idx = Number(btn.getAttribute("data-aria2-send"));
        const item = list[idx];
        const msg = shadow.getElementById(`msg_${idx}`);
        if (!item) return;
        btn.disabled = true;
        item.infoErr = false;
        item.infoOk = false;
        item.infoMsg = "Sending to Aria2...";
        if (msg) { msg.className = "msg"; msg.textContent = item.infoMsg; }
        try {
          const data = await apiCall("/api/aria2/add", "POST", {
            urls: [item.url],
            seed_time: 0,
            headers: /^magnet:/i.test(item.url) ? null : buildUpstreamHeaders(item),
          });
          item.infoOk = true;
          item.infoMsg = `Sent to Aria2 (${data.gid || "OK"})`;
          if (msg) { msg.className = "msg ok"; msg.textContent = item.infoMsg; }
        } catch (e) {
          item.infoErr = true;
          item.infoMsg = e.message === "NOT_LOGGED_IN" ? "Login expired — open Sign In" : `Error: ${e.message}`;
          if (msg) { msg.className = "msg err"; msg.textContent = item.infoMsg; }
        } finally {
          btn.disabled = false;
        }
      };
    });

    shadow.querySelectorAll("[data-inspect]").forEach((btn) => {
      btn.onclick = async () => {
        const idx = Number(btn.getAttribute("data-inspect"));
        const item = list[idx];
        const msg = shadow.getElementById(`msg_${idx}`);
        item.infoErr = false;
        item.infoOk = false;
        item.infoMsg = item.kind === "mp4" ? "Probing content & file size..." : "Inspecting qualities & segment health...";
        if (msg) {
          msg.className = "msg";
          msg.textContent = item.infoMsg;
        }
        await runSmartInspectOnItem(item);
        const meta = item.inspectMeta || {};
        if (item.variants && item.variants.length) {
          item.infoOk = meta.health_status !== "broken";
          item.infoErr = meta.health_status === "broken";
          const summaryParts = [
            `${item.variants.length} qualities`,
            meta.segment_count ? `${meta.segment_count} segs` : "",
            meta.duration_secs ? formatDurJs(meta.duration_secs) : "",
            meta.health_note || "",
          ].filter(Boolean);
          item.infoMsg = summaryParts.join(" · ");
        } else if (item.kind === "mp4") {
          item.infoOk = meta.health_status !== "broken";
          item.infoErr = meta.health_status === "broken";
          item.infoMsg = [item.fileSize ? formatBytesJs(item.fileSize) : "", meta.content_format || "", meta.health_note || ""].filter(Boolean).join(" · ") || "Checked";
        } else {
          item.infoOk = meta.health_status !== "broken";
          item.infoErr = meta.health_status === "broken";
          item.infoMsg = [meta.segment_count ? `${meta.segment_count} segs` : "", meta.duration_secs ? formatDurJs(meta.duration_secs) : "", meta.estimated_bytes ? `~${formatBytesJs(meta.estimated_bytes)}` : "", meta.health_note || ""].filter(Boolean).join(" · ");
        }
        requestRenderUi();
      };
    });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", renderUi, { once: true });
  } else {
    renderUi();
  }
})();
