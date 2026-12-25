importScripts("shared.js");

const S = globalThis.__nhShared;
const DEFAULT_FALLBACK_ORIGIN = "http://127.0.0.1:8090";
const STATE_KEY = "nh_tab_state_v1";

let tabStates = new Map();
let manifestCache = new Map();
let inspectQueue = [];
let inspectWorkers = 0;
let saveTimer = null;

async function getConfig() {
  let bundledOrigin = DEFAULT_FALLBACK_ORIGIN;
  try {
    const r = await fetch(chrome.runtime.getURL("server_config.json"));
    if (r.ok) {
      const cfg = await r.json();
      if (cfg?.default_origin) bundledOrigin = String(cfg.default_origin).replace(/\/+$/, "");
    }
  } catch (_) {}
  const st = await chrome.storage.local.get([
    "serverOrigin",
    "authToken",
    "shieldEnabled",
    "smartFilterEnabled",
    "floatingPillEnabled",
    "defaultConnections",
  ]);
  return {
    serverOrigin: String(st.serverOrigin || bundledOrigin || DEFAULT_FALLBACK_ORIGIN).replace(/\/+$/, ""),
    authToken: String(st.authToken || ""),
    shieldEnabled: st.shieldEnabled !== false,
    smartFilterEnabled: st.smartFilterEnabled !== false,
    floatingPillEnabled: Boolean(st.floatingPillEnabled),
    defaultConnections: String(st.defaultConnections || "8"),
  };
}

function makeTabState() {
  return {
    items: {},
    popupsBlocked: 0,
    adsBlocked: 0,
    pageUrl: "",
    pageTitle: "",
  };
}

async function hydrateState() {
  try {
    if (!chrome.storage?.session) return;
    const saved = await chrome.storage.session.get(STATE_KEY);
    const raw = saved?.[STATE_KEY];
    if (raw && typeof raw === "object") {
      tabStates = new Map(Object.entries(raw).map(([k, v]) => [Number(k), v]));
    }
  } catch (_) {}
}

function scheduleSave() {
  if (saveTimer || !chrome.storage?.session) return;
  saveTimer = setTimeout(() => {
    saveTimer = null;
    const obj = {};
    for (const [tabId, st] of tabStates.entries()) {
      obj[String(tabId)] = st;
    }
    chrome.storage.session.set({ [STATE_KEY]: obj }).catch(() => {});
  }, 200);
}

const readyPromise = hydrateState();

function getTabState(tabId) {
  let st = tabStates.get(tabId);
  if (!st) {
    st = makeTabState();
    tabStates.set(tabId, st);
  }
  return st;
}

function nameCandidatesForItem(item, targetUrl = "") {
  const out = [], seen = new Set();
  const push = (source, raw, host = "") => {
    const c = S.cleanTitle(raw, host);
    if (!c || (source !== "Custom" && S.isGenericTitle(c, host))) return;
    const k = c.toLowerCase();
    if (!seen.has(k)) { seen.add(k); out.push({ source, name: c }); }
  };
  if (item?.customName) push("Custom", item.customName);
  if (item?.inspectMeta?.suggested_name) push("Metadata", item.inspectMeta.suggested_name);
  const cached = manifestCache.get(targetUrl || item?.url) || manifestCache.get(item?.url);
  if (cached?.text) push("Manifest", S.manifestTitle(cached.text));
  if (targetUrl || item?.url) push("Stream URL", S.titleFromUrl(targetUrl || item.url, true));
  for (const c of item?.frameCandidates || []) push(c.source || "Frame", c.name);
  if (item?.frameTitle) push("Frame", item.frameTitle);
  if (item?.title) push("Detected", item.title);
  if (item?.pageSrc) push("Frame URL", S.titleFromUrl(item.pageSrc));
  return out;
}

function bestTitle(item, targetUrl = "") {
  const c = nameCandidatesForItem(item, targetUrl);
  if (c.length) return c[0].name.slice(0, 120);
  const host = (() => { try { return new URL(item?.pageSrc || "").hostname; } catch { return "video"; } })();
  return `video_${host.replace(/^www\./i, "").split(".")[0] || "video"}`.slice(0, 120);
}

function buildReqHeaders(item) {
  const ref = item?.pageSrc || "";
  const orig = item?.origin || S.originOf(ref);
  const hdrs = {};
  if (ref) hdrs.Referer = ref;
  if (orig) hdrs.Origin = orig;
  return hdrs;
}

async function updateBadge(tabId) {
  if (!Number.isInteger(tabId) || tabId < 0) return;
  const cfg = await getConfig();
  const st = tabStates.get(tabId);
  const items = st ? Object.values(st.items).filter((x) => !x.dismissed) : [];
  const visible = cfg.smartFilterEnabled ? items.filter((x) => !S.smartBucket(x).filtered) : items;
  const healthy = items.some((x) => S.smartBucket(x).tier === 0);
  try {
    if (!cfg.authToken) {
      await chrome.action.setBadgeText({ tabId, text: "!" });
      await chrome.action.setBadgeBackgroundColor({ tabId, color: "#F59E0B" });
    } else if (visible.length > 0) {
      await chrome.action.setBadgeText({ tabId, text: String(visible.length > 99 ? "99+" : visible.length) });
      await chrome.action.setBadgeBackgroundColor({ tabId, color: healthy ? "#10A37F" : "#303030" });
    } else {
      await chrome.action.setBadgeText({ tabId, text: "" });
    }
    chrome.tabs.sendMessage(tabId, { type: "BADGE_COUNT", count: visible.length, loggedIn: Boolean(cfg.authToken) }).catch(() => {});
  } catch (_) {}
}

async function apiCall(path, method = "GET", body = null) {
  const cfg = await getConfig();
  if (!cfg.authToken) throw new Error("NOT_LOGGED_IN");
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), 30000);
  let res;
  try {
    res = await fetch(`${cfg.serverOrigin}${path}`, {
      method,
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${cfg.authToken}`,
      },
      body: body ? JSON.stringify(body) : undefined,
      signal: ctl.signal,
    });
  } finally {
    clearTimeout(timer);
  }
  if (res.status === 401) {
    await chrome.storage.local.remove("authToken");
    throw new Error("NOT_LOGGED_IN");
  }
  let parsed = {};
  try { parsed = await res.json(); } catch (_) {}
  if (!res.ok) throw new Error(parsed.error || `HTTP ${res.status}`);
  return parsed;
}

async function fetchManifestFromTab(tabId, url) {
  const cached = manifestCache.get(url);
  if (cached?.text) return cached;
  try {
    const res = await chrome.tabs.sendMessage(tabId, { type: "FETCH_M3U8", url });
    if (res?.text) {
      manifestCache.set(url, res);
      return res;
    }
  } catch (_) {}
  try {
    const r = await fetch(url);
    if (r.ok) {
      const text = await r.text();
      if (text.trimStart().startsWith("#EXTM3U")) {
        const p = { finalUrl: r.url || url, text };
        manifestCache.set(url, p);
        return p;
      }
    }
  } catch (_) {}
  return null;
}

async function inspectItem(tabId, key, force = false) {
  const st = tabStates.get(tabId);
  const item = st?.items?.[key];
  if (!item || (item.probing && !force)) return null;
  item.probing = true;
  scheduleSave();

  try {
    if (item.kind === "abyss") {
      try {
        const data = await apiCall("/api/abyss/inspect", "POST", {
          url: item.url,
          referer: item.pageSrc || undefined,
        });
        if (data?.sources?.length) {
          item.abyssSlug = data.slug || item.abyssSlug;
          item.variants = data.sources.map((s) => ({
            url: data.player_url || item.url,
            quality: s.label,
            bandwidth: 0,
            resolution: s.label,
            codecs: s.codec || "h264",
            label: s.label,
            estimated_bytes: s.size || null,
            segment_count: s.segment_count || null,
          }));
          if (item.selectedVariantIdx == null) item.selectedVariantIdx = 0;
          item.fileSize = data.sources[0].size || item.fileSize;
          item.contentFormat = "abyss";
          item.inspectMeta = {
            kind: "abyss",
            estimated_bytes: data.sources[0].size || null,
            content_format: "abyss",
            health_status: "healthy",
            health_note: `Abyss ready · ${data.sources.length} qualities`,
            suggested_name: data.title || null,
          };
          if (!item.customName && data.title) item.title = S.cleanTitle(data.title).slice(0, 120);
        }
      } catch (err) {
        if (err.message === "NOT_LOGGED_IN") throw err;
        item.inspectMeta = {
          ...(item.inspectMeta || {}),
          kind: "abyss",
          health_status: "broken",
          health_note: `Abyss inspect failed: ${err.message}`,
        };
      }
      return item;
    }

    if (item.kind === "mp4") {
      let size = item.fileSize || null;
      let fmt = item.contentFormat || null;
      let hStatus = null;
      let hNote = null;
      let sName = item.inspectMeta?.suggested_name || null;
      let errMsg = "";
      try {
        const info = await apiCall("/api/inspect", "POST", { url: item.url, headers: buildReqHeaders(item) });
        size = info.estimated_bytes || size;
        fmt = info.content_format || fmt;
        hStatus = info.health_status || null;
        hNote = info.health_note || null;
        sName = info.suggested_name || sName;
      } catch (err) {
        if (err.message === "NOT_LOGGED_IN") throw err;
        errMsg = err.message;
      }
      if (!size) {
        try {
          const hr = await fetch(item.url, { method: "HEAD" });
          if (hr.ok) size = Number(hr.headers.get("content-length") || "0") || null;
        } catch (_) {}
      }
      if (!hStatus && errMsg && !size) {
        hStatus = "broken";
        hNote = `Server probe failed: ${errMsg}`;
      } else if (!hNote && errMsg) {
        hNote = `Server probe: ${errMsg}`;
      }
      if (size) item.fileSize = size;
      item.contentFormat = fmt || item.contentFormat;
      item.inspectMeta = {
        ...(item.inspectMeta || {}),
        kind: "direct",
        estimated_bytes: size,
        content_format: fmt || item.contentFormat,
        health_status: hStatus,
        health_note: hNote,
        suggested_name: sName,
      };
      if (!item.customName) item.title = bestTitle(item);
      return item;
    }

    if (item.kind === "hls") {
      let info = null;
      let errMsg = "";
      try {
        info = await apiCall("/api/inspect", "POST", { url: item.url, headers: buildReqHeaders(item) });
      } catch (err) {
        if (err.message === "NOT_LOGGED_IN") throw err;
        errMsg = err.message;
        const m = await fetchManifestFromTab(tabId, item.url);
        if (m?.text) {
          info = S.parseM3u8(m.finalUrl || item.url, m.text);
          const nm = S.manifestTitle(m.text) || S.titleFromUrl(m.finalUrl || item.url, true);
          if (nm) info.suggested_name = nm;
        }
      }
      if (!info) return item;
      if (info.kind === "master" && info.variants?.length && (!info.duration_secs || !info.health_status)) {
        const u0 = info.variants[0].url;
        let sub = manifestCache.get(u0)?.text ? S.parseM3u8(manifestCache.get(u0).finalUrl || u0, manifestCache.get(u0).text) : null;
        if (!sub?.health_status) {
          sub = await apiCall("/api/inspect", "POST", { url: u0, headers: buildReqHeaders(item) }).catch(() => null);
        }
        if (sub?.kind === "media") {
          for (const k of ["segment_count", "duration_secs", "segments_probed", "segments_healthy", "segments_broken"]) {
            info[k] = info[k] ?? sub[k];
          }
          info.encrypted = info.encrypted || Boolean(sub.encrypted);
          info.is_live = Boolean(sub.is_live);
          for (const k of ["content_format", "health_status", "health_note"]) {
            info[k] = info[k] || sub[k];
          }
          if (info.duration_secs > 0 && !info.is_live) {
            for (const v of info.variants) {
              if (!v.estimated_bytes && v.bandwidth > 0) v.estimated_bytes = Math.round((v.bandwidth * info.duration_secs) / 8);
            }
            info.estimated_bytes = info.estimated_bytes || info.variants[0].estimated_bytes;
          }
        }
      }
      if (errMsg && info.health_status !== "broken") {
        info.health_note = `${info.health_note ? info.health_note + " · " : ""}Server probe got ${errMsg}`;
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
      if (info.kind === "master" && info.variants?.length) {
        item.variants = info.variants;
        if (item.selectedVariantIdx == null) item.selectedVariantIdx = 0;
      } else if (info.estimated_bytes) {
        item.fileSize = info.estimated_bytes;
      }
      if (!item.customName) item.title = bestTitle(item);
    }
  } catch (err) {
    if (err?.message === "NOT_LOGGED_IN") {
      item.infoErr = true;
      item.infoMsg = "Sign in to NestHub to inspect streams.";
    }
  } finally {
    item.probing = false;
    scheduleSave();
    updateBadge(tabId);
  }
  return item;
}

function drainInspect() {
  while (inspectWorkers < 2 && inspectQueue.length) {
    const task = inspectQueue.shift();
    if (!task) continue;
    inspectWorkers++;
    inspectItem(task.tabId, task.key, false).finally(() => {
      inspectWorkers--;
      drainInspect();
    });
  }
}

function scheduleInspect(tabId, key) {
  if (inspectQueue.some((t) => t.tabId === tabId && t.key === key)) return;
  inspectQueue.push({ tabId, key });
  drainInspect();
}

async function registerStream(tabId, rawEntry) {
  await readyPromise;
  if (!Number.isInteger(tabId) || tabId < 0 || !rawEntry?.url) return;
  const abs = S.resolveAbs(rawEntry.url);
  if (!abs || S.isAdUrl(abs)) return;
  const kind = rawEntry.kind || S.classifyUrl(abs);
  if (!kind) return;
  const abyssSlug = kind === "abyss" ? (rawEntry.abyssSlug || S.extractAbyssSlug(abs) || S.extractAbyssSlug(rawEntry.pageSrc || "")) : "";
  const key = kind === "abyss" && abyssSlug ? `https://abyssplayer.com/?v=${abyssSlug}` : abs;

  const st = getTabState(tabId);
  const existing = st.items[key];
  if (existing) {
    if (rawEntry.fileSize > 0 && !existing.fileSize) existing.fileSize = rawEntry.fileSize;
    if (rawEntry.contentFormat && !existing.contentFormat) existing.contentFormat = rawEntry.contentFormat;
    if (rawEntry.pageSrc && (!existing.pageSrc || existing.pageSrc === existing.url)) {
      existing.pageSrc = rawEntry.pageSrc;
      existing.origin = rawEntry.origin || S.originOf(rawEntry.pageSrc) || existing.origin;
    }
    if (!existing.frameCandidates?.length && rawEntry.frameCandidates?.length) {
      existing.frameCandidates = rawEntry.frameCandidates;
      if (!existing.customName) existing.title = bestTitle(existing);
    }
    scheduleSave();
    return;
  }

  const cfg = await getConfig();
  const entry = {
    url: key,
    kind,
    abyssSlug,
    source: rawEntry.source || "webRequest",
    pageSrc: rawEntry.pageSrc || "",
    origin: rawEntry.origin || S.originOf(rawEntry.pageSrc || ""),
    frameId: rawEntry.frameId || "",
    frameTitle: rawEntry.frameTitle || "",
    frameCandidates: Array.isArray(rawEntry.frameCandidates) ? rawEntry.frameCandidates : [],
    title: "",
    customName: "",
    seenAt: Date.now(),
    selectedConns: kind === "abyss" && Number(cfg.defaultConnections) > 16 ? "16" : cfg.defaultConnections,
    variants: null,
    selectedVariantIdx: null,
    inspectMeta: rawEntry.contentFormat ? { content_format: rawEntry.contentFormat } : null,
    fileSize: rawEntry.fileSize > 0 ? rawEntry.fileSize : null,
    contentFormat: rawEntry.contentFormat || null,
    dismissed: false,
    infoMsg: "",
    infoOk: false,
    infoErr: false,
    probing: false,
  };
  entry.title = bestTitle(entry);
  st.items[key] = entry;
  scheduleSave();
  updateBadge(tabId);
  if (kind !== "torrent" && cfg.authToken) scheduleInspect(tabId, key);
}

// Passive webRequest detection (catches streams inside sandboxed cross-origin iframes too)
chrome.webRequest.onBeforeRequest.addListener(
  (details) => {
    if (details.tabId < 0 || !details.url) return;
    const slug = S.extractAbyssSlug(details.url);
    if (slug) {
      registerStream(details.tabId, {
        url: `https://abyssplayer.com/?v=${slug}`,
        kind: "abyss",
        abyssSlug: slug,
        source: "webRequest",
        pageSrc: details.initiator || details.url,
      });
      return;
    }
    const kind = S.classifyUrl(details.url);
    if (kind === "torrent" || kind === "hls") {
      registerStream(details.tabId, {
        url: details.url,
        kind,
        source: "webRequest",
        pageSrc: details.initiator || "",
      });
    }
  },
  { urls: ["<all_urls>"] }
);

chrome.webRequest.onHeadersReceived.addListener(
  (details) => {
    if (details.tabId < 0 || !details.url || details.statusCode < 200 || details.statusCode >= 300) return;
    if (S.isVirtualAbyss(details.url)) return;
    const hdrs = details.responseHeaders || [];
    let ct = "", cl = 0, cr = "";
    for (const h of hdrs) {
      const n = h.name.toLowerCase();
      if (n === "content-type") ct = String(h.value || "").toLowerCase();
      else if (n === "content-length") cl = Number(h.value || "0") || 0;
      else if (n === "content-range") cr = String(h.value || "");
    }
    const total = S.parseHdrSize(`content-range: ${cr}\ncontent-length: ${cl}`) || cl;
    if (/mpegurl/i.test(ct) || /\.m3u8(\?|#|$)/i.test(details.url)) {
      registerStream(details.tabId, {
        url: details.url,
        kind: "hls",
        source: "webRequest",
        contentFormat: "hls",
        pageSrc: details.initiator || "",
      });
    } else if (/^video\/(mp4|webm|quicktime|x-m4v)/i.test(ct) && (!total || total >= 65536)) {
      registerStream(details.tabId, {
        url: details.url,
        kind: "mp4",
        source: "webRequest",
        fileSize: total,
        contentFormat: ct.split("/")[1].split(";")[0],
        pageSrc: details.initiator || "",
      });
    }
  },
  { urls: ["<all_urls>"] },
  ["responseHeaders"]
);

chrome.tabs.onRemoved.addListener((tabId) => {
  tabStates.delete(tabId);
  scheduleSave();
});

chrome.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  if (changeInfo.status === "loading" && changeInfo.url) {
    const prev = tabStates.get(tabId);
    if (prev && prev.pageUrl && prev.pageUrl !== changeInfo.url) {
      tabStates.set(tabId, { ...makeTabState(), pageUrl: changeInfo.url, pageTitle: tab?.title || "" });
      scheduleSave();
      updateBadge(tabId);
    } else if (prev) {
      prev.pageUrl = changeInfo.url;
    }
  }
  if (changeInfo.title) {
    const st = tabStates.get(tabId);
    if (st) st.pageTitle = changeInfo.title;
  }
});

chrome.runtime.onInstalled.addListener(async () => {
  const st = await chrome.storage.local.get("serverOrigin");
  if (!st.serverOrigin) {
    const cfg = await getConfig();
    await chrome.storage.local.set({ serverOrigin: cfg.serverOrigin });
  }
});

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg?.type) return false;
  const senderTabId = sender?.tab?.id;

  (async () => {
    await readyPromise;

    if (msg.type === "AUTH_TOKEN_SET" && msg.token) {
      const updates = { authToken: String(msg.token) };
      if (msg.origin && /^https?:\/\//.test(msg.origin)) updates.serverOrigin = String(msg.origin).replace(/\/+$/, "");
      await chrome.storage.local.set(updates);
      for (const tabId of tabStates.keys()) updateBadge(tabId);
      sendResponse({ ok: true });
      return;
    }
    if (msg.type === "AUTH_TOKEN_CLEAR") {
      await chrome.storage.local.remove("authToken");
      for (const tabId of tabStates.keys()) updateBadge(tabId);
      sendResponse({ ok: true });
      return;
    }
    if (msg.type === "STREAM_FOUND" && Number.isInteger(senderTabId)) {
      await registerStream(senderTabId, msg.entry);
      sendResponse({ ok: true });
      return;
    }
    if (msg.type === "MANIFEST_FOUND" && msg.url && msg.text) {
      manifestCache.set(msg.url, { url: msg.url, finalUrl: msg.finalUrl || msg.url, text: msg.text, pageSrc: msg.pageSrc || "" });
      if (msg.finalUrl && msg.finalUrl !== msg.url) {
        manifestCache.set(msg.finalUrl, { url: msg.url, finalUrl: msg.finalUrl, text: msg.text, pageSrc: msg.pageSrc || "" });
      }
      sendResponse({ ok: true });
      return;
    }
    if (msg.type === "POPUP_BLOCKED" && Number.isInteger(senderTabId)) {
      const st = getTabState(senderTabId);
      st.popupsBlocked++;
      scheduleSave();
      sendResponse({ ok: true });
      return;
    }
    if (msg.type === "AD_BLOCKED" && Number.isInteger(senderTabId)) {
      const st = getTabState(senderTabId);
      st.adsBlocked++;
      scheduleSave();
      sendResponse({ ok: true });
      return;
    }
    if (msg.type === "REQUEST_OPEN_POPUP") {
      try { if (chrome.action?.openPopup) await chrome.action.openPopup(); } catch (_) {}
      sendResponse({ ok: true });
      return;
    }
    if (msg.type === "GET_TAB_DATA") {
      const tabId = Number(msg.tabId);
      const cfg = await getConfig();
      const st = tabStates.get(tabId) || makeTabState();
      // Also detect Abyss directly from active tab URL if content script hasn't reported yet
      try {
        const tab = await chrome.tabs.get(tabId);
        const slug = tab?.url ? S.extractAbyssSlug(tab.url) : "";
        if (slug) {
          await registerStream(tabId, {
            url: `https://abyssplayer.com/?v=${slug}`,
            kind: "abyss",
            abyssSlug: slug,
            source: "tab-url",
            pageSrc: tab.url,
          });
        }
      } catch (_) {}
      sendResponse({
        ok: true,
        config: {
          serverOrigin: cfg.serverOrigin,
          loggedIn: Boolean(cfg.authToken),
          shieldEnabled: cfg.shieldEnabled,
          smartFilterEnabled: cfg.smartFilterEnabled,
          floatingPillEnabled: cfg.floatingPillEnabled,
          defaultConnections: cfg.defaultConnections,
        },
        state: tabStates.get(tabId) || st,
      });
      return;
    }
    if (msg.type === "INSPECT_ITEM") {
      const item = await inspectItem(Number(msg.tabId), msg.key, true);
      sendResponse({ ok: Boolean(item), item });
      return;
    }
    if (msg.type === "UPDATE_ITEM") {
      const st = getTabState(Number(msg.tabId));
      const item = st.items[msg.key];
      if (item && msg.patch && typeof msg.patch === "object") {
        Object.assign(item, msg.patch);
        scheduleSave();
        updateBadge(Number(msg.tabId));
      }
      sendResponse({ ok: Boolean(item), item });
      return;
    }
    if (msg.type === "QUEUE_DOWNLOAD") {
      const st = getTabState(Number(msg.tabId));
      const item = st.items[msg.key];
      if (!item) { sendResponse({ ok: false, error: "Item not found" }); return; }
      const selV = Array.isArray(item.variants) && item.selectedVariantIdx != null ? item.variants[item.selectedVariantIdx] : null;
      const targetUrl = msg.targetUrl || selV?.url || item.url;
      const conns = Number(msg.connections || item.selectedConns) || 8;
      const cleanName = S.cleanTitle(msg.filename || item.customName || bestTitle(item, targetUrl)).slice(0, 120) || "video";
      try {
        if (item.kind === "torrent") {
          const data = await apiCall("/api/aria2/add", "POST", {
            urls: [item.url],
            seed_time: 0,
            headers: /^magnet:/i.test(item.url) ? null : buildReqHeaders(item),
          });
          item.infoOk = true; item.infoErr = false; item.infoMsg = `Sent to Aria2 (${data.gid || "OK"})`;
          scheduleSave();
          sendResponse({ ok: true, data });
          return;
        }
        const payload = {
          url: targetUrl,
          filename: cleanName,
          mode: msg.mode || (item.kind === "abyss" ? "abyss" : (selV ? "parallel" : "auto")),
          connections: item.kind === "abyss" ? Math.min(16, Math.max(1, conns)) : Math.min(32, Math.max(1, conns)),
          headers: buildReqHeaders(item),
        };
        if (item.kind === "abyss") {
          payload.mode = "abyss";
          payload.abyss = {
            slug: item.abyssSlug || S.extractAbyssSlug(targetUrl) || undefined,
            quality: msg.quality || selV?.quality || selV?.label || "best",
            referer: item.pageSrc || undefined,
          };
        }
        const data = await apiCall("/api/downloads", "POST", payload);
        item.customName = cleanName;
        item.title = cleanName;
        item.infoOk = true; item.infoErr = false;
        item.infoMsg = `Queued "${cleanName}"${item.kind === "abyss" && payload.abyss?.quality ? ` (${payload.abyss.quality})` : ""}!`;
        scheduleSave();
        sendResponse({ ok: true, data, item });
      } catch (err) {
        item.infoOk = false; item.infoErr = true;
        item.infoMsg = err.message === "NOT_LOGGED_IN" ? "Login expired — sign in again." : `Error: ${err.message}`;
        scheduleSave();
        sendResponse({ ok: false, error: err.message, item });
      }
      return;
    }
    if (msg.type === "TEST_CONNECTION") {
      const origin = String(msg.serverOrigin || (await getConfig()).serverOrigin).replace(/\/+$/, "");
      try {
        const h = await fetch(`${origin}/health`);
        if (!h.ok) { sendResponse({ ok: false, error: `Health check returned HTTP ${h.status}` }); return; }
        const cfg = await getConfig();
        if (!cfg.authToken) {
          sendResponse({ ok: true, reachable: true, loggedIn: false, user: null, origin });
          return;
        }
        const me = await fetch(`${origin}/api/auth/me`, {
          headers: { Authorization: `Bearer ${cfg.authToken}` },
        });
        if (me.ok) {
          const d = await me.json();
          sendResponse({ ok: true, reachable: true, loggedIn: true, user: d.user || "operator", origin });
        } else {
          sendResponse({ ok: true, reachable: true, loggedIn: false, user: null, origin });
        }
      } catch (err) {
        sendResponse({ ok: false, error: String(err.message || err) });
      }
      return;
    }
    if (msg.type === "SET_SETTING") {
      await chrome.storage.local.set(msg.values || {});
      const tabs = await chrome.tabs.query({});
      for (const t of tabs) {
        if (t.id == null) continue;
        if (Object.hasOwn(msg.values || {}, "shieldEnabled")) {
          chrome.tabs.sendMessage(t.id, { type: "SET_SHIELD", enabled: Boolean(msg.values.shieldEnabled) }).catch(() => {});
        }
        if (Object.hasOwn(msg.values || {}, "floatingPillEnabled")) {
          chrome.tabs.sendMessage(t.id, { type: "SET_PILL", enabled: Boolean(msg.values.floatingPillEnabled) }).catch(() => {});
        }
        updateBadge(t.id);
      }
      sendResponse({ ok: true });
      return;
    }
    if (msg.type === "TRIGGER_SCAN") {
      const tabId = Number(msg.tabId);
      try {
        await chrome.tabs.sendMessage(tabId, { type: "SCAN_NOW" });
      } catch (_) {}
      sendResponse({ ok: true });
      return;
    }
    sendResponse({ ok: false, error: "Unknown message" });
  })().catch((e) => sendResponse({ ok: false, error: String(e?.message || e) }));

  return true;
});
