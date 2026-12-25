// ==UserScript==
// @name         NestHub Unified Grabber
// @namespace    http://127.0.0.1:8090/
// @version      0.5.0
// @description  Unified HLS/MP4/Abyss/BitTorrent grabber with content sniffing, Smart Health Filter, popup shield, and fixed top-right UI for NestHub.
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
  const TOKEN_KEY = "nesthub_auth_token";
  const SHIELD_KEY = "nesthub_popup_shield";
  const SMART_KEY = "nesthub_smart_filter";
  const MSG = {
    FOUND: "__nh_found__",
    MANIFEST: "__nh_manifest__",
    TOUCH: "__nh_touch__",
    FETCH_REQ: "__nh_fetch_req__",
    FETCH_RES: "__nh_fetch_res__",
    POPUP: "__nh_popup__",
    SHIELD: "__nh_shield__",
  };
  const FRAME_ID = Math.random().toString(36).slice(2) + Date.now().toString(36);
  const isTopFrame = window.top === window.self;

  // --- Safe GM storage & HTTP helpers ---
  function syncGet(k, d) {
    try { const v = hasSyncGm ? GM_getValue(k, d) : d; return v === undefined ? d : v; } catch (_) { return d; }
  }
  async function gmGet(k, d) {
    try {
      if (typeof GM !== "undefined" && typeof GM.getValue === "function") {
        const v = await GM.getValue(k, d);
        return v === undefined ? d : v;
      }
    } catch (_) {}
    return syncGet(k, d);
  }
  async function gmSet(k, v) { try { await GM.setValue(k, v); } catch (_) {} }
  async function gmDel(k) { try { await GM.deleteValue(k); } catch (_) {} }
  function gmReq(opts) {
    return new Promise((res, rej) =>
      GM.xmlHttpRequest({ ...opts, onload: res, onerror: rej, ontimeout: () => rej(new Error("Request timed out")) })
    );
  }
  async function fetchTimeout(url, opts = {}, ms = 8000) {
    const ctl = typeof AbortController === "function" ? new AbortController() : null;
    const t = ctl ? setTimeout(() => ctl.abort(), ms) : 0;
    try { return await fetch(url, ctl ? { ...opts, signal: ctl.signal } : opts); }
    finally { if (t) clearTimeout(t); }
  }

  const SERVER_ORIGIN = String((hasSyncGm ? syncGet("nesthub_server_origin", DEFAULT_SERVER_ORIGIN) : await gmGet("nesthub_server_origin", DEFAULT_SERVER_ORIGIN)) || DEFAULT_SERVER_ORIGIN).replace(/\/+$/, "");
  const parsedServer = (() => { try { return new URL(SERVER_ORIGIN); } catch { return new URL(DEFAULT_SERVER_ORIGIN); } })();
  const srvPort = parsedServer.port || (parsedServer.protocol === "https:" ? "443" : "80");
  const curPort = location.port || (location.protocol === "https:" ? "443" : "80");
  const isDashboardHost = location.origin === SERVER_ORIGIN || (["127.0.0.1", "localhost"].includes(location.hostname) && curPort === srvPort);

  // --- 1. Auth token bridge on NestHub dashboard origin ---
  if (isDashboardHost) {
    window.addEventListener("hls-auth-token", (ev) => { if (ev.detail) gmSet(TOKEN_KEY, String(ev.detail)); });
    window.addEventListener("hls-auth-logout", () => gmDel(TOKEN_KEY));
    const syncToken = async () => {
      try {
        const r = await fetch("/api/auth/token", { credentials: "same-origin" });
        if (r.ok) { const d = await r.json(); if (d?.token) await gmSet(TOKEN_KEY, d.token); }
        else if (r.status === 401) await gmDel(TOKEN_KEY);
      } catch (_) {}
    };
    if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", syncToken, { once: true });
    else syncToken();
    return;
  }

  // --- 2. State & pure utilities ---
  let authToken = hasSyncGm ? String(syncGet(TOKEN_KEY, "") || "") : "";
  let shieldEnabled = hasSyncGm ? syncGet(SHIELD_KEY, true) !== false : true;
  let smartFilterEnabled = hasSyncGm ? syncGet(SMART_KEY, true) !== false : true;
  let detectorStarted = false, adBlockedCount = 0, popupsBlockedCount = 0;
  let showFilteredItems = false, nameDialogState = null, candidateScanRunning = false;
  let inspectWorkers = 0, panelOpen = false, streamFilter = "all";
  let burstTimer = null, burstStopTimer = null;
  let hostEl = null, shadow = null, rootEl = null, styleObs = null, mountObs = null, observedTarget = null, mutGuard = false, guardsBound = false;
  let renderQueued = false;

  const detected = new Map();
  const localSeen = new Set();
  const manifestCache = new Map();
  const probedUrls = new Set();
  const pendingFetches = new Map();
  const autoInspectDone = new Set();
  const inspectQueue = [];

  const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  const originOf = (u) => { try { const p = new URL(u); return /^https?:$/.test(p.protocol) ? p.origin : ""; } catch { return ""; } };
  const fmtBytes = (n) => {
    if (!Number.isFinite(n) || n <= 0) return "";
    const u = ["B", "KB", "MB", "GB", "TB"]; let i = 0, v = n;
    while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
    return `${v >= 100 || i === 0 ? v.toFixed(0) : v.toFixed(1)} ${u[i]}`;
  };
  const fmtDur = (secs) => {
    if (!Number.isFinite(secs) || secs <= 0) return "";
    const s = Math.round(secs), h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
    return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${String(r).padStart(2, "0")}` : `${String(m).padStart(2, "0")}:${String(r).padStart(2, "0")}`;
  };
  const parseHdrSize = (hdrs) => {
    const cr = String(hdrs || "").match(/content-range:\s*bytes\s+\d+-\d+\/(\d+)/i);
    if (cr) return Number(cr[1]) || 0;
    const cl = String(hdrs || "").match(/content-length:\s*(\d+)/i);
    return cl ? Number(cl[1]) || 0 : 0;
  };
  const resolveAbs = (raw) => {
    if (!raw || typeof raw !== "string") return "";
    const t = raw.trim();
    if (!t || /^(blob|data|javascript):/i.test(t)) return "";
    if (/^magnet:\?/i.test(t)) return t;
    try {
      const abs = new URL(t, location.href).href;
      return abs !== location.href && /^https?:\/\//i.test(abs) ? abs : "";
    } catch { return ""; }
  };

  const AD_HOSTS = [
    "doubleclick.net", "googlesyndication.com", "googleadservices.com", "imasdk.googleapis.com",
    "adnxs.com", "rubiconproject.com", "pubmatic.com", "openx.net", "taboola.com", "outbrain.com",
    "criteo.com", "exoclick.com", "realsrv.com", "tsyndicate.com", "trafficjunky.", "juicyads.com",
    "popads.net", "propellerads.", "adsterra.", "springserve.com", "spotxchange.com", "innovid.com",
    "connatix.com", "teads.tv", "adform.net", "moatads.com",
  ];
  const isAdUrl = (abs) => {
    try {
      const u = new URL(abs), h = u.hostname.toLowerCase();
      return AD_HOSTS.some((a) => h === a || h.endsWith("." + a) || h.includes(a)) ||
        /\/(vast|vpaid|preroll|midroll|postroll|adserver|ad_break|pixel)(\/|\.|_|\?|$)/i.test(u.pathname + u.search);
    } catch { return false; }
  };
  const isSegNoise = (abs) => {
    try {
      const p = new URL(abs).pathname.toLowerCase();
      return /\.(ts|m4s|aac|vtt|srt|css|woff2?|ttf|otf|svg|ico)(\?|#|$)|\/(seg|chunk|frag|segment)[-_]?\d+/i.test(p);
    } catch { return false; }
  };
  const isVirtualAbyss = (abs) => /^https?:\/\/storage\.googleapis\.com\/mediastorage\//i.test(abs || "") || /#mp4\/(r2|chunk)\//i.test(abs || "");
  const extractAbyssSlug = (raw) => {
    if (!raw || typeof raw !== "string") return "";
    try {
      const u = new URL(raw, location.href), h = u.hostname.toLowerCase();
      const isAbyss = /^(www\.)?(abyssplayer\.com|mobomark2021\.com|abyss\.to|abysscdn\.com|playhydrax\.com|zplayer\.io)$/.test(h) || h.endsWith(".abyss.to") || h.endsWith(".abyssplayer.com");
      const isWrap = u.pathname.includes("/video-player/player.html");
      const isShort = h === "short.ink";
      if (!isAbyss && !isWrap && !isShort) return "";
      for (const k of ["v", "id", "slug"]) {
        const v = (u.searchParams.get(k) || "").trim();
        if (/^[A-Za-z0-9_-]{4,48}$/.test(v)) return v;
      }
      if (isShort) {
        const last = u.pathname.split("/").filter(Boolean).pop() || "";
        if (/^[A-Za-z0-9_-]{4,48}$/.test(last) && !/^(embed|player|assets|static)$/i.test(last)) return last;
      }
    } catch (_) {}
    return "";
  };
  const classifyUrl = (abs) => {
    if (!abs || isVirtualAbyss(abs)) return null;
    if (extractAbyssSlug(abs)) return "abyss";
    if (/^magnet:\?/i.test(abs) || /\.(torrent|metalink|meta4)(\?|#|$)/i.test(abs)) return "torrent";
    if (/\.m3u8(\?|#|$)|\/playlist\.m3u8|format=m3u8/i.test(abs)) return "hls";
    if (/\.(mp4|webm|mov|m4v)(\?|#|$)/i.test(abs)) return "mp4";
    return null;
  };

  // --- Shared helpers (also serialized once into page MAIN world) ---
  function sniffBytes(bytes, contentType = "") {
    const ct = String(contentType || "").toLowerCase();
    if (bytes && bytes.length) {
      let s = 0;
      while (s < bytes.length && s < 64 && bytes[s] <= 32) s++;
      if (bytes.length - s >= 7 && bytes[s] === 0x23 && bytes[s + 1] === 0x45 && bytes[s + 2] === 0x58 && bytes[s + 3] === 0x54 && bytes[s + 4] === 0x4d && bytes[s + 5] === 0x33 && bytes[s + 6] === 0x55) {
        return { kind: "hls", format: "hls" };
      }
      const isImg = (bytes.length >= 8 && bytes[0] === 0x89 && bytes[1] === 0x50 && bytes[2] === 0x4e && bytes[3] === 0x47) ||
        (bytes.length >= 4 && bytes[0] === 0x47 && bytes[1] === 0x49 && bytes[2] === 0x46 && bytes[3] === 0x38) ||
        (bytes.length >= 3 && bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff);
      if (isImg) {
        const lim = Math.min(bytes.length - 189, 2048);
        for (let i = 0; i < lim; i++) if (bytes[i] === 0x47 && bytes[i + 188] === 0x47) return { kind: "ts-image", format: "mpegts-in-image" };
        return { kind: "image", format: "image" };
      }
      if (bytes.length >= 8) {
        const box = String.fromCharCode(bytes[4], bytes[5], bytes[6], bytes[7]);
        if (box === "ftyp") return { kind: "mp4", format: "mp4" };
        if (box === "styp" || box === "moof" || box === "sidx") return { kind: "fmp4", format: "fmp4" };
      }
      if (bytes.length >= 4 && bytes[0] === 0x1a && bytes[1] === 0x45 && bytes[2] === 0xdf && bytes[3] === 0xa3) return { kind: "mp4", format: "webm" };
      if (bytes.length >= 4 && bytes[0] === 0x46 && bytes[1] === 0x4c && bytes[2] === 0x56 && bytes[3] === 0x01) return { kind: "mp4", format: "flv" };
      if (bytes.length >= 189 && bytes[0] === 0x47 && bytes[188] === 0x47) return { kind: "ts", format: "mpegts" };
      const head = new TextDecoder("utf-8", { fatal: false }).decode(bytes.subarray(s, Math.min(bytes.length, s + 32))).toLowerCase();
      if (head.startsWith("<!doctype html") || head.startsWith("<html") || head.startsWith("<head")) return { kind: "html", format: "html" };
      if ((head.startsWith("{") || head.startsWith("[")) && (head.includes("error") || head.includes("code"))) return { kind: "json", format: "json" };
    }
    if (/mpegurl/i.test(ct)) return { kind: "hls", format: "hls" };
    if (/^video\/(mp4|webm|quicktime|x-m4v)/i.test(ct)) return { kind: "mp4", format: ct.split("/")[1].split(";")[0] };
    if (/^video\//i.test(ct)) return { kind: "mp4", format: "video" };
    return null;
  }

  function isHijackOverlay(el) {
    if (!el || el.nodeType !== 1 || el.id === "ayush-hls-host" || el.closest?.("#ayush-hls-host")) return false;
    const tag = el.tagName;
    if (!tag || /^(HTML|BODY|VIDEO|AUDIO|IFRAME|INPUT|SELECT|TEXTAREA|OPTION|BUTTON|PATH|SVG|CANVAS|IMG)$/i.test(tag)) return false;
    const cls = typeof el.className === "string" ? el.className : "";
    if (/contract-trigger|expand-trigger|resize-sensor|jw-icon|jw-slider|jw-knob|jw-progress|jw-menu|jw-controlbar|vjs-control|plyr__control/i.test(cls)) return false;
    if (el.closest?.("button,[role='button'],[role='slider'],.jw-controlbar,.vjs-control-bar,.plyr__controls")) return false;
    const cs = getComputedStyle(el);
    if (cs.pointerEvents === "none" || cs.display === "none" || cs.visibility === "hidden") return false;
    if (cs.position !== "fixed" && cs.position !== "absolute") return false;
    const r = el.getBoundingClientRect();
    if (r.width < 160 || r.height < 100) return false;
    const coversVp = r.width >= (window.innerWidth || 1000) * 0.45 && r.height >= (window.innerHeight || 700) * 0.45;
    let coversMedia = false;
    if (!coversVp) {
      for (const pl of document.querySelectorAll("video,iframe,.jwplayer,.video-js,.plyr,[id*='player']")) {
        const pr = pl.getBoundingClientRect();
        if (pr.width < 120 || pr.height < 80) continue;
        const ix = Math.max(0, Math.min(r.right, pr.right) - Math.max(r.left, pr.left));
        const iy = Math.max(0, Math.min(r.bottom, pr.bottom) - Math.max(r.top, pr.top));
        if (ix * iy >= pr.width * pr.height * 0.45) { coversMedia = true; break; }
      }
    }
    if (!coversVp && !coversMedia) return false;
    if (el.querySelector?.("video,audio,iframe,img,svg,canvas,input,select,button,[role='button'],[role='slider']")) return false;
    if ((cs.backgroundImage || "none") !== "none") return false;
    const txtLen = (el.innerText || "").trim().length;
    const zi = parseInt(cs.zIndex || "0", 10) || 0;
    const op = parseFloat(cs.opacity || "1");
    if (op === 0 && zi < 50) return false;
    const bg = cs.backgroundColor || "";
    const am = bg.match(/^rgba\(\s*[\d.]+\s*,\s*[\d.]+\s*,\s*[\d.]+\s*,\s*([\d.]+)\s*\)$/i);
    const transBg = !bg || bg === "transparent" || bg === "rgba(0, 0, 0, 0)" || (am ? parseFloat(am[1]) <= 0.15 : false);
    if (tag === "A" && txtLen <= 4) return true;
    if (txtLen > 2) return false;
    if (!((op > 0 && op <= 0.65) || transBg || cs.cursor === "pointer")) return false;
    const pZi = el.parentElement ? (parseInt(getComputedStyle(el.parentElement).zIndex || "0", 10) || 0) : 0;
    return zi >= 50 || pZi >= 50 || (op > 0 && op <= 0.65) || (cs.cursor === "pointer" && transBg) || (el.parentElement === document.body && transBg);
  }

  async function readStreamBytes(reader, minBytes, maxBytes) {
    const chunks = [];
    let total = 0, done = false;
    while (total < minBytes) {
      const nxt = await reader.read();
      if (nxt.value?.length) { chunks.push(nxt.value); total += nxt.value.length; }
      if (nxt.done) { done = true; break; }
    }
    const merged = new Uint8Array(Math.min(total, maxBytes));
    let off = 0;
    for (const c of chunks) {
      const take = Math.min(c.length, merged.length - off);
      if (take > 0) { merged.set(c.subarray(0, take), off); off += take; }
    }
    return { bytes: merged, done };
  }

  async function readFullFromReader(reader, initialBytes, maxBytes = 1500000) {
    const chunks = [initialBytes];
    let total = initialBytes.length;
    while (total < maxBytes) {
      const nxt = await reader.read();
      if (nxt.value?.length) { chunks.push(nxt.value); total += nxt.value.length; }
      if (nxt.done) break;
    }
    const out = new Uint8Array(total);
    let off = 0;
    for (const c of chunks) { out.set(c, off); off += c.length; }
    return new TextDecoder("utf-8", { fatal: false }).decode(out);
  }

  // --- Title extraction ---
  const stripMediaExt = (s) => String(s ?? "").trim().replace(/\.(m3u8|m3u|mp4|m4v|mkv|webm|mov|ts|mpd|woff2|png|txt)$/i, "");
  function cleanTitle(raw, pageHost = "") {
    let s = String(raw ?? "").replace(/[\r\n\t\0]+/g, " ").replace(/\s+/g, " ").trim().replace(/^[|\-:._\s]+|[|\-:._\s]+$/g, "").trim();
    if (!s || !pageHost) return s;
    const bare = pageHost.replace(/^www\./i, "").toLowerCase(), root = bare.split(".")[0];
    const parts = s.split(/\s+(?:\||-|–|—|·|::)\s+/);
    if (parts.length > 1) {
      const tail = parts[parts.length - 1].trim().toLowerCase();
      if (tail === bare || tail === root || /^(watch online|full video|hd video)$/i.test(tail)) {
        parts.pop();
        s = parts.join(" - ").trim();
      }
    }
    return s;
  }
  const GENERIC_WORDS = new Set(["embed", "player", "video", "stream", "watch", "iframe", "frame", "index", "master", "playlist", "chunklist", "media", "clip", "untitled", "default", "about:blank", "loading", "redirect", "home", "main", "error", "403", "404", "just a moment", "attention required", "checking your browser", "jw player", "plyr", "video player", "embed video", "hls", "hls2", "hls3", "v", "e", "index-v1-a1", "index-v1", "index-a1"]);
  function isGenericTitle(raw, pageHost = "") {
    const norm = stripMediaExt(cleanTitle(raw, pageHost)).replace(/^[|\-:._\s]+|[|\-:._\s]+$/g, "").toLowerCase();
    if (!norm || norm.length < 2 || GENERIC_WORDS.has(norm) || /^(index-v|chunklist|seg_|segment|embed\s*\d*$)/i.test(norm) || /^[\d_-]+$/.test(norm)) return true;
    if (pageHost) {
      const bare = pageHost.replace(/^www\./i, "").toLowerCase();
      if (norm === bare || norm === bare.split(".")[0]) return true;
    }
    const stem = norm.replace(/_[nhlx]$/i, "");
    if (!/[\s.\-]/.test(stem) && stem.length >= 9 && /^[a-z0-9]+$/i.test(stem) && (/^[0-9a-f]+$/i.test(stem) || (/[a-z]/i.test(stem) && /\d/.test(stem)))) return true;
    return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(norm);
  }
  function titleFromUrl(rawUrl, isMedia = false) {
    try {
      const u = new URL(rawUrl);
      for (const k of ["filename", "file", "title", "name", "dn"]) {
        const v = u.searchParams.get(k);
        if (v) {
          const c = cleanTitle(stripMediaExt(v).replace(/_/g, " "), u.hostname);
          if (!isGenericTitle(c, u.hostname)) return c;
        }
      }
      const segs = u.pathname.split("/").filter(Boolean);
      for (let i = segs.length - 1; i >= 0; i--) {
        let seg = segs[i]; try { seg = decodeURIComponent(seg); } catch (_) {}
        const s = isMedia ? stripMediaExt(seg) : seg.replace(/\.(html?|php|aspx?|jsp)$/i, "");
        const c = cleanTitle(s.replace(/_/g, " "), u.hostname);
        if (!isGenericTitle(c, u.hostname)) return c;
      }
    } catch (_) {}
    return "";
  }
  function manifestTitle(text) {
    for (const raw of String(text || "").split(/\r?\n/)) {
      const l = raw.trim();
      if (!l.startsWith("#EXT-X-SESSION-DATA:")) continue;
      const id = l.match(/DATA-ID="([^"]+)"/i), val = l.match(/VALUE="([^"]+)"/i);
      if (id && val && /(title|name)/i.test(id[1])) {
        const c = cleanTitle(val[1]);
        if (!isGenericTitle(c)) return c;
      }
    }
    return "";
  }
  function domTitleCandidates(doc, matchSrc = "") {
    const out = [];
    if (!doc) return out;
    let host = ""; try { host = doc.location?.hostname || ""; } catch (_) {}
    const push = (source, raw) => { const c = cleanTitle(raw, host); if (!isGenericTitle(c, host)) out.push({ source, name: c }); };
    try {
      if (matchSrc) {
        const noHash = matchSrc.split("#")[0];
        for (const fr of doc.querySelectorAll("iframe")) {
          const src = fr.currentSrc || fr.src || fr.getAttribute("data-src") || "";
          if (src && (src === matchSrc || src.split("#")[0] === noHash)) push("Iframe", fr.title || fr.getAttribute("aria-label") || fr.getAttribute("data-title"));
        }
      }
      for (const sel of ['meta[property="og:title"]', 'meta[name="twitter:title"]', 'meta[name="title"]']) {
        const el = doc.querySelector(sel); if (el?.content) push("Meta", el.content);
      }
      for (const v of doc.querySelectorAll("video[title],video[data-title],[itemprop='name']")) {
        const t = v.getAttribute("title") || v.getAttribute("data-title") || v.getAttribute("content") || v.textContent;
        if (t && t.length <= 140) push("Video", t);
      }
      const h1 = doc.querySelector("h1"); if (h1?.innerText && h1.innerText.trim().length <= 140) push("Heading", h1.innerText);
      if (doc.title) push("Page", doc.title);
      if (doc.location?.href) { const slug = titleFromUrl(doc.location.href); if (slug) out.push({ source: "URL", name: slug }); }
    } catch (_) {}
    return out;
  }
  function frameTitleContext() {
    const out = [], seen = new Set();
    const add = (arr) => { for (const c of arr) { const k = c.name.toLowerCase(); if (!seen.has(k)) { seen.add(k); out.push(c); } } };
    try { if (window.top?.document && window.top !== window.self) add(domTitleCandidates(window.top.document, location.href)); } catch (_) {}
    add(domTitleCandidates(document));
    return out.slice(0, 5);
  }
  function nameCandidates(item, targetUrl = "") {
    const out = [], seen = new Set();
    const push = (source, raw, host = "") => {
      const c = cleanTitle(raw, host);
      if (!c || (source !== "Custom" && isGenericTitle(c, host))) return;
      const k = c.toLowerCase(); if (!seen.has(k)) { seen.add(k); out.push({ source, name: c }); }
    };
    if (item?.customName) push("Custom", item.customName);
    if (item?.inspectMeta?.suggested_name) push("Metadata", item.inspectMeta.suggested_name);
    const cached = manifestCache.get(targetUrl || item?.url) || manifestCache.get(item?.url);
    if (cached?.text) push("Manifest", manifestTitle(cached.text));
    if (targetUrl || item?.url) push("Stream URL", titleFromUrl(targetUrl || item.url, true));
    if (isTopFrame) for (const c of domTitleCandidates(document, item?.pageSrc || "")) push(c.source, c.name, location.hostname);
    for (const c of item?.frameCandidates || []) push(c.source || "Frame", c.name);
    if (item?.frameTitle) push("Frame", item.frameTitle);
    if (item?.title) push("Detected", item.title);
    if (item?.pageSrc) push("Frame URL", titleFromUrl(item.pageSrc));
    return out;
  }
  function bestTitle(item, targetUrl = "") {
    const c = nameCandidates(item, targetUrl);
    if (c.length) return c[0].name.slice(0, 120);
    return isTopFrame ? `video_${(location.hostname || "video").replace(/^www\./i, "").split(".")[0] || "video"}`.slice(0, 120) : "video";
  }

  // --- Reporting & manifest cache ---
  function cacheManifest(url, finalUrl, text, pageSrc) {
    if (!url || !text || !String(text).trimStart().startsWith("#EXTM3U")) return;
    const m = { url, finalUrl: finalUrl || url, text: String(text), pageSrc: pageSrc || location.href };
    if (isTopFrame) {
      manifestCache.set(url, m);
      if (finalUrl && finalUrl !== url) manifestCache.set(finalUrl, m);
    } else {
      try { window.top.postMessage({ action: MSG.MANIFEST, manifest: m }, "*"); } catch (_) {}
    }
  }
  function reportPopup() {
    if (isTopFrame) { popupsBlockedCount++; updateHeaderStats(); }
    else { try { window.top.postMessage({ action: MSG.POPUP }, "*"); } catch (_) {} }
  }
  function reportStream(rawUrl, source, forcedKind = null, meta = null) {
    if (!authToken) return;
    const abs = resolveAbs(rawUrl);
    if (!abs) return;
    if (isVirtualAbyss(abs)) {
      const slug = extractAbyssSlug(location.href);
      if (slug) reportStream(`https://abyssplayer.com/?v=${slug}`, "abyss-sw", "abyss", { abyssSlug: slug });
      return;
    }
    const kind = forcedKind || classifyUrl(abs);
    if (!kind) return;
    if (isAdUrl(abs)) { if (isTopFrame) adBlockedCount++; return; }
    if (kind === "mp4" && isSegNoise(abs) && !meta?.fromContentSniff) return;

    const abyssSlug = kind === "abyss" ? (meta?.abyssSlug || extractAbyssSlug(abs) || extractAbyssSlug(location.href)) : "";
    const key = kind === "abyss" && abyssSlug ? `https://abyssplayer.com/?v=${abyssSlug}` : abs;
    if (isTopFrame) {
      const existing = detected.get(key);
      if (existing) {
        if (meta?.contentLength > 0 && !existing.fileSize) existing.fileSize = meta.contentLength;
        if (meta?.contentFormat && !existing.contentFormat) existing.contentFormat = meta.contentFormat;
        return;
      }
    } else if (localSeen.has(key)) return;

    localSeen.add(key);
    const frameCandidates = frameTitleContext();
    const entry = {
      url: key,
      kind,
      abyssSlug,
      source: isTopFrame ? source : `iframe:${source}`,
      pageSrc: location.href,
      origin: originOf(location.href),
      frameId: FRAME_ID,
      frameTitle: frameCandidates[0]?.name || "",
      frameCandidates,
      title: frameCandidates[0]?.name || "",
      customName: "",
      seenAt: Date.now(),
      selectedConns: "8",
      variants: null,
      selectedVariantIdx: null,
      inspectMeta: meta?.contentFormat ? { content_format: meta.contentFormat } : null,
      fileSize: meta?.contentLength > 0 ? meta.contentLength : null,
      contentFormat: meta?.contentFormat || null,
      dismissed: false,
      infoMsg: "",
    };
    if (isTopFrame) {
      entry.title = bestTitle(entry);
      detected.set(key, entry);
      if (kind !== "torrent") scheduleInspect(entry);
      scheduleRender();
    } else {
      try { window.top.postMessage({ action: MSG.FOUND, entry }, "*"); } catch (_) {}
    }
  }

  // --- Inline script candidate scanner (safe regex packer unpack, zero eval) ---
  function unpackPacked(src) {
    const out = [];
    if (!src?.includes("eval(function(p,a,c,k,e,")) return out;
    const re = /eval\(function\(p,a,c,k,e,[dr]\)\{[\s\S]*?\}\(\s*(['"])((?:\\.|(?!\1)[^\\])*)\1\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*(['"])((?:\\.|(?!\5)[^\\])*)\5\.split\(['"]\|['"]\)/g;
    let m;
    while ((m = re.exec(src)) !== null) {
      try {
        const unesc = (s, q) => s.replace(/\\\\/g, "\u0000").replace(new RegExp("\\\\" + q, "g"), q).replace(/\\n/g, "\n").replace(/\u0000/g, "\\");
        const payload = unesc(m[2], m[1]), radix = Math.max(2, Math.min(62, parseInt(m[3], 10) || 36)), count = parseInt(m[4], 10) || 0;
        const dict = unesc(m[6], m[5]).split("|"), digits = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        const enc = (n) => { if (!n) return "0"; let x = n, s = ""; while (x > 0) { s = digits[x % radix] + s; x = Math.floor(x / radix); } return s; };
        const sym = Object.create(null);
        for (let i = 0; i < count && i < dict.length; i++) if (dict[i]) sym[enc(i)] = dict[i];
        out.push(payload.replace(/\b[0-9a-zA-Z]+\b/g, (tok) => (tok in sym ? sym[tok] : tok)));
      } catch (_) {}
    }
    return out;
  }
  function extractUrls(text) {
    const out = new Set();
    if (!text) return out;
    const norm = text.replace(/\\\//g, "/").replace(/\\u0026/gi, "&").replace(/&amp;/gi, "&");
    for (const m of norm.matchAll(/https?:\/\/[^\s"'<>\\`)]+/gi)) out.add(m[0].replace(/[,;)\]]+$/, ""));
    for (const m of norm.matchAll(/["'](\/[a-zA-Z0-9_~./?=&%-]{4,350})["']/g)) out.add(m[1]);
    return out;
  }
  function isProbeCand(abs) {
    try {
      const u = new URL(abs);
      if (isAdUrl(abs) || isVirtualAbyss(abs)) return false;
      if (/\.(js|css|png|jpe?g|gif|webp|avif|svg|ico|woff2?|ttf|otf|vtt|srt|xml|rss)(\?|#|$)/i.test(u.pathname)) return false;
      if (/\/(embed|e|v)\/[a-z0-9_-]+$/i.test(u.pathname)) return false;
      if (classifyUrl(abs)) return true;
      return /\.(txt|php|ashx)(\?|#|$)|\/(hls\d*|stream|master|playlist|manifest|index|video|media|play)\b|format=(hls|m3u8|mp4)/i.test(u.pathname + u.search);
    } catch { return false; }
  }
  async function probeCandidate(absUrl) {
    if (probedUrls.has(absUrl) || !authToken || isAdUrl(absUrl)) return;
    probedUrls.add(absUrl);
    const sameOrig = originOf(absUrl) === location.origin;
    for (const creds of ["include", "omit"]) {
      try {
        const res = await fetchTimeout(absUrl, { method: "GET", credentials: creds, mode: "cors", headers: sameOrig ? { Range: "bytes=0-4095" } : undefined }, 7000);
        if (!res.ok || !res.body?.getReader) continue;
        const ct = (res.headers.get("content-type") || "").toLowerCase();
        const totalSize = parseHdrSize(`content-range: ${res.headers.get("content-range") || ""}\ncontent-length: ${res.headers.get("content-length") || ""}`);
        const reader = res.body.getReader();
        const { bytes, done } = await readStreamBytes(reader, 2048, 4096);
        const sniff = sniffBytes(bytes, ct);
        if (sniff?.kind === "hls") {
          const text = done ? new TextDecoder("utf-8", { fatal: false }).decode(bytes) : await readFullFromReader(reader, bytes);
          if (text.trimStart().startsWith("#EXTM3U")) {
            cacheManifest(absUrl, res.url || absUrl, text, location.href);
            reportStream(absUrl, "content-scan", "hls", { contentFormat: "hls" });
          }
          return;
        }
        try { await reader.cancel(); } catch (_) {}
        if (sniff?.kind === "mp4") reportStream(absUrl, "content-scan", "mp4", { contentLength: totalSize, contentFormat: sniff.format, fromContentSniff: true });
        return;
      } catch (_) {}
    }
    try {
      const gm = await gmReq({ method: "GET", url: absUrl, headers: { Range: "bytes=0-4095", Referer: location.href, Origin: location.origin }, responseType: "arraybuffer", timeout: 8000 });
      if (gm.status < 200 || gm.status >= 300) return;
      const bytes = gm.response ? new Uint8Array(gm.response) : new Uint8Array(0);
      const hdrs = String(gm.responseHeaders || "");
      const ct = (hdrs.match(/^content-type:\s*([^\r\n]+)/im)?.[1] || "").toLowerCase();
      const totalSize = parseHdrSize(hdrs);
      const sniff = sniffBytes(bytes, ct);
      if (sniff?.kind === "hls") {
        let text = new TextDecoder("utf-8", { fatal: false }).decode(bytes);
        if (gm.status === 206 || bytes.length >= 4096) {
          const full = await gmReq({ method: "GET", url: absUrl, headers: { Referer: location.href, Origin: location.origin }, timeout: 12000 }).catch(() => null);
          if (full?.status >= 200 && full.status < 300 && full.responseText) text = full.responseText;
        }
        if (text.trimStart().startsWith("#EXTM3U")) {
          cacheManifest(absUrl, gm.finalUrl || absUrl, text, location.href);
          reportStream(absUrl, "content-scan", "hls", { contentFormat: "hls" });
        }
      } else if (sniff?.kind === "mp4") {
        reportStream(absUrl, "content-scan", "mp4", { contentLength: totalSize, contentFormat: sniff.format, fromContentSniff: true });
      }
    } catch (_) {}
  }
  async function scanInline() {
    if (!authToken || candidateScanRunning) return;
    candidateScanRunning = true;
    try {
      const cands = [], seen = new Set();
      const add = (raw) => {
        const abs = resolveAbs(raw);
        if (abs && !seen.has(abs) && !localSeen.has(abs) && !probedUrls.has(abs) && isProbeCand(abs)) { seen.add(abs); cands.push(abs); }
      };
      try {
        for (const el of document.querySelectorAll("[data-src],[data-file],[data-url],[data-hls],[data-stream]")) {
          for (const a of ["data-src", "data-file", "data-url", "data-hls", "data-stream"]) { const v = el.getAttribute(a); if (v) add(v); }
        }
        for (const s of document.querySelectorAll("script:not([src]),script[type*='json']")) {
          const t = s.textContent || "";
          if (!t || t.length > 500000) continue;
          extractUrls(t).forEach(add);
          unpackPacked(t).forEach((u) => extractUrls(u).forEach(add));
        }
      } catch (_) {}
      cands.sort((a, b) => (/master|playlist|m3u8|hls/i.test(a) ? 0 : 1) - (/master|playlist|m3u8|hls/i.test(b) ? 0 : 1));
      const slice = cands.slice(0, 12);
      for (let i = 0; i < slice.length; i += 3) await Promise.all(slice.slice(i, i + 3).map(probeCandidate));
    } finally { candidateScanRunning = false; }
  }

  // --- Overlay sweep (throttled & skipped on non-media pages) ---
  function sweepOverlays() {
    if (!shieldEnabled || !document.body) return;
    if (isTopFrame && !document.querySelector("video,iframe")) return;
    let blocked = 0;
    try {
      for (const el of document.querySelectorAll("div,a,span,ins,section")) {
        const prev = el.getAttribute("data-nesthub-shielded");
        if (prev && el.style.display === "none" && el.style.pointerEvents === "none") continue;
        if (isHijackOverlay(el)) {
          if (!prev) { el.setAttribute("data-nesthub-shielded", "1"); blocked++; }
          el.style.setProperty("pointer-events", "none", "important");
          el.style.setProperty("display", "none", "important");
        }
      }
    } catch (_) {}
    if (blocked > 0) reportPopup();
  }

  // --- 3. Page MAIN-world hook bootstrap (reuses sniffBytes & isHijackOverlay) ---
  function pageHook(cfg, sniffFn, overlayFn, readHeadFn, readFullFn) {
    if (window.__nhHooked) return;
    window.__nhHooked = true;
    window.__nhShield = cfg.shieldOn !== false;

    let allowOpenUntil = 0, allowNavUntil = 0, lastClickAt = 0, lastBlockAt = 0, fwdClick = false;
    const { isTopFrame: isTop, serverOrigin: srvOrig } = cfg;
    const emit = (t, detail) => { try { window.dispatchEvent(new CustomEvent(t, { detail })); } catch (_) {} };
    const emitUrl = (url, src, meta = null) => emit("__nh_url", { url: String(url || ""), src, meta });
    const emitM3u8 = (url, finalUrl, text) => { if (text?.trimStart().startsWith("#EXTM3U")) emit("__nh_m3u8", { url: String(url || ""), finalUrl: String(finalUrl || url || ""), text: String(text) }); };
    const emitPopup = () => { lastBlockAt = Date.now(); emit("__nh_popup", {}); };

    window.addEventListener("__nh_shield_set", (e) => { window.__nhShield = Boolean(e.detail); });
    window.addEventListener("__nh_allow_open", () => { allowOpenUntil = Date.now() + 1500; });

    const isPlayerEl = (t) => t?.nodeType === 1 && !t.closest?.("#ayush-hls-host") && (t.tagName === "VIDEO" || t.tagName === "IFRAME" || Boolean(t.closest?.("video,.jwplayer,.jw-wrapper,[class*='jw-'],.video-js,[class*='vjs-'],.plyr,.dplayer,[id*='player'],[class*='player']")));
    const hasMediaCtx = () => !isTop || Boolean(document.querySelector("video,.jwplayer,.video-js,.plyr,[id*='player']"));
    const hideEl = (el) => { try { el.setAttribute("data-nesthub-shielded", "1"); el.style.setProperty("pointer-events", "none", "important"); el.style.setProperty("display", "none", "important"); } catch (_) {} };
    const stubWin = { closed: false, opener: null, focus() {}, blur() {}, close() { this.closed = true; }, postMessage() {}, location: { href: "", assign() {}, replace() {} } };

    const shouldBlockOpen = (win, url, target, features) => {
      const u = String(url || "");
      if (!window.__nhShield || Date.now() < allowOpenUntil || (srvOrig && u.startsWith(srvOrig))) return false;
      if (win !== window) return true;
      const tLow = String(target || "").toLowerCase();
      return !isTop || Date.now() - lastClickAt < 4000 || Boolean(features && String(features).trim()) || (hasMediaCtx() && (!tLow || !["_self", "_parent", "_top"].includes(tLow)));
    };

    try {
      window.navigation?.addEventListener?.("navigate", (ev) => {
        if (!window.__nhShield || !ev?.cancelable) return;
        const dest = ev.destination?.url || "";
        if (!dest || (srvOrig && dest.startsWith(srvOrig))) return;
        let cross = false; try { cross = new URL(dest, location.href).origin !== location.origin; } catch (_) {}
        if (!cross || Date.now() < allowNavUntil) return;
        if (!isTop || Date.now() - lastClickAt < 4500 || Date.now() - lastBlockAt < 4500 || (hasMediaCtx() && ev.navigationType === "replace")) {
          ev.preventDefault();
          emitPopup();
        }
      });
    } catch (_) {}

    const patchRealm = (win) => {
      try { if (!win?.Object || win.__nhPatched) return; win.__nhPatched = true; } catch { return; }
      try {
        const oOpen = win.open;
        if (oOpen) {
          const gOpen = function (u, t, f) {
            if (shouldBlockOpen(win, u, t, f)) {
              emitPopup();
              const s = String(u || "");
              if (!("navigation" in window) && (s === "" || s === location.href || !isTop)) throw new Error("Popup blocked");
              return Object.create(stubWin);
            }
            return oOpen.apply(this, arguments);
          };
          try { win.open = gOpen; } catch (_) {}
          try { if (win.Window?.prototype) win.Window.prototype.open = gOpen; } catch (_) {}
        }
      } catch (_) {}
      try {
        const oAClick = win.HTMLAnchorElement?.prototype?.click;
        if (oAClick) win.HTMLAnchorElement.prototype.click = function () {
          if (window.__nhShield && !this.closest?.("#ayush-hls-host")) {
            const r = this.getBoundingClientRect ? this.getBoundingClientRect() : { width: 0, height: 0 };
            const tLow = String(this.target || "").toLowerCase();
            let cross = false; try { cross = Boolean(this.href && new URL(this.href, location.href).origin !== location.origin); } catch (_) {}
            if (win !== window || !this.isConnected || !r.width || !r.height || (((tLow && tLow !== "_self") || cross) && (!isTop || hasMediaCtx() || Date.now() - lastClickAt < 4000))) { emitPopup(); return; }
          }
          return oAClick.apply(this, arguments);
        };
      } catch (_) {}
      try {
        const oSub = win.HTMLFormElement?.prototype?.submit;
        if (oSub) win.HTMLFormElement.prototype.submit = function () {
          if (window.__nhShield) {
            const tLow = String(this.target || "").toLowerCase();
            if (win !== window || (tLow && tLow !== "_self" && (hasMediaCtx() || !isTop))) { emitPopup(); return; }
          }
          return oSub.apply(this, arguments);
        };
      } catch (_) {}
      try {
        const oDisp = win.EventTarget?.prototype?.dispatchEvent;
        if (oDisp) win.EventTarget.prototype.dispatchEvent = function (ev) {
          if (window.__nhShield && ev && !ev.isTrusted && /^(click|dblclick|mousedown|mouseup|pointerdown|pointerup|auxclick)$/i.test(ev.type || "")) {
            if (this?.tagName === "A") {
              const tLow = String(this.target || "").toLowerCase();
              if (win !== window || !this.isConnected || (tLow && tLow !== "_self")) { emitPopup(); return false; }
            } else if (win !== window) { emitPopup(); return false; }
          }
          return oDisp.apply(this, arguments);
        };
      } catch (_) {}
      try {
        const d = Object.getOwnPropertyDescriptor(win.HTMLIFrameElement.prototype, "contentWindow");
        if (d?.get && d.configurable) Object.defineProperty(win.HTMLIFrameElement.prototype, "contentWindow", {
          configurable: true, get() { const cw = d.get.call(this); if (cw) try { patchRealm(cw); } catch (_) {} return cw; },
        });
      } catch (_) {}
      const checkIframes = (n) => {
        if (!n || n.nodeType !== 1) return;
        const list = n.tagName === "IFRAME" ? [n] : (n.querySelectorAll ? n.querySelectorAll("iframe") : []);
        for (const f of list) {
          try { patchRealm(f.contentWindow); } catch (_) {}
          try { f.addEventListener("load", () => { try { patchRealm(f.contentWindow); } catch (_) {} }, true); } catch (_) {}
        }
      };
      for (const fn of ["appendChild", "insertBefore", "replaceChild"]) {
        const o = win.Node?.prototype?.[fn];
        if (o) try { win.Node.prototype[fn] = function () { const r = o.apply(this, arguments); checkIframes(arguments[0]); return r; }; } catch (_) {}
      }
      for (const fn of ["append", "prepend", "after", "before", "replaceWith"]) {
        const o = win.Element?.prototype?.[fn];
        if (o) try { win.Element.prototype[fn] = function () { const r = o.apply(this, arguments); for (let i = 0; i < arguments.length; i++) checkIframes(arguments[i]); return r; }; } catch (_) {}
      }
    };
    patchRealm(window);

    const peelAt = (cx, cy, first) => {
      let hid = 0, cur = first?.nodeType === 1 ? first : null;
      for (let i = 0; i < 4 && cur && cur !== document.body; i++, cur = cur.parentElement) if (overlayFn(cur)) { hideEl(cur); hid++; }
      if (typeof cx === "number" && typeof cy === "number" && document.elementFromPoint) {
        for (let step = 0; step < 8; step++) {
          const top = document.elementFromPoint(cx, cy);
          if (!top || top === document.body || top === document.documentElement) break;
          let hit = false;
          for (let j = 0, c2 = top; j < 4 && c2 && c2 !== document.body; j++, c2 = c2.parentElement) {
            if (overlayFn(c2)) { hideEl(c2); hid++; hit = true; break; }
          }
          if (!hit) break;
        }
      }
      return hid;
    };

    const guard = (ev) => {
      if ((fwdClick && !ev.isTrusted) || !window.__nhShield) return;
      if ((ev.composedPath?.() || []).some((n) => n?.id === "ayush-hls-host")) return;
      const tgt = ev.target;
      if (!ev.isTrusted && tgt?.closest?.("a[target]")) {
        const tLow = String(tgt.closest("a[target]").target || "").toLowerCase();
        if (tLow && tLow !== "_self") { ev.preventDefault(); ev.stopPropagation(); ev.stopImmediatePropagation(); emitPopup(); return; }
      }
      if (ev.isTrusted && tgt?.closest?.("a[href]")) {
        const a = tgt.closest("a[href]");
        if (!isPlayerEl(a) && !overlayFn(a) && ((a.innerText || "").trim().length > 2 || a.querySelector("img[src]"))) allowNavUntil = Date.now() + 2000;
      }
      if (isPlayerEl(tgt) || hasMediaCtx()) lastClickAt = Date.now();
      const cx = ev.clientX ?? ev.changedTouches?.[0]?.clientX;
      const cy = ev.clientY ?? ev.changedTouches?.[0]?.clientY;
      let hid = peelAt(cx, cy, tgt);
      if (!hid && hasMediaCtx() && tgt?.closest?.("a[target]")) {
        const a = tgt.closest("a[target]"), tLow = String(a.target || "").toLowerCase();
        if (tLow && tLow !== "_self" && !(a.innerText || "").trim() && !a.querySelector("img[src]")) { hideEl(a); hid++; }
      }
      if (hid > 0) {
        ev.preventDefault(); ev.stopPropagation(); ev.stopImmediatePropagation();
        emitPopup(); lastClickAt = Date.now();
        if ((ev.type === "click" || ev.type === "touchend") && typeof cx === "number" && typeof cy === "number") {
          const under = document.elementFromPoint(cx, cy);
          if (under && isPlayerEl(under)) {
            if (under.tagName === "VIDEO" && (!ev.detail || ev.detail <= 1)) { try { under.paused ? under.play() : under.pause(); } catch (_) {} }
            else { fwdClick = true; try { under.click(); } catch (_) {} finally { fwdClick = false; } }
          }
        }
      }
    };
    for (const ev of ["pointerdown", "mousedown", "pointerup", "mouseup", "touchstart", "touchend", "click", "dblclick", "auxclick"]) {
      window.addEventListener(ev, guard, true);
    }

    // Unified fetch & XHR sniffing (supports text, arraybuffer, HLS, MP4, fMP4, MPEG-TS)
    const isM3u8Meta = (u, ct) => /\.m3u8(\?|#|$)/i.test(u || "") || /mpegurl/i.test(ct || "");
    const oFetch = window.fetch;
    if (oFetch) {
      window.fetch = function (input) {
        const reqUrl = typeof input === "string" ? input : input?.url || "";
        if (reqUrl) emitUrl(reqUrl, "fetch");
        const p = oFetch.apply(this, arguments);
        p.then(async (res) => {
          if (!res?.ok) return;
          const finalUrl = res.url || reqUrl;
          const ct = res.headers?.get?.("content-type") || "";
          const cl = Number(res.headers?.get?.("content-length") || "0") || 0;
          if (/^(image|font)\//i.test(ct) || /text\/css|javascript|ecmascript/i.test(ct)) return;
          if (/^video\/(mp4|webm|quicktime|x-m4v)/i.test(ct) && (!cl || cl >= 65536)) {
            emitUrl(finalUrl, "fetch", { contentLength: cl, contentFormat: ct.split("/")[1].split(";")[0], detectedKind: "mp4", fromContentSniff: true });
            return;
          }
          if (isM3u8Meta(finalUrl, ct)) {
            emitUrl(finalUrl, "fetch", { contentLength: cl, detectedKind: "hls" });
            try { const txt = await res.clone().text(); if (txt.length < 2000000) emitM3u8(reqUrl || finalUrl, finalUrl, txt); } catch (_) {}
            return;
          }
          if (res.body?.getReader && (!cl || cl < 2500000 || /octet-stream/i.test(ct))) {
            try {
              const reader = res.clone().body.getReader();
              const { bytes, done } = await readHeadFn(reader, 256, 4096);
              const sniff = sniffFn(bytes, ct);
              if (sniff?.kind === "hls") {
                const txt = done ? new TextDecoder("utf-8", { fatal: false }).decode(bytes) : await readFullFn(reader, bytes, 1500000);
                if (txt.trimStart().startsWith("#EXTM3U")) { emitUrl(finalUrl || reqUrl, "fetch-sniff", { detectedKind: "hls", contentFormat: "hls" }); emitM3u8(reqUrl || finalUrl, finalUrl, txt); }
              } else {
                try { await reader.cancel(); } catch (_) {}
                if (sniff?.kind === "mp4" && (!cl || cl >= 65536)) emitUrl(finalUrl, "fetch-sniff", { detectedKind: "mp4", contentFormat: sniff.format, contentLength: cl, fromContentSniff: true });
              }
            } catch (_) {}
          }
        }).catch(() => {});
        return p;
      };
    }

    const oOpen = XMLHttpRequest.prototype.open, oSend = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (_m, url) {
      try { if (url) { this.__nhUrl = new URL(url, location.href).href; emitUrl(this.__nhUrl, "xhr"); } } catch (_) {}
      return oOpen.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function () {
      if (!this.__nhHooked) {
        this.__nhHooked = true;
        this.addEventListener("load", () => {
          try {
            if (this.status < 200 || this.status >= 300) return;
            const finalUrl = this.responseURL || this.__nhUrl || "";
            const ct = this.getResponseHeader?.("content-type") || "";
            const cl = Number(this.getResponseHeader?.("content-length") || "0") || 0;
            if ((!this.responseType || this.responseType === "text") && typeof this.responseText === "string") {
              if (isM3u8Meta(finalUrl, ct) || this.responseText.trimStart().startsWith("#EXTM3U")) {
                emitUrl(finalUrl, "xhr", { detectedKind: "hls", contentFormat: "hls" });
                emitM3u8(this.__nhUrl || finalUrl, finalUrl, this.responseText);
                return;
              }
            } else if (this.responseType === "arraybuffer" && this.response) {
              const sniff = sniffFn(new Uint8Array(this.response, 0, Math.min(this.response.byteLength, 4096)), ct);
              if (sniff?.kind === "hls") {
                const txt = new TextDecoder("utf-8", { fatal: false }).decode(this.response);
                if (txt.trimStart().startsWith("#EXTM3U")) { emitUrl(finalUrl, "xhr-ab", { detectedKind: "hls", contentFormat: "hls" }); emitM3u8(this.__nhUrl || finalUrl, finalUrl, txt); return; }
              } else if (sniff?.kind === "mp4" && (!cl || cl >= 65536)) {
                emitUrl(finalUrl, "xhr-ab", { detectedKind: "mp4", contentFormat: sniff.format, contentLength: cl || this.response.byteLength, fromContentSniff: true });
                return;
              }
            }
            if (/^video\/(mp4|webm|quicktime|x-m4v)/i.test(ct) && (!cl || cl >= 65536)) {
              emitUrl(finalUrl, "xhr", { detectedKind: "mp4", contentFormat: ct.split("/")[1].split(";")[0], contentLength: cl, fromContentSniff: true });
            }
          } catch (_) {}
        });
      }
      return oSend.apply(this, arguments);
    };
  }

  function injectPageHooks() {
    try {
      const s = document.createElement("script");
      const cfg = JSON.stringify({ shieldOn: shieldEnabled, serverOrigin: SERVER_ORIGIN, isTopFrame });
      s.textContent = `(${pageHook.toString()})(${cfg},${sniffBytes.toString()},${isHijackOverlay.toString()},${readStreamBytes.toString()},${readFullFromReader.toString()});`;
      (document.head || document.documentElement).appendChild(s);
      s.remove();
    } catch (_) {}
  }

  // --- 4. DOM/Perf scanner & detector lifecycle ---
  function observeVideo(v) {
    if (!v || v.__nhObs) return;
    v.__nhObs = true;
    const check = () => {
      if (!authToken) return;
      const d = v.currentSrc || v.src || v.getAttribute("src");
      if (d) { const k = classifyUrl(resolveAbs(d)); if (k) reportStream(d, "videoTag", k); }
      for (const s of v.querySelectorAll("source")) { const u = s.src || s.getAttribute("src"); if (u) reportStream(u, "sourceTag"); }
    };
    try {
      new MutationObserver(check).observe(v, { attributes: true, attributeFilter: ["src"], childList: true, subtree: true });
      v.addEventListener("loadedmetadata", check);
    } catch (_) {}
    check();
  }
  function scanFrame() {
    if (!authToken) return;
    if (shieldEnabled) sweepOverlays();
    const pageSlug = extractAbyssSlug(location.href);
    if (pageSlug) reportStream(`https://abyssplayer.com/?v=${pageSlug}`, "abyss-page", "abyss", { abyssSlug: pageSlug });
    try {
      for (const ifr of document.querySelectorAll("iframe")) {
        const slug = extractAbyssSlug(ifr.currentSrc || ifr.src || ifr.getAttribute("src") || "");
        if (slug) reportStream(`https://abyssplayer.com/?v=${slug}`, "abyss-iframe", "abyss", { abyssSlug: slug });
      }
      document.querySelectorAll("video").forEach(observeVideo);
      for (const s of document.querySelectorAll("video source,audio source")) { const u = s.src || s.getAttribute("src"); if (u) reportStream(u, "sourceTag"); }
      for (const a of document.querySelectorAll('a[href^="magnet:"],a[href*=".torrent"],a[href*=".metalink"],a[href*=".meta4"]')) {
        const href = a.getAttribute("href") || a.href;
        if (classifyUrl(resolveAbs(href)) === "torrent") reportStream(href, "link", "torrent", { contentFormat: /^magnet:/i.test(href) ? "magnet" : "torrent" });
      }
    } catch (_) {}
    try { for (const e of performance.getEntriesByType("resource")) reportStream(e.name, e.initiatorType || "perf"); } catch (_) {}
    scanInline();
  }
  function startBurst(ms = 20000) {
    if (!authToken) return;
    scanFrame();
    if (burstTimer) clearInterval(burstTimer);
    if (burstStopTimer) clearTimeout(burstStopTimer);
    burstTimer = setInterval(scanFrame, 1500);
    burstStopTimer = setTimeout(() => { if (burstTimer) clearInterval(burstTimer); burstTimer = null; }, ms);
  }
  const HOST_PROPS = [
    ["all", "initial"], ["position", "fixed"],
    ["top", "calc(12px + env(safe-area-inset-top, 0px))"],
    ["right", "calc(12px + env(safe-area-inset-right, 0px))"],
    ["bottom", "auto"], ["left", "auto"], ["z-index", "2147483647"],
    ["display", "block"], ["visibility", "visible"], ["opacity", "1"], ["pointer-events", "auto"],
    ["width", "auto"], ["height", "auto"], ["min-width", "0"], ["min-height", "0"],
    ["max-width", "none"], ["max-height", "none"], ["margin", "0"], ["padding", "0"], ["border", "0"],
    ["background", "transparent"], ["transform", "none"], ["filter", "none"],
    ["backdrop-filter", "none"], ["-webkit-backdrop-filter", "none"],
    ["clip-path", "none"], ["clip", "auto"], ["contain", "none"], ["overflow", "visible"],
    ["direction", "ltr"], ["color-scheme", "dark"],
    ["font-family", "-apple-system,BlinkMacSystemFont,'SF Pro Text','Segoe UI',sans-serif"],
    ["font-size", "13px"], ["line-height", "1.2"], ["-webkit-font-smoothing", "antialiased"],
  ];
  const HOST_CHECKS = [["position", "fixed"], ["display", "block"], ["visibility", "visible"], ["opacity", "1"], ["pointer-events", "auto"], ["bottom", "auto"], ["left", "auto"], ["z-index", "2147483647"], ["transform", "none"]];
  const UI_CSS = `
    :host{all:initial !important;position:fixed !important;top:calc(12px + env(safe-area-inset-top,0px)) !important;right:calc(12px + env(safe-area-inset-right,0px)) !important;bottom:auto !important;left:auto !important;z-index:2147483647 !important;display:block !important;visibility:visible !important;opacity:1 !important;pointer-events:auto !important;transform:none !important;filter:none !important;contain:none !important;overflow:visible !important;direction:ltr !important;color-scheme:dark !important;font-family:-apple-system,BlinkMacSystemFont,'SF Pro Text','Segoe UI',sans-serif !important}
    *{box-sizing:border-box}button,select{font-family:inherit;-webkit-tap-highlight-color:transparent}
    .pill{display:inline-flex;align-items:center;gap:7px;min-height:40px;padding:0 13px;border-radius:999px;background:rgba(18,24,33,.94);-webkit-backdrop-filter:blur(12px);backdrop-filter:blur(12px);color:#EDF2F7;border:1px solid #36465C;box-shadow:0 10px 28px rgba(0,0,0,.45);font-size:12.5px;font-weight:600;cursor:pointer;touch-action:manipulation;white-space:nowrap}
    .pill:hover{border-color:#2D9CDB}.pill.quiet{opacity:.9}.pill.quiet:hover{opacity:1}.pill.locked{border-color:rgba(224,159,62,.6);color:#FFE2B5}.pill-dot{width:8px;height:8px;border-radius:999px;background:#E09F3E}
    .pill-count{display:inline-flex;align-items:center;justify-content:center;min-width:20px;height:20px;padding:0 6px;border-radius:999px;background:#2D9CDB;color:#07131D;font-size:11px;font-weight:700;font-variant-numeric:tabular-nums}.pill-count.ok{background:#2EB872}
    .scrim{position:fixed;inset:0;background:rgba(7,10,15,.52);-webkit-backdrop-filter:blur(3px);backdrop-filter:blur(3px);z-index:1;overscroll-behavior:contain;touch-action:none}
    .panel{position:fixed;top:calc(12px + env(safe-area-inset-top,0px));right:calc(12px + env(safe-area-inset-right,0px));z-index:2;width:430px;max-width:calc(100vw - 24px - env(safe-area-inset-left,0px) - env(safe-area-inset-right,0px));max-height:min(calc(100dvh - 24px - env(safe-area-inset-top,0px) - env(safe-area-inset-bottom,0px)),720px);display:flex;flex-direction:column;background:#0B0F14;color:#EDF2F7;border:1px solid #263242;border-radius:14px;box-shadow:0 24px 60px rgba(0,0,0,.68);overflow:hidden;overscroll-behavior:contain}
    @media(max-width:520px){.panel{top:calc(10px + env(safe-area-inset-top,0px));left:calc(10px + env(safe-area-inset-left,0px));right:calc(10px + env(safe-area-inset-right,0px));width:auto;max-width:none;max-height:calc(100dvh - 20px - env(safe-area-inset-top,0px) - env(safe-area-inset-bottom,0px))}}
    .head,.foot{display:flex;align-items:center;justify-content:space-between;gap:10px;padding:10px 13px;background:#121821;flex-shrink:0}.head{border-bottom:1px solid #263242}.foot{border-top:1px solid #263242;padding:8px 13px}
    .brand{display:flex;align-items:center;gap:8px;min-width:0}.title{font-size:14px;font-weight:600}.sub,.mono{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;color:#6C7A8E}
    .row{display:flex;align-items:center;gap:6px;flex-wrap:wrap}.toolbar{display:flex;flex-direction:column;gap:6px;padding:8px 13px;background:#0E131A;border-bottom:1px solid #263242;flex-shrink:0}
    .tabs{display:inline-flex;align-items:center;gap:3px;padding:3px;border-radius:8px;background:#18202C;border:1px solid #263242;flex-wrap:wrap}
    .ftab,.tbtn,.mini{border:1px solid transparent;border-radius:6px;background:transparent;color:#9AA6B8;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;font-weight:600;cursor:pointer;padding:4px 8px}
    .ftab.active{background:#1E2937;color:#EDF2F7;border-color:#36465C}.tbtn,.mini{background:#18202C;border-color:#263242}.tbtn.blue{background:rgba(45,156,219,.16);border-color:rgba(45,156,219,.5);color:#8CCDEE}.tbtn.green{background:rgba(46,184,114,.15);border-color:rgba(46,184,114,.45);color:#6EE7B7}
    .link{background:none;border:0;padding:0;color:#8CCDEE;font:inherit;cursor:pointer;text-decoration:underline;font-size:10.5px}
    .body{flex:1 1 auto;min-height:0;padding:12px;overflow-y:auto;-webkit-overflow-scrolling:touch;overscroll-behavior:contain;touch-action:pan-y;display:flex;flex-direction:column;gap:10px}
    .btn,.ibtn{display:inline-flex;align-items:center;justify-content:center;gap:5px;border-radius:8px;cursor:pointer;text-decoration:none;white-space:nowrap;font-weight:600}
    .btn{height:36px;padding:0 11px;background:#2D9CDB;color:#07131D;border:1px solid transparent;font-size:12.5px;flex:1 1 auto}.btn.sec{background:#18202C;color:#EDF2F7;border-color:#263242}
    .ibtn{min-width:32px;min-height:32px;padding:0 8px;background:#18202C;color:#9AA6B8;border:1px solid #263242;font-size:12px}.ibtn:hover,.btn.sec:hover,.mini:hover{color:#EDF2F7;border-color:#36465C}
    .card{background:#121821;border:1px solid #263242;border-radius:10px;padding:11px;display:flex;flex-direction:column;gap:8px}.card.filt{opacity:.66;border-style:dashed}
    .badges{display:flex;align-items:center;gap:5px;min-width:0;flex:1 1 auto;flex-wrap:wrap}.tag{padding:2px 7px;border-radius:999px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10px;font-weight:600;background:rgba(45,156,219,.14);border:1px solid rgba(45,156,219,.4);color:#2D9CDB}
    .tag.g{background:#10291D;border-color:rgba(46,184,114,.4);color:#6EE7B7}.tag.a{background:rgba(168,85,247,.16);border-color:rgba(168,85,247,.48);color:#D8B4FE}.tag.w{background:rgba(224,159,62,.15);border-color:rgba(224,159,62,.45);color:#FCD34D}.tag.b{background:rgba(224,90,90,.16);border-color:rgba(224,90,90,.48);color:#FCA5A5}.tag.s{background:#18202C;border-color:#36465C;color:#CBD5E1}
    .stitle{font-size:13px;font-weight:700;overflow-wrap:anywhere}.surl{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;line-height:1.4;color:#CBD5E1;background:#18202C;border:1px solid #263242;border-radius:7px;padding:6px 8px;overflow-wrap:anywhere;word-break:break-all;user-select:all;-webkit-user-select:all}
    select{height:36px;padding:0 8px;border-radius:8px;background:#18202C;color:#EDF2F7;border:1px solid #36465C;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12px;font-weight:600}
    .vgrid{display:flex;flex-wrap:wrap;gap:5px}.vgrid:empty{display:none}.vbtn{padding:4px 9px;border-radius:7px;background:#18202C;color:#EDF2F7;border:1px solid #36465C;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;cursor:pointer}.vbtn.active{background:rgba(45,156,219,.2);border-color:#2D9CDB}
    .msg{font-size:11.5px;color:#9AA6B8}.msg:empty{display:none}.msg.ok{color:#2EB872}.msg.err{color:#FCA5A5}
    .empty,.note{padding:14px;text-align:center;color:#9AA6B8;background:#121821;border:1px dashed #263242;border-radius:10px;font-size:12.5px}.note{text-align:left;border-style:solid;background:#18202C}
    .dlg-bg{position:absolute;inset:0;z-index:20;background:rgba(7,10,15,.8);display:flex;align-items:center;justify-content:center;padding:14px}
    .dlg{width:100%;max-width:380px;background:#121821;border:1px solid #36465C;border-radius:12px;padding:13px;display:flex;flex-direction:column;gap:9px}
    .dlg-in{flex:1 1 auto;min-width:0;height:36px;padding:0 10px;border-radius:8px;background:#18202C;color:#EDF2F7;border:1px solid #36465C;font-size:13px;outline:none}.dlg-in:focus{border-color:#2D9CDB}
    .chip{padding:4px 7px;border-radius:6px;background:#18202C;border:1px solid #263242;color:#CBD5E1;font-size:11px;cursor:pointer;max-width:100%;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
    .wg{color:#8CCDEE;font-size:12px;text-decoration:none;font-weight:500}.wg:hover{text-decoration:underline}
  `;

  function getMount() {
    const fs = document.fullscreenElement || document.webkitFullscreenElement;
    return fs && fs.nodeType === 1 && !/^(VIDEO|AUDIO|IFRAME|IMG|CANVAS|INPUT|SELECT|TEXTAREA|SVG)$/i.test(fs.tagName) ? fs : (document.documentElement || document.body);
  }

  function startDetector() {
    if (detectorStarted || !authToken) return;
    detectorStarted = true;
    injectPageHooks();
    window.addEventListener("__nh_url", (ev) => { const d = ev.detail; if (d?.url) reportStream(d.url, d.src || "net", d.meta?.detectedKind || null, d.meta); });
    window.addEventListener("__nh_m3u8", (ev) => {
      const d = ev.detail; if (!d?.url || !d.text) return;
      const abs = resolveAbs(d.url); if (!abs) return;
      reportStream(abs, "manifest", "hls", { contentFormat: "hls" });
      cacheManifest(abs, resolveAbs(d.finalUrl) || abs, d.text, location.href);
    });
    window.addEventListener("__nh_popup", reportPopup);
    try {
      if ("PerformanceObserver" in window) {
        new PerformanceObserver((list) => { for (const e of list.getEntries()) reportStream(e.name, e.initiatorType || "perf"); }).observe({ entryTypes: ["resource"] });
      }
    } catch (_) {}
    const onReady = () => {
      try {
        new MutationObserver((muts) => {
          let added = false;
          for (const m of muts) for (const n of m.addedNodes) {
            if (n?.nodeType !== 1) continue;
            added = true;
            if (n.tagName === "VIDEO") observeVideo(n);
            else n.querySelectorAll?.("video").forEach(observeVideo);
          }
          if (added && shieldEnabled) sweepOverlays();
        }).observe(document.documentElement, { childList: true, subtree: true });
      } catch (_) {}
      startBurst(20000);
      setInterval(() => { if (shieldEnabled) sweepOverlays(); }, 2000);
    };
    window.addEventListener("touchend", () => setTimeout(() => {
      startBurst(15000);
      if (!isTopFrame) try { window.top.postMessage({ action: MSG.TOUCH }, "*"); } catch (_) {}
    }, 120), { passive: true, capture: true });
    if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", onReady, { once: true });
    else onReady();
  }

  // --- Cross-frame message bridge ---
  async function browserFetchM3u8(url) {
    for (const creds of ["include", "omit"]) {
      try {
        const r = await fetchTimeout(url, { credentials: creds, mode: "cors" }, 8000);
        if (r.ok) { const text = await r.text(); if (text.trimStart().startsWith("#EXTM3U")) return { finalUrl: r.url || url, text }; }
      } catch (_) {}
    }
    return null;
  }
  window.addEventListener("message", async (ev) => {
    const d = ev.data;
    if (!d?.action) return;
    if (isTopFrame) {
      if (d.action === MSG.FOUND && d.entry?.url && authToken) {
        const e = d.entry, ex = detected.get(e.url);
        if (!ex) { e.title = bestTitle(e); detected.set(e.url, e); if (e.kind !== "torrent") scheduleInspect(e); scheduleRender(); }
        else {
          if (e.fileSize && !ex.fileSize) ex.fileSize = e.fileSize;
          if (!ex.customName && (!ex.title || isGenericTitle(ex.title))) ex.title = bestTitle(ex);
        }
      } else if (d.action === MSG.MANIFEST && d.manifest?.url && d.manifest.text && authToken) {
        manifestCache.set(d.manifest.url, d.manifest);
        if (d.manifest.finalUrl) manifestCache.set(d.manifest.finalUrl, d.manifest);
      } else if (d.action === MSG.POPUP) { popupsBlockedCount++; updateHeaderStats(); }
      else if (d.action === MSG.TOUCH && authToken) startBurst(15000);
      else if (d.action === MSG.FETCH_RES && d.reqId) { const cb = pendingFetches.get(d.reqId); if (cb) { pendingFetches.delete(d.reqId); cb(d.payload || null); } }
    } else if (authToken) {
      if (d.action === MSG.TOUCH) startBurst(15000);
      else if (d.action === MSG.SHIELD) { shieldEnabled = Boolean(d.enabled); window.dispatchEvent(new CustomEvent("__nh_shield_set", { detail: shieldEnabled })); }
      else if (d.action === MSG.FETCH_REQ && d.reqId && d.url && (!d.targetFrameId || d.targetFrameId === FRAME_ID) && localSeen.has(d.url)) {
        try { window.top.postMessage({ action: MSG.FETCH_RES, reqId: d.reqId, payload: await browserFetchM3u8(d.url) }, "*"); } catch (_) {}
      }
    }
  });

  if (authToken) startDetector();
  if (!hasSyncGm || !authToken) {
    const [t, sh, sm] = await Promise.all([gmGet(TOKEN_KEY, ""), gmGet(SHIELD_KEY, true), gmGet(SMART_KEY, true)]);
    authToken = String(t || ""); shieldEnabled = sh !== false; smartFilterEnabled = sm !== false;
    window.dispatchEvent(new CustomEvent("__nh_shield_set", { detail: shieldEnabled }));
    if (authToken && !detectorStarted) startDetector();
  }
  if (!isTopFrame) return;

  // --- 5. Inspect & smart health filter (unified across HLS / MP4 / Abyss / BT) ---
  const reqHeaders = (item) => {
    const ref = item.pageSrc || location.href, orig = item.origin || originOf(ref);
    return orig ? { Referer: ref, Origin: orig, "User-Agent": navigator.userAgent } : { Referer: ref, "User-Agent": navigator.userAgent };
  };
  async function apiCall(path, method = "GET", body = null) {
    const token = await gmGet(TOKEN_KEY, "");
    if (!token) throw new Error("NOT_LOGGED_IN");
    const res = await gmReq({
      method, url: `${SERVER_ORIGIN}${path}`,
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${token}` },
      data: body ? JSON.stringify(body) : undefined, timeout: 30000,
    });
    if (res.status === 401) { await gmDel(TOKEN_KEY); authToken = ""; renderUi(); throw new Error("NOT_LOGGED_IN"); }
    let parsed = {}; try { parsed = JSON.parse(res.responseText || "{}"); } catch (_) {}
    if (res.status < 200 || res.status >= 300) throw new Error(parsed.error || `HTTP ${res.status}`);
    return parsed;
  }
  function parseM3u8(baseUrl, text) {
    const lines = String(text || "").split(/\r?\n/).map((l) => l.trim());
    if (text.includes("#EXT-X-STREAM-INF")) {
      const variants = [];
      for (let i = 0; i < lines.length; i++) {
        if (!lines[i].startsWith("#EXT-X-STREAM-INF:")) continue;
        const a = lines[i].slice(18);
        const bw = Number(a.match(/BANDWIDTH=(\d+)/)?.[1] || 0);
        const resolution = a.match(/RESOLUTION=(\d+x\d+)/i)?.[1] || null;
        const codecs = a.match(/CODECS="([^"]+)"/i)?.[1] || null;
        const next = lines.slice(i + 1).find((x) => x && !x.startsWith("#"));
        if (next) {
          try {
            const kbps = Math.round(bw / 1000);
            variants.push({ url: new URL(next, baseUrl).href, bandwidth: bw, resolution, codecs, label: resolution && kbps ? `${resolution} (${kbps} kbps)` : (resolution || (kbps ? `${kbps} kbps` : "Stream")), estimated_bytes: null });
          } catch (_) {}
        }
      }
      variants.sort((a, b) => (b.bandwidth || 0) - (a.bandwidth || 0));
      return { kind: "master", variants, segment_count: null, duration_secs: null, encrypted: false, is_live: false };
    }
    let segs = 0, dur = 0, brSum = 0, encrypted = false, ended = false;
    for (const l of lines) {
      if (l.startsWith("#EXTINF:")) { segs++; const d = parseFloat(l.slice(8).split(",")[0]); if (Number.isFinite(d)) dur += d; }
      else if (l.startsWith("#EXT-X-BYTERANGE:")) { const n = parseInt(l.slice(17).split("@")[0], 10); if (n > 0) brSum += n; }
      else if (l.startsWith("#EXT-X-KEY:") && !l.includes("METHOD=NONE")) encrypted = true;
      else if (l === "#EXT-X-ENDLIST") ended = true;
    }
    return { kind: "media", variants: [], segment_count: segs, duration_secs: dur, estimated_bytes: brSum > 0 ? brSum : null, encrypted, is_live: !ended };
  }
  async function probeSegHealth(plUrl, text, encrypted, headers) {
    const segs = [];
    for (const raw of String(text || "").split(/\r?\n/)) { const l = raw.trim(); if (l && !l.startsWith("#")) try { segs.push(new URL(l, plUrl).href); } catch (_) {} }
    if (!segs.length) return null;
    const idxs = [...new Set([0, 1, 2, Math.floor(segs.length / 4), Math.floor(segs.length / 2)].filter((i) => i < segs.length))];
    let probed = 0, healthy = 0, broken = 0, fmt = null; const sizes = [];
    await Promise.all(idxs.map(async (i) => {
      const u = segs[i]; let st = 0, bytes = new Uint8Array(0), rep = 0;
      try {
        const r = await fetchTimeout(u, { method: "GET", mode: "cors", headers: originOf(u) === location.origin ? { Range: "bytes=0-4095" } : undefined }, 7000);
        st = r.status;
        if (r.ok && r.body?.getReader) {
          rep = parseHdrSize(`content-range: ${r.headers.get("content-range") || ""}\ncontent-length: ${r.headers.get("content-length") || ""}`);
          const rd = r.body.getReader(); bytes = (await readStreamBytes(rd, 2048, 4096)).bytes; try { await rd.cancel(); } catch (_) {}
        }
      } catch {
        const gm = await gmReq({ method: "GET", url: u, headers: { ...headers, Range: "bytes=0-4095" }, responseType: "arraybuffer", timeout: 8000 }).catch(() => null);
        if (gm) { st = gm.status; if (st >= 200 && st < 300) { bytes = gm.response ? new Uint8Array(gm.response) : new Uint8Array(0); rep = parseHdrSize(gm.responseHeaders); } }
      }
      if (!st) return;
      probed++;
      if (st < 200 || st >= 300) { broken++; return; }
      const sn = sniffBytes(bytes), sz = rep || bytes.length;
      if ((sn && ["image", "html", "json"].includes(sn.kind)) || sz <= 256 || (!encrypted && bytes.length <= 256)) broken++;
      else { healthy++; fmt = encrypted ? "hls-aes128" : (sn?.format || fmt); if (sz > 256) sizes.push(sz); }
    }));
    if (!probed) return null;
    const status = (healthy === 0 || broken * 3 >= probed) ? "broken" : (broken > 0 ? "degraded" : "healthy");
    return {
      estimated_bytes: sizes.length ? Math.round((sizes.reduce((a, b) => a + b, 0) / sizes.length) * segs.length) : null,
      content_format: fmt, health_status: status,
      health_note: status === "broken" ? `${broken}/${probed} segments broken` : (status === "degraded" ? `${healthy}/${probed} healthy, ${broken} broken` : `${healthy}/${probed} segments verified (browser)`),
      segments_probed: probed, segments_healthy: healthy, segments_broken: broken,
    };
  }
  function reqIframeFetch(item) {
    return new Promise((resolve) => {
      if (!item.frameId || item.frameId === FRAME_ID) return resolve(null);
      const id = `f_${Date.now()}_${Math.random().toString(36).slice(2)}`;
      const t = setTimeout(() => { pendingFetches.delete(id); resolve(null); }, 4000);
      pendingFetches.set(id, (p) => { clearTimeout(t); resolve(p); });
      for (let i = 0; i < window.frames.length; i++) try { window.frames[i].postMessage({ action: MSG.FETCH_REQ, reqId: id, url: item.url, targetFrameId: item.frameId }, "*"); } catch (_) {}
    });
  }
  async function fetchManifestClient(url, item) {
    const c = manifestCache.get(url); if (c?.text) return c;
    const fromFr = url === item.url ? await reqIframeFetch(item) : null;
    if (fromFr?.text) { manifestCache.set(url, fromFr); return fromFr; }
    const fromTop = await browserFetchM3u8(url);
    if (fromTop?.text) { manifestCache.set(url, fromTop); return fromTop; }
    const gm = await gmReq({ method: "GET", url, headers: reqHeaders(item), timeout: 15000 }).catch(() => null);
    if (gm?.status >= 200 && gm.status < 300 && gm.responseText?.trimStart().startsWith("#EXTM3U")) {
      const p = { text: gm.responseText, finalUrl: gm.finalUrl || url }; manifestCache.set(url, p); return p;
    }
    return null;
  }
  async function gmHeadSize(url, headers) {
    const r = await gmReq({ method: "HEAD", url, headers, timeout: 10000 }).catch(() => null);
    return r?.status >= 200 && r.status < 300 ? (parseHdrSize(r.responseHeaders) || null) : null;
  }

  async function inspectItem(item) {
    if (!item || !authToken) return;
    item.probing = true;
    try {
      if (item.kind === "abyss") {
        try {
          const data = await apiCall("/api/abyss/inspect", "POST", { url: item.url, referer: item.pageSrc || location.href });
          if (data?.sources?.length) {
            item.abyssSlug = data.slug || item.abyssSlug;
            item.variants = data.sources.map((s) => ({ url: data.player_url || item.url, quality: s.label, bandwidth: 0, resolution: s.label, codecs: s.codec || "h264", label: s.label, estimated_bytes: s.size || null }));
            if (item.selectedVariantIdx == null) item.selectedVariantIdx = 0;
            item.fileSize = data.sources[0].size || item.fileSize;
            item.contentFormat = "abyss";
            item.inspectMeta = { kind: "abyss", estimated_bytes: data.sources[0].size || null, content_format: "abyss", health_status: "healthy", health_note: `Abyss ready · ${data.sources.length} qualities`, suggested_name: data.title || null };
            if (!item.customName && data.title) item.title = cleanTitle(data.title).slice(0, 120);
          }
        } catch (err) {
          if (err.message === "NOT_LOGGED_IN") throw err;
          item.inspectMeta = { ...(item.inspectMeta || {}), kind: "abyss", health_status: "broken", health_note: `Abyss inspect failed: ${err.message}` };
        }
        return;
      }
      if (item.kind === "mp4") {
        let size = item.fileSize || null, fmt = item.contentFormat || null, hStatus = null, hNote = null, sName = item.inspectMeta?.suggested_name || null, errMsg = "";
        try {
          const info = await apiCall("/api/inspect", "POST", { url: item.url, headers: reqHeaders(item) });
          size = info.estimated_bytes || size; fmt = info.content_format || fmt; hStatus = info.health_status || null; hNote = info.health_note || null; sName = info.suggested_name || sName;
        } catch (err) { if (err.message === "NOT_LOGGED_IN") throw err; errMsg = err.message; }
        if (!size) size = await gmHeadSize(item.url, reqHeaders(item));
        if (!hStatus && errMsg && !size) { hStatus = "broken"; hNote = `Server probe failed: ${errMsg}`; }
        else if (!hNote && errMsg) hNote = `Server probe: ${errMsg}`;
        if (size) item.fileSize = size;
        item.contentFormat = fmt || item.contentFormat;
        item.inspectMeta = { ...(item.inspectMeta || {}), kind: "direct", estimated_bytes: size, content_format: fmt || item.contentFormat, health_status: hStatus, health_note: hNote, suggested_name: sName };
        if (!item.customName) item.title = bestTitle(item);
        return;
      }
      // HLS
      let info = null, errMsg = "";
      try { info = await apiCall("/api/inspect", "POST", { url: item.url, headers: reqHeaders(item) }); }
      catch (err) {
        if (err.message === "NOT_LOGGED_IN") throw err;
        errMsg = err.message;
        const m = await fetchManifestClient(item.url, item);
        if (m?.text) {
          info = parseM3u8(m.finalUrl || item.url, m.text);
          const nm = manifestTitle(m.text) || titleFromUrl(m.finalUrl || item.url, true); if (nm) info.suggested_name = nm;
          if (info.kind === "media" && !info.is_live) Object.assign(info, await probeSegHealth(m.finalUrl || item.url, m.text, info.encrypted, reqHeaders(item)) || {});
        }
      }
      if (!info) return;
      if (info.kind === "master" && info.variants?.length && (!info.duration_secs || !info.health_status)) {
        const u0 = info.variants[0].url;
        let sub = manifestCache.get(u0)?.text ? parseM3u8(manifestCache.get(u0).finalUrl || u0, manifestCache.get(u0).text) : null;
        if (!sub?.health_status) {
          sub = await apiCall("/api/inspect", "POST", { url: u0, headers: reqHeaders(item) }).catch(async () => {
            const cm = await fetchManifestClient(u0, item); if (!cm?.text) return null;
            const p = parseM3u8(cm.finalUrl || u0, cm.text);
            return Object.assign(p, await probeSegHealth(cm.finalUrl || u0, cm.text, p.encrypted, reqHeaders(item)) || {});
          });
        }
        if (sub?.kind === "media") {
          for (const k of ["segment_count", "duration_secs", "segments_probed", "segments_healthy", "segments_broken"]) info[k] = info[k] ?? sub[k];
          info.encrypted = info.encrypted || Boolean(sub.encrypted); info.is_live = Boolean(sub.is_live);
          for (const k of ["content_format", "health_status", "health_note"]) info[k] = info[k] || sub[k];
          if (info.duration_secs > 0 && !info.is_live) {
            for (const v of info.variants) if (!v.estimated_bytes && v.bandwidth > 0) v.estimated_bytes = Math.round((v.bandwidth * info.duration_secs) / 8);
            info.estimated_bytes = info.estimated_bytes || info.variants[0].estimated_bytes;
          } else if (!info.variants[0].estimated_bytes && sub.estimated_bytes) info.variants[0].estimated_bytes = sub.estimated_bytes;
        }
      }
      if (errMsg && info.health_status !== "broken") info.health_note = `${info.health_note ? info.health_note + " · " : ""}Server probe got ${errMsg} (IP-locked?)`;
      item.inspectMeta = {
        kind: info.kind, segment_count: info.segment_count || null, duration_secs: info.duration_secs || null,
        estimated_bytes: info.estimated_bytes || null, encrypted: Boolean(info.encrypted), is_live: Boolean(info.is_live),
        content_format: info.content_format || item.contentFormat || "hls", health_status: info.health_status || null,
        health_note: info.health_note || null, segments_probed: info.segments_probed ?? null,
        segments_healthy: info.segments_healthy ?? null, segments_broken: info.segments_broken ?? null,
        suggested_name: info.suggested_name || item.inspectMeta?.suggested_name || null,
      };
      if (info.kind === "master" && info.variants?.length) { item.variants = info.variants; if (item.selectedVariantIdx == null) item.selectedVariantIdx = 0; }
      else if (info.estimated_bytes) item.fileSize = info.estimated_bytes;
      if (!item.customName) item.title = bestTitle(item);
    } catch (_) {}
    finally { item.probing = false; if (panelOpen) scheduleRender(); }
  }
  function drainInspect() {
    while (inspectWorkers < 2 && inspectQueue.length) {
      const it = inspectQueue.shift(); if (!it || it.dismissed) continue;
      inspectWorkers++; inspectItem(it).finally(() => { inspectWorkers--; drainInspect(); });
    }
  }
  function scheduleInspect(item) {
    if (!item?.url || autoInspectDone.has(item.url) || !authToken) return;
    autoInspectDone.add(item.url); inspectQueue.push(item); drainInspect();
  }
  function smartBucket(item) {
    const m = item.inspectMeta || {}, sz = item.fileSize || m.estimated_bytes || 0, low = item.url.toLowerCase();
    if (m.health_status === "broken") return { filtered: true, reason: m.health_note || "Broken", tier: 3 };
    if (item.kind === "mp4" && sz > 0 && sz < 2 * 1024 * 1024) return { filtered: true, reason: `Small preview (${fmtBytes(sz)})`, tier: 2 };
    if (item.kind === "mp4" && /(heat[-_]?preview|thumb|poster|teaser|trailer)/i.test(low) && (!sz || sz < 10 * 1024 * 1024)) return { filtered: true, reason: "Preview clip", tier: 2 };
    if (item.kind === "hls" && m.duration_secs > 0 && m.duration_secs < 15 && !m.is_live) return { filtered: true, reason: `Short clip (${Math.round(m.duration_secs)}s)`, tier: 2 };
    return { filtered: false, reason: m.health_note || "", tier: m.health_status === "healthy" ? 0 : 1 };
  }
  function itemBytes(item) {
    let best = Number(item?.fileSize || 0) || Number(item?.inspectMeta?.estimated_bytes || 0) || 0;
    if (Array.isArray(item?.variants)) for (const v of item.variants) best = Math.max(best, Number(v?.estimated_bytes || 0) || 0);
    return best;
  }
  function orderedItems() {
    return [...detected.values()].filter((x) => !x.dismissed).sort((a, b) => {
      if (smartFilterEnabled) {
        const ba = smartBucket(a), bb = smartBucket(b);
        if (ba.filtered !== bb.filtered) return ba.filtered ? 1 : -1;
        if (ba.filtered && ba.tier !== bb.tier) return ba.tier - bb.tier;
      }
      const sa = itemBytes(a), sb = itemBytes(b); if (sa !== sb) return sb - sa;
      if (smartFilterEnabled) { const ta = smartBucket(a).tier, tb = smartBucket(b).tier; if (ta !== tb) return ta - tb; }
      const rank = { abyss: 0, hls: 1, mp4: 2, torrent: 3 };
      return ((rank[a.kind] ?? 9) - (rank[b.kind] ?? 9)) || (a.seenAt - b.seenAt);
    });
  }

  // --- 6. Fixed top-right Shadow DOM UI (persistent <style>, zero flicker) ---
  function enforceHost(el, force = false) {
    if (!el || mutGuard) return;
    let dirty = force || el.hidden || el.hasAttribute("hidden") || el.hasAttribute("inert");
    if (!dirty) {
      const top = el.style.getPropertyValue("top"), right = el.style.getPropertyValue("right");
      if (!top.includes("12px") || el.style.getPropertyPriority("top") !== "important" || !right.includes("12px") || el.style.getPropertyPriority("right") !== "important") dirty = true;
    }
    if (!dirty) for (const [k, v] of HOST_CHECKS) if (el.style.getPropertyValue(k) !== v || el.style.getPropertyPriority(k) !== "important") { dirty = true; break; }
    if (!dirty) return;
    mutGuard = true;
    try {
      el.hidden = false; el.removeAttribute("hidden"); el.removeAttribute("inert");
      for (const [k, v] of HOST_PROPS) el.style.setProperty(k, v, "important");
      styleObs?.takeRecords();
    } finally { mutGuard = false; }
  }
  function mountHost() {
    const target = getMount(); if (!target || !hostEl) return;
    if (hostEl.parentNode !== target) {
      mutGuard = true;
      try { target.appendChild(hostEl); mountObs?.takeRecords(); } catch (_) {} finally { mutGuard = false; }
    }
    if (observedTarget !== target && typeof MutationObserver !== "undefined") {
      try { mountObs?.disconnect(); } catch (_) {}
      observedTarget = target;
      mountObs = new MutationObserver(() => { if (!mutGuard && hostEl) mountHost(); });
      try { mountObs.observe(target, { childList: true }); } catch (_) {}
    }
    enforceHost(hostEl);
  }
  function ensureUi() {
    if (!getMount()) return;
    if (!hostEl) {
      hostEl = document.createElement("div");
      hostEl.id = "ayush-hls-host";
      shadow = hostEl.attachShadow({ mode: "open" });
      const st = document.createElement("style"); st.textContent = UI_CSS;
      rootEl = document.createElement("div");
      shadow.appendChild(st); shadow.appendChild(rootEl);
      enforceHost(hostEl, true);
      if (typeof MutationObserver !== "undefined") {
        styleObs = new MutationObserver(() => { if (!mutGuard && hostEl) enforceHost(hostEl, false); });
        try { styleObs.observe(hostEl, { attributes: true, attributeFilter: ["style", "class", "hidden", "inert"] }); } catch (_) {}
      }
    }
    mountHost();
    if (!guardsBound) {
      guardsBound = true;
      const tick = () => { if (!hostEl) { ensureUi(); renderUi(); } else { mountHost(); if (!rootEl?.firstChild) renderUi(); } };
      for (const ev of ["pageshow", "load", "resize"]) window.addEventListener(ev, tick, { passive: true });
      document.addEventListener("fullscreenchange", tick);
      document.addEventListener("webkitfullscreenchange", tick);
      setInterval(tick, 1500);
      window.addEventListener("keydown", (e) => {
        if (e.key !== "Escape") return;
        if (nameDialogState) { e.preventDefault(); e.stopPropagation(); nameDialogState = null; renderUi(); }
        else if (panelOpen) { panelOpen = false; renderUi(); }
      });
    }
  }
  function openSafe(url) { try { window.dispatchEvent(new CustomEvent("__nh_allow_open")); } catch (_) {} window.open(url, "_blank"); }
  function updateHeaderStats() {
    if (!rootEl) return;
    const sh = rootEl.querySelector("#shieldBtn"); if (sh) sh.textContent = `Shield${popupsBlockedCount ? ` (${popupsBlockedCount})` : ""}`;
    const meta = rootEl.querySelector("#statsMeta"); if (meta) meta.textContent = `${popupsBlockedCount} popups · ${adBlockedCount} ads blocked`;
    if (!panelOpen) scheduleRender();
  }
  function scheduleRender() {
    if (nameDialogState && panelOpen && rootEl?.querySelector("#nameDlgIn")) return;
    if (renderQueued) return;
    renderQueued = true;
    requestAnimationFrame(() => { renderQueued = false; renderUi(); });
  }

  function renderUi() {
    ensureUi();
    if (!rootEl) return;
    const prevScroll = rootEl.querySelector(".body")?.scrollTop || 0;
    const all = orderedItems();
    const visible = smartFilterEnabled && !showFilteredItems ? all.filter((x) => !smartBucket(x).filtered) : all;
    const filteredCount = smartFilterEnabled ? all.length - all.filter((x) => !smartBucket(x).filtered).length : 0;
    const counts = { all: visible.length, hls: 0, mp4: 0, abyss: 0, torrent: 0 };
    for (const x of visible) counts[x.kind] = (counts[x.kind] || 0) + 1;
    const list = streamFilter === "all" ? visible : visible.filter((x) => x.kind === streamFilter);
    const healthyCount = all.filter((x) => smartBucket(x).tier === 0).length;

    if (!panelOpen) {
      if (!authToken) {
        rootEl.innerHTML = `<button class="pill locked" id="toggleBtn" type="button"><span class="pill-dot"></span><span>HLS Sign In</span></button>`;
      } else {
        const q = counts.all === 0 && !document.querySelector("video,iframe") ? " quiet" : "";
        const badge = counts.all > 0 ? `<span class="pill-count${healthyCount ? " ok" : ""}">${counts.all}</span>` : "";
        rootEl.innerHTML = `<button class="pill${q}" id="toggleBtn" type="button"><span>HLS</span>${badge}</button>`;
      }
      rootEl.querySelector("#toggleBtn").onclick = (e) => { e.stopPropagation(); panelOpen = true; renderUi(); };
      return;
    }

    const closePanel = () => { nameDialogState = null; panelOpen = false; renderUi(); };
    if (!authToken) {
      rootEl.innerHTML = `<div class="scrim" id="scrim"></div><div class="panel" role="dialog"><div class="head"><div class="brand"><div class="title">NestHub</div><div class="sub">${esc(parsedServer.host)}</div></div><button class="ibtn" id="closeBtn" type="button">&times;</button></div><div class="body"><div class="note">Sign in at <strong>${esc(parsedServer.host)}/login</strong> to enable stream detection and popup shield.</div><div class="row"><button class="btn" id="loginBtn" type="button">Open Sign In</button><button class="btn sec" id="recheckBtn" type="button">I Logged In</button></div></div><div class="foot"><a class="wg" href="${SERVER_ORIGIN}" target="_blank" rel="noopener">Open NestHub Dashboard</a></div></div>`;
      rootEl.querySelector("#scrim").onclick = closePanel;
      rootEl.querySelector("#closeBtn").onclick = closePanel;
      rootEl.querySelector("#loginBtn").onclick = () => openSafe(`${SERVER_ORIGIN}/login`);
      rootEl.querySelector("#recheckBtn").onclick = async () => { authToken = String(await gmGet(TOKEN_KEY, "") || ""); if (authToken) { startDetector(); startBurst(15000); } renderUi(); };
      return;
    }

    const cards = list.map((item, idx) => {
      const sb = smartBucket(item), m = item.inspectMeta || {}, sz = item.fileSize || m.estimated_bytes;
      const selV = Array.isArray(item.variants) && item.selectedVariantIdx != null ? item.variants[item.selectedVariantIdx] : null;
      const tagCls = item.kind === "abyss" ? "a" : (item.kind === "mp4" || item.kind === "torrent" ? "g" : "");
      const extLabel = item.kind === "abyss" ? "ABYSS" : item.kind === "torrent" ? (/^magnet:/i.test(item.url) ? "MAGNET" : "TORRENT") : item.kind === "hls" ? (/\.m3u8(\?|#|$)/i.test(item.url) ? ".M3U8" : "HLS") : (m.content_format || "VIDEO").toUpperCase();
      const hPill = m.health_status === "healthy" ? `<span class="tag g">${m.segments_probed ? `${m.segments_healthy}/${m.segments_probed} OK` : "OK"}</span>`
        : m.health_status === "degraded" ? `<span class="tag w">${m.segments_healthy}/${m.segments_probed} OK</span>`
        : m.health_status === "broken" ? `<span class="tag b">BROKEN</span>`
        : sb.filtered ? `<span class="tag w">${esc(sb.reason)}</span>`
        : item.probing ? `<span class="tag s">Probing...</span>` : "";
      const vHtml = Array.isArray(item.variants) && item.variants.length
        ? item.variants.map((v, vi) => `<button class="vbtn${item.selectedVariantIdx === vi ? " active" : ""}" type="button" data-i="${idx}" data-v="${vi}">${esc(v.resolution || v.label)}${v.estimated_bytes ? ` · ~${esc(fmtBytes(v.estimated_bytes))}` : ""}</button>`).join("") : "";
      const cVal = item.selectedConns || "8";
      const connOpts = (item.kind === "abyss" ? [2, 4, 8, 12, 16] : [4, 8, 16, 32]).map((n) => `<option value="${n}"${String(n) === cVal ? " selected" : ""}>${n}x</option>`).join("");
      const dlText = selV?.estimated_bytes ? `Download (~${fmtBytes(selV.estimated_bytes)})` : selV ? `Download (${selV.resolution || selV.label})` : sz ? `Download (${fmtBytes(sz)})` : "Download";
      const controls = item.kind === "torrent"
        ? `<div class="row"><button class="btn" type="button" data-aria2="${idx}">Send to Aria2</button><a class="btn sec" href="${SERVER_ORIGIN}/ariang/" target="_blank" rel="noopener">Aria2 UI</a></div>`
        : `<div class="row"><select id="conn_${idx}">${connOpts}</select><button class="btn sec" type="button" data-insp="${idx}">${item.kind === "mp4" ? "Size" : "Qualities"}</button><button class="btn" type="button" data-dl="${idx}" id="dl_${idx}">${esc(dlText)}</button></div>`;
      const statusTxt = item.infoMsg || m.health_note || (sb.filtered ? sb.reason : "");
      const statusCls = item.infoErr || m.health_status === "broken" ? "err" : (item.infoOk || m.health_status === "healthy" ? "ok" : "");
      return `<div class="card${sb.filtered ? " filt" : ""}">
        <div class="row" style="justify-content:space-between">
          <div class="badges"><span class="tag ${tagCls}">${esc(extLabel)}</span>${hPill}${sz ? `<span class="tag s">~${esc(fmtBytes(sz))}</span>` : ""}<span class="mono">${esc(item.source)}</span></div>
          <div class="row">${item.kind === "torrent" ? "" : `<button class="mini" type="button" data-ren="${idx}">Rename</button>`}<button class="mini" type="button" data-cp="${idx}">Copy</button><button class="mini" type="button" data-rm="${idx}">&times;</button></div>
        </div>
        <div class="stitle">${esc(bestTitle(item, selV?.url || item.url))}</div>
        <div class="surl">${esc(item.url)}</div>
        ${controls}
        <div class="vgrid" id="var_${idx}">${vHtml}</div>
        <div class="msg ${statusCls}" id="msg_${idx}">${esc(statusTxt)}</div>
      </div>`;
    }).join("");

    const dlgHtml = nameDialogState ? `<div class="dlg-bg" id="dlgBg"><form class="dlg" id="dlgForm">
      <div class="row" style="justify-content:space-between"><strong>${nameDialogState.renameOnly ? "Set Video Name" : "Name & Send Download"}</strong><button class="ibtn" type="button" id="dlgX">&times;</button></div>
      <div class="mono" style="color:#8CCDEE">${esc(nameDialogState.metaLine)}</div>
      <div class="row"><input class="dlg-in" id="nameDlgIn" type="text" maxlength="120" value="${esc(nameDialogState.draftName)}" autocomplete="off" spellcheck="false" /><span class="mono">.mp4</span></div>
      ${nameDialogState.candidates.length > 1 ? `<div class="row">${nameDialogState.candidates.map((c, i) => `<button class="chip" type="button" data-pick="${i}">${esc(c.source)}: ${esc(c.name)}</button>`).join("")}</div>` : ""}
      <div class="msg err" id="dlgErr">${esc(nameDialogState.errMsg || "")}</div>
      <div class="row"><button class="btn sec" type="button" id="dlgCancel">Cancel</button><button class="btn" type="submit">${nameDialogState.renameOnly ? "Save" : "Start Download"}</button></div>
    </form></div>` : "";

    const emptyTxt = !all.length ? 'No streams detected yet. Start playback and tap <strong>Scan</strong>.'
      : (filteredCount && !showFilteredItems ? `All ${filteredCount} item(s) filtered. Tap <strong>Show hidden</strong>.` : `No ${streamFilter.toUpperCase()} items match this filter.`);
    const extraTabs = (counts.abyss ? `<button class="ftab${streamFilter === "abyss" ? " active" : ""}" data-f="abyss" type="button">Abyss (${counts.abyss})</button>` : "") +
      (counts.torrent ? `<button class="ftab${streamFilter === "torrent" ? " active" : ""}" data-f="torrent" type="button">BT (${counts.torrent})</button>` : "");

    rootEl.innerHTML = `<div class="scrim" id="scrim"></div>
      <div class="panel" id="panel" role="dialog">
        ${dlgHtml}
        <div class="head"><div class="brand"><div><div class="title">NestHub</div><div class="sub">${esc(parsedServer.host)} · ${counts.all} active</div></div></div>
          <div class="row"><button class="ibtn" id="scanBtn" type="button">Scan</button><button class="ibtn" id="dashBtn" type="button">UI</button><button class="ibtn" id="closeBtn" type="button">&times;</button></div>
        </div>
        <div class="toolbar">
          <div class="row" style="justify-content:space-between">
            <div class="tabs">
              <button class="ftab${streamFilter === "all" ? " active" : ""}" data-f="all" type="button">All (${counts.all})</button>
              <button class="ftab${streamFilter === "hls" ? " active" : ""}" data-f="hls" type="button">HLS (${counts.hls})</button>
              <button class="ftab${streamFilter === "mp4" ? " active" : ""}" data-f="mp4" type="button">Video (${counts.mp4})</button>
              ${extraTabs}
            </div>
            <div class="row">
              <button class="tbtn${smartFilterEnabled ? " blue" : ""}" id="smartBtn" type="button">Smart ${smartFilterEnabled ? "ON" : "OFF"}</button>
              <button class="tbtn${shieldEnabled ? " green" : ""}" id="shieldBtn" type="button">Shield${popupsBlockedCount ? ` (${popupsBlockedCount})` : ""}</button>
            </div>
          </div>
          <div class="row mono" style="justify-content:space-between">
            <span id="statsMeta">${popupsBlockedCount} popups · ${adBlockedCount} ads blocked</span>
            ${filteredCount ? `<button class="link" id="hidBtn" type="button">${showFilteredItems ? `Hide filtered (${filteredCount})` : `Show hidden (${filteredCount})`}</button>` : ""}
          </div>
        </div>
        <div class="body">${cards || `<div class="empty">${emptyTxt}</div>`}</div>
        <div class="foot"><a class="wg" href="${SERVER_ORIGIN}" target="_blank" rel="noopener">Open NestHub Dashboard</a></div>
      </div>`;

    const scrim = rootEl.querySelector("#scrim"), panel = rootEl.querySelector("#panel"), body = panel?.querySelector(".body");
    if (body && prevScroll > 0) body.scrollTop = prevScroll;
    scrim.onclick = closePanel;
    scrim.addEventListener("touchmove", (e) => { e.preventDefault(); e.stopPropagation(); }, { passive: false });
    panel.onclick = (e) => e.stopPropagation();
    rootEl.querySelector("#closeBtn").onclick = closePanel;
    rootEl.querySelector("#dashBtn").onclick = () => openSafe(SERVER_ORIGIN);
    rootEl.querySelector("#scanBtn").onclick = () => {
      probedUrls.clear(); startBurst(15000);
      for (let i = 0; i < window.frames.length; i++) try { window.frames[i].postMessage({ action: MSG.TOUCH }, "*"); } catch (_) {}
    };
    rootEl.querySelector("#smartBtn").onclick = async () => { smartFilterEnabled = !smartFilterEnabled; await gmSet(SMART_KEY, smartFilterEnabled); renderUi(); };
    rootEl.querySelector("#shieldBtn").onclick = async () => {
      shieldEnabled = !shieldEnabled; await gmSet(SHIELD_KEY, shieldEnabled);
      window.dispatchEvent(new CustomEvent("__nh_shield_set", { detail: shieldEnabled }));
      for (let i = 0; i < window.frames.length; i++) try { window.frames[i].postMessage({ action: MSG.SHIELD, enabled: shieldEnabled }, "*"); } catch (_) {}
      if (shieldEnabled) sweepOverlays();
      renderUi();
    };
    const hidBtn = rootEl.querySelector("#hidBtn"); if (hidBtn) hidBtn.onclick = () => { showFilteredItems = !showFilteredItems; renderUi(); };
    rootEl.querySelectorAll("[data-f]").forEach((b) => { b.onclick = () => { streamFilter = b.dataset.f || "all"; renderUi(); }; });
    rootEl.querySelectorAll("[data-cp]").forEach((b) => {
      b.onclick = async () => {
        const it = list[Number(b.dataset.cp)]; if (!it) return;
        const u = (it.variants && it.selectedVariantIdx != null && it.variants[it.selectedVariantIdx]?.url) || it.url;
        try { await navigator.clipboard.writeText(u); b.textContent = "Copied"; setTimeout(() => { b.textContent = "Copy"; }, 1200); } catch (_) {}
      };
    });
    rootEl.querySelectorAll("[data-rm]").forEach((b) => { b.onclick = () => { const it = list[Number(b.dataset.rm)]; if (it) { it.dismissed = true; renderUi(); } }; });
    list.forEach((it, idx) => { const s = rootEl.querySelector(`#conn_${idx}`); if (s) s.onchange = () => { it.selectedConns = s.value; }; });
    rootEl.querySelectorAll("[data-v]").forEach((b) => {
      b.onclick = () => {
        const idx = Number(b.dataset.i), vi = Number(b.dataset.v), it = list[idx], v = it?.variants?.[vi]; if (!v) return;
        it.selectedVariantIdx = vi;
        it.infoOk = true; it.infoErr = false;
        it.infoMsg = [v.resolution || v.label, v.estimated_bytes ? `~${fmtBytes(v.estimated_bytes)}` : "", "ready"].filter(Boolean).join(" · ");
        renderUi();
      };
    });

    const queueDl = async (item, targetUrl, idx, mode, filename) => {
      const conns = Number(rootEl.querySelector(`#conn_${idx}`)?.value || item.selectedConns) || 8;
      const cleanName = cleanTitle(filename || bestTitle(item, targetUrl)).slice(0, 120) || "video";
      const selV = item.variants && item.selectedVariantIdx != null ? item.variants[item.selectedVariantIdx] : null;
      const msg = rootEl.querySelector(`#msg_${idx}`);
      item.infoErr = false; item.infoOk = false; item.infoMsg = `Queueing "${cleanName}"...`;
      if (msg) { msg.className = "msg"; msg.textContent = item.infoMsg; }
      try {
        const payload = { url: targetUrl, filename: cleanName, mode, connections: conns, headers: reqHeaders(item) };
        if (item.kind === "abyss") { payload.mode = "abyss"; payload.abyss = { slug: item.abyssSlug || extractAbyssSlug(targetUrl) || undefined, quality: selV?.quality || selV?.label || "best" }; }
        await apiCall("/api/downloads", "POST", payload);
        item.infoOk = true; item.infoMsg = `Queued "${cleanName}"!`;
      } catch (e) { item.infoErr = true; item.infoMsg = e.message === "NOT_LOGGED_IN" ? "Login expired" : `Error: ${e.message}`; }
      const m2 = rootEl.querySelector(`#msg_${idx}`);
      if (m2) { m2.className = `msg ${item.infoErr ? "err" : "ok"}`; m2.textContent = item.infoMsg; }
    };
    const openDlg = (item, idx, renameOnly = false) => {
      if (!item) return;
      const selV = item.variants && item.selectedVariantIdx != null ? item.variants[item.selectedVariantIdx] : null;
      const targetUrl = selV ? selV.url : item.url;
      const conns = Number(rootEl.querySelector(`#conn_${idx}`)?.value || item.selectedConns) || 8;
      nameDialogState = {
        itemUrl: item.url, idx, targetUrl, mode: item.kind === "abyss" ? "abyss" : (selV ? "parallel" : "auto"),
        renameOnly, candidates: nameCandidates(item, targetUrl), draftName: bestTitle(item, targetUrl), errMsg: "",
        metaLine: [selV?.resolution || item.kind.toUpperCase(), (selV?.estimated_bytes || item.fileSize) ? `~${fmtBytes(selV?.estimated_bytes || item.fileSize)}` : "", `${conns}x`].filter(Boolean).join(" · "),
      };
      renderUi();
    };
    rootEl.querySelectorAll("[data-ren]").forEach((b) => { b.onclick = () => openDlg(list[Number(b.dataset.ren)], Number(b.dataset.ren), true); });
    rootEl.querySelectorAll("[data-dl]").forEach((b) => { b.onclick = () => openDlg(list[Number(b.dataset.dl)], Number(b.dataset.dl), false); });
    rootEl.querySelectorAll("[data-aria2]").forEach((b) => {
      b.onclick = async () => {
        const idx = Number(b.dataset.aria2), it = list[idx]; if (!it) return;
        b.disabled = true; it.infoMsg = "Sending to Aria2..."; it.infoErr = false; it.infoOk = false; renderUi();
        try { const d = await apiCall("/api/aria2/add", "POST", { urls: [it.url], seed_time: 0, headers: /^magnet:/i.test(it.url) ? null : reqHeaders(it) }); it.infoOk = true; it.infoMsg = `Sent to Aria2 (${d.gid || "OK"})`; }
        catch (e) { it.infoErr = true; it.infoMsg = `Error: ${e.message}`; }
        finally { b.disabled = false; renderUi(); }
      };
    });
    rootEl.querySelectorAll("[data-insp]").forEach((b) => {
      b.onclick = async () => {
        const idx = Number(b.dataset.insp), it = list[idx]; if (!it) return;
        it.infoMsg = "Inspecting..."; it.infoErr = false; it.infoOk = false; renderUi();
        await inspectItem(it);
        const m = it.inspectMeta || {};
        it.infoOk = m.health_status !== "broken"; it.infoErr = m.health_status === "broken";
        it.infoMsg = [it.variants?.length ? `${it.variants.length} qualities` : "", m.segment_count ? `${m.segment_count} segs` : "", m.duration_secs ? fmtDur(m.duration_secs) : "", m.health_note || ""].filter(Boolean).join(" · ") || "Checked";
        renderUi();
      };
    });
    if (nameDialogState) {
      const bg = rootEl.querySelector("#dlgBg"), form = rootEl.querySelector("#dlgForm"), inp = rootEl.querySelector("#nameDlgIn"), err = rootEl.querySelector("#dlgErr");
      const close = () => { nameDialogState = null; renderUi(); };
      bg.onclick = (e) => { e.stopPropagation(); if (e.target === bg) close(); };
      rootEl.querySelector("#dlgX").onclick = close;
      rootEl.querySelector("#dlgCancel").onclick = close;
      for (const ev of ["click", "mousedown", "pointerdown", "touchstart", "keydown", "keyup", "keypress"]) form.addEventListener(ev, (e) => e.stopPropagation());
      rootEl.querySelectorAll("[data-pick]").forEach((c) => {
        c.onclick = (e) => { e.preventDefault(); const n = nameDialogState.candidates[Number(c.dataset.pick)]?.name; if (n && inp) { inp.value = n; nameDialogState.draftName = n; inp.focus(); } };
      });
      form.onsubmit = (e) => {
        e.preventDefault(); e.stopPropagation();
        const st = nameDialogState, val = cleanTitle(inp?.value || st.draftName);
        if (!val) { st.errMsg = "Enter a file name."; if (err) err.textContent = st.errMsg; inp?.focus(); return; }
        const it = detected.get(st.itemUrl);
        if (it) { it.customName = val.slice(0, 120); it.title = it.customName; }
        nameDialogState = null; renderUi();
        if (!st.renameOnly && it) {
          const curList = streamFilter === "all"
            ? (smartFilterEnabled && !showFilteredItems ? orderedItems().filter((x) => !smartBucket(x).filtered) : orderedItems())
            : (smartFilterEnabled && !showFilteredItems ? orderedItems().filter((x) => !smartBucket(x).filtered) : orderedItems()).filter((x) => x.kind === streamFilter);
          queueDl(it, st.targetUrl, curList.indexOf(it) >= 0 ? curList.indexOf(it) : st.idx, st.mode, val);
        }
      };
      inp?.addEventListener("input", () => { if (nameDialogState) nameDialogState.draftName = inp.value; if (err) err.textContent = ""; });
      requestAnimationFrame(() => { inp?.focus(); inp?.select(); });
    }
  }

  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", renderUi, { once: true });
  else renderUi();
})();
