(() => {
  const ROOM_PREFIX = "lanxfer-web-v1-";
  const CHUNK_SIZE = 256 * 1024; // 256 KiB chunks (max reliable SCTP batch without fragmentation stall)
  const BUFFER_HIGH = 8 * 1024 * 1024; // 8 MiB send window
  const BUFFER_LOW = 2 * 1024 * 1024;  // Wake immediately via bufferedamountlow event
  const WRITE_BATCH_BYTES = 2 * 1024 * 1024; // Batch disk writes to 2 MiB on receiver

  // Theme toggle
  const html = document.documentElement;
  const themeBtn = document.getElementById("theme-toggle");
  const themeLabel = document.getElementById("theme-label");
  const savedTheme = localStorage.getItem("lanxfer-theme");
  if (savedTheme === "light" || savedTheme === "dark") {
    html.setAttribute("data-theme", savedTheme);
  }
  const syncTheme = () => {
    themeLabel.textContent = html.getAttribute("data-theme") === "dark" ? "Light" : "Dark";
  };
  syncTheme();
  themeBtn.addEventListener("click", () => {
    const next = html.getAttribute("data-theme") === "dark" ? "light" : "dark";
    html.setAttribute("data-theme", next);
    localStorage.setItem("lanxfer-theme", next);
    syncTheme();
  });

  // Elements
  const connBadge = document.getElementById("conn-badge");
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
  const incomingCard = document.getElementById("incoming-card");
  const incomingTitle = document.getElementById("incoming-title");
  const incomingMeta = document.getElementById("incoming-meta");
  const acceptBtn = document.getElementById("accept-btn");
  const declineBtn = document.getElementById("decline-btn");
  const progressList = document.getElementById("progress-list");
  const toastEl = document.getElementById("toast");

  let peer = null;
  let activeConn = null;
  let myPin = "";
  let toastTimer = null;
  let pendingOffer = null;
  let activeRecv = null;
  let sendingCancelled = false;
  let currentSendId = null;
  let resolveAccept = null;

  const fmtBytes = (b) => {
    if (b >= 1024 ** 3) return `${(b / 1024 ** 3).toFixed(2)} GB`;
    if (b >= 1024 ** 2) return `${(b / 1024 ** 2).toFixed(1)} MB`;
    if (b >= 1024) return `${(b / 1024).toFixed(1)} KB`;
    return `${b} B`;
  };

  const showToast = (msg) => {
    toastEl.textContent = msg;
    toastEl.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => (toastEl.hidden = true), 3000);
  };

  const setStatus = (msg) => {
    statusText.textContent = msg;
  };

  const sendCtrl = (conn, obj) => {
    conn.send(JSON.stringify(obj));
  };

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

  const createRow = (id, name, total, direction) => {
    const row = document.createElement("div");
    row.className = "progress-item";
    row.id = `row-${id}`;
    row.innerHTML = `
      <div class="progress-head">
        <strong class="progress-name"></strong>
        <span class="progress-state">${direction}</span>
      </div>
      <div class="progress-track"><div class="progress-fill"></div></div>
      <div class="progress-meta">
        <span class="progress-bytes">0 B / ${fmtBytes(total)}</span>
        <span class="progress-speed">Starting&hellip;</span>
      </div>
    `;
    row.querySelector(".progress-name").textContent = name;
    progressList.prepend(row);
    return row;
  };

  const updateRow = (row, done, total, speedText, stateText) => {
    const pct = total > 0 ? Math.min(100, (done / total) * 100) : 100;
    row.querySelector(".progress-fill").style.width = `${pct}%`;
    row.querySelector(".progress-bytes").textContent = `${fmtBytes(done)} / ${fmtBytes(total)}`;
    row.querySelector(".progress-speed").textContent = speedText;
    if (stateText) row.querySelector(".progress-state").textContent = stateText;
  };

  const flushRecvBatch = async (recv) => {
    if (!recv.writable || recv.writeQueue.length === 0) return;
    const parts = recv.writeQueue;
    recv.writeQueue = [];
    recv.writeQueueBytes = 0;
    const blob = new Blob(parts);
    await recv.writable.write(blob);
  };

  const bindConnection = (conn, label) => {
    activeConn = conn;
    conn.on("open", () => {
      if (conn.dataChannel) {
        conn.dataChannel.binaryType = "arraybuffer";
        conn.dataChannel.bufferedAmountLowThreshold = BUFFER_LOW;
      }
      connectGrid.hidden = true;
      transferPanel.hidden = false;
      connBadge.textContent = "Connected directly";
      connectedTitle.textContent = label || "Connected to peer";
      showToast("Devices connected!");
    });

    conn.on("data", async (raw) => {
      // Binary chunk (raw ArrayBuffer — zero BinaryPack overhead!)
      if (raw instanceof ArrayBuffer || ArrayBuffer.isView(raw)) {
        if (!activeRecv) return;
        const u8 = raw instanceof ArrayBuffer
          ? new Uint8Array(raw)
          : new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);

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
          updateRow(activeRecv.row, activeRecv.received, activeRecv.size, `${fmtBytes(activeRecv.received / elapsed)}/s`);
        }
        return;
      }

      // Control JSON string
      let data = raw;
      if (typeof raw === "string") {
        try {
          data = JSON.parse(raw);
        } catch (_) {
          return;
        }
      }
      if (!data || typeof data !== "object") return;

      if (data.type === "offer") {
        pendingOffer = data;
        incomingTitle.textContent = `Incoming: ${data.name}`;
        incomingMeta.textContent = `Size: ${fmtBytes(data.size)} • Accept to save directly on this device.`;
        incomingCard.hidden = false;
        showToast(`Incoming file: ${data.name}`);
      } else if (data.type === "accept" && data.id === currentSendId) {
        if (resolveAccept) resolveAccept(true);
      } else if (data.type === "decline" && data.id === currentSendId) {
        if (resolveAccept) resolveAccept(false);
      } else if (data.type === "done" && activeRecv && data.id === activeRecv.id) {
        const recv = activeRecv;
        activeRecv = null;
        if (recv.writable) {
          await flushRecvBatch(recv);
          await recv.writable.close();
        } else {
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
        }
        updateRow(recv.row, recv.size, recv.size, "Saved", "Completed");
        showToast(`Saved ${recv.name}`);
      }
    });

    conn.on("close", () => {
      activeConn = null;
      sendingCancelled = true;
      incomingCard.hidden = true;
      transferPanel.hidden = true;
      connectGrid.hidden = false;
      connBadge.textContent = "Disconnected";
      setStatus("Connection closed. Ready to pair again.");
      showToast("Disconnected");
    });

    conn.on("error", (err) => {
      setStatus(`Connection error: ${err.message || err}`);
      showToast("Connection error");
    });
  };

  const waitForBufferLow = (dc) =>
    new Promise((resolve) => {
      const done = () => {
        dc.removeEventListener("bufferedamountlow", done);
        resolve();
      };
      dc.addEventListener("bufferedamountlow", done, { once: true });
      // Safety fallback if threshold was already crossed before listener attached
      if (dc.bufferedAmount <= BUFFER_LOW) done();
    });

  const startHost = () => {
    if (peer) {
      try {
        peer.destroy();
      } catch (_) {}
    }
    myPin = generatePin();
    myPinEl.textContent = myPin;
    connBadge.textContent = "Ready to pair";
    setStatus("Waiting for the other device…");

    if (typeof window.Peer !== "function") {
      setStatus("Could not load WebRTC library. Check your internet connection and refresh.");
      return;
    }

    peer = new window.Peer(ROOM_PREFIX + myPin, {
      debug: 0,
      config: {
        iceServers: [{ urls: "stun:stun.l.google.com:19302" }],
      },
    });

    peer.on("open", () => {
      renderQr(myPin);
      connBadge.textContent = "Ready to pair";
      const urlCode = new URLSearchParams(location.search).get("code");
      if (urlCode && /^\d{4}$/.test(urlCode)) {
        joinPinInput.value = urlCode;
        connectToPin(urlCode);
      }
    });

    peer.on("connection", (conn) => {
      bindConnection(conn, "Connected — ready to share");
    });

    peer.on("error", (err) => {
      if (err.type === "unavailable-id") {
        startHost();
        return;
      }
      if (err.type === "peer-unavailable") {
        setStatus("No device found with that 4-digit code. Make sure the page is open on the other device.");
        showToast("Code not found");
        return;
      }
      setStatus(`Signaling error: ${err.type || err.message}`);
    });
  };

  const connectToPin = (pin) => {
    if (!peer || !/^\d{4}$/.test(pin)) {
      showToast("Enter a 4-digit code");
      return;
    }
    setStatus(`Connecting to ${pin}…`);
    // serialization: "none" avoids PeerJS BinaryPack wrapping for raw wire-speed binary transfers.
    const conn = peer.connect(ROOM_PREFIX + pin, { reliable: true, serialization: "none" });
    bindConnection(conn, `Connected to ${pin}`);
  };

  // Send files sequentially using raw RTCDataChannel + event-driven backpressure
  const sendFiles = async (fileList) => {
    if (!activeConn || !activeConn.open) {
      showToast("Connect to a device first");
      return;
    }
    const files = Array.from(fileList);
    for (const file of files) {
      sendingCancelled = false;
      const id = `${Date.now()}-${Math.random().toString(16).slice(2, 8)}`;
      currentSendId = id;
      const row = createRow(id, file.name, file.size, "Waiting for Accept");

      sendCtrl(activeConn, {
        type: "offer",
        id,
        name: file.name,
        size: file.size,
        mime: file.type || "application/octet-stream",
      });

      const accepted = await new Promise((resolve) => {
        resolveAccept = resolve;
      });
      resolveAccept = null;

      if (!accepted) {
        updateRow(row, 0, file.size, "Declined", "Declined");
        continue;
      }

      updateRow(row, 0, file.size, "Sending…", "Sending");
      const dc = activeConn.dataChannel;
      const startedAt = performance.now();
      let offset = 0;
      let lastUi = 0;

      while (offset < file.size && !sendingCancelled) {
        if (dc && dc.bufferedAmount > BUFFER_HIGH) {
          await waitForBufferLow(dc);
          continue;
        }
        const slice = await file.slice(offset, offset + CHUNK_SIZE).arrayBuffer();
        if (dc && dc.readyState === "open") {
          dc.send(slice);
        } else {
          activeConn.send(slice);
        }
        offset += slice.byteLength;
        const now = performance.now();
        if (now - lastUi > 120 || offset >= file.size) {
          lastUi = now;
          const elapsed = Math.max(0.001, (now - startedAt) / 1000);
          updateRow(row, offset, file.size, `${fmtBytes(offset / elapsed)}/s`);
        }
      }

      if (!sendingCancelled) {
        sendCtrl(activeConn, { type: "done", id });
        updateRow(row, file.size, file.size, "Sent", "Completed");
        showToast(`Sent ${file.name}`);
      }
    }
  };

  // Accept / Decline incoming
  acceptBtn.addEventListener("click", async () => {
    if (!pendingOffer || !activeConn) return;
    const offer = pendingOffer;
    pendingOffer = null;
    incomingCard.hidden = true;

    let writable = null;
    if (typeof window.showSaveFilePicker === "function") {
      try {
        const handle = await window.showSaveFilePicker({ suggestedName: offer.name });
        writable = await handle.createWritable();
      } catch (_) {
        writable = null;
      }
    }

    const row = createRow(offer.id, offer.name, offer.size, "Receiving");
    activeRecv = {
      id: offer.id,
      name: offer.name,
      size: offer.size,
      mime: offer.mime,
      writable,
      writeQueue: [],
      writeQueueBytes: 0,
      chunks: [],
      received: 0,
      startedAt: performance.now(),
      lastUi: 0,
      row,
    };
    sendCtrl(activeConn, { type: "accept", id: offer.id });
  });

  declineBtn.addEventListener("click", () => {
    if (!pendingOffer || !activeConn) return;
    sendCtrl(activeConn, { type: "decline", id: pendingOffer.id });
    pendingOffer = null;
    incomingCard.hidden = true;
    showToast("Declined file");
  });

  // UI Events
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

  fileInput.addEventListener("change", () => {
    if (fileInput.files.length) {
      sendFiles(fileInput.files);
      fileInput.value = "";
    }
  });

  dropzone.addEventListener("dragover", (e) => {
    e.preventDefault();
    dropzone.classList.add("drag-over");
  });
  dropzone.addEventListener("dragleave", () => dropzone.classList.remove("drag-over"));
  dropzone.addEventListener("drop", (e) => {
    e.preventDefault();
    dropzone.classList.remove("drag-over");
    if (e.dataTransfer.files.length) sendFiles(e.dataTransfer.files);
  });

  window.addEventListener("load", startHost);
})();
