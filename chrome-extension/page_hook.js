(function () {
  "use strict";
  const S = globalThis.__nhShared;
  if (!S || window.__nhHooked) return;
  window.__nhHooked = true;
  window.__nhShield = true;

  let srvOrig = "";
  let allowOpenUntil = 0;
  let allowNavUntil = 0;
  let lastClickAt = 0;
  let lastBlockAt = 0;
  let fwdClick = false;
  const isTop = window.top === window.self;

  const emit = (t, detail) => {
    try { window.dispatchEvent(new CustomEvent(t, { detail })); } catch (_) {}
  };
  const emitUrl = (url, src, meta = null) => emit("__nh_url", { url: String(url || ""), src, meta });
  const emitM3u8 = (url, finalUrl, text) => {
    if (text?.trimStart().startsWith("#EXTM3U")) {
      emit("__nh_m3u8", { url: String(url || ""), finalUrl: String(finalUrl || url || ""), text: String(text) });
    }
  };
  const emitPopup = () => {
    lastBlockAt = Date.now();
    emit("__nh_popup", {});
  };

  window.addEventListener("__nh_shield_set", (e) => { window.__nhShield = Boolean(e.detail); });
  window.addEventListener("__nh_server_set", (e) => { srvOrig = String(e.detail || ""); });
  window.addEventListener("__nh_allow_open", () => { allowOpenUntil = Date.now() + 1500; });

  const isPlayerEl = (t) =>
    t?.nodeType === 1 &&
    !t.closest?.("#nesthub-ext-host") &&
    (t.tagName === "VIDEO" || t.tagName === "IFRAME" || Boolean(t.closest?.("video,.jwplayer,.jw-wrapper,[class*='jw-'],.video-js,[class*='vjs-'],.plyr,.dplayer,[id*='player'],[class*='player']")));

  const hasMediaCtx = () => !isTop || Boolean(document.querySelector("video,.jwplayer,.video-js,.plyr,[id*='player']"));

  const hideEl = (el) => {
    try {
      el.setAttribute("data-nesthub-shielded", "1");
      el.style.setProperty("pointer-events", "none", "important");
      el.style.setProperty("display", "none", "important");
    } catch (_) {}
  };

  const stubWin = {
    closed: false,
    opener: null,
    focus() {},
    blur() {},
    close() { this.closed = true; },
    postMessage() {},
    location: { href: "", assign() {}, replace() {} },
  };

  const shouldBlockOpen = (win, url, target, features) => {
    const u = String(url || "");
    if (!window.__nhShield || Date.now() < allowOpenUntil || (srvOrig && u.startsWith(srvOrig))) return false;
    if (win !== window) return true;
    const tLow = String(target || "").toLowerCase();
    return !isTop || Date.now() - lastClickAt < 4000 || Boolean(features && String(features).trim()) ||
      (hasMediaCtx() && (!tLow || !["_self", "_parent", "_top"].includes(tLow)));
  };

  try {
    window.navigation?.addEventListener?.("navigate", (ev) => {
      if (!window.__nhShield || !ev?.cancelable) return;
      const dest = ev.destination?.url || "";
      if (!dest || (srvOrig && dest.startsWith(srvOrig))) return;
      let cross = false;
      try { cross = new URL(dest, location.href).origin !== location.origin; } catch (_) {}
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
            if (!("navigation" in window) && (s === "" || s === location.href || !isTop)) {
              throw new Error("Popup blocked");
            }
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
      if (oAClick) {
        win.HTMLAnchorElement.prototype.click = function () {
          if (window.__nhShield && !this.closest?.("#nesthub-ext-host")) {
            const r = this.getBoundingClientRect ? this.getBoundingClientRect() : { width: 0, height: 0 };
            const tLow = String(this.target || "").toLowerCase();
            let cross = false;
            try { cross = Boolean(this.href && new URL(this.href, location.href).origin !== location.origin); } catch (_) {}
            if (win !== window || !this.isConnected || !r.width || !r.height || (((tLow && tLow !== "_self") || cross) && (!isTop || hasMediaCtx() || Date.now() - lastClickAt < 4000))) {
              emitPopup();
              return;
            }
          }
          return oAClick.apply(this, arguments);
        };
      }
    } catch (_) {}
    try {
      const oSub = win.HTMLFormElement?.prototype?.submit;
      if (oSub) {
        win.HTMLFormElement.prototype.submit = function () {
          if (window.__nhShield) {
            const tLow = String(this.target || "").toLowerCase();
            if (win !== window || (tLow && tLow !== "_self" && (hasMediaCtx() || !isTop))) {
              emitPopup();
              return;
            }
          }
          return oSub.apply(this, arguments);
        };
      }
    } catch (_) {}
    try {
      const oDisp = win.EventTarget?.prototype?.dispatchEvent;
      if (oDisp) {
        win.EventTarget.prototype.dispatchEvent = function (ev) {
          if (window.__nhShield && ev && !ev.isTrusted && /^(click|dblclick|mousedown|mouseup|pointerdown|pointerup|auxclick)$/i.test(ev.type || "")) {
            if (this?.tagName === "A") {
              const tLow = String(this.target || "").toLowerCase();
              if (win !== window || !this.isConnected || (tLow && tLow !== "_self")) { emitPopup(); return false; }
            } else if (win !== window) {
              emitPopup();
              return false;
            }
          }
          return oDisp.apply(this, arguments);
        };
      }
    } catch (_) {}
    try {
      const d = Object.getOwnPropertyDescriptor(win.HTMLIFrameElement.prototype, "contentWindow");
      if (d?.get && d.configurable) {
        Object.defineProperty(win.HTMLIFrameElement.prototype, "contentWindow", {
          configurable: true,
          get() {
            const cw = d.get.call(this);
            if (cw) try { patchRealm(cw); } catch (_) {}
            return cw;
          },
        });
      }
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
    for (let i = 0; i < 4 && cur && cur !== document.body; i++, cur = cur.parentElement) {
      if (S.isHijackOverlay(cur)) { hideEl(cur); hid++; }
    }
    if (typeof cx === "number" && typeof cy === "number" && document.elementFromPoint) {
      for (let step = 0; step < 8; step++) {
        const top = document.elementFromPoint(cx, cy);
        if (!top || top === document.body || top === document.documentElement) break;
        let hit = false;
        for (let j = 0, c2 = top; j < 4 && c2 && c2 !== document.body; j++, c2 = c2.parentElement) {
          if (S.isHijackOverlay(c2)) { hideEl(c2); hid++; hit = true; break; }
        }
        if (!hit) break;
      }
    }
    return hid;
  };

  const guard = (ev) => {
    if ((fwdClick && !ev.isTrusted) || !window.__nhShield) return;
    if ((ev.composedPath?.() || []).some((n) => n?.id === "nesthub-ext-host")) return;
    const tgt = ev.target;
    if (!ev.isTrusted && tgt?.closest?.("a[target]")) {
      const tLow = String(tgt.closest("a[target]").target || "").toLowerCase();
      if (tLow && tLow !== "_self") { ev.preventDefault(); ev.stopPropagation(); ev.stopImmediatePropagation(); emitPopup(); return; }
    }
    if (ev.isTrusted && tgt?.closest?.("a[href]")) {
      const a = tgt.closest("a[href]");
      if (!isPlayerEl(a) && !S.isHijackOverlay(a) && ((a.innerText || "").trim().length > 2 || a.querySelector("img[src]"))) {
        allowNavUntil = Date.now() + 2000;
      }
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
          if (under.tagName === "VIDEO" && (!ev.detail || ev.detail <= 1)) {
            try { under.paused ? under.play() : under.pause(); } catch (_) {}
          } else {
            fwdClick = true;
            try { under.click(); } catch (_) {}
            finally { fwdClick = false; }
          }
        }
      }
    }
  };
  for (const ev of ["pointerdown", "mousedown", "pointerup", "mouseup", "touchstart", "touchend", "click", "dblclick", "auxclick"]) {
    window.addEventListener(ev, guard, true);
  }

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
            const { bytes, done } = await S.readStreamBytes(reader, 256, 4096);
            const sniff = S.sniffBytes(bytes, ct);
            if (sniff?.kind === "hls") {
              const txt = done ? new TextDecoder("utf-8", { fatal: false }).decode(bytes) : await S.readFullFromReader(reader, bytes, 1500000);
              if (txt.trimStart().startsWith("#EXTM3U")) {
                emitUrl(finalUrl || reqUrl, "fetch-sniff", { detectedKind: "hls", contentFormat: "hls" });
                emitM3u8(reqUrl || finalUrl, finalUrl, txt);
              }
            } else {
              try { await reader.cancel(); } catch (_) {}
              if (sniff?.kind === "mp4" && (!cl || cl >= 65536)) {
                emitUrl(finalUrl, "fetch-sniff", { detectedKind: "mp4", contentFormat: sniff.format, contentLength: cl, fromContentSniff: true });
              }
            }
          } catch (_) {}
        }
      }).catch(() => {});
      return p;
    };
  }

  const oOpen = XMLHttpRequest.prototype.open;
  const oSend = XMLHttpRequest.prototype.send;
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
            const sniff = S.sniffBytes(new Uint8Array(this.response, 0, Math.min(this.response.byteLength, 4096)), ct);
            if (sniff?.kind === "hls") {
              const txt = new TextDecoder("utf-8", { fatal: false }).decode(this.response);
              if (txt.trimStart().startsWith("#EXTM3U")) {
                emitUrl(finalUrl, "xhr-ab", { detectedKind: "hls", contentFormat: "hls" });
                emitM3u8(this.__nhUrl || finalUrl, finalUrl, txt);
                return;
              }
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
})();
