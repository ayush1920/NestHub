(async function () {
  "use strict";
  const S = globalThis.__nhShared;
  const app = document.getElementById("app");

  let activeTab = null;
  let config = {
    serverOrigin: "http://127.0.0.1:8090",
    loggedIn: false,
    shieldEnabled: true,
    smartFilterEnabled: true,
    floatingPillEnabled: false,
    defaultConnections: "8",
  };
  let tabState = { items: {}, popupsBlocked: 0, adsBlocked: 0 };
  let streamFilter = "all";
  let showFiltered = false;
  let dlgState = null;

  const EMBLEM_SVG = `<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square"><rect x="3" y="3" width="7" height="7" stroke="#F5F5F5"/><rect x="14" y="3" width="7" height="7" stroke="#F5F5F5"/><rect x="3" y="14" width="7" height="7" stroke="#F5F5F5"/><path d="M14 17.5h7M17.5 14v7" stroke="#10A37F"/></svg>`;

  function sendMsg(payload) {
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(payload, (res) => {
          if (chrome.runtime.lastError) return resolve({ ok: false, error: chrome.runtime.lastError.message });
          resolve(res || { ok: false });
        });
      } catch (e) {
        resolve({ ok: false, error: String(e?.message || e) });
      }
    });
  }

  function hostOf(origin) {
    try { return new URL(origin).host; } catch { return origin; }
  }

  function orderedItems() {
    const items = Object.values(tabState.items || {}).filter((x) => !x.dismissed);
    return items.sort((a, b) => {
      if (config.smartFilterEnabled) {
        const ba = S.smartBucket(a), bb = S.smartBucket(b);
        if (ba.filtered !== bb.filtered) return ba.filtered ? 1 : -1;
        if (ba.filtered && ba.tier !== bb.tier) return ba.tier - bb.tier;
      }
      const sa = S.itemBytes(a), sb = S.itemBytes(b);
      if (sa !== sb) return sb - sa;
      if (config.smartFilterEnabled) {
        const ta = S.smartBucket(a).tier, tb = S.smartBucket(b).tier;
        if (ta !== tb) return ta - tb;
      }
      const rank = { abyss: 0, hls: 1, mp4: 2, torrent: 3 };
      return ((rank[a.kind] ?? 9) - (rank[b.kind] ?? 9)) || ((a.seenAt || 0) - (b.seenAt || 0));
    });
  }

  function nameCandidates(item, targetUrl = "") {
    const out = [], seen = new Set();
    const push = (source, raw) => {
      const c = S.cleanTitle(raw);
      if (!c || (source !== "Custom" && S.isGenericTitle(c))) return;
      const k = c.toLowerCase();
      if (!seen.has(k)) { seen.add(k); out.push({ source, name: c }); }
    };
    if (item?.customName) push("Custom", item.customName);
    if (item?.inspectMeta?.suggested_name) push("Metadata", item.inspectMeta.suggested_name);
    if (targetUrl || item?.url) push("URL", S.titleFromUrl(targetUrl || item.url, true));
    for (const c of item?.frameCandidates || []) push(c.source || "Frame", c.name);
    if (item?.frameTitle) push("Frame", item.frameTitle);
    if (item?.title) push("Detected", item.title);
    return out;
  }

  let lastSnapshot = "";
  async function refreshData(force = false) {
    if (!activeTab?.id) return;
    const res = await sendMsg({ type: "GET_TAB_DATA", tabId: activeTab.id });
    if (res?.ok) {
      const nextCfg = res.config || config;
      const nextState = res.state || tabState;
      const snap = JSON.stringify([nextCfg, nextState]);
      if (!force && snap === lastSnapshot) return;
      lastSnapshot = snap;
      config = nextCfg;
      tabState = nextState;
    }
    render();
  }

  function openTab(url) {
    chrome.tabs.create({ url });
  }

  function render() {
    const hostLabel = hostOf(config.serverOrigin);
    const all = orderedItems();
    const visible = config.smartFilterEnabled && !showFiltered ? all.filter((x) => !S.smartBucket(x).filtered) : all;
    const filteredCount = config.smartFilterEnabled ? all.length - all.filter((x) => !S.smartBucket(x).filtered).length : 0;
    const counts = { all: visible.length, hls: 0, mp4: 0, abyss: 0, torrent: 0 };
    for (const x of visible) counts[x.kind] = (counts[x.kind] || 0) + 1;
    const list = streamFilter === "all" ? visible : visible.filter((x) => x.kind === streamFilter);

    const head = `
      <div class="head">
        <div class="brand">
          <div class="emblem">${EMBLEM_SVG}</div>
          <div style="min-width:0">
            <div class="title">NestHub Grabber</div>
            <div class="sub"><span class="status-dot${config.loggedIn ? "" : " warn"}" style="margin-right:4px"></span>${S.esc(hostLabel)}</div>
          </div>
        </div>
        <div class="row row--nowrap">
          <button class="icon-btn" id="scanBtn" type="button" title="Rescan current tab">Scan</button>
          <button class="icon-btn" id="optsBtn" type="button" title="Extension settings">Config</button>
        </div>
      </div>`;

    const foot = `
      <div class="foot">
        <div class="row">
          <button class="foot-link" id="dashBtn" type="button">Dashboard</button>
          <span class="meta-line">&middot;</span>
          <button class="foot-link" id="extsBtn" type="button">Extensions</button>
        </div>
        <button class="tbtn${config.floatingPillEnabled ? " on" : ""}" id="pillBtn" type="button" title="Toggle optional in-page floating pill">Pill ${config.floatingPillEnabled ? "ON" : "OFF"}</button>
      </div>`;

    if (!config.loggedIn) {
      app.innerHTML = `${head}
        <div class="body">
          <div class="note">
            Sign in to <strong>${S.esc(hostLabel)}/login</strong> in Chrome. The extension syncs your operator token automatically after sign-in.
          </div>
          <div class="row">
            <button class="btn" id="loginBtn" type="button">Open Sign In</button>
            <button class="btn sec" id="recheckBtn" type="button">Recheck</button>
          </div>
        </div>${foot}`;
      document.getElementById("scanBtn").onclick = () => refreshData();
      document.getElementById("optsBtn").onclick = () => chrome.runtime.openOptionsPage();
      document.getElementById("dashBtn").onclick = () => openTab(config.serverOrigin);
      document.getElementById("extsBtn").onclick = () => openTab(`${config.serverOrigin}/extensions/`);
      document.getElementById("loginBtn").onclick = () => openTab(`${config.serverOrigin}/login`);
      document.getElementById("recheckBtn").onclick = refreshData;
      document.getElementById("pillBtn").onclick = async () => {
        const next = !config.floatingPillEnabled;
        await sendMsg({ type: "SET_SETTING", values: { floatingPillEnabled: next } });
        config.floatingPillEnabled = next;
        render();
      };
      return;
    }

    const cardsHtml = list.map((item, idx) => {
      const sb = S.smartBucket(item);
      const m = item.inspectMeta || {};
      const selV = Array.isArray(item.variants) && item.selectedVariantIdx != null ? item.variants[item.selectedVariantIdx] : null;
      const sz = selV?.estimated_bytes || item.fileSize || m.estimated_bytes;
      const kindTag = item.kind === "abyss" ? "ABYSS" : item.kind === "torrent" ? (/^magnet:/i.test(item.url) ? "MAGNET" : "TORRENT") : item.kind === "hls" ? "HLS" : (m.content_format || "VIDEO").toUpperCase();
      const kindCls = item.kind === "abyss" || item.kind === "mp4" || item.kind === "torrent" ? "ok" : "";
      const healthTag = m.health_status === "healthy"
        ? `<span class="tag ok">${m.segments_probed ? `${m.segments_healthy}/${m.segments_probed} OK` : "READY"}</span>`
        : m.health_status === "degraded"
          ? `<span class="tag warn">${m.segments_healthy}/${m.segments_probed} OK</span>`
          : m.health_status === "broken"
            ? `<span class="tag bad">BROKEN</span>`
            : item.probing
              ? `<span class="tag">Probing</span>`
              : "";
      const vHtml = Array.isArray(item.variants) && item.variants.length
        ? item.variants.map((v, vi) => `<button class="vbtn${item.selectedVariantIdx === vi ? " active" : ""}" type="button" data-i="${idx}" data-v="${vi}">${S.esc(v.resolution || v.label)}${v.estimated_bytes ? ` · ${S.esc(S.fmtBytes(v.estimated_bytes))}` : ""}</button>`).join("")
        : "";
      const cVal = String(item.selectedConns || config.defaultConnections || "8");
      const connOpts = (item.kind === "abyss" ? [1, 2, 4, 8, 12, 16] : [4, 8, 16, 32])
        .map((n) => `<option value="${n}"${String(n) === cVal ? " selected" : ""}>${n}x</option>`).join("");
      const dlText = selV
        ? `Download ${selV.resolution || selV.label}${selV.estimated_bytes ? ` (${S.fmtBytes(selV.estimated_bytes)})` : ""}`
        : sz
          ? `Download (${S.fmtBytes(sz)})`
          : "Download";
      const controls = item.kind === "torrent"
        ? `<div class="row"><button class="btn" type="button" data-aria2="${idx}">Send to Aria2</button><button class="btn sec" type="button" data-open-a2="1">Aria2 UI</button></div>`
        : `<div class="row row--nowrap"><select id="conn_${idx}" aria-label="Connections">${connOpts}</select><button class="btn sec" type="button" data-insp="${idx}">${item.kind === "mp4" ? "Size" : "Inspect"}</button><button class="btn" type="button" data-dl="${idx}">${S.esc(dlText)}</button></div>`;
      const statusTxt = item.infoMsg || m.health_note || (sb.filtered ? sb.reason : "");
      const statusCls = item.infoErr || m.health_status === "broken" ? "err" : (item.infoOk || m.health_status === "healthy" ? "ok" : "");
      return `<div class="card${sb.filtered ? " filt" : ""}">
        <div class="row row--between row--nowrap">
          <div class="badges">
            <span class="tag ${kindCls}">${S.esc(kindTag)}</span>
            ${healthTag}
            ${sz ? `<span class="tag">${S.esc(S.fmtBytes(sz))}</span>` : ""}
            <span class="meta-line">${S.esc(item.source || "")}</span>
          </div>
          <div class="row row--nowrap">
            ${item.kind === "torrent" ? "" : `<button class="mini" type="button" data-ren="${idx}">Name</button>`}
            <button class="mini" type="button" data-cp="${idx}">Copy</button>
            <button class="mini" type="button" data-rm="${idx}" aria-label="Dismiss">&times;</button>
          </div>
        </div>
        <div class="stitle">${S.esc(item.customName || item.title || S.titleFromUrl(item.url, true) || "video")}</div>
        <div class="surl">${S.esc(item.url)}</div>
        <div class="vgrid">${vHtml}</div>
        ${controls}
        <div class="msg ${statusCls}">${S.esc(statusTxt)}</div>
      </div>`;
    }).join("");

    const extraTabs =
      (counts.abyss ? `<button class="ftab${streamFilter === "abyss" ? " active" : ""}" data-f="abyss" type="button">Abyss (${counts.abyss})</button>` : "") +
      (counts.torrent ? `<button class="ftab${streamFilter === "torrent" ? " active" : ""}" data-f="torrent" type="button">BT (${counts.torrent})</button>` : "");

    const dlgHtml = dlgState ? `<div class="dlg-bg" id="dlgBg">
      <form class="dlg" id="dlgForm">
        <div class="row row--between"><strong>${dlgState.renameOnly ? "Set Filename" : "Confirm & Trigger Download"}</strong><button class="mini" type="button" id="dlgX">&times;</button></div>
        <div class="meta-line" style="color:var(--accent-mint)">${S.esc(dlgState.metaLine)}</div>
        <div class="row row--nowrap"><input class="dlg-in" id="dlgIn" type="text" maxlength="120" value="${S.esc(dlgState.draftName)}" autocomplete="off" spellcheck="false"><span class="meta-line">.mp4</span></div>
        ${dlgState.candidates.length > 1 ? `<div class="row">${dlgState.candidates.map((c, i) => `<button class="chip" type="button" data-pick="${i}">${S.esc(c.source)}: ${S.esc(c.name)}</button>`).join("")}</div>` : ""}
        <div class="msg err" id="dlgErr">${S.esc(dlgState.errMsg || "")}</div>
        <div class="row"><button class="btn sec" type="button" id="dlgCancel">Cancel</button><button class="btn" type="submit">${dlgState.renameOnly ? "Save" : "Start Download"}</button></div>
      </form>
    </div>` : "";

    const emptyTxt = !all.length
      ? "No streams detected on this tab yet. Start playback and click <strong>Scan</strong>."
      : (filteredCount && !showFiltered ? `All ${filteredCount} item(s) hidden by Smart filter.` : `No ${S.esc(streamFilter.toUpperCase())} items found.`);

    app.innerHTML = `${dlgHtml}${head}
      <div class="toolbar">
        <div class="row row--between">
          <div class="tabs">
            <button class="ftab${streamFilter === "all" ? " active" : ""}" data-f="all" type="button">All (${counts.all})</button>
            <button class="ftab${streamFilter === "hls" ? " active" : ""}" data-f="hls" type="button">HLS (${counts.hls})</button>
            <button class="ftab${streamFilter === "mp4" ? " active" : ""}" data-f="mp4" type="button">Video (${counts.mp4})</button>
            ${extraTabs}
          </div>
          <div class="row row--nowrap">
            <button class="tbtn${config.smartFilterEnabled ? " on" : ""}" id="smartBtn" type="button">Smart</button>
            <button class="tbtn${config.shieldEnabled ? " on" : ""}" id="shieldBtn" type="button">Shield${tabState.popupsBlocked ? ` (${tabState.popupsBlocked})` : ""}</button>
          </div>
        </div>
        <div class="row row--between meta-line">
          <span>${tabState.popupsBlocked || 0} popups &middot; ${tabState.adsBlocked || 0} ads blocked</span>
          ${filteredCount ? `<button class="link-btn" id="hidBtn" type="button">${showFiltered ? `Hide (${filteredCount})` : `Show hidden (${filteredCount})`}</button>` : ""}
        </div>
      </div>
      <div class="body">${cardsHtml || `<div class="empty">${emptyTxt}</div>`}</div>
      ${foot}`;

    document.getElementById("scanBtn").onclick = async () => {
      if (!activeTab?.id) return;
      await sendMsg({ type: "TRIGGER_SCAN", tabId: activeTab.id });
      setTimeout(refreshData, 600);
    };
    document.getElementById("optsBtn").onclick = () => chrome.runtime.openOptionsPage();
    document.getElementById("dashBtn").onclick = () => openTab(config.serverOrigin);
    document.getElementById("extsBtn").onclick = () => openTab(`${config.serverOrigin}/extensions/`);
    document.getElementById("pillBtn").onclick = async () => {
      const next = !config.floatingPillEnabled;
      await sendMsg({ type: "SET_SETTING", values: { floatingPillEnabled: next } });
      config.floatingPillEnabled = next;
      render();
    };
    document.getElementById("smartBtn").onclick = async () => {
      const next = !config.smartFilterEnabled;
      await sendMsg({ type: "SET_SETTING", values: { smartFilterEnabled: next } });
      config.smartFilterEnabled = next;
      render();
    };
    document.getElementById("shieldBtn").onclick = async () => {
      const next = !config.shieldEnabled;
      await sendMsg({ type: "SET_SETTING", values: { shieldEnabled: next } });
      config.shieldEnabled = next;
      render();
    };
    const hidBtn = document.getElementById("hidBtn");
    if (hidBtn) hidBtn.onclick = () => { showFiltered = !showFiltered; render(); };

    app.querySelectorAll("[data-f]").forEach((b) => {
      b.onclick = () => { streamFilter = b.dataset.f || "all"; render(); };
    });
    app.querySelectorAll("[data-open-a2]").forEach((b) => {
      b.onclick = () => openTab(`${config.serverOrigin}/ariang/`);
    });
    app.querySelectorAll("[data-cp]").forEach((b) => {
      b.onclick = async () => {
        const it = list[Number(b.dataset.cp)];
        if (!it) return;
        const u = (it.variants && it.selectedVariantIdx != null && it.variants[it.selectedVariantIdx]?.url) || it.url;
        try { await navigator.clipboard.writeText(u); b.textContent = "Copied"; setTimeout(() => { b.textContent = "Copy"; }, 1200); } catch (_) {}
      };
    });
    app.querySelectorAll("[data-rm]").forEach((b) => {
      b.onclick = async () => {
        const it = list[Number(b.dataset.rm)];
        if (!it) return;
        await sendMsg({ type: "UPDATE_ITEM", tabId: activeTab.id, key: it.url, patch: { dismissed: true } });
        await refreshData();
      };
    });
    list.forEach((it, idx) => {
      const s = document.getElementById(`conn_${idx}`);
      if (s) s.onchange = async () => {
        it.selectedConns = s.value;
        await sendMsg({ type: "UPDATE_ITEM", tabId: activeTab.id, key: it.url, patch: { selectedConns: s.value } });
      };
    });
    app.querySelectorAll("[data-v]").forEach((b) => {
      b.onclick = async () => {
        const it = list[Number(b.dataset.i)];
        const vi = Number(b.dataset.v);
        const v = it?.variants?.[vi];
        if (!it || !v) return;
        it.selectedVariantIdx = vi;
        it.infoOk = true; it.infoErr = false;
        it.infoMsg = [v.resolution || v.label, v.estimated_bytes ? S.fmtBytes(v.estimated_bytes) : "", "selected"].filter(Boolean).join(" · ");
        await sendMsg({ type: "UPDATE_ITEM", tabId: activeTab.id, key: it.url, patch: { selectedVariantIdx: vi, infoOk: true, infoErr: false, infoMsg: it.infoMsg } });
        render();
      };
    });
    app.querySelectorAll("[data-insp]").forEach((b) => {
      b.onclick = async () => {
        const it = list[Number(b.dataset.insp)];
        if (!it) return;
        b.disabled = true;
        it.infoMsg = "Inspecting..."; it.infoOk = false; it.infoErr = false;
        render();
        const res = await sendMsg({ type: "INSPECT_ITEM", tabId: activeTab.id, key: it.url });
        if (res?.item) tabState.items[it.url] = res.item;
        render();
      };
    });
    app.querySelectorAll("[data-aria2]").forEach((b) => {
      b.onclick = async () => {
        const it = list[Number(b.dataset.aria2)];
        if (!it) return;
        b.disabled = true;
        await sendMsg({ type: "QUEUE_DOWNLOAD", tabId: activeTab.id, key: it.url });
        await refreshData();
      };
    });
    const openDlg = (it, idx, renameOnly) => {
      if (!it) return;
      const selV = Array.isArray(it.variants) && it.selectedVariantIdx != null ? it.variants[it.selectedVariantIdx] : null;
      const conns = Number(document.getElementById(`conn_${idx}`)?.value || it.selectedConns) || 8;
      dlgState = {
        key: it.url,
        targetUrl: selV?.url || it.url,
        quality: selV?.quality || selV?.label || undefined,
        connections: conns,
        mode: it.kind === "abyss" ? "abyss" : (selV ? "parallel" : "auto"),
        renameOnly,
        candidates: nameCandidates(it, selV?.url || it.url),
        draftName: it.customName || it.title || S.titleFromUrl(it.url, true) || "video",
        errMsg: "",
        metaLine: [selV?.resolution || it.kind.toUpperCase(), (selV?.estimated_bytes || it.fileSize) ? S.fmtBytes(selV?.estimated_bytes || it.fileSize) : "", `${conns}x`].filter(Boolean).join(" · "),
      };
      render();
    };
    app.querySelectorAll("[data-ren]").forEach((b) => {
      b.onclick = () => openDlg(list[Number(b.dataset.ren)], Number(b.dataset.ren), true);
    });
    app.querySelectorAll("[data-dl]").forEach((b) => {
      b.onclick = () => openDlg(list[Number(b.dataset.dl)], Number(b.dataset.dl), false);
    });

    if (dlgState) {
      const close = () => { dlgState = null; render(); };
      const inp = document.getElementById("dlgIn");
      const err = document.getElementById("dlgErr");
      document.getElementById("dlgBg").onclick = (e) => { if (e.target.id === "dlgBg") close(); };
      document.getElementById("dlgX").onclick = close;
      document.getElementById("dlgCancel").onclick = close;
      app.querySelectorAll("[data-pick]").forEach((c) => {
        c.onclick = () => {
          const n = dlgState.candidates[Number(c.dataset.pick)]?.name;
          if (n && inp) { inp.value = n; dlgState.draftName = n; inp.focus(); }
        };
      });
      inp?.addEventListener("input", () => { if (dlgState) dlgState.draftName = inp.value; if (err) err.textContent = ""; });
      document.getElementById("dlgForm").onsubmit = async (e) => {
        e.preventDefault();
        const st = dlgState;
        const val = S.cleanTitle(inp?.value || st.draftName);
        if (!val) { st.errMsg = "Enter a filename."; if (err) err.textContent = st.errMsg; inp?.focus(); return; }
        dlgState = null;
        if (st.renameOnly) {
          await sendMsg({ type: "UPDATE_ITEM", tabId: activeTab.id, key: st.key, patch: { customName: val.slice(0, 120), title: val.slice(0, 120) } });
          await refreshData();
        } else {
          await sendMsg({
            type: "QUEUE_DOWNLOAD",
            tabId: activeTab.id,
            key: st.key,
            targetUrl: st.targetUrl,
            filename: val,
            mode: st.mode,
            quality: st.quality,
            connections: st.connections,
          });
          await refreshData();
        }
      };
      requestAnimationFrame(() => { inp?.focus(); inp?.select(); });
    }
  }

  const tabs = await chrome.tabs.query({ active: true, currentWindow: true });
  activeTab = tabs[0] || null;
  await refreshData(true);
  setInterval(() => {
    const tag = document.activeElement?.tagName;
    if (!dlgState && tag !== "SELECT" && tag !== "INPUT" && document.visibilityState === "visible") {
      refreshData(false);
    }
  }, 1800);
})();
