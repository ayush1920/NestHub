// ==UserScript==
// @name         NestHub HLS Grabber
// @namespace    http://127.0.0.1:8090/
// @version      0.1.0
// @description  Auto-detect m3u8/mp4 streams (including iframes & lazy players) once logged into your local NestHub instance, filter ads by extension, inspect quality variants & file sizes, and send multi-connection downloads.
// @match        *://*/*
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
  const SERVER_ORIGIN = String(
    (await GM.getValue("nesthub_server_origin", DEFAULT_SERVER_ORIGIN)) || DEFAULT_SERVER_ORIGIN
  ).replace(/\/+$/, "");
  const TOKEN_KEY = "nesthub_auth_token";
  const MSG_FOUND = "__nesthub_hls_frame_found__";
  const MSG_MANIFEST = "__nesthub_hls_frame_manifest__";
  const MSG_TOUCH = "__nesthub_hls_touchend__";
  const MSG_FETCH_REQ = "__nesthub_hls_fetch_req__";
  const MSG_FETCH_RES = "__nesthub_hls_fetch_res__";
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

  // 2. Auth gate: do not autodetect or send streams until logged in
  let authToken = await GM.getValue(TOKEN_KEY, "");
  let detectorStarted = false;
  const detectedUrls = new Map(); // url -> { url, kind, source, pageSrc, origin, frameId, title, seenAt, selectedConns, variants, selectedVariantIdx, inspectMeta, fileSize, dismissed, infoMsg }
  const localDetectedHere = new Set();
  const manifestCache = new Map(); // url -> { text, finalUrl, pageSrc }
  const pendingFetchCallbacks = new Map();
  let adBlockedCount = 0;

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

  function resolveAbsUrl(raw) {
    if (!raw || typeof raw !== "string") return "";
    const trimmed = raw.trim();
    if (!trimmed || trimmed.startsWith("blob:") || trimmed.startsWith("data:")) return "";
    try {
      const abs = new URL(trimmed, location.href).href;
      if (abs === location.href) return "";
      if (!abs.startsWith("http://") && !abs.startsWith("https://")) return "";
      return abs;
    } catch (_) {
      return "";
    }
  }

  function classifyMediaUrl(absUrl) {
    if (!absUrl) return null;
    if (/\.m3u8(\?|#|$)/i.test(absUrl) || /\/playlist\.m3u8/i.test(absUrl) || /format=m3u8/i.test(absUrl)) {
      return "hls";
    }
    if (/\.mp4(\?|#|$)/i.test(absUrl)) {
      return "mp4";
    }
    return null;
  }

  function getBestTitle() {
    try {
      if (window.top && window.top.document && window.top.document.title) {
        return window.top.document.title;
      }
    } catch (_) {}
    return document.title || "video";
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

  function reportStream(rawUrl, source, forcedKind = null) {
    if (!authToken) return;
    const abs = resolveAbsUrl(rawUrl);
    if (!abs) return;
    const kind = forcedKind || classifyMediaUrl(abs);
    if (!kind) return;
    if (isLikelyAdUrl(abs)) {
      if (isTopFrame) adBlockedCount++;
      return;
    }

    localDetectedHere.add(abs);
    const entry = {
      url: abs,
      kind,
      source: isTopFrame ? source : `iframe:${source}`,
      pageSrc: location.href,
      origin: deriveOrigin(location.href),
      frameId: FRAME_ID,
      title: getBestTitle(),
      seenAt: Date.now(),
      selectedConns: "8",
      variants: null,
      selectedVariantIdx: null,
      inspectMeta: null,
      fileSize: null,
      dismissed: false,
      infoMsg: "",
    };

    if (isTopFrame) {
      if (!detectedUrls.has(abs)) {
        detectedUrls.set(abs, entry);
        renderUi();
      }
    } else {
      try {
        window.top.postMessage({ action: MSG_FOUND, entry }, "*");
      } catch (_) {}
    }
  }

  // Page-context hooks: capture fetch/XHR URLs AND response #EXTM3U playlists passively
  function injectPageHooks() {
    try {
      const s = document.createElement("script");
      s.textContent = `(() => {
        if (window.__nesthubHlsHooked) return;
        window.__nesthubHlsHooked = true;
        const emit = (u, src) => {
          try { window.dispatchEvent(new CustomEvent("__nesthub_hls_url", { detail: { url: String(u || ""), src } })); } catch {}
        };
        const emitManifest = (u, finalUrl, text) => {
          try {
            if (text && text.trimStart().startsWith("#EXTM3U")) {
              window.dispatchEvent(new CustomEvent("__nesthub_hls_manifest", {
                detail: { url: String(u || ""), finalUrl: String(finalUrl || u || ""), text: String(text) }
              }));
            }
          } catch {}
        };
        const looksM3u8 = (u, ct) =>
          /\.m3u8(\?|#|$)/i.test(u || "") || /mpegurl|x-mpegurl/i.test(ct || "");

        const origFetch = window.fetch;
        if (origFetch) {
          window.fetch = function(input) {
            let reqUrl = "";
            try {
              reqUrl = typeof input === "string" ? input : (input && input.url) || "";
              if (reqUrl) emit(reqUrl, "fetch");
            } catch {}
            const p = origFetch.apply(this, arguments);
            try {
              p.then((res) => {
                if (!res || !res.ok) return;
                const finalUrl = res.url || reqUrl;
                const ct = res.headers && res.headers.get ? res.headers.get("content-type") : "";
                if (looksM3u8(finalUrl, ct)) {
                  if (finalUrl) emit(finalUrl, "fetch");
                  res.clone().text().then((txt) => {
                    if (txt && txt.length < 2000000) emitManifest(reqUrl || finalUrl, finalUrl, txt);
                  }).catch(() => {});
                }
              }).catch(() => {});
            } catch {}
            return p;
          };
        }

        const origOpen = XMLHttpRequest.prototype.open;
        const origSend = XMLHttpRequest.prototype.send;
        XMLHttpRequest.prototype.open = function(method, url) {
          try {
            if (url) {
              const abs = new URL(url, location.href).href;
              this.__nesthubUrl = abs;
              emit(abs, "xhr");
            }
          } catch {}
          return origOpen.apply(this, arguments);
        };
        XMLHttpRequest.prototype.send = function() {
          try {
            if (!this.__nesthubLoadHooked) {
              this.__nesthubLoadHooked = true;
              this.addEventListener("load", () => {
                try {
                  if (this.status < 200 || this.status >= 300) return;
                  if (this.responseType && this.responseType !== "text") return;
                  const finalUrl = this.responseURL || this.__nesthubUrl || "";
                  const ct = this.getResponseHeader ? (this.getResponseHeader("content-type") || "") : "";
                  if (looksM3u8(finalUrl, ct) || (typeof this.responseText === "string" && this.responseText.trimStart().startsWith("#EXTM3U"))) {
                    if (finalUrl) emit(finalUrl, "xhr");
                    emitManifest(this.__nesthubUrl || finalUrl, finalUrl, this.responseText);
                  }
                } catch {}
              });
            }
          } catch {}
          return origSend.apply(this, arguments);
        };

        const origCreateElement = document.createElement;
        document.createElement = function(tag) {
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
            } catch {}
          }
          return el;
        };
        document.createElement.toString = () => "function () { [native code] }";
      })();`;
      (document.head || document.documentElement).appendChild(s);
      s.remove();
    } catch (_) {}
  }

  function observeVideoElement(videoEl) {
    if (!videoEl || videoEl.__nesthubObserved) return;
    videoEl.__nesthubObserved = true;

    const inspectVideo = () => {
      if (!authToken) return;
      const direct = videoEl.currentSrc || videoEl.src || videoEl.getAttribute("src");
      if (direct) {
        const k = classifyMediaUrl(resolveAbsUrl(direct)) || "hls";
        if (/\.m3u8|\.mp4/i.test(direct)) reportStream(direct, "videoTag", k);
      }
      videoEl.querySelectorAll("source").forEach((srcEl) => {
        const s = srcEl.src || srcEl.getAttribute("src");
        if (s && /\.m3u8|\.mp4/i.test(s)) reportStream(s, "sourceTag");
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
    try {
      document.querySelectorAll("video").forEach(observeVideoElement);
      document.querySelectorAll("video source, audio source").forEach((el) => {
        const s = el.src || el.getAttribute("src");
        if (s) reportStream(s, "sourceTag");
      });
    } catch (_) {}
    try {
      performance.getEntriesByType("resource").forEach((entry) => {
        reportStream(entry.name, entry.initiatorType || "perf");
      });
    } catch (_) {}
  }

  let burstTimer = null;
  let burstStopTimer = null;
  function startBurstScan(durationMs = 20000) {
    if (!authToken) return;
    scanFrame();
    if (burstTimer) clearInterval(burstTimer);
    if (burstStopTimer) clearTimeout(burstStopTimer);
    burstTimer = setInterval(scanFrame, 1000);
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

  function startDetector() {
    if (detectorStarted || !authToken) return;
    detectorStarted = true;

    injectPageHooks();
    window.addEventListener("__nesthub_hls_url", (ev) => {
      if (ev.detail && ev.detail.url) {
        reportStream(ev.detail.url, ev.detail.src || "net");
      }
    });
    window.addEventListener("__nesthub_hls_manifest", (ev) => {
      if (ev.detail && ev.detail.url && ev.detail.text) {
        const abs = resolveAbsUrl(ev.detail.url);
        const absFinal = resolveAbsUrl(ev.detail.finalUrl || ev.detail.url) || abs;
        if (abs) {
          reportStream(abs, "manifest", "hls");
          cacheManifest(abs, absFinal, ev.detail.text, location.href);
        }
      }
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
          for (const m of mutations) {
            for (const node of m.addedNodes) {
              if (node && node.nodeType === 1) {
                if (node.tagName === "VIDEO") observeVideoElement(node);
                else if (node.querySelectorAll) node.querySelectorAll("video").forEach(observeVideoElement);
              }
            }
          }
        }).observe(document.documentElement, { childList: true, subtree: true });
      } catch (_) {}

      startBurstScan(20000);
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
      true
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
        if (e.url && !detectedUrls.has(e.url)) {
          detectedUrls.set(e.url, e);
          renderUi();
        }
      } else if (ev.data.action === MSG_MANIFEST && ev.data.manifest && authToken) {
        const m = ev.data.manifest;
        if (m.url && m.text) {
          manifestCache.set(m.url, m);
          if (m.finalUrl && m.finalUrl !== m.url) manifestCache.set(m.finalUrl, m);
        }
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

  // 3. Top-frame floating Shadow-DOM UI
  if (!isTopFrame) return;

  let panelOpen = false;
  let streamFilter = "all"; // "all" | "hls" | "mp4"
  let hostEl = null;
  let shadow = null;

  function ensureUi() {
    if (hostEl || !document.body) return;
    hostEl = document.createElement("div");
    hostEl.id = "nesthub-hls-host";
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
    if (info.duration_secs && info.duration_secs > 0 && info.variants.every((v) => !v.bandwidth || v.estimated_bytes)) {
      return info;
    }
    try {
      const firstUrl = info.variants[0].url;
      let subParsed = null;
      const subCached = manifestCache.get(firstUrl);
      if (subCached && subCached.text) {
        subParsed = parseM3u8ClientSide(subCached.finalUrl || firstUrl, subCached.text);
      } else {
        try {
          subParsed = await apiCall("/api/inspect", "POST", {
            url: firstUrl,
            headers: buildUpstreamHeaders(item),
          });
        } catch (_) {
          const clientSub = await fetchManifestTextClientSide(firstUrl, item);
          if (clientSub && clientSub.text) {
            subParsed = parseM3u8ClientSide(clientSub.finalUrl || firstUrl, clientSub.text);
          }
        }
      }
      if (subParsed && subParsed.kind === "media") {
        info.segment_count = info.segment_count ?? subParsed.segment_count;
        info.duration_secs = info.duration_secs ?? subParsed.duration_secs;
        info.encrypted = info.encrypted || Boolean(subParsed.encrypted);
        info.is_live = Boolean(subParsed.is_live);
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
      return parseM3u8ClientSide(res.finalUrl || item.url, res.text);
    }
    return null;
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

  function orderedStreams() {
    return [...detectedUrls.values()]
      .filter((item) => !item.dismissed)
      .sort((a, b) => {
        const aManifest = manifestCache.has(a.url) ? 1 : 0;
        const bManifest = manifestCache.has(b.url) ? 1 : 0;
        if (aManifest !== bManifest) return bManifest - aManifest;
        if (a.kind !== b.kind) return a.kind === "hls" ? -1 : 1;
        return a.seenAt - b.seenAt;
      });
  }

  function renderUi() {
    ensureUi();
    if (!shadow) return;

    const allStreams = orderedStreams();
    const allCount = allStreams.length;
    const hlsCount = allStreams.filter((x) => x.kind === "hls").length;
    const mp4Count = allStreams.filter((x) => x.kind === "mp4").length;
    const list = streamFilter === "all"
      ? allStreams
      : allStreams.filter((x) => x.kind === streamFilter);
    const count = allCount;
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

    const style = `<style>
      *{box-sizing:border-box}
      button,select{font-family:inherit;-webkit-tap-highlight-color:transparent}
      .pill{display:inline-flex;align-items:center;gap:7px;min-height:42px;padding:0 14px;border-radius:999px;background:rgba(18,24,33,.92);-webkit-backdrop-filter:blur(12px);backdrop-filter:blur(12px);color:#EDF2F7;border:1px solid #36465C;box-shadow:0 10px 28px rgba(0,0,0,.45);font-size:12.5px;font-weight:600;cursor:pointer;touch-action:none;transition:transform .15s ease,border-color .15s ease,opacity .15s ease}
      .pill.quiet{opacity:.78}
      .pill.quiet:hover{opacity:1}
      .pill:hover{border-color:#2D9CDB}
      .pill:active{transform:scale(.97)}
      .pill-count{display:inline-flex;align-items:center;justify-content:center;min-width:20px;height:20px;padding:0 6px;border-radius:999px;background:#2D9CDB;color:#07131D;font-size:11px;font-weight:700;font-variant-numeric:tabular-nums}
      .pill.locked{border-color:rgba(224,159,62,.6);color:#FFE2B5}
      .pill.locked .pill-dot{width:8px;height:8px;border-radius:999px;background:#E09F3E}
      .scrim{position:fixed;inset:0;background:rgba(7,10,15,.52);-webkit-backdrop-filter:blur(3px);backdrop-filter:blur(3px);z-index:1;animation:fadeIn .14s ease-out}
      .panel{position:fixed;bottom:calc(16px + env(safe-area-inset-bottom,0px));right:16px;z-index:2;width:410px;max-width:calc(100vw - 24px);max-height:min(82dvh,700px);display:flex;flex-direction:column;background:#0B0F14;color:#EDF2F7;border:1px solid #263242;border-radius:14px;box-shadow:0 24px 60px rgba(0,0,0,.68);overflow:hidden;animation:slideUp .16s ease-out}
      @media(max-width:520px){.panel{left:10px;right:10px;width:auto;max-width:none;bottom:calc(10px + env(safe-area-inset-bottom,0px));max-height:82dvh}}
      @keyframes fadeIn{from{opacity:0}to{opacity:1}}
      @keyframes slideUp{from{opacity:0;transform:translateY(8px)}to{opacity:1;transform:translateY(0)}}
      .head{display:flex;align-items:center;justify-content:space-between;gap:10px;padding:11px 13px;background:#121821;border-bottom:1px solid #263242;flex-shrink:0}
      .head-brand{display:flex;align-items:center;gap:9px;min-width:0}
      .head-title{font-size:14px;font-weight:600;letter-spacing:-.01em;color:#EDF2F7;white-space:nowrap}
      .head-sub{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;color:#6C7A8E}
      .head-actions{display:flex;align-items:center;gap:6px;flex-shrink:0}
      .toolbar{display:flex;align-items:center;justify-content:space-between;gap:8px;padding:8px 13px;background:#0E131A;border-bottom:1px solid #263242;flex-shrink:0;flex-wrap:wrap}
      .filter-tabs{display:inline-flex;align-items:center;gap:4px;padding:3px;border-radius:8px;background:#18202C;border:1px solid #263242}
      .ftab{min-height:28px;padding:0 10px;border:0;border-radius:6px;background:transparent;color:#9AA6B8;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11.5px;font-weight:500;cursor:pointer;transition:all .15s ease}
      .ftab:hover{color:#EDF2F7}
      .ftab.active{background:#1E2937;color:#EDF2F7;box-shadow:inset 0 0 0 1px #36465C}
      .toolbar-meta{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;color:#6C7A8E}
      .body{padding:12px;overflow-y:auto;-webkit-overflow-scrolling:touch;display:flex;flex-direction:column;gap:10px}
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
      .card-top{display:flex;align-items:center;justify-content:space-between;gap:8px}
      .card-mini-actions{display:inline-flex;align-items:center;gap:5px;flex-shrink:0}
      .badges{display:flex;align-items:center;gap:6px;min-width:0;flex:1 1 auto}
      .tag{display:inline-flex;align-items:center;padding:2px 8px;border-radius:999px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:10.5px;font-weight:600;letter-spacing:.03em;background:rgba(45,156,219,.14);border:1px solid rgba(45,156,219,.4);color:#2D9CDB;flex-shrink:0}
      .tag.mp4{background:#10291D;border-color:rgba(46,184,114,.38);color:#2EB872}
      .tag.size{background:#18202C;border-color:#36465C;color:#CBD5E1}
      .src-tag{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;color:#6C7A8E;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
      .stream-host{font-size:13px;font-weight:600;color:#EDF2F7;overflow-wrap:anywhere;word-break:break-word}
      .stream-url{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:11px;line-height:1.45;color:#CBD5E1;background:#18202C;border:1px solid #263242;border-radius:7px;padding:7px 9px;white-space:pre-wrap;overflow-wrap:anywhere;word-break:break-all;user-select:all;-webkit-user-select:all}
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
      .msg{font-size:12px;line-height:1.4;color:#9AA6B8}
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
        ? `${style}<button class="pill${isQuiet ? " quiet" : ""}" id="toggleBtn" type="button">${brandSvg}<span>HLS</span><span class="pill-count">${count}</span></button>`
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
            <div class="auth-note">Sign in at <strong style="color:#EDF2F7;">${escHtml(parsedServer.host)}/login</strong> to enable automatic stream detection and multi-connection downloads.</div>
            <div class="controls">
              <button class="btn" id="loginOpenBtn" type="button">Open Sign In</button>
              <button class="btn sec" id="recheckBtn" type="button">I Logged In</button>
            </div>
          </div>
          <div class="foot">
            <a class="wg-link" href="${SERVER_ORIGIN}" target="_blank" rel="noopener">${dashSvg}<span>Open NestHub Dashboard</span></a>
          </div>
        </div>`;
      const closePanel = () => { panelOpen = false; renderUi(); };
      shadow.getElementById("scrim").onclick = closePanel;
      shadow.getElementById("closeBtn").onclick = closePanel;
      shadow.getElementById("panelBox").onclick = (e) => e.stopPropagation();
      shadow.getElementById("loginOpenBtn").onclick = () => window.open(`${SERVER_ORIGIN}/login`, "_blank");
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
      const knownBytes = item.fileSize || (item.inspectMeta && item.inspectMeta.estimated_bytes);
      const sizePill = knownBytes ? `<span class="tag size">~${escHtml(formatBytesJs(knownBytes))}</span>` : "";
      const inspectLabel = item.kind === "hls" ? "Qualities" : "File Size";
      return `
      <div class="card">
        <div class="card-top">
          <div class="badges">
            <span class="tag ${item.kind === "mp4" ? "mp4" : ""}">${escHtml(item.kind === "hls" ? ".M3U8" : ".MP4")}</span>
            ${sizePill}
            <span class="src-tag">${escHtml(summary.host)} · ${escHtml(item.source)}</span>
          </div>
          <div class="card-mini-actions">
            <button class="mini-btn" type="button" data-copy="${idx}" title="Copy full URL">Copy</button>
            <button class="mini-btn" type="button" data-dismiss="${idx}" title="Hide URL">&times;</button>
          </div>
        </div>
        <div class="stream-host">${escHtml(summary.leaf)}</div>
        <div class="stream-url">${escHtml(item.url)}</div>
        <div class="controls">
          <select id="conn_${idx}" aria-label="Download connections">
            <option value="8" ${cVal === "8" ? "selected" : ""}>8x</option>
            <option value="16" ${cVal === "16" ? "selected" : ""}>16x</option>
            <option value="4" ${cVal === "4" ? "selected" : ""}>4x</option>
          </select>
          <button class="btn sec" type="button" data-inspect="${idx}">${layersSvg}<span>${inspectLabel}</span></button>
          <button class="btn" type="button" data-dl="${idx}" id="dl_btn_${idx}">${dlSvg}<span>${escHtml(dlLabel)}</span></button>
        </div>
        <div id="var_${idx}" class="vgrid">${varHtml}</div>
        <div id="sel_${idx}">${selInfoHtml}</div>
        <div id="msg_${idx}" class="msg ${item.infoErr ? "err" : (item.infoOk ? "ok" : "")}">${escHtml(item.infoMsg || "")}</div>
      </div>`;
    }).join("");

    const emptyMsg = allCount === 0
      ? 'No streams detected yet. Start video playback and tap <strong>Scan</strong>.'
      : `No ${streamFilter === "hls" ? ".m3u8" : ".mp4"} streams detected. Switch filter to <strong>All</strong> or tap <strong>Scan</strong>.`;

    shadow.innerHTML = `${style}
      <div class="scrim" id="scrim"></div>
      <div class="panel" id="panelBox" role="dialog" aria-label="NestHub Control Panel">
        <div class="head">
          <div class="head-brand">
            ${brandSvg}
            <div>
              <div class="head-title">NestHub</div>
              <div class="head-sub">${escHtml(parsedServer.host)} · ${allCount} stream${allCount === 1 ? "" : "s"}</div>
            </div>
          </div>
          <div class="head-actions">
            <button class="icon-btn" id="rescanBtn" type="button" title="Rescan streams">${scanSvg}<span>Scan</span></button>
            <button class="icon-btn" id="dashBtn" type="button" title="Open Web UI">${dashSvg}<span>UI</span></button>
            <button class="icon-btn" id="closeBtn" type="button" aria-label="Close panel">${closeSvg}</button>
          </div>
        </div>
        <div class="toolbar">
          <div class="filter-tabs" role="tablist" aria-label="Filter stream extension">
            <button class="ftab ${streamFilter === "all" ? "active" : ""}" data-filter="all" type="button">All (${allCount})</button>
            <button class="ftab ${streamFilter === "hls" ? "active" : ""}" data-filter="hls" type="button">.m3u8 (${hlsCount})</button>
            <button class="ftab ${streamFilter === "mp4" ? "active" : ""}" data-filter="mp4" type="button">.mp4 (${mp4Count})</button>
          </div>
          <span class="toolbar-meta">${adBlockedCount > 0 ? `${adBlockedCount} ads blocked` : "Ad filter on"}</span>
        </div>
        <div class="body">
          ${itemsHtml || `<div class="empty">${emptyMsg}</div>`}
        </div>
        <div class="foot">
          <a class="wg-link" href="${SERVER_ORIGIN}" target="_blank" rel="noopener">${dashSvg}<span>Open NestHub Dashboard</span></a>
        </div>
      </div>`;

    const closePanel = () => { panelOpen = false; renderUi(); };
    shadow.getElementById("scrim").onclick = closePanel;
    shadow.getElementById("closeBtn").onclick = closePanel;
    shadow.getElementById("panelBox").onclick = (e) => e.stopPropagation();
    shadow.getElementById("dashBtn").onclick = () => window.open(SERVER_ORIGIN, "_blank");

    shadow.querySelectorAll("[data-filter]").forEach((fbtn) => {
      fbtn.onclick = () => {
        streamFilter = fbtn.getAttribute("data-filter") || "all";
        renderUi();
      };
    });

    shadow.getElementById("rescanBtn").onclick = () => {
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

    const queueDownload = async (item, targetUrl, idx, mode, labelHint = "") => {
      const msg = shadow.getElementById(`msg_${idx}`);
      const conns = Number(shadow.getElementById(`conn_${idx}`).value) || 8;
      item.infoErr = false;
      item.infoOk = false;
      item.infoMsg = labelHint ? `Queueing ${labelHint}...` : "Queueing download...";
      if (msg) {
        msg.className = "msg";
        msg.textContent = item.infoMsg;
      }
      try {
        await apiCall("/api/downloads", "POST", {
          url: targetUrl,
          filename: (item.title || document.title || "video").slice(0, 80),
          mode,
          connections: conns,
          headers: buildUpstreamHeaders(item),
        });
        item.infoOk = true;
        item.infoMsg = labelHint ? `Queued ${labelHint}!` : "Queued on server!";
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
        const item = list[idx];
        const selVar = Array.isArray(item.variants) && item.selectedVariantIdx !== null
          ? item.variants[item.selectedVariantIdx]
          : null;
        if (selVar) {
          const qSz = selVar.estimated_bytes ? ` · ~${formatBytesJs(selVar.estimated_bytes)}` : "";
          queueDownload(item, selVar.url, idx, "parallel", `${selVar.resolution || selVar.label}${qSz}`);
        } else {
          queueDownload(item, item.url, idx, "auto");
        }
      };
    });

    shadow.querySelectorAll("[data-inspect]").forEach((btn) => {
      btn.onclick = async () => {
        const idx = Number(btn.getAttribute("data-inspect"));
        const item = list[idx];
        const msg = shadow.getElementById(`msg_${idx}`);
        const vbox = shadow.getElementById(`var_${idx}`);
        item.infoErr = false;
        item.infoOk = false;
        item.infoMsg = item.kind === "mp4" ? "Checking file size..." : "Checking qualities & file size...";
        if (msg) {
          msg.className = "msg";
          msg.textContent = item.infoMsg;
        }

        try {
          if (item.kind === "mp4") {
            let sizeBytes = null;
            try {
              const info = await apiCall("/api/inspect", "POST", {
                url: item.url,
                headers: buildUpstreamHeaders(item),
              });
              if (info && info.estimated_bytes) sizeBytes = info.estimated_bytes;
            } catch (_) {}
            if (!sizeBytes) {
              sizeBytes = await gmHeadSize(item.url, buildUpstreamHeaders(item));
            }
            if (sizeBytes) {
              item.fileSize = sizeBytes;
              item.infoOk = true;
              item.infoMsg = `MP4 file size: ${formatBytesJs(sizeBytes)}`;
              renderUi();
            } else {
              item.infoOk = true;
              item.infoMsg = "Server did not advertise Content-Length";
              if (msg) {
                msg.className = "msg ok";
                msg.textContent = item.infoMsg;
              }
            }
            return;
          }

          let info = null;
          const cached = manifestCache.get(item.url);
          if (cached && cached.text) {
            info = parseM3u8ClientSide(cached.finalUrl || item.url, cached.text);
          }

          if (!info) {
            try {
              info = await apiCall("/api/inspect", "POST", {
                url: item.url,
                headers: buildUpstreamHeaders(item),
              });
            } catch (serverErr) {
              if (serverErr.message === "NOT_LOGGED_IN") throw serverErr;
              info = await inspectClientSide(item);
              if (!info) throw serverErr;
            }
          }

          info = await enrichInspectSizes(info, item);
          item.inspectMeta = {
            kind: info.kind,
            segment_count: info.segment_count || null,
            duration_secs: info.duration_secs || null,
            estimated_bytes: info.estimated_bytes || null,
            encrypted: Boolean(info.encrypted),
            is_live: Boolean(info.is_live),
          };

          if (info.kind === "master" && info.variants && info.variants.length) {
            item.variants = info.variants;
            item.selectedVariantIdx = 0;
            item.infoOk = true;
            const summaryParts = [
              `${info.variants.length} qualities`,
              info.segment_count ? `${info.segment_count} segs` : "",
              info.duration_secs ? formatDurJs(info.duration_secs) : "",
              info.encrypted ? "AES-128" : "",
              "select one below",
            ].filter(Boolean);
            item.infoMsg = summaryParts.join(" · ");
            renderUi();
            return;
          } else if (info.kind === "media") {
            item.variants = null;
            item.selectedVariantIdx = null;
            if (info.estimated_bytes) item.fileSize = info.estimated_bytes;
            item.infoOk = true;
            const parts = [
              info.segment_count ? `${info.segment_count} segs` : "",
              info.duration_secs ? formatDurJs(info.duration_secs) : "",
              info.estimated_bytes ? `~${formatBytesJs(info.estimated_bytes)}` : "",
            ].filter(Boolean);
            item.infoMsg = parts.join(" · ") || "Single quality stream";
            renderUi();
            return;
          } else {
            item.variants = null;
            item.selectedVariantIdx = null;
            if (info.estimated_bytes) item.fileSize = info.estimated_bytes;
            item.infoOk = true;
            item.infoMsg = info.estimated_bytes ? `Direct (${formatBytesJs(info.estimated_bytes)})` : `Type: ${info.kind}`;
            renderUi();
            return;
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
    });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", renderUi, { once: true });
  } else {
    renderUi();
  }
})();
