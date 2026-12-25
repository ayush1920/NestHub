(async function () {
  "use strict";
  const originEl = document.getElementById("server-origin");
  const smartEl = document.getElementById("opt-smart");
  const shieldEl = document.getElementById("opt-shield");
  const pillEl = document.getElementById("opt-pill");
  const connsEl = document.getElementById("opt-conns");
  const statusEl = document.getElementById("status");
  const loginLink = document.getElementById("login-link");

  function setStatus(msg, cls = "") {
    statusEl.textContent = msg;
    statusEl.className = `status ${cls}`.trim();
  }

  function normOrigin(raw) {
    try {
      const u = new URL(String(raw || "").trim());
      if (!/^https?:$/.test(u.protocol)) return null;
      return u.origin;
    } catch {
      return null;
    }
  }

  let bundled = "http://127.0.0.1:8090";
  try {
    const r = await fetch(chrome.runtime.getURL("server_config.json"));
    if (r.ok) {
      const cfg = await r.json();
      if (cfg?.default_origin) bundled = String(cfg.default_origin).replace(/\/+$/, "");
    }
  } catch (_) {}

  const st = await chrome.storage.local.get([
    "serverOrigin",
    "smartFilterEnabled",
    "shieldEnabled",
    "floatingPillEnabled",
    "defaultConnections",
  ]);
  const origin = String(st.serverOrigin || bundled);
  originEl.value = origin;
  loginLink.href = `${origin}/login`;
  smartEl.checked = st.smartFilterEnabled !== false;
  shieldEl.checked = st.shieldEnabled !== false;
  pillEl.checked = Boolean(st.floatingPillEnabled);
  connsEl.value = String(st.defaultConnections || "8");

  async function save() {
    const clean = normOrigin(originEl.value);
    if (!clean) {
      setStatus("Enter a valid http:// or https:// server origin.", "err");
      return null;
    }
    originEl.value = clean;
    loginLink.href = `${clean}/login`;
    await new Promise((res) => {
      chrome.runtime.sendMessage({
        type: "SET_SETTING",
        values: {
          serverOrigin: clean,
          smartFilterEnabled: smartEl.checked,
          shieldEnabled: shieldEl.checked,
          floatingPillEnabled: pillEl.checked,
          defaultConnections: connsEl.value,
        },
      }, res);
    });
    setStatus(`Saved settings for ${clean}.`, "ok");
    return clean;
  }

  document.getElementById("save-btn").addEventListener("click", save);
  document.getElementById("test-btn").addEventListener("click", async () => {
    const clean = await save();
    if (!clean) return;
    setStatus("Testing connection...");
    chrome.runtime.sendMessage({ type: "TEST_CONNECTION", serverOrigin: clean }, (res) => {
      if (!res?.ok) {
        setStatus(`Unreachable: ${res?.error || "Connection failed"}`, "err");
      } else if (res.loggedIn) {
        setStatus(`Connected to ${res.origin} as ${res.user}.`, "ok");
      } else {
        setStatus(`Server reachable (${res.origin}), but not signed in yet. Open Sign In to sync token.`, "");
      }
    });
  });
})();
