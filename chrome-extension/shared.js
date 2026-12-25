(function (root) {
  "use strict";

  const AD_HOSTS = [
    "doubleclick.net", "googlesyndication.com", "googleadservices.com", "imasdk.googleapis.com",
    "adnxs.com", "rubiconproject.com", "pubmatic.com", "openx.net", "taboola.com", "outbrain.com",
    "criteo.com", "exoclick.com", "realsrv.com", "tsyndicate.com", "trafficjunky.", "juicyads.com",
    "popads.net", "propellerads.", "adsterra.", "springserve.com", "spotxchange.com", "innovid.com",
    "connatix.com", "teads.tv", "adform.net", "moatads.com",
  ];

  const GENERIC_WORDS = new Set([
    "embed", "player", "video", "stream", "watch", "iframe", "frame", "index", "master", "playlist",
    "chunklist", "media", "clip", "untitled", "default", "about:blank", "loading", "redirect", "home",
    "main", "error", "403", "404", "just a moment", "attention required", "checking your browser",
    "jw player", "plyr", "video player", "embed video", "hls", "hls2", "hls3", "v", "e",
    "index-v1-a1", "index-v1", "index-a1",
  ]);

  const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

  const originOf = (u) => {
    try { const p = new URL(u); return /^https?:$/.test(p.protocol) ? p.origin : ""; }
    catch { return ""; }
  };

  const fmtBytes = (n) => {
    if (!Number.isFinite(n) || n <= 0) return "";
    const u = ["B", "KB", "MB", "GB", "TB"];
    let i = 0, v = n;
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

  const resolveAbs = (raw, baseHref) => {
    if (!raw || typeof raw !== "string") return "";
    const t = raw.trim();
    if (!t || /^(blob|data|javascript|chrome|chrome-extension):/i.test(t)) return "";
    if (/^magnet:\?/i.test(t)) return t;
    try {
      const base = baseHref || (typeof location !== "undefined" ? location.href : undefined);
      const abs = base ? new URL(t, base).href : new URL(t).href;
      return (!base || abs !== base) && /^https?:\/\//i.test(abs) ? abs : "";
    } catch { return ""; }
  };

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

  const isVirtualAbyss = (abs) =>
    /^https?:\/\/storage\.googleapis\.com\/mediastorage\//i.test(abs || "") ||
    /#mp4\/(r2|chunk)\//i.test(abs || "");

  const extractAbyssSlug = (raw, baseHref) => {
    if (!raw || typeof raw !== "string") return "";
    try {
      const base = baseHref || (typeof location !== "undefined" ? location.href : undefined);
      const u = base ? new URL(raw, base) : new URL(raw);
      const h = u.hostname.toLowerCase();
      const isAbyss = /^(www\.)?(abyssplayer\.com|mobomark2021\.com|abyss\.to|abysscdn\.com|playhydrax\.com|zplayer\.io)$/.test(h) ||
        h.endsWith(".abyss.to") || h.endsWith(".abyssplayer.com");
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

  const sniffBytes = (bytes, contentType = "") => {
    const ct = String(contentType || "").toLowerCase();
    if (bytes && bytes.length) {
      let s = 0;
      while (s < bytes.length && s < 64 && bytes[s] <= 32) s++;
      if (
        bytes.length - s >= 7 &&
        bytes[s] === 0x23 && bytes[s + 1] === 0x45 && bytes[s + 2] === 0x58 &&
        bytes[s + 3] === 0x54 && bytes[s + 4] === 0x4d && bytes[s + 5] === 0x33 && bytes[s + 6] === 0x55
      ) {
        return { kind: "hls", format: "hls" };
      }
      const isImg =
        (bytes.length >= 8 && bytes[0] === 0x89 && bytes[1] === 0x50 && bytes[2] === 0x4e && bytes[3] === 0x47) ||
        (bytes.length >= 4 && bytes[0] === 0x47 && bytes[1] === 0x49 && bytes[2] === 0x46 && bytes[3] === 0x38) ||
        (bytes.length >= 3 && bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff);
      if (isImg) {
        const lim = Math.min(bytes.length - 189, 2048);
        for (let i = 0; i < lim; i++) {
          if (bytes[i] === 0x47 && bytes[i + 188] === 0x47) return { kind: "ts-image", format: "mpegts-in-image" };
        }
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
  };

  const isHijackOverlay = (el) => {
    if (!el || el.nodeType !== 1 || el.id === "nesthub-ext-host" || el.closest?.("#nesthub-ext-host")) return false;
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
  };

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

  const stripMediaExt = (s) => String(s ?? "").trim().replace(/\.(m3u8|m3u|mp4|m4v|mkv|webm|mov|ts|mpd|woff2|png|txt)$/i, "");

  const cleanTitle = (raw, pageHost = "") => {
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
  };

  const isGenericTitle = (raw, pageHost = "") => {
    const norm = stripMediaExt(cleanTitle(raw, pageHost)).replace(/^[|\-:._\s]+|[|\-:._\s]+$/g, "").toLowerCase();
    if (!norm || norm.length < 2 || GENERIC_WORDS.has(norm) || /^(index-v|chunklist|seg_|segment|embed\s*\d*$)/i.test(norm) || /^[\d_-]+$/.test(norm)) return true;
    if (pageHost) {
      const bare = pageHost.replace(/^www\./i, "").toLowerCase();
      if (norm === bare || norm === bare.split(".")[0]) return true;
    }
    const stem = norm.replace(/_[nhlx]$/i, "");
    if (!/[\s.\-]/.test(stem) && stem.length >= 9 && /^[a-z0-9]+$/i.test(stem) && (/^[0-9a-f]+$/i.test(stem) || (/[a-z]/i.test(stem) && /\d/.test(stem)))) return true;
    return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(norm);
  };

  const titleFromUrl = (rawUrl, isMedia = false) => {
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
        let seg = segs[i];
        try { seg = decodeURIComponent(seg); } catch (_) {}
        const s = isMedia ? stripMediaExt(seg) : seg.replace(/\.(html?|php|aspx?|jsp)$/i, "");
        const c = cleanTitle(s.replace(/_/g, " "), u.hostname);
        if (!isGenericTitle(c, u.hostname)) return c;
      }
    } catch (_) {}
    return "";
  };

  const manifestTitle = (text) => {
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
  };

  const domTitleCandidates = (doc, matchSrc = "") => {
    const out = [];
    if (!doc) return out;
    let host = "";
    try { host = doc.location?.hostname || ""; } catch (_) {}
    const push = (source, raw) => {
      const c = cleanTitle(raw, host);
      if (!isGenericTitle(c, host)) out.push({ source, name: c });
    };
    try {
      if (matchSrc) {
        const noHash = matchSrc.split("#")[0];
        for (const fr of doc.querySelectorAll("iframe")) {
          const src = fr.currentSrc || fr.src || fr.getAttribute("data-src") || "";
          if (src && (src === matchSrc || src.split("#")[0] === noHash)) {
            push("Iframe", fr.title || fr.getAttribute("aria-label") || fr.getAttribute("data-title"));
          }
        }
      }
      for (const sel of ['meta[property="og:title"]', 'meta[name="twitter:title"]', 'meta[name="title"]']) {
        const el = doc.querySelector(sel);
        if (el?.content) push("Meta", el.content);
      }
      for (const v of doc.querySelectorAll("video[title],video[data-title],[itemprop='name']")) {
        const t = v.getAttribute("title") || v.getAttribute("data-title") || v.getAttribute("content") || v.textContent;
        if (t && t.length <= 140) push("Video", t);
      }
      const h1 = doc.querySelector("h1");
      if (h1?.innerText && h1.innerText.trim().length <= 140) push("Heading", h1.innerText);
      if (doc.title) push("Page", doc.title);
      if (doc.location?.href) {
        const slug = titleFromUrl(doc.location.href);
        if (slug) out.push({ source: "URL", name: slug });
      }
    } catch (_) {}
    return out;
  };

  const parseM3u8 = (baseUrl, text) => {
    const lines = String(text || "").split(/\r?\n/).map((l) => l.trim());
    if (String(text || "").includes("#EXT-X-STREAM-INF")) {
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
            variants.push({
              url: new URL(next, baseUrl).href,
              bandwidth: bw,
              resolution,
              codecs,
              label: resolution && kbps ? `${resolution} (${kbps} kbps)` : (resolution || (kbps ? `${kbps} kbps` : "Stream")),
              estimated_bytes: null,
            });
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
  };

  const smartBucket = (item) => {
    const m = item?.inspectMeta || {}, sz = item?.fileSize || m.estimated_bytes || 0, low = String(item?.url || "").toLowerCase();
    if (m.health_status === "broken") return { filtered: true, reason: m.health_note || "Broken", tier: 3 };
    if (item?.kind === "mp4" && sz > 0 && sz < 2 * 1024 * 1024) return { filtered: true, reason: `Small preview (${fmtBytes(sz)})`, tier: 2 };
    if (item?.kind === "mp4" && /(heat[-_]?preview|thumb|poster|teaser|trailer)/i.test(low) && (!sz || sz < 10 * 1024 * 1024)) return { filtered: true, reason: "Preview clip", tier: 2 };
    if (item?.kind === "hls" && m.duration_secs > 0 && m.duration_secs < 15 && !m.is_live) return { filtered: true, reason: `Short clip (${Math.round(m.duration_secs)}s)`, tier: 2 };
    return { filtered: false, reason: m.health_note || "", tier: m.health_status === "healthy" ? 0 : 1 };
  };

  const itemBytes = (item) => {
    let best = Number(item?.fileSize || 0) || Number(item?.inspectMeta?.estimated_bytes || 0) || 0;
    if (Array.isArray(item?.variants)) {
      for (const v of item.variants) best = Math.max(best, Number(v?.estimated_bytes || 0) || 0);
    }
    return best;
  };

  root.__nhShared = {
    AD_HOSTS,
    esc,
    originOf,
    fmtBytes,
    fmtDur,
    parseHdrSize,
    resolveAbs,
    isAdUrl,
    isSegNoise,
    isVirtualAbyss,
    extractAbyssSlug,
    classifyUrl,
    sniffBytes,
    isHijackOverlay,
    readStreamBytes,
    readFullFromReader,
    stripMediaExt,
    cleanTitle,
    isGenericTitle,
    titleFromUrl,
    manifestTitle,
    domTitleCandidates,
    parseM3u8,
    smartBucket,
    itemBytes,
  };
})(globalThis);
