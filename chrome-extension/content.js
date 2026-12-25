(async function () {
  "use strict";
  const S = globalThis.__nhShared;
  if (!S) return;

  const isTopFrame = window.top === window.self;
  const FRAME_ID = Math.random().toString(36).slice(2) + Date.now().toString(36);
  const DEFAULT_FALLBACK_ORIGIN = "http://127.0.0.1:8090";

  let serverOrigin = DEFAULT_FALLBACK_ORIGIN;
  let authToken = "";
  let shieldEnabled = true;
  let pillEnabled = false;
  let detectorStarted = false;
  let candidateScanRunning = false;
  let burstTimer = null;
  let burstStopTimer = null;
  let hostEl = null;
  let rootEl = null;
  let lastCount = 0;

  const localSeen = new Set();
  const probedUrls = new Set();

  function sendMsg(payload) {
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(payload, (res) => {
          if (chrome.runtime.lastError) return resolve(null);
          resolve(res || null);
        });
      } catch (_) {
        resolve(null);
      }
    });
  }

  async function loadConfig() {
    let defaultOrigin = DEFAULT_FALLBACK_ORIGIN;
    try {
      const cfgRes = await fetch(chrome.runtime.getURL("server_config.json"));
      if (cfgRes.ok) {
        const cfg = await cfgRes.json();
        if (cfg?.default_origin) defaultOrigin = String(cfg.default_origin).replace(/\/+$/, "");
      }
    } catch (_) {}
    const stored = await chrome.storage.local.get([
      "serverOrigin",
      "authToken",
      "shieldEnabled",
      "floatingPillEnabled",
    ]).catch(() => ({}));
    serverOrigin = String(stored.serverOrigin || defaultOrigin || DEFAULT_FALLBACK_ORIGIN).replace(/\/+$/, "");
    authToken = String(stored.authToken || "");
    shieldEnabled = stored.shieldEnabled !== false;
    pillEnabled = Boolean(stored.floatingPillEnabled);
    try {
      window.dispatchEvent(new CustomEvent("__nh_server_set", { detail: serverOrigin }));
      window.dispatchEvent(new CustomEvent("__nh_shield_set", { detail: shieldEnabled }));
    } catch (_) {}
  }

  await loadConfig();

  const parsedServer = (() => {
    try { return new URL(serverOrigin); } catch { return new URL(DEFAULT_FALLBACK_ORIGIN); }
  })();
  const srvPort = parsedServer.port || (parsedServer.protocol === "https:" ? "443" : "80");
  const curPort = location.port || (location.protocol === "https:" ? "443" : "80");
  const isDashboardHost =
    location.origin === serverOrigin ||
    (["127.0.0.1", "localhost"].includes(location.hostname) && curPort === srvPort);

  // Dashboard auth token bridge
  if (isDashboardHost && isTopFrame) {
    try { window.dispatchEvent(new CustomEvent("__nh_shield_set", { detail: false })); } catch (_) {}
    window.addEventListener("hls-auth-token", (ev) => {
      if (ev.detail) sendMsg({ type: "AUTH_TOKEN_SET", token: String(ev.detail), origin: location.origin });
    });
    window.addEventListener("hls-auth-logout", () => {
      sendMsg({ type: "AUTH_TOKEN_CLEAR" });
    });
    const syncToken = async () => {
      try {
        const r = await fetch("/api/auth/token", { credentials: "same-origin" });
        if (r.ok) {
          const d = await r.json();
          if (d?.token) await sendMsg({ type: "AUTH_TOKEN_SET", token: String(d.token), origin: location.origin });
        } else if (r.status === 401) {
          await sendMsg({ type: "AUTH_TOKEN_CLEAR" });
        }
      } catch (_) {}
    };
    if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", syncToken, { once: true });
    else syncToken();
    return;
  }

  async function fetchTimeout(url, opts = {}, ms = 8000) {
    const ctl = typeof AbortController === "function" ? new AbortController() : null;
    const t = ctl ? setTimeout(() => ctl.abort(), ms) : 0;
    try { return await fetch(url, ctl ? { ...opts, signal: ctl.signal } : opts); }
    finally { if (t) clearTimeout(t); }
  }

  function frameTitleContext() {
    const out = [], seen = new Set();
    const add = (arr) => {
      for (const c of arr) {
        const k = c.name.toLowerCase();
        if (!seen.has(k)) { seen.add(k); out.push(c); }
      }
    };
    try {
      if (window.top?.document && window.top !== window.self) {
        add(S.domTitleCandidates(window.top.document, location.href));
      }
    } catch (_) {}
    add(S.domTitleCandidates(document));
    return out.slice(0, 5);
  }

  function reportPopup() {
    sendMsg({ type: "POPUP_BLOCKED" });
  }

  function cacheManifest(url, finalUrl, text) {
    if (!url || !text || !String(text).trimStart().startsWith("#EXTM3U")) return;
    sendMsg({ type: "MANIFEST_FOUND", url, finalUrl: finalUrl || url, text: String(text), pageSrc: location.href });
  }

  function reportStream(rawUrl, source, forcedKind = null, meta = null) {
    const abs = S.resolveAbs(rawUrl, location.href);
    if (!abs) return;
    if (S.isVirtualAbyss(abs)) {
      const slug = S.extractAbyssSlug(location.href);
      if (slug) reportStream(`https://abyssplayer.com/?v=${slug}`, "abyss-sw", "abyss", { abyssSlug: slug });
      return;
    }
    const kind = forcedKind || S.classifyUrl(abs);
    if (!kind) return;
    if (S.isAdUrl(abs)) {
      sendMsg({ type: "AD_BLOCKED" });
      return;
    }
    if (kind === "mp4" && S.isSegNoise(abs) && !meta?.fromContentSniff) return;

    const abyssSlug = kind === "abyss" ? (meta?.abyssSlug || S.extractAbyssSlug(abs) || S.extractAbyssSlug(location.href)) : "";
    const key = kind === "abyss" && abyssSlug ? `https://abyssplayer.com/?v=${abyssSlug}` : abs;
    if (localSeen.has(key) && !meta?.contentLength && !meta?.contentFormat) return;
    localSeen.add(key);

    const frameCandidates = frameTitleContext();
    sendMsg({
      type: "STREAM_FOUND",
      entry: {
        url: key,
        kind,
        abyssSlug,
        source: isTopFrame ? source : `iframe:${source}`,
        pageSrc: location.href,
        origin: S.originOf(location.href),
        frameId: FRAME_ID,
        frameTitle: frameCandidates[0]?.name || "",
        frameCandidates,
        fileSize: meta?.contentLength > 0 ? meta.contentLength : null,
        contentFormat: meta?.contentFormat || null,
      },
    });
  }

  // Safe regex unpacker for packed scripts (no eval)
  function unpackPacked(src) {
    const out = [];
    if (!src?.includes("eval(function(p,a,c,k,e,")) return out;
    const re = /eval\(function\(p,a,c,k,e,[dr]\)\{[\s\S]*?\}\(\s*(['"])((?:\\.|(?!\1)[^\\])*)\1\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*(['"])((?:\\.|(?!\5)[^\\])*)\5\.split\(['"]\|['"]\)/g;
    let m;
    while ((m = re.exec(src)) !== null) {
      try {
        const unesc = (s, q) => s.replace(/\\\\/g, "\u0000").replace(new RegExp("\\\\" + q, "g"), q).replace(/\\n/g, "\n").replace(/\u0000/g, "\\");
        const payload = unesc(m[2], m[1]);
        const radix = Math.max(2, Math.min(62, parseInt(m[3], 10) || 36));
        const count = parseInt(m[4], 10) || 0;
        const dict = unesc(m[6], m[5]).split("|");
        const digits = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        const enc = (n) => {
          if (!n) return "0";
          let x = n, s = "";
          while (x > 0) { s = digits[x % radix] + s; x = Math.floor(x / radix); }
          return s;
        };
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
      if (S.isAdUrl(abs) || S.isVirtualAbyss(abs)) return false;
      if (/\.(js|css|png|jpe?g|gif|webp|avif|svg|ico|woff2?|ttf|otf|vtt|srt|xml|rss)(\?|#|$)/i.test(u.pathname)) return false;
      if (/\/(embed|e|v)\/[a-z0-9_-]+$/i.test(u.pathname)) return false;
      if (S.classifyUrl(abs)) return true;
      return /\.(txt|php|ashx)(\?|#|$)|\/(hls\d*|stream|master|playlist|manifest|index|video|media|play)\b|format=(hls|m3u8|mp4)/i.test(u.pathname + u.search);
    } catch { return false; }
  }

  async function probeCandidate(absUrl) {
    if (probedUrls.has(absUrl) || S.isAdUrl(absUrl)) return;
    probedUrls.add(absUrl);
    const sameOrig = S.originOf(absUrl) === location.origin;
    for (const creds of ["include", "omit"]) {
      try {
        const res = await fetchTimeout(absUrl, { method: "GET", credentials: creds, mode: "cors", headers: sameOrig ? { Range: "bytes=0-4095" } : undefined }, 7000);
        if (!res.ok || !res.body?.getReader) continue;
        const ct = (res.headers.get("content-type") || "").toLowerCase();
        const totalSize = S.parseHdrSize(`content-range: ${res.headers.get("content-range") || ""}\ncontent-length: ${res.headers.get("content-length") || ""}`);
        const reader = res.body.getReader();
        const { bytes, done } = await S.readStreamBytes(reader, 2048, 4096);
        const sniff = S.sniffBytes(bytes, ct);
        if (sniff?.kind === "hls") {
          const text = done ? new TextDecoder("utf-8", { fatal: false }).decode(bytes) : await S.readFullFromReader(reader, bytes);
          if (text.trimStart().startsWith("#EXTM3U")) {
            cacheManifest(absUrl, res.url || absUrl, text);
            reportStream(absUrl, "content-scan", "hls", { contentFormat: "hls" });
          }
          return;
        }
        try { await reader.cancel(); } catch (_) {}
        if (sniff?.kind === "mp4") {
          reportStream(absUrl, "content-scan", "mp4", { contentLength: totalSize, contentFormat: sniff.format, fromContentSniff: true });
        }
        return;
      } catch (_) {}
    }
  }

  async function scanInline() {
    if (candidateScanRunning) return;
    candidateScanRunning = true;
    try {
      const cands = [], seen = new Set();
      const add = (raw) => {
        const abs = S.resolveAbs(raw, location.href);
        if (abs && !seen.has(abs) && !localSeen.has(abs) && !probedUrls.has(abs) && isProbeCand(abs)) {
          seen.add(abs);
          cands.push(abs);
        }
      };
      try {
        for (const el of document.querySelectorAll("[data-src],[data-file],[data-url],[data-hls],[data-stream]")) {
          for (const a of ["data-src", "data-file", "data-url", "data-hls", "data-stream"]) {
            const v = el.getAttribute(a);
            if (v) add(v);
          }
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
    } finally {
      candidateScanRunning = false;
    }
  }

  function sweepOverlays() {
    if (!shieldEnabled || !document.body) return;
    if (isTopFrame && !document.querySelector("video,iframe")) return;
    let blocked = 0;
    try {
      for (const el of document.querySelectorAll("div,a,span,ins,section")) {
        const prev = el.getAttribute("data-nesthub-shielded");
        if (prev && el.style.display === "none" && el.style.pointerEvents === "none") continue;
        if (S.isHijackOverlay(el)) {
          if (!prev) { el.setAttribute("data-nesthub-shielded", "1"); blocked++; }
          el.style.setProperty("pointer-events", "none", "important");
          el.style.setProperty("display", "none", "important");
        }
      }
    } catch (_) {}
    if (blocked > 0) reportPopup();
  }

  function observeVideo(v) {
    if (!v || v.__nhObs) return;
    v.__nhObs = true;
    const check = () => {
      const d = v.currentSrc || v.src || v.getAttribute("src");
      if (d) { const k = S.classifyUrl(S.resolveAbs(d, location.href)); if (k) reportStream(d, "videoTag", k); }
      for (const s of v.querySelectorAll("source")) {
        const u = s.src || s.getAttribute("src");
        if (u) reportStream(u, "sourceTag");
      }
    };
    try {
      new MutationObserver(check).observe(v, { attributes: true, attributeFilter: ["src"], childList: true, subtree: true });
      v.addEventListener("loadedmetadata", check);
    } catch (_) {}
    check();
  }

  function scanFrame() {
    if (shieldEnabled) sweepOverlays();
    const pageSlug = S.extractAbyssSlug(location.href);
    if (pageSlug) reportStream(`https://abyssplayer.com/?v=${pageSlug}`, "abyss-page", "abyss", { abyssSlug: pageSlug });
    try {
      for (const ifr of document.querySelectorAll("iframe")) {
        const slug = S.extractAbyssSlug(ifr.currentSrc || ifr.src || ifr.getAttribute("src") || "", location.href);
        if (slug) reportStream(`https://abyssplayer.com/?v=${slug}`, "abyss-iframe", "abyss", { abyssSlug: slug });
      }
      document.querySelectorAll("video").forEach(observeVideo);
      for (const s of document.querySelectorAll("video source,audio source")) {
        const u = s.src || s.getAttribute("src");
        if (u) reportStream(u, "sourceTag");
      }
      for (const a of document.querySelectorAll('a[href^="magnet:"],a[href*=".torrent"],a[href*=".metalink"],a[href*=".meta4"]')) {
        const href = a.getAttribute("href") || a.href;
        if (S.classifyUrl(S.resolveAbs(href, location.href)) === "torrent") {
          reportStream(href, "link", "torrent", { contentFormat: /^magnet:/i.test(href) ? "magnet" : "torrent" });
        }
      }
    } catch (_) {}
    try {
      for (const e of performance.getEntriesByType("resource")) reportStream(e.name, e.initiatorType || "perf");
    } catch (_) {}
    scanInline();
  }

  function startBurst(ms = 18000) {
    scanFrame();
    if (burstTimer) clearInterval(burstTimer);
    if (burstStopTimer) clearTimeout(burstStopTimer);
    burstTimer = setInterval(scanFrame, 1500);
    burstStopTimer = setTimeout(() => { if (burstTimer) clearInterval(burstTimer); burstTimer = null; }, ms);
  }

  // Optional compact floating pill (off by default on Chrome desktop; toggled in Options/Popup)
  function renderPill() {
    if (!isTopFrame) return;
    if (!pillEnabled) {
      if (hostEl) { hostEl.remove(); hostEl = null; rootEl = null; }
      return;
    }
    const mount = document.documentElement || document.body;
    if (!mount) return;
    if (!hostEl) {
      hostEl = document.createElement("div");
      hostEl.id = "nesthub-ext-host";
      hostEl.style.cssText = "all:initial !important;position:fixed !important;top:calc(12px + env(safe-area-inset-top,0px)) !important;right:calc(12px + env(safe-area-inset-right,0px)) !important;z-index:2147483647 !important;display:block !important;pointer-events:auto !important;";
      const shadow = hostEl.attachShadow({ mode: "open" });
      const st = document.createElement("style");
      st.textContent = `
        button{font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;display:inline-flex;align-items:center;gap:6px;height:32px;padding:0 10px;border-radius:6px;background:#0A0A0A;color:#F5F5F5;border:1px solid #303030;font-size:12px;font-weight:600;cursor:pointer;box-shadow:0 8px 20px rgba(0,0,0,.55)}
        button:hover{border-color:#10A37F}
        .cnt{display:inline-flex;align-items:center;justify-content:center;min-width:18px;height:18px;padding:0 5px;border-radius:4px;background:#10A37F;color:#050505;font-family:ui-monospace,Menlo,monospace;font-size:11px;font-weight:700}
      `;
      rootEl = document.createElement("button");
      rootEl.type = "button";
      rootEl.title = "Open NestHub extension popup from toolbar icon";
      rootEl.onclick = (e) => {
        e.stopPropagation();
        probedUrls.clear();
        startBurst(12000);
        sendMsg({ type: "REQUEST_OPEN_POPUP" });
      };
      shadow.appendChild(st);
      shadow.appendChild(rootEl);
    }
    if (hostEl.parentNode !== mount) mount.appendChild(hostEl);
    rootEl.innerHTML = authToken
      ? `<span>NestHub</span>${lastCount > 0 ? `<span class="cnt">${lastCount}</span>` : ""}`
      : `<span>NestHub</span><span class="cnt" style="background:#F59E0B">!</span>`;
  }

  function startDetector() {
    if (detectorStarted) return;
    detectorStarted = true;
    window.addEventListener("__nh_url", (ev) => {
      const d = ev.detail;
      if (d?.url) reportStream(d.url, d.src || "net", d.meta?.detectedKind || null, d.meta);
    });
    window.addEventListener("__nh_m3u8", (ev) => {
      const d = ev.detail;
      if (!d?.url || !d.text) return;
      const abs = S.resolveAbs(d.url, location.href);
      if (!abs) return;
      reportStream(abs, "manifest", "hls", { contentFormat: "hls" });
      cacheManifest(abs, S.resolveAbs(d.finalUrl, location.href) || abs, d.text);
    });
    window.addEventListener("__nh_popup", reportPopup);

    try {
      if ("PerformanceObserver" in window) {
        new PerformanceObserver((list) => {
          for (const e of list.getEntries()) reportStream(e.name, e.initiatorType || "perf");
        }).observe({ entryTypes: ["resource"] });
      }
    } catch (_) {}

    const onReady = () => {
      renderPill();
      try {
        new MutationObserver((muts) => {
          let added = false;
          for (const m of muts) {
            for (const n of m.addedNodes) {
              if (n?.nodeType !== 1) continue;
              added = true;
              if (n.tagName === "VIDEO") observeVideo(n);
              else n.querySelectorAll?.("video").forEach(observeVideo);
            }
          }
          if (added && shieldEnabled) sweepOverlays();
          if (pillEnabled && isTopFrame && hostEl && hostEl.parentNode !== (document.documentElement || document.body)) renderPill();
        }).observe(document.documentElement, { childList: true, subtree: true });
      } catch (_) {}
      startBurst(18000);
      setInterval(() => { if (shieldEnabled) sweepOverlays(); }, 2000);
    };

    if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", onReady, { once: true });
    else onReady();
  }

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg?.type) return false;
    if (msg.type === "SCAN_NOW") {
      probedUrls.clear();
      localSeen.clear();
      startBurst(15000);
      sendResponse({ ok: true });
      return false;
    }
    if (msg.type === "SET_SHIELD") {
      shieldEnabled = Boolean(msg.enabled);
      window.dispatchEvent(new CustomEvent("__nh_shield_set", { detail: shieldEnabled }));
      if (shieldEnabled) sweepOverlays();
      sendResponse({ ok: true });
      return false;
    }
    if (msg.type === "SET_PILL") {
      pillEnabled = Boolean(msg.enabled);
      renderPill();
      sendResponse({ ok: true });
      return false;
    }
    if (msg.type === "BADGE_COUNT") {
      lastCount = Number(msg.count || 0);
      authToken = msg.loggedIn ? (authToken || "1") : "";
      if (pillEnabled) renderPill();
      sendResponse({ ok: true });
      return false;
    }
    if (msg.type === "GET_PAGE_CONTEXT") {
      if (isTopFrame) {
        sendResponse({
          title: document.title || "",
          href: location.href,
          hostname: location.hostname,
          candidates: S.domTitleCandidates(document),
        });
      }
      return false;
    }
    if (msg.type === "FETCH_M3U8" && msg.url && localSeen.has(msg.url)) {
      (async () => {
        for (const creds of ["include", "omit"]) {
          try {
            const r = await fetchTimeout(msg.url, { credentials: creds, mode: "cors" }, 8000);
            if (r.ok) {
              const text = await r.text();
              if (text.trimStart().startsWith("#EXTM3U")) {
                sendResponse({ finalUrl: r.url || msg.url, text });
                return;
              }
            }
          } catch (_) {}
        }
        sendResponse(null);
      })();
      return true;
    }
    return false;
  });

  startDetector();
})();
