(() => {
  const ROOM_PREFIX = "lanxfer-web-v1-";
  // Use the largest SCTP message the browser negotiates (256 KiB on Chrome /
  // Android, 64 KiB fallback for older Safari/Firefox).
  const MAX_CHUNK_SIZE = 256 * 1024;
  const FALLBACK_CHUNK_SIZE = 64 * 1024;
  const BUFFER_HIGH = 8 * 1024 * 1024;
  const BUFFER_LOW = 4 * 1024 * 1024;
  const WRITE_BATCH_BYTES = 2 * 1024 * 1024;

  // STUN discovers public addresses; TURN relays traffic when a direct path is
  // blocked (different networks, CGNAT/cellular, guest Wi-Fi or iOS restrictions).
  // Closest relays first so ICE prefers the lowest-latency path when relaying.
  // DTLS still encrypts traffic end to end through relays.
  const ICE_SERVERS = [
    { urls: "stun:stun.l.google.com:19302" },
    { urls: "stun:stun1.l.google.com:19302" },
    { urls: "stun:stun.cloudflare.com:3478" },
    {
      urls: [
        "turn:152.67.9.43:3478",
        "turn:152.67.9.43:3478?transport=tcp",
        "turn:152.67.9.43:443?transport=tcp",
      ],
      username: "contus",
      credential: "SAE@admin",
    },
    {
      urls: [
        "turn:146.190.244.213:3478",
        "turn:146.190.244.213:3478?transport=tcp",
        "turn:turn.quickblox.com:3478",
        "turn:turn.quickblox.com:3478?transport=tcp",
      ],
      username: "quickblox",
      credential: "baccb97ba2d92d71e26eb9886da5f1e0",
    },
    {
      urls: [
        "turn:188.40.107.24:3478",
        "turn:188.40.107.24:3478?transport=tcp",
        "turn:turn.bettercrewl.ink:3478",
        "turn:turn.bettercrewl.ink:3478?transport=tcp",
      ],
      username: "M9DRVaByiujoXeuYAAAG",
      credential: "TpHR9HQNZ8taxjb3",
    },
    {
      urls: [
        "turn:47.96.130.35:3478",
        "turn:47.96.130.35:3478?transport=tcp",
      ],
      username: "webrtc",
      credential: "Webrtc987123654",
    },
  ];

  // Short-lived Cloudflare Realtime TURN credentials come from our Worker
  // (turn-worker/). If it is unreachable the public relays above still work.
  // Direct connections are preferred by ICE; Cloudflare is only used for relay.
  const TURN_CREDENTIALS_URL = "https://lanxfer-turn.adobe-webdev2000.workers.dev/turn-credentials";
  const ICE_CREDENTIALS_TIMEOUT_MS = 4000;
  const ICE_CREDENTIALS_CACHE_MS = 55 * 60 * 1000;
  let cloudflareIceCache = null; // { servers, expiresAt }
  let cloudflareIcePromise = null;

  const loadIceServers = async () => {
    if (!cloudflareIceCache || cloudflareIceCache.expiresAt <= Date.now()) {
      if (!cloudflareIcePromise) {
        cloudflareIcePromise = (async () => {
          const ctrl = new AbortController();
          const timer = setTimeout(() => ctrl.abort(), ICE_CREDENTIALS_TIMEOUT_MS);
          try {
            const res = await fetch(TURN_CREDENTIALS_URL, { signal: ctrl.signal, cache: "no-store" });
            if (!res.ok) throw new Error(`HTTP ${res.status}`);
            const data = await res.json();
            const servers = Array.isArray(data.iceServers) ? data.iceServers : [];
            if (!servers.length) throw new Error("No ICE servers");
            cloudflareIceCache = { servers, expiresAt: Date.now() + ICE_CREDENTIALS_CACHE_MS };
            return servers;
          } catch (_) {
            return [];
          } finally {
            clearTimeout(timer);
            cloudflareIcePromise = null;
          }
        })();
      }
      await cloudflareIcePromise;
    }
    const cloudflare = cloudflareIceCache ? cloudflareIceCache.servers : [];
    return [...cloudflare, ...ICE_SERVERS];
  };

  const STORAGE = {
    theme: "lanxfer-theme",
    scale: "lanxfer-text-scale",
    deviceName: "lanxfer-web-device-name",
    conflict: "lanxfer-web-conflict",
    history: "lanxfer-web-history",
    trusted: "lanxfer-web-trusted",
    notify: "lanxfer-web-notify",
  };

  // Elements
  const html = document.documentElement;
  const themeToggle = document.getElementById("theme-toggle");
  const themeLabel = document.getElementById("theme-label");
  const connBadge = document.getElementById("conn-badge");
  const txBadge = document.getElementById("tx-badge");
  const myPinEl = document.getElementById("my-pin");
  const copyPinBtn = document.getElementById("copy-pin-btn");
  const newPinBtn = document.getElementById("new-pin-btn");
  const copyLinkBtn = document.getElementById("copy-link-btn");
  const qrWrap = document.getElementById("qr-wrap");
  const qrBox = document.getElementById("qr-box");
  const joinForm = document.getElementById("join-form");
  const joinPinInput = document.getElementById("join-pin");
  const statusText = document.getElementById("status-text");
  const connectGrid = document.getElementById("connect-grid");
  const transferPanel = document.getElementById("transfer-panel");
  const connectedTitle = document.getElementById("connected-title");
  const disconnectBtn = document.getElementById("disconnect-btn");
  const dropzone = document.getElementById("dropzone");
  const fileInput = document.getElementById("file-input");
  const folderInput = document.getElementById("folder-input");
  const pickFilesBtn = document.getElementById("pick-files-btn");
  const pickFolderBtn = document.getElementById("pick-folder-btn");
  const queueWrap = document.getElementById("queue-wrap");
  const queueSummary = document.getElementById("queue-summary");
  const queueList = document.getElementById("queue-list");
  const clearQueueBtn = document.getElementById("clear-queue-btn");
  const sendQueueBtn = document.getElementById("send-queue-btn");
  const incomingCard = document.getElementById("incoming-card");
  const incomingTitle = document.getElementById("incoming-title");
  const incomingMeta = document.getElementById("incoming-meta");
  const acceptBtn = document.getElementById("accept-btn");
  const declineBtn = document.getElementById("decline-btn");
  const transfersEmpty = document.getElementById("transfers-empty");
  const progressList = document.getElementById("progress-list");
  const historyEmpty = document.getElementById("history-empty");
  const historyList = document.getElementById("history-list");
  const clearHistoryBtn = document.getElementById("clear-history-btn");
  const deviceNameInput = document.getElementById("device-name-input");
  const conflictSelect = document.getElementById("conflict-select");
  const pickDestBtn = document.getElementById("pick-dest-btn");
  const resetDestBtn = document.getElementById("reset-dest-btn");
  const saveDirLabel = document.getElementById("save-dir-label");
  const setLightBtn = document.getElementById("set-light-btn");
  const setDarkBtn = document.getElementById("set-dark-btn");
  const notifyBtn = document.getElementById("notify-btn");
  const trustedEmpty = document.getElementById("trusted-empty");
  const trustedList = document.getElementById("trusted-list");
  const confirmModal = document.getElementById("confirm-modal");
  const confirmBody = document.getElementById("confirm-body");
  const confirmKeep = document.getElementById("confirm-keep");
  const confirmCancel = document.getElementById("confirm-cancel");
  const openScannerBtn = document.getElementById("open-scanner-btn");
  const closeScannerBtn = document.getElementById("close-scanner-btn");
  const qrScanModal = document.getElementById("qr-scan-modal");
  const qrScanStatus = document.getElementById("qr-scan-status");
  const toastEl = document.getElementById("toast");

  let html5Scanner = null;

  // State
  let peer = null;
  let activeConn = null;
  let peerName = "Remote device";
  let myPin = "";
  let toastTimer = null;
  let destDirHandle = null;
  let selectedQueue = []; // File[]
  let seenNames = new Set(); // tracks duplicates within session when no directory handle
  let pendingOffer = null;
  let activeSend = null; // { id, paused, cancelled, row, wakePause }
  let activeRecv = null; // { id, name, size, mime, writable, writeQueue, writeQueueBytes, chunks, received, paused, cancelled, startedAt, lastUi, row }
  let resolveAccept = null;
  let pendingCancelTarget = null; // { id, side }
  let pendingConn = null;
  let connectTimer = null;
  let peerOpen = false;
  let hostPin = "";
  const CONNECT_TIMEOUT_MS = 30000;

  const clearConnectTimer = () => {
    if (connectTimer) {
      clearTimeout(connectTimer);
      connectTimer = null;
    }
  };

  // Settings init
  const defaultDeviceName = () => {
    const ua = navigator.userAgent;
    if (/iPhone/i.test(ua)) return "iPhone Browser";
    if (/iPad/i.test(ua)) return "iPad Browser";
    if (/Android/i.test(ua)) return "Android Browser";
    if (/Windows/i.test(ua)) return "Windows Browser";
    if (/Mac/i.test(ua)) return "Mac Browser";
    return "Web Device";
  };

  let deviceName = localStorage.getItem(STORAGE.deviceName) || defaultDeviceName();
  let conflictPolicy = localStorage.getItem(STORAGE.conflict) || "keep_both";
  let notificationsEnabled = localStorage.getItem(STORAGE.notify) === "1";
  deviceNameInput.value = deviceName;
  conflictSelect.value = conflictPolicy;

  const applyTheme = (theme) => {
    html.setAttribute("data-theme", theme);
    localStorage.setItem(STORAGE.theme, theme);
    themeLabel.textContent = theme === "dark" ? "Light" : "Dark";
    setLightBtn.classList.toggle("primary", theme === "light");
    setDarkBtn.classList.toggle("primary", theme === "dark");
  };
  applyTheme(localStorage.getItem(STORAGE.theme) || "dark");

  const applyScale = (scale) => {
    document.body.style.fontSize = `${Math.round(scale * 100)}%`;
    localStorage.setItem(STORAGE.scale, String(scale));
    document.querySelectorAll(".text-size-btn").forEach((b) => {
      b.classList.toggle("primary", Number(b.dataset.scale) === scale);
    });
  };
  applyScale(Number(localStorage.getItem(STORAGE.scale) || "1"));

  const syncNotifyBtn = () => {
    if (!("Notification" in window)) {
      notifyBtn.textContent = "Unavailable";
      notifyBtn.disabled = true;
      return;
    }
    notifyBtn.textContent = notificationsEnabled && Notification.permission === "granted" ? "On" : "Enable";
    notifyBtn.classList.toggle("primary", notificationsEnabled && Notification.permission === "granted");
  };
  syncNotifyBtn();

  // Save-location handling. The File System Access API lets Chromium-based
  // browsers pick a folder (or a file per transfer). Chosen folder handles are
  // stored in IndexedDB so the selection survives reloads; permission is
  // re-checked/requested when needed. Browsers without the API can still use
  // the system share sheet ("Save to…") on completed files.
  const DEST_DB = "lanxfer-web";
  const DEST_STORE = "handles";
  const DEST_KEY = "destDir";

  const idbOpen = () =>
    new Promise((resolve, reject) => {
      if (!("indexedDB" in window)) {
        reject(new Error("IndexedDB unavailable"));
        return;
      }
      const req = indexedDB.open(DEST_DB, 1);
      req.onupgradeneeded = () => {
        if (!req.result.objectStoreNames.contains(DEST_STORE)) {
          req.result.createObjectStore(DEST_STORE);
        }
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => reject(req.error);
    });

  const idbGet = async (key) => {
    const db = await idbOpen();
    try {
      return await new Promise((resolve, reject) => {
        const tx = db.transaction(DEST_STORE, "readonly");
        const req = tx.objectStore(DEST_STORE).get(key);
        req.onsuccess = () => resolve(req.result || null);
        req.onerror = () => reject(req.error);
      });
    } finally {
      db.close();
    }
  };

  const idbSet = async (key, value) => {
    const db = await idbOpen();
    try {
      await new Promise((resolve, reject) => {
        const tx = db.transaction(DEST_STORE, "readwrite");
        tx.objectStore(DEST_STORE).put(value, key);
        tx.oncomplete = () => resolve();
        tx.onerror = () => reject(tx.error);
        tx.onabort = () => reject(tx.error);
      });
    } finally {
      db.close();
    }
  };

  const idbDelete = async (key) => {
    const db = await idbOpen();
    try {
      await new Promise((resolve, reject) => {
        const tx = db.transaction(DEST_STORE, "readwrite");
        tx.objectStore(DEST_STORE).delete(key);
        tx.oncomplete = () => resolve();
        tx.onerror = () => reject(tx.error);
        tx.onabort = () => reject(tx.error);
      });
    } finally {
      db.close();
    }
  };

  const canPickFolder = () => typeof window.showDirectoryPicker === "function";
  const canPickFile = () => typeof window.showSaveFilePicker === "function";

  const handlePermission = async (handle, request = false) => {
    try {
      if (!handle || typeof handle.queryPermission !== "function") return "granted";
      let state = await handle.queryPermission({ mode: "readwrite" });
      if (state !== "granted" && request && typeof handle.requestPermission === "function") {
        state = await handle.requestPermission({ mode: "readwrite" });
      }
      return state;
    } catch (_) {
      return "prompt";
    }
  };

  const updateSaveDirUI = (needsPermission = false) => {
    if (destDirHandle) {
      saveDirLabel.textContent = needsPermission
        ? `${destDirHandle.name} (tap Change to re-allow access)`
        : destDirHandle.name;
      resetDestBtn.hidden = false;
      pickDestBtn.hidden = false;
      return;
    }
    resetDestBtn.hidden = true;
    pickDestBtn.hidden = false;
    if (canPickFile()) {
      saveDirLabel.textContent = "Ask where to save each file";
    } else if (canPickFolder()) {
      saveDirLabel.textContent = "Browser Downloads (tap Change to choose a folder)";
    } else {
      saveDirLabel.textContent = "Browser Downloads (browser cannot choose a folder)";
    }
  };
  updateSaveDirUI();

  const restoreDestDir = async () => {
    if (!canPickFolder()) return;
    try {
      const stored = await idbGet(DEST_KEY);
      if (!stored || typeof stored.queryPermission !== "function") return;
      const state = await handlePermission(stored, false);
      if (state === "denied") {
        try { await idbDelete(DEST_KEY); } catch (_) {}
        return;
      }
      destDirHandle = stored;
      updateSaveDirUI(state !== "granted");
    } catch (_) {}
  };
  restoreDestDir();

  // Helpers
  const fmtBytes = (b) => {
    if (b >= 1024 ** 3) return `${(b / 1024 ** 3).toFixed(2)} GB`;
    if (b >= 1024 ** 2) return `${(b / 1024 ** 2).toFixed(1)} MB`;
    if (b >= 1024) return `${(b / 1024).toFixed(1)} KB`;
    return `${b} B`;
  };

  const fmtEta = (sec) => {
    if (!isFinite(sec) || sec <= 0) return "—";
    if (sec >= 60) return `${Math.floor(sec / 60)}m ${Math.round(sec % 60)}s left`;
    return `${Math.round(sec)}s left`;
  };

  const showToast = (msg) => {
    toastEl.textContent = msg;
    toastEl.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => (toastEl.hidden = true), 3000);
  };

  const maybeNotify = (title, body) => {
    if (notificationsEnabled && "Notification" in window && Notification.permission === "granted") {
      try {
        new Notification(title, { body });
      } catch (_) {}
    }
  };

  const switchTab = (tabName) => {
    document.querySelectorAll(".web-tab").forEach((b) => {
      b.classList.toggle("active", b.dataset.tab === tabName);
    });
    document.querySelectorAll(".tab-panel").forEach((p) => {
      p.hidden = p.id !== `tab-${tabName}`;
    });
  };
  document.querySelectorAll(".web-tab").forEach((b) => {
    b.addEventListener("click", () => switchTab(b.dataset.tab));
  });

  const setStatus = (msg) => {
    statusText.textContent = msg;
  };

  const sendCtrl = (conn, obj) => {
    if (conn && conn.open) conn.send(JSON.stringify(obj));
  };

  const updateActiveBadge = () => {
    const count = progressList.querySelectorAll(".progress-item").length;
    transfersEmpty.hidden = count > 0;
    txBadge.textContent = String(count);
    txBadge.hidden = count === 0;
  };

  // History storage
  const loadJson = (key, fallback) => {
    try {
      return JSON.parse(localStorage.getItem(key) || "null") ?? fallback;
    } catch (_) {
      return fallback;
    }
  };
  const saveJson = (key, val) => {
    try {
      localStorage.setItem(key, JSON.stringify(val));
    } catch (_) {}
  };

  const addHistory = (entry) => {
    const list = loadJson(STORAGE.history, []);
    list.unshift({ ...entry, when: new Date().toLocaleString() });
    saveJson(STORAGE.history, list.slice(0, 100));
    renderHistory();
  };

  const renderHistory = () => {
    const list = loadJson(STORAGE.history, []);
    historyEmpty.hidden = list.length > 0;
    historyList.innerHTML = "";
    for (const item of list) {
      const div = document.createElement("div");
      div.className = "history-row";
      div.innerHTML = `
        <div class="history-info">
          <strong></strong>
          <small></small>
        </div>
        <span class="badge small ${item.state === "Completed" ? "" : "warn-badge"}"></span>
      `;
      div.querySelector("strong").textContent = item.name;
      div.querySelector("small").textContent = `${item.direction} • ${item.peer} • ${fmtBytes(item.size)} • ${item.when}`;
      div.querySelector(".badge").textContent = item.state;
      historyList.appendChild(div);
    }
  };
  renderHistory();

  // Trusted/recent paired devices storage
  const addTrusted = (name) => {
    const list = loadJson(STORAGE.trusted, []).filter((d) => d.name !== name);
    list.unshift({ name, lastSeen: new Date().toLocaleString() });
    saveJson(STORAGE.trusted, list.slice(0, 20));
    renderTrusted();
  };

  const renderTrusted = () => {
    const list = loadJson(STORAGE.trusted, []);
    trustedEmpty.hidden = list.length > 0;
    trustedList.innerHTML = "";
    for (const dev of list) {
      const div = document.createElement("div");
      div.className = "history-row";
      div.innerHTML = `
        <div class="history-info">
          <strong></strong>
          <small></small>
        </div>
        <button class="pill-btn danger compact-btn" type="button">Revoke</button>
      `;
      div.querySelector("strong").textContent = dev.name;
      div.querySelector("small").textContent = `Paired • ${dev.lastSeen}`;
      div.querySelector("button").addEventListener("click", () => {
        const next = loadJson(STORAGE.trusted, []).filter((d) => d.name !== dev.name);
        saveJson(STORAGE.trusted, next);
        renderTrusted();
        showToast(`Revoked ${dev.name}`);
      });
      trustedList.appendChild(div);
    }
  };
  renderTrusted();

  // Selection Queue with per-item X remove
  const renderQueue = () => {
    queueWrap.hidden = selectedQueue.length === 0;
    const totalBytes = selectedQueue.reduce((s, f) => s + f.size, 0);
    queueSummary.textContent = `${selectedQueue.length} item(s) • ${fmtBytes(totalBytes)}`;
    queueList.innerHTML = "";
    selectedQueue.forEach((file, idx) => {
      const row = document.createElement("div");
      row.className = "queue-row";
      const label = file.webkitRelativePath || file.name;
      row.innerHTML = `
        <span class="queue-name"></span>
        <span class="queue-size"></span>
        <button class="queue-remove" type="button" aria-label="Remove item">&times;</button>
      `;
      row.querySelector(".queue-name").textContent = label;
      row.querySelector(".queue-size").textContent = fmtBytes(file.size);
      row.querySelector(".queue-remove").addEventListener("click", () => {
        selectedQueue.splice(idx, 1);
        renderQueue();
      });
      queueList.appendChild(row);
    });
  };

  const addFilesToQueue = (files) => {
    const arr = Array.from(files);
    if (!arr.length) return;
    selectedQueue.push(...arr);
    renderQueue();
    showToast(`Added ${arr.length} item(s)`);
  };

  // Duplicate conflict resolver & safe nested folder helper
  const sanitizeRelSegments = (rawRel) =>
    String(rawRel || "")
      .replace(/\\/g, "/")
      .split("/")
      .map((s) => s.replace(/[<>:"|?*\x00-\x1f]/g, "_").trim())
      .filter((s) => s && s !== "." && s !== "..");

  const ensureSubdirHandle = async (rootDir, dirSegments) => {
    let cur = rootDir;
    for (const seg of dirSegments) {
      cur = await cur.getDirectoryHandle(seg, { create: true });
    }
    return cur;
  };

  const createBlake3Hasher = async () => {
    if (window.hashwasm && typeof window.hashwasm.createBLAKE3 === "function") {
      try {
        return await window.hashwasm.createBLAKE3();
      } catch (_) {}
    }
    return null;
  };

  const keepBothName = (name, existsFn) => {
    const dot = name.lastIndexOf(".");
    const base = dot > 0 ? name.slice(0, dot) : name;
    const ext = dot > 0 ? name.slice(dot) : "";
    let i = 1;
    let candidate = `${base} (${i})${ext}`;
    while (existsFn(candidate)) {
      i += 1;
      candidate = `${base} (${i})${ext}`;
    }
    return candidate;
  };

  const dirFileExists = async (dirHandle, name) => {
    try {
      await dirHandle.getFileHandle(name, { create: false });
      return true;
    } catch (_) {
      return false;
    }
  };

  const resolveDestName = async (rawRelPath, targetDirHandle) => {
    const segs = sanitizeRelSegments(rawRelPath);
    const safeName = segs.pop() || "file";
    const key = segs.length ? `${segs.join("/")}/${safeName}` : safeName;
    let exists = seenNames.has(key);
    if (!exists && targetDirHandle) {
      exists = await dirFileExists(targetDirHandle, safeName);
    }
    if (!exists) return { action: "save", name: safeName, key };

    if (conflictPolicy === "replace") return { action: "save", name: safeName, key };
    if (conflictPolicy === "skip") return { action: "skip", name: safeName, key };
    if (conflictPolicy === "ask") {
      const ok = window.confirm(`"${key}" already exists. Click OK to replace it, or Cancel to keep both.`);
      if (ok) return { action: "save", name: safeName, key };
    }
    // Keep Both
    let candidate = keepBothName(safeName, (n) => seenNames.has(segs.length ? `${segs.join("/")}/${n}` : n));
    if (targetDirHandle) {
      let i = 1;
      const dot = safeName.lastIndexOf(".");
      const base = dot > 0 ? safeName.slice(0, dot) : safeName;
      const ext = dot > 0 ? safeName.slice(dot) : "";
      while (
        seenNames.has(segs.length ? `${segs.join("/")}/${candidate}` : candidate) ||
        (await dirFileExists(targetDirHandle, candidate))
      ) {
        i += 1;
        candidate = `${base} (${i})${ext}`;
      }
    }
    return { action: "save", name: candidate, key: segs.length ? `${segs.join("/")}/${candidate}` : candidate };
  };

  // Transfer card UI with Pause / Resume / Cancel
  const createRow = (id, name, total, side, directionLabel) => {
    const row = document.createElement("div");
    row.className = "progress-item";
    row.id = `row-${id}`;
    row.innerHTML = `
      <div class="progress-head">
        <strong class="progress-name"></strong>
        <span class="progress-state">${directionLabel}</span>
      </div>
      <div class="progress-track"><div class="progress-fill"></div></div>
      <div class="progress-meta">
        <span class="progress-bytes">0 B / ${fmtBytes(total)}</span>
        <span class="progress-speed">Starting&hellip;</span>
      </div>
      <div class="btn-row progress-actions" style="margin-top:10px; justify-content:flex-end;">
        <button class="pill-btn compact-btn toggle-pause-btn" type="button">Pause</button>
        <button class="pill-btn danger compact-btn cancel-btn" type="button">Cancel</button>
      </div>
    `;
    row.querySelector(".progress-name").textContent = name;
    row.querySelector(".toggle-pause-btn").addEventListener("click", () => {
      togglePause(id, side);
    });
    row.querySelector(".cancel-btn").addEventListener("click", () => {
      pendingCancelTarget = { id, side, name };
      confirmBody.textContent = `Stop transferring "${name}"?`;
      confirmModal.hidden = false;
    });
    progressList.prepend(row);
    updateActiveBadge();
    return row;
  };

  const setRowPausedVisual = (row, paused) => {
    if (!row) return;
    const btn = row.querySelector(".toggle-pause-btn");
    const st = row.querySelector(".progress-state");
    const sp = row.querySelector(".progress-speed");
    if (btn) {
      btn.textContent = paused ? "Resume" : "Pause";
      btn.classList.toggle("primary", paused);
    }
    if (st) st.textContent = paused ? "Paused" : "Transferring";
    if (sp && paused) sp.textContent = "Paused";
  };

  const removeRow = (id) => {
    const el = document.getElementById(`row-${id}`);
    if (el) el.remove();
    updateActiveBadge();
  };

  const updateRow = (row, done, total, speedText, stateText, hideActions = false) => {
    if (!row) return;
    const pct = total > 0 ? Math.min(100, (done / total) * 100) : 100;
    row.querySelector(".progress-fill").style.width = `${pct}%`;
    row.querySelector(".progress-bytes").textContent = `${fmtBytes(done)} / ${fmtBytes(total)}`;
    row.querySelector(".progress-speed").textContent = speedText;
    if (stateText) row.querySelector(".progress-state").textContent = stateText;
    if (hideActions) {
      const act = row.querySelector(".progress-actions");
      if (act) act.hidden = true;
    }
  };

  // For browsers that cannot pick a save folder/file (iOS Safari, Firefox, older
  // Android browsers), let the receiver open the system share sheet on a
  // completed file and pick "Save to Files" / another app or folder.
  const addShareSaveButton = (row, blob, name, mime) => {
    if (!row || typeof navigator.share !== "function" || typeof File !== "function") return;
    let file;
    try {
      file = new File([blob], name, { type: mime || blob.type || "application/octet-stream" });
    } catch (_) {
      return;
    }
    let shareable = false;
    try {
      shareable = typeof navigator.canShare === "function" ? navigator.canShare({ files: [file] }) : true;
    } catch (_) {
      shareable = false;
    }
    if (!shareable) return;
    const wrap = document.createElement("div");
    wrap.className = "btn-row";
    wrap.style.cssText = "margin-top:10px; justify-content:flex-end;";
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "pill-btn compact-btn";
    btn.textContent = "Save to…";
    btn.title = "Open the system share sheet to choose a folder or app";
    btn.addEventListener("click", async () => {
      try {
        await navigator.share({ files: [file], title: name });
      } catch (err) {
        if (!err || err.name !== "AbortError") showToast("Could not open the share sheet");
      }
    });
    wrap.appendChild(btn);
    row.appendChild(wrap);
  };

  const togglePause = (id, side) => {
    if (side === "send" && activeSend && activeSend.id === id) {
      activeSend.paused = !activeSend.paused;
      setRowPausedVisual(activeSend.row, activeSend.paused);
      sendCtrl(activeConn, { type: activeSend.paused ? "pause" : "resume", id });
      if (!activeSend.paused && activeSend.wakePause) {
        activeSend.wakePause();
        activeSend.wakePause = null;
      }
      showToast(activeSend.paused ? "Paused transfer" : "Resumed transfer");
    } else if (side === "recv" && activeRecv && activeRecv.id === id) {
      activeRecv.paused = !activeRecv.paused;
      setRowPausedVisual(activeRecv.row, activeRecv.paused);
      sendCtrl(activeConn, { type: activeRecv.paused ? "pause" : "resume", id });
      showToast(activeRecv.paused ? "Paused transfer" : "Resumed transfer");
    }
  };

  const cancelTransfer = async (id, side, name, notifyPeer = true) => {
    if (notifyPeer) sendCtrl(activeConn, { type: "cancel", id });
    if (side === "send" && activeSend && activeSend.id === id) {
      activeSend.cancelled = true;
      if (activeSend.wakePause) activeSend.wakePause();
      addHistory({ name: name || activeSend.name, size: activeSend.size, direction: "Sent", peer: peerName, state: "Cancelled" });
      activeSend = null;
    }
    if (side === "recv" && activeRecv && activeRecv.id === id) {
      const recv = activeRecv;
      activeRecv = null;
      if (recv.writable) {
        try {
          await recv.writable.abort();
        } catch (_) {}
      }
      addHistory({ name: name || recv.name, size: recv.size, direction: "Received", peer: peerName, state: "Cancelled" });
    }
    removeRow(id);
    showToast("Transfer cancelled");
  };

  confirmKeep.addEventListener("click", () => {
    pendingCancelTarget = null;
    confirmModal.hidden = true;
  });
  confirmCancel.addEventListener("click", () => {
    if (pendingCancelTarget) {
      const { id, side, name } = pendingCancelTarget;
      pendingCancelTarget = null;
      confirmModal.hidden = true;
      cancelTransfer(id, side, name, true);
    }
  });

  // WebRTC Connection & Protocol
  const flushRecvBatch = async (recv) => {
    if (!recv.writable || recv.writeQueue.length === 0) return;
    const parts = recv.writeQueue;
    recv.writeQueue = [];
    recv.writeQueueBytes = 0;
    await recv.writable.write(new Blob(parts));
  };

  const updateConnectionPath = async (conn) => {
    if (!conn || activeConn !== conn) return;
    try {
      const pc = conn.peerConnection;
      if (!pc || typeof pc.getStats !== "function") return;
      const stats = await pc.getStats();
      let pair = null;
      let selectedId = null;
      stats.forEach((report) => {
        if (report.type === "transport" && report.selectedCandidatePairId) {
          selectedId = report.selectedCandidatePairId;
        }
      });
      if (selectedId) pair = stats.get(selectedId);
      if (!pair) {
        stats.forEach((report) => {
          if (report.type === "candidate-pair" && (report.selected || report.nominated) && report.state === "succeeded") {
            pair = report;
          }
        });
      }
      if (!pair) return;
      const local = stats.get(pair.localCandidateId);
      const remote = stats.get(pair.remoteCandidateId);
      const relayed = local?.candidateType === "relay" || remote?.candidateType === "relay";
      if (activeConn === conn) {
        connBadge.textContent = relayed ? "Connected via relay" : "Connected directly";
      }
    } catch (_) {}
  };

  const bindConnection = (conn, fallbackLabel) => {
    activeConn = conn;
    let connOpened = false;
    conn.on("open", () => {
      connOpened = true;
      if (pendingConn === conn) pendingConn = null;
      clearConnectTimer();
      if (conn.dataChannel) {
        conn.dataChannel.binaryType = "arraybuffer";
        conn.dataChannel.bufferedAmountLowThreshold = BUFFER_LOW;
      }
      sendCtrl(conn, { type: "hello", name: deviceName });
      connectGrid.hidden = true;
      transferPanel.hidden = false;
      connBadge.textContent = "Connected directly";
      connectedTitle.textContent = fallbackLabel || "Connected";
      setStatus("Connected — ready to share files.");
      showToast("Devices connected!");
      updateConnectionPath(conn);
      setTimeout(() => updateConnectionPath(conn), 750);
    });

    conn.on("data", async (raw) => {
      if (raw instanceof Blob) {
        raw = await raw.arrayBuffer();
      }
      // Raw binary chunk
      if (raw instanceof ArrayBuffer || ArrayBuffer.isView(raw)) {
        if (!activeRecv) return;
        const u8 = raw instanceof ArrayBuffer
          ? new Uint8Array(raw)
          : new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);

        if (activeRecv.hasher) activeRecv.hasher.update(u8);
        if (activeRecv.writable) {
          activeRecv.writeQueue.push(u8);
          activeRecv.writeQueueBytes += u8.byteLength;
          if (activeRecv.writeQueueBytes >= WRITE_BATCH_BYTES) {
            await flushRecvBatch(activeRecv);
          }
        } else {
          activeRecv.chunks.push(u8);
        }

        activeRecv.received += u8.byteLength;
        const now = performance.now();
        if (now - activeRecv.lastUi > 120 || activeRecv.received >= activeRecv.size) {
          activeRecv.lastUi = now;
          const elapsed = Math.max(0.001, (now - activeRecv.startedAt) / 1000);
          const bps = activeRecv.received / elapsed;
          const eta = bps > 0 ? fmtEta((activeRecv.size - activeRecv.received) / bps) : "—";
          updateRow(
            activeRecv.row,
            activeRecv.received,
            activeRecv.size,
            `${fmtBytes(bps)}/s • ${eta}`,
            activeRecv.paused ? "Paused" : "Receiving"
          );
        }
        return;
      }

      // Control JSON
      let data = raw;
      if (typeof raw === "string") {
        try {
          data = JSON.parse(raw);
        } catch (_) {
          return;
        }
      }
      if (!data || typeof data !== "object") return;

      if (data.type === "hello" && data.name) {
        peerName = String(data.name).slice(0, 40);
        connectedTitle.textContent = `Connected to ${peerName}`;
        addTrusted(peerName);
      } else if (data.type === "offer") {
        pendingOffer = data;
        incomingTitle.textContent = `Incoming: ${data.name}`;
        incomingMeta.textContent = `From ${peerName} • ${fmtBytes(data.size)}`;
        incomingCard.hidden = false;
        switchTab("pair");
        maybeNotify("Incoming file", `${peerName} wants to send ${data.name}`);
        showToast(`Incoming file: ${data.name}`);
      } else if (data.type === "accept" && data.id === currentSendId) {
        if (resolveAccept) resolveAccept({ accepted: true });
      } else if (data.type === "decline" && data.id === currentSendId) {
        if (resolveAccept) resolveAccept({ accepted: false, reason: data.reason || "Declined" });
      } else if (data.type === "pause") {
        if (activeSend && activeSend.id === data.id) {
          activeSend.paused = true;
          setRowPausedVisual(activeSend.row, true);
        }
        if (activeRecv && activeRecv.id === data.id) {
          activeRecv.paused = true;
          setRowPausedVisual(activeRecv.row, true);
        }
      } else if (data.type === "resume") {
        if (activeSend && activeSend.id === data.id) {
          activeSend.paused = false;
          setRowPausedVisual(activeSend.row, false);
          if (activeSend.wakePause) {
            activeSend.wakePause();
            activeSend.wakePause = null;
          }
        }
        if (activeRecv && activeRecv.id === data.id) {
          activeRecv.paused = false;
          setRowPausedVisual(activeRecv.row, false);
        }
      } else if (data.type === "cancel") {
        if (activeSend && activeSend.id === data.id) {
          await cancelTransfer(data.id, "send", activeSend.name, false);
        } else if (activeRecv && activeRecv.id === data.id) {
          await cancelTransfer(data.id, "recv", activeRecv.name, false);
        }
      } else if (data.type === "done" && activeRecv && data.id === activeRecv.id) {
        const recv = activeRecv;
        activeRecv = null;
        const actualHash = recv.hasher ? recv.hasher.digest("hex") : null;
        const hashOk = !data.blake3 || !actualHash || data.blake3 === actualHash;
        if (recv.writable) {
          await flushRecvBatch(recv);
          if (hashOk) {
            await recv.writable.close();
          } else {
            try { await recv.writable.abort(); } catch (_) {}
          }
        } else if (hashOk) {
          const blob = new Blob(recv.chunks, { type: recv.mime || "application/octet-stream" });
          const a = document.createElement("a");
          a.href = URL.createObjectURL(blob);
          a.download = recv.name;
          document.body.appendChild(a);
          a.click();
          setTimeout(() => {
            URL.revokeObjectURL(a.href);
            a.remove();
          }, 1000);
          addShareSaveButton(recv.row, blob, recv.name, recv.mime);
        }
        if (hashOk) {
          seenNames.add(recv.key || recv.name);
          const verifiedLabel = actualHash && data.blake3 ? "Verified (BLAKE3)" : "Saved";
          updateRow(recv.row, recv.size, recv.size, verifiedLabel, "Completed", true);
          addHistory({ name: recv.key || recv.name, size: recv.size, direction: "Received", peer: peerName, state: "Completed" });
          maybeNotify("File received", recv.name);
          showToast(actualHash && data.blake3 ? `Verified & saved ${recv.name}` : `Saved ${recv.name}`);
        } else {
          updateRow(recv.row, recv.received, recv.size, "Checksum mismatch!", "Error", true);
          addHistory({ name: recv.key || recv.name, size: recv.size, direction: "Received", peer: peerName, state: "Failed" });
          showToast(`Checksum mismatch on ${recv.name} — file discarded`);
        }
      }
    });

    conn.on("iceStateChanged", (iceState) => {
      if (connOpened || pendingConn !== conn) return;
      if (iceState === "checking") {
        setStatus("Negotiating a direct connection…");
      } else if (iceState === "connected" || iceState === "completed") {
        setStatus("Securing connection…");
      } else if (iceState === "disconnected") {
        setStatus("Connection interrupted — retrying…");
      }
    });

    conn.on("close", () => {
      const wasPending = pendingConn === conn;
      if (wasPending) pendingConn = null;
      clearConnectTimer();
      if (activeConn === conn) activeConn = null;
      if (activeSend) {
        activeSend.cancelled = true;
        if (activeSend.wakePause) activeSend.wakePause();
        activeSend = null;
      }
      activeRecv = null;
      incomingCard.hidden = true;
      transferPanel.hidden = true;
      connectGrid.hidden = false;
      connBadge.textContent = peerOpen ? "Ready to pair" : "Disconnected";
      if (wasPending && !connOpened) {
        setStatus("Could not connect to that device. Make sure both tabs stay open and try again — if one device is an iPhone, allow Local Network access when prompted.");
        showToast("Could not connect");
      } else {
        setStatus("Connection closed. Ready to pair again.");
        showToast("Disconnected");
      }
    });

    conn.on("error", (err) => {
      if (pendingConn === conn) {
        pendingConn = null;
        clearConnectTimer();
        connBadge.textContent = peerOpen ? "Ready to pair" : "Connection error";
        setStatus(`Connection failed: ${err.message || err}. Check the code and try again.`);
      }
      showToast("Connection error");
    });
  };

  let currentSendId = null;

  const waitForBufferLow = (dc) =>
    new Promise((resolve) => {
      let poll = null;
      const done = () => {
        dc.removeEventListener("bufferedamountlow", done);
        if (poll) clearInterval(poll);
        resolve();
      };
      dc.addEventListener("bufferedamountlow", done, { once: true });
      // Safari can miss the bufferedamountlow event; poll as a safety net.
      poll = setInterval(() => {
        if (dc.bufferedAmount <= BUFFER_LOW) done();
      }, 20);
      if (dc.bufferedAmount <= BUFFER_LOW) done();
    });

  const sendFiles = async (files) => {
    if (!activeConn || !activeConn.open) {
      showToast("Connect to a device first");
      return;
    }
    switchTab("transfers");
    for (const file of files) {
      if (!activeConn || !activeConn.open) break;
      const id = `${Date.now()}-${Math.random().toString(16).slice(2, 8)}`;
      const displayName = file.webkitRelativePath || file.name;
      currentSendId = id;
      const row = createRow(id, displayName, file.size, "send", "Waiting for Accept");
      activeSend = { id, name: displayName, size: file.size, paused: false, cancelled: false, row, wakePause: null };

      sendCtrl(activeConn, {
        type: "offer",
        id,
        name: file.name,
        relPath: displayName,
        size: file.size,
        mime: file.type || "application/octet-stream",
      });

      const resp = await new Promise((resolve) => {
        resolveAccept = resolve;
      });
      resolveAccept = null;

      if (!activeSend || activeSend.cancelled) continue;
      if (!resp.accepted) {
        const label = resp.reason === "Skipped (duplicate)" ? "Skipped" : "Declined";
        updateRow(row, 0, file.size, label, label, true);
        addHistory({ name: displayName, size: file.size, direction: "Sent", peer: peerName, state: label });
        activeSend = null;
        continue;
      }

      updateRow(row, 0, file.size, "Sending…", "Transferring");
      const dc = activeConn.dataChannel;
      const maxMessageSize = activeConn.peerConnection?.sctp?.maxMessageSize;
      const chunkSize = maxMessageSize > 0 ? Math.min(MAX_CHUNK_SIZE, maxMessageSize) : FALLBACK_CHUNK_SIZE;
      const readChunk = (start) =>
        file
          .slice(start, Math.min(file.size, start + chunkSize))
          .arrayBuffer()
          .catch(() => null);
      const hasher = await createBlake3Hasher();
      const startedAt = performance.now();
      let offset = 0;
      let lastUi = 0;
      // Read one chunk ahead so slow mobile storage never starves the data channel.
      let pendingRead = file.size > 0 ? readChunk(0) : null;

      while (offset < file.size && activeSend && !activeSend.cancelled) {
        if (activeSend.paused) {
          await new Promise((r) => {
            activeSend.wakePause = r;
          });
          continue;
        }
        if (dc && dc.bufferedAmount > BUFFER_HIGH) {
          await waitForBufferLow(dc);
          continue;
        }
        const slice = await pendingRead;
        if (!slice) {
          updateRow(row, offset, file.size, "Could not read file", "Error", true);
          addHistory({ name: displayName, size: file.size, direction: "Sent", peer: peerName, state: "Failed" });
          showToast("Could not read the selected file");
          activeSend.cancelled = true;
          break;
        }
        const nextOffset = offset + slice.byteLength;
        pendingRead = nextOffset < file.size ? readChunk(nextOffset) : null;
        if (hasher) hasher.update(new Uint8Array(slice));
        try {
          if (dc && dc.readyState === "open") {
            dc.send(slice);
          } else if (activeConn && activeConn.open) {
            activeConn.send(slice);
          } else {
            break;
          }
        } catch (err) {
          updateRow(row, offset, file.size, `Send failed: ${err.message || err}`, "Error", true);
          addHistory({ name: displayName, size: file.size, direction: "Sent", peer: peerName, state: "Failed" });
          showToast("Transfer failed — connection may have closed");
          activeSend.cancelled = true;
          break;
        }
        offset = nextOffset;
        const now = performance.now();
        if (now - lastUi > 120 || offset >= file.size) {
          lastUi = now;
          const elapsed = Math.max(0.001, (now - startedAt) / 1000);
          const bps = offset / elapsed;
          const eta = bps > 0 ? fmtEta((file.size - offset) / bps) : "—";
          updateRow(row, offset, file.size, `${fmtBytes(bps)}/s • ${eta}`);
        }
      }

      if (activeSend && !activeSend.cancelled && activeConn && activeConn.open) {
        const blake3 = hasher ? hasher.digest("hex") : null;
        sendCtrl(activeConn, { type: "done", id, blake3 });
        updateRow(row, file.size, file.size, blake3 ? "Sent (BLAKE3)" : "Sent", "Completed", true);
        addHistory({ name: displayName, size: file.size, direction: "Sent", peer: peerName, state: "Completed" });
        maybeNotify("File sent", displayName);
        showToast(`Sent ${displayName}`);
      }
      activeSend = null;
    }
  };

  // Accept / Decline incoming with Conflict Policy handling
  acceptBtn.addEventListener("click", async () => {
    if (!pendingOffer || !activeConn) return;
    const offer = pendingOffer;
    pendingOffer = null;
    incomingCard.hidden = true;

    const relPath = offer.relPath || offer.name;
    const segs = sanitizeRelSegments(relPath);
    segs.pop(); // keep directory segments only
    let targetDir = null;
    if (destDirHandle) {
      let state = await handlePermission(destDirHandle, true);
      if (state === "granted") {
        targetDir = destDirHandle;
        if (segs.length > 0) {
          try {
            targetDir = await ensureSubdirHandle(destDirHandle, segs);
          } catch (_) {
            targetDir = destDirHandle;
          }
        }
      } else {
        showToast("Save folder access was not granted — pick a new location");
        destDirHandle = null;
        try { await idbDelete(DEST_KEY); } catch (_) {}
        updateSaveDirUI();
      }
    }

    const decision = await resolveDestName(relPath, targetDir);
    if (decision.action === "skip") {
      sendCtrl(activeConn, { type: "decline", id: offer.id, reason: "Skipped (duplicate)" });
      addHistory({ name: decision.key, size: offer.size, direction: "Received", peer: peerName, state: "Skipped" });
      showToast(`Skipped duplicate: ${decision.name}`);
      return;
    }

    let writable = null;
    let userCancelledSave = false;
    if (targetDir) {
      try {
        const fh = await targetDir.getFileHandle(decision.name, { create: true });
        writable = await fh.createWritable();
      } catch (_) {
        writable = null;
        const folderName = destDirHandle ? destDirHandle.name : "selected folder";
        showToast(`Could not write to "${folderName}" — choose another location`);
        destDirHandle = null;
        try { await idbDelete(DEST_KEY); } catch (_) {}
        updateSaveDirUI();
      }
    }
    if (!writable && typeof window.showSaveFilePicker === "function") {
      try {
        const handle = await window.showSaveFilePicker({ suggestedName: decision.name });
        writable = await handle.createWritable();
      } catch (err) {
        if (err && err.name === "AbortError") {
          userCancelledSave = true;
        } else {
          writable = null;
        }
      }
    }
    if (userCancelledSave) {
      sendCtrl(activeConn, { type: "decline", id: offer.id, reason: "Declined" });
      addHistory({ name: decision.key, size: offer.size, direction: "Received", peer: peerName, state: "Cancelled" });
      showToast("Save cancelled — transfer declined");
      return;
    }

    const hasher = await createBlake3Hasher();
    const row = createRow(offer.id, decision.key, offer.size, "recv", "Receiving");
    activeRecv = {
      id: offer.id,
      name: decision.name,
      key: decision.key,
      size: offer.size,
      mime: offer.mime,
      hasher,
      writable,
      writeQueue: [],
      writeQueueBytes: 0,
      chunks: [],
      received: 0,
      paused: false,
      cancelled: false,
      startedAt: performance.now(),
      lastUi: 0,
      row,
    };
    switchTab("transfers");
    sendCtrl(activeConn, { type: "accept", id: offer.id });
  });

  declineBtn.addEventListener("click", () => {
    if (!pendingOffer || !activeConn) return;
    const offer = pendingOffer;
    pendingOffer = null;
    incomingCard.hidden = true;
    sendCtrl(activeConn, { type: "decline", id: offer.id, reason: "Declined" });
    addHistory({ name: offer.name, size: offer.size, direction: "Received", peer: peerName, state: "Declined" });
    showToast("Declined file");
  });

  // PeerJS startup
  const generatePin = () => {
    const arr = new Uint32Array(1);
    crypto.getRandomValues(arr);
    return String(arr[0] % 10000).padStart(4, "0");
  };

  const renderQr = (pin) => {
    const url = `${location.origin}/send?code=${pin}`;
    if (typeof window.qrcode !== "function") return;
    const qr = window.qrcode(0, "M");
    qr.addData(url);
    qr.make();
    qrBox.innerHTML = qr.createSvgTag({ cellSize: 5, margin: 2 });
    qrWrap.hidden = false;
  };

  let hostRequestSeq = 0;

  const startHost = async () => {
    clearConnectTimer();
    pendingConn = null;
    peerOpen = false;
    myPin = "";
    myPinEl.textContent = "----";
    qrWrap.hidden = true;
    connBadge.textContent = "Starting session…";
    setStatus("Registering your 4-digit code…");
    if (peer) {
      try {
        peer.destroy();
      } catch (_) {}
    }
    hostPin = generatePin();

    if (typeof window.Peer !== "function") {
      connBadge.textContent = "Offline";
      setStatus("Could not load WebRTC library. Check your internet connection and refresh.");
      return;
    }

    const seq = ++hostRequestSeq;
    const iceServers = await loadIceServers();
    if (seq !== hostRequestSeq) return;

    const p = new window.Peer(ROOM_PREFIX + hostPin, {
      debug: 0,
      config: { iceServers },
    });
    peer = p;

    p.on("open", () => {
      if (peer !== p) return;
      peerOpen = true;
      myPin = hostPin;
      myPinEl.textContent = hostPin;
      connBadge.textContent = "Ready to pair";
      setStatus("Waiting for the other device…");
      renderQr(hostPin);
      const urlCode = new URLSearchParams(location.search).get("code");
      if (urlCode && /^\d{4}$/.test(urlCode)) {
        joinPinInput.value = urlCode;
        connectToPin(urlCode);
      }
    });

    p.on("connection", (conn) => {
      if (peer !== p) return;
      bindConnection(conn, "Connected — ready to share");
    });

    p.on("disconnected", () => {
      if (peer !== p) return;
      peerOpen = false;
      connBadge.textContent = "Reconnecting…";
      setStatus("Pairing service connection lost — reconnecting…");
      setTimeout(() => {
        if (peer === p && !p.destroyed && p.disconnected) {
          try {
            p.reconnect();
          } catch (_) {}
        }
      }, 1500);
    });

    p.on("error", (err) => {
      if (peer !== p) return;
      if (err.type === "unavailable-id") {
        startHost();
        return;
      }
      if (err.type === "peer-unavailable") {
        if (pendingConn) {
          pendingConn = null;
          clearConnectTimer();
        }
        connBadge.textContent = peerOpen ? "Ready to pair" : "Code not found";
        setStatus("No device found with that 4-digit code. Check the code on the other device and try again.");
        showToast("Code not found");
        return;
      }
      if (err.type === "network" || err.type === "server-error" || err.type === "socket-error" || err.type === "socket-closed") {
        connBadge.textContent = "Pairing service unreachable";
        setStatus("Could not reach the pairing service. Check your internet connection and refresh.");
        return;
      }
      setStatus(`Signaling error: ${err.type || err.message}`);
    });
  };

  const connectToPin = (pin) => {
    if (!/^\d{4}$/.test(pin)) {
      showToast("Enter a 4-digit code");
      return;
    }
    if (!peer || peer.destroyed) {
      startHost();
      setStatus("Pairing service not ready yet — tap Connect again in a second.");
      return;
    }
    if (!peer.open) {
      setStatus(`Preparing connection to ${pin}…`);
      let waited = 0;
      const waitTimer = setInterval(() => {
        waited += 200;
        if (!peer || peer.destroyed) {
          clearInterval(waitTimer);
          return;
        }
        if (peer.open) {
          clearInterval(waitTimer);
          connectToPin(pin);
        } else if (peer.disconnected) {
          clearInterval(waitTimer);
          try {
            peer.reconnect();
          } catch (_) {}
          setStatus("Reconnecting to the pairing service — tap Connect again in a second.");
        } else if (waited >= 8000) {
          clearInterval(waitTimer);
          setStatus("Pairing service is not responding. Check your internet connection and refresh.");
        }
      }, 200);
      return;
    }
    clearConnectTimer();
    connBadge.textContent = "Connecting…";
    setStatus(`Connecting to ${pin}…`);
    let conn;
    try {
      // PeerJS names its raw data-channel serializer "raw" (Serialization.None = "raw").
      conn = peer.connect(ROOM_PREFIX + pin, { reliable: true, serialization: "raw" });
    } catch (err) {
      connBadge.textContent = "Ready to pair";
      setStatus(`Could not start the connection: ${err.message || err}`);
      showToast("Connection failed");
      return;
    }
    pendingConn = conn;
    bindConnection(conn, `Connected to ${pin}`);
    connectTimer = setTimeout(() => {
      if (pendingConn === conn && !conn.open) {
        pendingConn = null;
        try {
          conn.close();
        } catch (_) {}
        connBadge.textContent = peerOpen ? "Ready to pair" : "Connection timed out";
        setStatus("Could not reach that device. Make sure the code is still shown on the other device, both tabs stay open, and both devices have internet.");
        showToast("Connection timed out");
      }
    }, CONNECT_TIMEOUT_MS);
  };

  // UI listeners
  themeToggle.addEventListener("click", () => applyTheme(html.getAttribute("data-theme") === "dark" ? "light" : "dark"));
  setLightBtn.addEventListener("click", () => applyTheme("light"));
  setDarkBtn.addEventListener("click", () => applyTheme("dark"));
  document.querySelectorAll(".text-size-btn").forEach((b) => {
    b.addEventListener("click", () => applyScale(Number(b.dataset.scale)));
  });

  deviceNameInput.addEventListener("input", () => {
    deviceName = deviceNameInput.value.trim() || defaultDeviceName();
    localStorage.setItem(STORAGE.deviceName, deviceName);
  });

  conflictSelect.addEventListener("change", () => {
    conflictPolicy = conflictSelect.value;
    localStorage.setItem(STORAGE.conflict, conflictPolicy);
    showToast(`Duplicate policy: ${conflictSelect.options[conflictSelect.selectedIndex].text}`);
  });

  pickDestBtn.addEventListener("click", async () => {
    if (typeof window.showDirectoryPicker !== "function") {
      if (typeof window.showSaveFilePicker === "function") {
        showToast("Your browser asks where to save each file when you tap Accept & Save.");
      } else {
        showToast("This browser can't choose a folder — use “Save to…” on a received file to pick a location.");
      }
      return;
    }
    try {
      const handle = await window.showDirectoryPicker({ mode: "readwrite" });
      destDirHandle = handle;
      try {
        await idbSet(DEST_KEY, handle);
      } catch (_) {}
      updateSaveDirUI();
      showToast(`Save folder set to "${handle.name}"`);
    } catch (err) {
      if (err && err.name === "AbortError") return;
      showToast(`Could not open folder picker: ${(err && err.message) || err}`);
    }
  });

  resetDestBtn.addEventListener("click", async () => {
    destDirHandle = null;
    try {
      await idbDelete(DEST_KEY);
    } catch (_) {}
    updateSaveDirUI();
    showToast(canPickFile() ? "Save location reset — you will be asked for each file" : "Save location reset to browser Downloads");
  });

  notifyBtn.addEventListener("click", async () => {
    if (!("Notification" in window)) return;
    if (Notification.permission === "granted") {
      notificationsEnabled = !notificationsEnabled;
      localStorage.setItem(STORAGE.notify, notificationsEnabled ? "1" : "0");
    } else {
      const perm = await Notification.requestPermission();
      notificationsEnabled = perm === "granted";
      localStorage.setItem(STORAGE.notify, notificationsEnabled ? "1" : "0");
    }
    syncNotifyBtn();
  });

  copyPinBtn.addEventListener("click", async () => {
    if (!myPin) return;
    await navigator.clipboard.writeText(myPin).catch(() => {});
    showToast(`Copied code ${myPin}`);
  });

  copyLinkBtn.addEventListener("click", async () => {
    if (!myPin) return;
    const url = `${location.origin}/send?code=${myPin}`;
    await navigator.clipboard.writeText(url).catch(() => {});
    showToast("Copied pairing link");
  });

  newPinBtn.addEventListener("click", () => {
    startHost();
    showToast("Generated new 4-digit code");
  });

  joinForm.addEventListener("submit", (e) => {
    e.preventDefault();
    connectToPin(joinPinInput.value.trim());
  });

  disconnectBtn.addEventListener("click", () => {
    if (activeConn) activeConn.close();
  });

  pickFilesBtn.addEventListener("click", () => fileInput.click());
  pickFolderBtn.addEventListener("click", () => folderInput.click());
  fileInput.addEventListener("change", () => {
    addFilesToQueue(fileInput.files);
    fileInput.value = "";
  });
  folderInput.addEventListener("change", () => {
    addFilesToQueue(folderInput.files);
    folderInput.value = "";
  });

  dropzone.addEventListener("dragover", (e) => {
    e.preventDefault();
    dropzone.classList.add("drag-over");
  });
  dropzone.addEventListener("dragleave", () => dropzone.classList.remove("drag-over"));
  dropzone.addEventListener("drop", (e) => {
    e.preventDefault();
    dropzone.classList.remove("drag-over");
    if (e.dataTransfer.files.length) addFilesToQueue(e.dataTransfer.files);
  });

  clearQueueBtn.addEventListener("click", () => {
    selectedQueue = [];
    renderQueue();
  });

  sendQueueBtn.addEventListener("click", () => {
    if (!selectedQueue.length) return;
    const batch = selectedQueue.slice();
    selectedQueue = [];
    renderQueue();
    sendFiles(batch);
  });

  clearHistoryBtn.addEventListener("click", () => {
    localStorage.removeItem(STORAGE.history);
    seenNames.clear();
    renderHistory();
    showToast("Cleared history");
  });

  // In-page QR scanner (Html5Qrcode)
  const stopScanner = async () => {
    qrScanModal.hidden = true;
    if (html5Scanner) {
      try {
        await html5Scanner.stop();
        html5Scanner.clear();
      } catch (_) {}
      html5Scanner = null;
    }
  };

  openScannerBtn.addEventListener("click", async () => {
    if (typeof window.Html5Qrcode !== "function") {
      showToast("QR scanner unavailable — enter the 4-digit code below.");
      return;
    }
    qrScanStatus.textContent = "Point your camera at the QR code on the other device.";
    qrScanModal.hidden = false;
    try {
      html5Scanner = new window.Html5Qrcode("qr-reader");
      await html5Scanner.start(
        { facingMode: "environment" },
        { fps: 10, qrbox: { width: 220, height: 220 } },
        async (decodedText) => {
          let code = "";
          const match = decodedText.match(/[?&]code=(\d{4})/);
          if (match) {
            code = match[1];
          } else if (/^\d{4}$/.test(decodedText.trim())) {
            code = decodedText.trim();
          }
          if (code) {
            await stopScanner();
            joinPinInput.value = code;
            connectToPin(code);
          }
        },
        () => {}
      );
    } catch (err) {
      qrScanStatus.textContent = "Camera access denied or unavailable. Enter the 4-digit code manually.";
    }
  });

  closeScannerBtn.addEventListener("click", stopScanner);

  window.addEventListener("load", startHost);
})();
