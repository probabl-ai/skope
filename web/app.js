// skope viewer/composer: connects to /ws, runs Python cells, renders
// live + persisted notebook entries.

const statusEl = document.getElementById("status");
const sessionEl = document.getElementById("session");
const countEl = document.getElementById("count");
const entriesEl = document.getElementById("entries");
const codeInput = document.getElementById("code");
const runBtn = document.getElementById("run");
const cancelBtn = document.getElementById("cancel");
const composer = document.getElementById("composer");

let socket = null;
let count = 0;
let activeCellId = null;

const wsUrl = () => {
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  return `${proto}//${location.host}/ws`;
};

const setStatus = (label) => {
  statusEl.textContent = label;
  statusEl.className = `status ${label}`;
};

const setCount = (n) => {
  count = n;
  countEl.textContent = `${n} entr${n === 1 ? "y" : "ies"}`;
};

const setRunning = (cellId) => {
  activeCellId = cellId;
  if (cellId) {
    runBtn.disabled = true;
    cancelBtn.disabled = false;
  } else {
    runBtn.disabled = false;
    cancelBtn.disabled = true;
  }
};

const send = (op) => {
  if (socket && socket.readyState === WebSocket.OPEN) {
    socket.send(JSON.stringify(op));
  }
};

const newUlid = () => {
  // Quick non-cryptographic id; the server will accept any client-supplied
  // string. Crockford base32 over 10 random + 6 time bytes is overkill —
  // use a random hex prefix instead.
  const r = crypto.getRandomValues(new Uint8Array(10));
  return (
    Date.now().toString(36).toUpperCase() +
    "-" +
    Array.from(r, (b) => b.toString(16).padStart(2, "0")).join("")
  );
};

const scrollIfAtBottom = () => {
  const main = document.querySelector("main");
  const atBottom =
    main.scrollHeight - main.scrollTop - main.clientHeight < 80;
  if (atBottom) main.scrollTop = main.scrollHeight;
};

// --- entry rendering ----------------------------------------------------

const renderGeneric = (entry) => {
  const li = document.createElement("li");
  li.className = "entry";
  const header = document.createElement("header");
  const type = document.createElement("span");
  type.className = "type";
  type.textContent = entry.type;
  const ts = document.createElement("span");
  ts.className = "ts";
  ts.textContent = entry.ts;
  const id = document.createElement("span");
  id.className = "id";
  id.textContent = entry.id;
  header.append(type, ts, id);
  const body = document.createElement("pre");
  const { id: _i, ts: _t, type: _ty, ...rest } = entry;
  body.textContent = JSON.stringify(rest, null, 2);
  li.append(header, body);
  return li;
};

const cellCardId = (cellId) => `cell-${cellId}`;

const renderCellStarted = (entry) => {
  const existing = document.getElementById(cellCardId(entry.cell_id));
  if (existing) return existing;

  const li = document.createElement("li");
  li.className = "entry cell";
  li.id = cellCardId(entry.cell_id);
  li.dataset.cellId = entry.cell_id;

  const header = document.createElement("header");
  const type = document.createElement("span");
  type.className = "type";
  type.textContent = "cell";
  const badge = document.createElement("span");
  badge.className = "status-badge running";
  badge.textContent = "running";
  badge.dataset.role = "badge";
  const ts = document.createElement("span");
  ts.className = "ts";
  ts.textContent = entry.ts;
  const id = document.createElement("span");
  id.className = "id";
  id.textContent = entry.cell_id;
  header.append(type, badge, ts, id);

  const code = document.createElement("pre");
  code.className = "code";
  code.textContent = entry.code;

  const stdoutPanel = document.createElement("div");
  stdoutPanel.className = "panel stdout";
  stdoutPanel.dataset.role = "stdout";
  stdoutPanel.hidden = true;
  stdoutPanel.innerHTML = "<h4>stdout</h4><pre></pre>";

  const stderrPanel = document.createElement("div");
  stderrPanel.className = "panel stderr";
  stderrPanel.dataset.role = "stderr";
  stderrPanel.hidden = true;
  stderrPanel.innerHTML = "<h4>stderr</h4><pre></pre>";

  const resultPanel = document.createElement("div");
  resultPanel.className = "panel result";
  resultPanel.dataset.role = "result";
  resultPanel.hidden = true;

  li.append(header, code, stdoutPanel, stderrPanel, resultPanel);
  return li;
};

const appendLive = (cellId, kind, chunk) => {
  const card = document.getElementById(cellCardId(cellId));
  if (!card) return;
  const panel = card.querySelector(`[data-role="${kind}"]`);
  if (!panel) return;
  panel.hidden = false;
  panel.querySelector("pre").textContent += chunk;
  scrollIfAtBottom();
};

const finalizeCell = (entry) => {
  const env = entry.envelope;
  const card =
    document.getElementById(cellCardId(entry.cell_id)) ||
    renderCellStarted({
      ...entry,
      type: "cell_started",
      code: entry.code,
    });
  if (!document.getElementById(cellCardId(entry.cell_id))) {
    entriesEl.appendChild(card);
  }

  const badge = card.querySelector('[data-role="badge"]');
  if (badge) {
    badge.className = `status-badge ${env.status}`;
    const label = env.duration_ms != null
      ? `${env.status} · ${env.duration_ms}ms`
      : env.status;
    badge.textContent = label;
  }

  // stdout / stderr: replace whatever we streamed with the canonical text.
  for (const role of ["stdout", "stderr"]) {
    const panel = card.querySelector(`[data-role="${role}"]`);
    const text = env[role] || "";
    if (text) {
      panel.hidden = false;
      panel.querySelector("pre").textContent = text;
    }
  }

  // Result + introspection.
  const resultPanel = card.querySelector('[data-role="result"]');
  resultPanel.replaceChildren();
  if (env.result || env.introspection) {
    resultPanel.hidden = false;
    const h4 = document.createElement("h4");
    h4.textContent = "result";
    resultPanel.appendChild(h4);
    if (env.result) {
      if (env.result.title) {
        const t = document.createElement("div");
        t.className = "title";
        t.textContent = `${env.result.title} (${env.result.type})`;
        resultPanel.appendChild(t);
      }
      if (env.result.preview != null) {
        const pre = document.createElement("pre");
        pre.textContent =
          env.result.preview +
          (env.result.preview_truncated ? "\n… (truncated)" : "");
        resultPanel.appendChild(pre);
      }
    }
    if (env.introspection) {
      const details = document.createElement("details");
      const summary = document.createElement("summary");
      summary.textContent = `introspection · ${env.introspection.kind || "object"}`;
      const pre = document.createElement("pre");
      pre.textContent = JSON.stringify(env.introspection, null, 2);
      details.append(summary, pre);
      resultPanel.appendChild(details);
    }
  }

  if (activeCellId === entry.cell_id) {
    setRunning(null);
  }
};

const renderEntry = (entry) => {
  if (entry.type === "cell_started") {
    const card = renderCellStarted(entry);
    if (!card.isConnected) entriesEl.appendChild(card);
    setCount(count + 1);
    scrollIfAtBottom();
    return;
  }
  if (entry.type === "cell_exec") {
    const exists = !!document.getElementById(cellCardId(entry.cell_id));
    finalizeCell(entry);
    if (!exists) setCount(count + 1);
    scrollIfAtBottom();
    return;
  }
  const li = renderGeneric(entry);
  entriesEl.appendChild(li);
  setCount(count + 1);
  scrollIfAtBottom();
};

// --- event dispatch -----------------------------------------------------

const handleEvent = (ev) => {
  switch (ev.event) {
    case "welcome":
      sessionEl.textContent = ev.session_id;
      break;
    case "notebook_entry":
      renderEntry(ev.entry);
      break;
    case "cell_stdout":
      appendLive(ev.cell_id, "stdout", ev.chunk);
      break;
    case "cell_stderr":
      appendLive(ev.cell_id, "stderr", ev.chunk);
      break;
    case "subscribed":
      break;
    case "error":
      console.warn("server error:", ev);
      if (ev.op === "cell_run") setRunning(null);
      break;
    default:
      break;
  }
};

// --- ws lifecycle -------------------------------------------------------

const connect = () => {
  setStatus("connecting");
  socket = new WebSocket(wsUrl());
  socket.onopen = () => {
    setStatus("connected");
    send({ op: "hello", client: "web" });
    send({ op: "subscribe", from: null });
  };
  socket.onmessage = (m) => {
    try {
      handleEvent(JSON.parse(m.data));
    } catch (e) {
      console.error("bad event payload", m.data, e);
    }
  };
  socket.onclose = () => {
    setStatus("disconnected");
    setRunning(null);
    setTimeout(connect, 1500);
  };
};

// --- composer -----------------------------------------------------------

const submit = () => {
  const code = codeInput.value;
  if (!code.trim()) return;
  const cellId = newUlid();
  setRunning(cellId);
  send({
    op: "cell_run",
    cell_id: cellId,
    language: "python",
    code,
  });
  codeInput.value = "";
};

composer.addEventListener("submit", (e) => {
  e.preventDefault();
  submit();
});

codeInput.addEventListener("keydown", (e) => {
  if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
    e.preventDefault();
    submit();
  }
});

cancelBtn.addEventListener("click", () => {
  if (!activeCellId) return;
  send({ op: "cell_cancel", cell_id: activeCellId });
});

connect();
