// skope viewer/composer: connects to /ws, runs cells, talks to the agent,
// renders live + persisted notebook entries.

const statusEl = document.getElementById("status");
const sessionEl = document.getElementById("session");
const countEl = document.getElementById("count");
const entriesEl = document.getElementById("entries");
const input = document.getElementById("input");
const runBtn = document.getElementById("run");
const cancelBtn = document.getElementById("cancel");
const composer = document.getElementById("composer");
const modeButtons = document.querySelectorAll("button.mode");
const autonomyButtons = document.querySelectorAll("button.autonomy");
const hintEl = document.getElementById("hint");
const overviewToggleBtn = document.getElementById("overview-toggle");
const debugToggleBtn = document.getElementById("debug-toggle");
const drawerEl = document.getElementById("drawer");
const drawerTabs = document.querySelectorAll("button.drawer-tab");
const drawerSummaryEl = document.getElementById("drawer-summary");
const drawerCloseBtn = document.getElementById("drawer-close");
const debugListEl = document.getElementById("debug-list");
const debugClearBtn = document.getElementById("debug-clear");
const overviewBodyEl = document.getElementById("overview-body");

let socket = null;
let count = 0;
let activeCellId = null;
let agentRunning = false;
let activeAgentText = null; // The DOM <pre> we're appending tokens into.
let mode = "ask"; // "ask" or "code"
let autonomy = "L2";

// Debug-drawer state. Pair key = `${turn}:${attempt}`. Each pair holds the
// pending request and (when it arrives) the response.
const debugPairs = new Map();
let debugCallCount = 0;

// Live overview metrics. Recomputed-incrementally on each entry arrival.
// `filesTouched`: workspace-relative path -> { added, removed, lastAction,
// lastEntryId }. Only modifying actions count (create/edit/delete/move);
// reads have their own counter.
const filesTouched = new Map();
const toolCounts = new Map();
const metrics = {
  tokensIn: 0,
  tokensOut: 0,
  agentMs: 0,
  reads: 0,
  approvalsAllowed: 0,
  approvalsDenied: 0,
  model: null,
};

// Drawer state: open boolean + active tab ("overview" | "debug").
let drawerOpen = false;
let drawerTab = "overview";

const updateDrawerSummary = () => {
  if (drawerTab === "debug") {
    drawerSummaryEl.textContent = `${debugCallCount} call${debugCallCount === 1 ? "" : "s"}`;
    debugClearBtn.hidden = false;
  } else {
    const filesN = filesTouched.size;
    drawerSummaryEl.textContent = `${filesN} file${filesN === 1 ? "" : "s"}`;
    debugClearBtn.hidden = true;
  }
};

const applyDrawer = () => {
  document.body.classList.toggle("drawer-open", drawerOpen);
  drawerEl.hidden = !drawerOpen;
  overviewBodyEl.hidden = !(drawerOpen && drawerTab === "overview");
  debugListEl.hidden = !(drawerOpen && drawerTab === "debug");
  overviewToggleBtn.classList.toggle("active", drawerOpen && drawerTab === "overview");
  debugToggleBtn.classList.toggle("active", drawerOpen && drawerTab === "debug");
  for (const btn of drawerTabs) {
    const active = drawerOpen && btn.dataset.tab === drawerTab;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-selected", active ? "true" : "false");
  }
  updateDrawerSummary();
  if (drawerOpen && drawerTab === "overview") refreshOverview();
  try {
    localStorage.setItem("skope.drawer.open", drawerOpen ? "1" : "0");
    localStorage.setItem("skope.drawer.tab", drawerTab);
  } catch (_) {}
};

const openDrawer = (tab) => {
  if (drawerOpen && drawerTab === tab) {
    drawerOpen = false; // toggle off when re-clicking the active tab's header button
  } else {
    drawerOpen = true;
    drawerTab = tab;
  }
  applyDrawer();
};

overviewToggleBtn.addEventListener("click", () => openDrawer("overview"));
debugToggleBtn.addEventListener("click", () => openDrawer("debug"));
drawerCloseBtn.addEventListener("click", () => {
  drawerOpen = false;
  applyDrawer();
});
for (const btn of drawerTabs) {
  btn.addEventListener("click", () => {
    drawerTab = btn.dataset.tab;
    drawerOpen = true;
    applyDrawer();
  });
}
debugClearBtn.addEventListener("click", () => {
  debugPairs.clear();
  debugCallCount = 0;
  debugListEl.replaceChildren();
  updateDrawerSummary();
});

try {
  const savedTab = localStorage.getItem("skope.drawer.tab");
  if (savedTab === "overview" || savedTab === "debug") drawerTab = savedTab;
  if (localStorage.getItem("skope.drawer.open") === "1") drawerOpen = true;
} catch (_) {}
// applyDrawer() is invoked at the end of the file, after refreshOverview
// is defined.

// --- mode toggle --------------------------------------------------------

const setMode = (next) => {
  mode = next;
  for (const btn of modeButtons) {
    const active = btn.dataset.mode === mode;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-selected", active ? "true" : "false");
  }
  if (mode === "ask") {
    input.placeholder = "Ask the agent…  ⌘/Ctrl+Enter to send";
    hintEl.textContent = "agent · ⌘/Ctrl+Enter";
  } else {
    input.placeholder = "Python code…  ⌘/Ctrl+Enter to run";
    hintEl.textContent = "code · ⌘/Ctrl+Enter";
  }
};

for (const btn of modeButtons) {
  btn.addEventListener("click", () => setMode(btn.dataset.mode));
}

// --- autonomy toggle ----------------------------------------------------

const setAutonomy = (level, { send: sendOp = false } = {}) => {
  autonomy = level;
  for (const btn of autonomyButtons) {
    const active = btn.dataset.level === level;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-selected", active ? "true" : "false");
  }
  if (sendOp) send({ op: "set_autonomy", level });
};

for (const btn of autonomyButtons) {
  btn.addEventListener("click", () => {
    if (autonomy === btn.dataset.level) return;
    setAutonomy(btn.dataset.level, { send: true });
  });
}

// --- ws / wire ---------------------------------------------------------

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

const setRunning = ({ cell, agent }) => {
  if (cell !== undefined) activeCellId = cell;
  if (agent !== undefined) agentRunning = agent;
  runBtn.disabled = !!activeCellId || agentRunning;
  cancelBtn.disabled = !activeCellId && !agentRunning;
};

const send = (op) => {
  if (socket && socket.readyState === WebSocket.OPEN) {
    socket.send(JSON.stringify(op));
  }
};

const newClientCellId = () => {
  const r = crypto.getRandomValues(new Uint8Array(10));
  return (
    Date.now().toString(36).toUpperCase() +
    "-" +
    Array.from(r, (b) => b.toString(16).padStart(2, "0")).join("")
  );
};

const scrollIfAtBottom = () => {
  const main = document.querySelector("main");
  const atBottom = main.scrollHeight - main.scrollTop - main.clientHeight < 80;
  if (atBottom) main.scrollTop = main.scrollHeight;
};

// --- entry rendering ----------------------------------------------------

const cellCardId = (cellId) => `cell-${cellId}`;
const entryCardId = (id) => `entry-${id}`;

const makeHeader = (label, ts, id, klass = "type") => {
  const h = document.createElement("header");
  const t = document.createElement("span");
  t.className = klass;
  t.textContent = label;
  const tsEl = document.createElement("span");
  tsEl.className = "ts";
  tsEl.textContent = ts || "";
  const idEl = document.createElement("span");
  idEl.className = "id";
  idEl.textContent = id || "";
  h.append(t, tsEl, idEl);
  return h;
};

const renderUserIntent = (entry) => {
  const li = document.createElement("li");
  li.className = "entry user";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("user", entry.ts, entry.id));
  const body = document.createElement("pre");
  body.textContent = entry.text;
  li.appendChild(body);
  return li;
};

const renderAgentText = (entry) => {
  const li = document.createElement("li");
  li.className = "entry agent";
  li.id = entryCardId(entry.id);
  li.dataset.role = "agent_text";
  li.appendChild(makeHeader("agent", entry.ts, entry.id));
  const body = document.createElement("pre");
  body.textContent = entry.text;
  li.appendChild(body);
  return li;
};

const renderAgentTurn = (entry) => {
  const li = document.createElement("li");
  li.className = "entry";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("agent_turn", entry.ts, entry.id));
  const bits = [];
  bits.push(`${entry.model}`);
  if (entry.duration_ms != null) bits.push(`${entry.duration_ms}ms`);
  if (entry.input_tokens != null) bits.push(`in ${entry.input_tokens}`);
  if (entry.output_tokens != null) bits.push(`out ${entry.output_tokens}`);
  if (entry.tool_calls != null) bits.push(`tools ${entry.tool_calls}`);
  if (entry.stop_reason) bits.push(`stop: ${entry.stop_reason}`);
  const info = document.createElement("div");
  info.className = "turn-info";
  info.textContent = bits.join(" · ");
  li.appendChild(info);
  return li;
};

// Map of request_id -> pending card element so PermissionResolved can
// transition it without rebuilding from scratch.
const pendingPermissionCards = new Map();

const renderPermissionRequest = (entry) => {
  const li = document.createElement("li");
  li.className = "entry permission pending";
  li.id = entryCardId(entry.id);
  li.dataset.requestId = entry.request_id;
  li.appendChild(makeHeader("approval", entry.ts, entry.id));

  const summary = document.createElement("div");
  summary.className = "perm-summary";
  const tool = document.createElement("strong");
  tool.textContent = entry.tool;
  const sep = document.createTextNode("  ·  ");
  const scope = document.createElement("span");
  scope.className = "perm-scope";
  scope.textContent = entry.scope;
  summary.append(tool, sep, scope);
  li.appendChild(summary);

  if (entry.rationale) {
    const r = document.createElement("div");
    r.className = "perm-rationale";
    r.textContent = entry.rationale;
    li.appendChild(r);
  }

  const actions = document.createElement("div");
  actions.className = "perm-actions";
  actions.dataset.role = "perm-actions";
  const decisions = [
    ["deny", "Deny", "danger"],
    ["allow_once", "Allow once", ""],
    ["allow_session", "Allow session", ""],
    ["allow_always", "Allow always", ""],
  ];
  for (const [decision, label, cls] of decisions) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = `perm-btn ${cls}`.trim();
    b.textContent = label;
    b.addEventListener("click", () => {
      // Disable all buttons immediately so the user can't double-click.
      for (const child of actions.querySelectorAll("button")) child.disabled = true;
      send({
        op: "approve_permission",
        request_id: entry.request_id,
        decision,
      });
    });
    actions.appendChild(b);
  }
  li.appendChild(actions);

  pendingPermissionCards.set(entry.request_id, li);
  return li;
};

const renderPermissionDecision = (entry) => {
  // Try to attach the decision to the existing pending card; otherwise
  // render a small standalone card (e.g. for actor=auto on hard deny).
  const existing = document.querySelector(
    `.entry.permission[data-request-id="${entry.request_id}"]`
  );
  if (existing) {
    existing.classList.remove("pending");
    existing.classList.add(`decided-${entry.decision}`);
    const actions = existing.querySelector('[data-role="perm-actions"]');
    if (actions) {
      actions.replaceChildren();
      const result = document.createElement("span");
      result.className = `perm-result perm-${entry.decision}`;
      result.textContent = labelForDecision(entry.decision, entry.actor);
      actions.appendChild(result);
    }
    pendingPermissionCards.delete(entry.request_id);
    return null;
  }
  // Fallback: minimal informational card.
  const li = document.createElement("li");
  li.className = `entry permission decided-${entry.decision}`;
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("approval", entry.ts, entry.id));
  const body = document.createElement("div");
  body.className = "perm-summary";
  body.textContent = `${entry.tool} · ${entry.scope} · ${labelForDecision(
    entry.decision,
    entry.actor
  )}`;
  li.appendChild(body);
  return li;
};

const labelForDecision = (decision, actor) => {
  switch (decision) {
    case "allow_once":
      return "allowed";
    case "allow_session":
      return "allowed (session)";
    case "allow_always":
      return "allowed (always)";
    case "deny":
      return actor === "auto" ? "auto-denied" : "denied";
    default:
      return decision;
  }
};

const renderAutonomyChanged = (entry) => {
  const li = document.createElement("li");
  li.className = "entry autonomy-changed";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("autonomy", entry.ts, entry.id));
  const info = document.createElement("div");
  info.className = "turn-info";
  info.textContent = `${entry.from} → ${entry.to}`;
  li.appendChild(info);
  return li;
};

const renderFileRead = (entry) => {
  const li = document.createElement("li");
  li.className = "entry file-read";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("read", entry.ts, entry.id));
  const summary = document.createElement("div");
  summary.className = "file-summary";
  const path = document.createElement("strong");
  path.textContent = entry.path;
  summary.appendChild(path);
  const meta = document.createElement("span");
  meta.className = "muted";
  let metaText = ` · ${entry.returned_lines}/${entry.total_lines} lines`;
  if (entry.range_start && entry.range_end) {
    metaText += ` · range ${entry.range_start}-${entry.range_end}`;
  }
  if (entry.truncated) metaText += " · truncated";
  meta.textContent = metaText;
  summary.appendChild(meta);
  li.appendChild(summary);
  return li;
};

const renderGlob = (entry) => {
  const li = document.createElement("li");
  li.className = "entry file-glob";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("glob", entry.ts, entry.id));
  const summary = document.createElement("div");
  summary.className = "file-summary";
  const pat = document.createElement("strong");
  pat.textContent = entry.pattern;
  summary.appendChild(pat);
  const meta = document.createElement("span");
  meta.className = "muted";
  meta.textContent =
    ` · ${entry.matches} match${entry.matches === 1 ? "" : "es"}` +
    (entry.truncated ? " · truncated" : "");
  summary.appendChild(meta);
  li.appendChild(summary);
  return li;
};

const renderFileCreated = (entry) => {
  const li = document.createElement("li");
  li.className = "entry file-created";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("create", entry.ts, entry.id));
  const summary = document.createElement("div");
  summary.className = "file-summary";
  const path = document.createElement("strong");
  path.textContent = entry.path;
  summary.appendChild(path);
  const meta = document.createElement("span");
  meta.className = "muted";
  meta.textContent = ` · ${entry.bytes_written} bytes`;
  summary.appendChild(meta);
  li.appendChild(summary);
  if (entry.rationale) {
    const r = document.createElement("div");
    r.className = "perm-rationale";
    r.textContent = entry.rationale;
    li.appendChild(r);
  }
  return li;
};

const renderFileDeleted = (entry) => {
  const li = document.createElement("li");
  li.className = "entry file-deleted";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("delete", entry.ts, entry.id));
  const summary = document.createElement("div");
  summary.className = "file-summary";
  const path = document.createElement("strong");
  path.textContent = entry.path;
  summary.appendChild(path);
  const meta = document.createElement("span");
  meta.className = "muted";
  meta.textContent = ` · ${entry.bytes_removed} bytes`;
  summary.appendChild(meta);
  li.appendChild(summary);
  if (entry.rationale) {
    const r = document.createElement("div");
    r.className = "perm-rationale";
    r.textContent = entry.rationale;
    li.appendChild(r);
  }
  return li;
};

const renderFileMoved = (entry) => {
  const li = document.createElement("li");
  li.className = "entry file-moved";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("move", entry.ts, entry.id));
  const summary = document.createElement("div");
  summary.className = "file-summary";
  const from = document.createElement("strong");
  from.textContent = entry.from;
  const arrow = document.createTextNode("  →  ");
  const to = document.createElement("strong");
  to.textContent = entry.to;
  const meta = document.createElement("span");
  meta.className = "muted";
  meta.textContent = ` · ${entry.bytes} bytes`;
  summary.append(from, arrow, to, meta);
  li.appendChild(summary);
  if (entry.rationale) {
    const r = document.createElement("div");
    r.className = "perm-rationale";
    r.textContent = entry.rationale;
    li.appendChild(r);
  }
  return li;
};

const renderFileEdited = (entry) => {
  const li = document.createElement("li");
  li.className = "entry file-edited";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("edit", entry.ts, entry.id));
  const summary = document.createElement("div");
  summary.className = "file-summary";
  const path = document.createElement("strong");
  path.textContent = entry.path;
  summary.appendChild(path);
  const meta = document.createElement("span");
  meta.className = "muted";
  const delta = entry.bytes_after - entry.bytes_before;
  const sign = delta >= 0 ? "+" : "";
  meta.textContent = ` · ${sign}${delta} bytes (${entry.bytes_before} → ${entry.bytes_after})`;
  summary.appendChild(meta);
  li.appendChild(summary);
  if (entry.rationale) {
    const r = document.createElement("div");
    r.className = "perm-rationale";
    r.textContent = entry.rationale;
    li.appendChild(r);
  }
  return li;
};

const renderGrep = (entry) => {
  const li = document.createElement("li");
  li.className = "entry file-grep";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("grep", entry.ts, entry.id));
  const summary = document.createElement("div");
  summary.className = "file-summary";
  const pat = document.createElement("strong");
  pat.textContent = entry.pattern;
  summary.appendChild(pat);
  const meta = document.createElement("span");
  meta.className = "muted";
  let metaText = "";
  if (entry.path) metaText += ` · in ${entry.path}`;
  metaText += ` · ${entry.matches} match${entry.matches === 1 ? "" : "es"}`;
  if (entry.truncated) metaText += " · truncated";
  meta.textContent = metaText;
  summary.appendChild(meta);
  li.appendChild(summary);
  return li;
};

const renderDoomLoop = (entry) => {
  const li = document.createElement("li");
  li.className = "entry doom-loop";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("doom_loop", entry.ts, entry.id));
  const info = document.createElement("div");
  info.className = "turn-info";
  info.textContent = `${entry.repeats}× ${entry.tool}`;
  li.appendChild(info);
  return li;
};

const renderError = (entry) => {
  const li = document.createElement("li");
  li.className = "entry";
  li.style.borderColor = "var(--err)";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader("error", entry.ts, entry.id));
  const pre = document.createElement("pre");
  pre.style.color = "var(--err)";
  pre.textContent = entry.message;
  li.appendChild(pre);
  return li;
};

const renderGeneric = (entry) => {
  const li = document.createElement("li");
  li.className = "entry";
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader(entry.type, entry.ts, entry.id));
  const body = document.createElement("pre");
  const { id: _i, ts: _t, type: _ty, ...rest } = entry;
  body.textContent = JSON.stringify(rest, null, 2);
  li.appendChild(body);
  return li;
};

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

const appendLiveCell = (cellId, kind, chunk) => {
  const card = document.getElementById(cellCardId(cellId));
  if (!card) return;
  const panel = card.querySelector(`[data-role="${kind}"]`);
  if (!panel) return;
  panel.hidden = false;
  panel.querySelector("pre").textContent += chunk;
  scrollIfAtBottom();
};

const appendAgentToken = (delta) => {
  if (!activeAgentText) {
    // Open a placeholder card and stream into it. When the persisted
    // agent_text arrives, we replace this card.
    const li = document.createElement("li");
    li.className = "entry agent";
    li.id = "agent-streaming";
    li.appendChild(makeHeader("agent", "", "streaming"));
    const body = document.createElement("pre");
    li.appendChild(body);
    entriesEl.appendChild(li);
    activeAgentText = body;
  }
  activeAgentText.textContent += delta;
  scrollIfAtBottom();
};

const closeAgentStream = () => {
  const placeholder = document.getElementById("agent-streaming");
  if (placeholder) placeholder.remove();
  activeAgentText = null;
};

const finalizeCell = (entry) => {
  const env = entry.envelope;
  let card = document.getElementById(cellCardId(entry.cell_id));
  if (!card) {
    card = renderCellStarted({
      ts: entry.ts,
      cell_id: entry.cell_id,
      code: entry.code,
    });
    entriesEl.appendChild(card);
  }

  const badge = card.querySelector('[data-role="badge"]');
  if (badge) {
    badge.className = `status-badge ${env.status}`;
    const label = env.duration_ms != null ? `${env.status} · ${env.duration_ms}ms` : env.status;
    badge.textContent = label;
  }

  for (const role of ["stdout", "stderr"]) {
    const panel = card.querySelector(`[data-role="${role}"]`);
    const text = env[role] || "";
    if (text) {
      panel.hidden = false;
      panel.querySelector("pre").textContent = text;
    }
  }

  // Inline displays (matplotlib figures, rich-repr images).
  let displaysPanel = card.querySelector('[data-role="displays"]');
  if (!displaysPanel) {
    displaysPanel = document.createElement("div");
    displaysPanel.className = "panel displays";
    displaysPanel.dataset.role = "displays";
    displaysPanel.hidden = true;
    // Insert before the result panel.
    const resultEl = card.querySelector('[data-role="result"]');
    if (resultEl) card.insertBefore(displaysPanel, resultEl);
    else card.appendChild(displaysPanel);
  }
  displaysPanel.replaceChildren();
  if (env.displays && env.displays.length) {
    displaysPanel.hidden = false;
    const h4 = document.createElement("h4");
    h4.textContent = `display${env.displays.length === 1 ? "" : "s"}`;
    displaysPanel.appendChild(h4);
    for (const d of env.displays) {
      if (d.truncated) {
        const note = document.createElement("div");
        note.className = "muted";
        note.textContent = `(${d.mime} truncated · ${d.bytes ?? "?"} bytes)`;
        displaysPanel.appendChild(note);
        continue;
      }
      if (!d.data) continue;
      if (d.mime === "image/png" || d.mime === "image/jpeg") {
        const img = document.createElement("img");
        img.className = "display-img";
        img.src = `data:${d.mime};base64,${d.data}`;
        if (d.width) img.style.maxWidth = `${d.width}px`;
        displaysPanel.appendChild(img);
      } else {
        const note = document.createElement("div");
        note.className = "muted";
        note.textContent = `(${d.mime} · ${d.bytes ?? "?"} bytes)`;
        displaysPanel.appendChild(note);
      }
    }
  }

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
          env.result.preview + (env.result.preview_truncated ? "\n… (truncated)" : "");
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

  if (activeCellId === entry.cell_id) setRunning({ cell: null });
};

const touchFile = (path, action, entryId, added, removed) => {
  const prev = filesTouched.get(path) || { added: 0, removed: 0 };
  filesTouched.set(path, {
    added: prev.added + (added || 0),
    removed: prev.removed + (removed || 0),
    lastAction: action,
    lastEntryId: entryId,
  });
};

const recordMetrics = (entry) => {
  switch (entry.type) {
    case "file_read":
      metrics.reads += 1;
      break;
    case "file_created":
      touchFile(entry.path, "create", entry.id, entry.lines_added || 0, 0);
      toolCounts.set("file_create", (toolCounts.get("file_create") || 0) + 1);
      break;
    case "file_edited":
      touchFile(
        entry.path,
        "edit",
        entry.id,
        entry.lines_added || 0,
        entry.lines_removed || 0,
      );
      toolCounts.set("file_edit", (toolCounts.get("file_edit") || 0) + 1);
      break;
    case "file_deleted":
      touchFile(entry.path, "delete", entry.id, 0, entry.lines_removed || 0);
      toolCounts.set("file_delete", (toolCounts.get("file_delete") || 0) + 1);
      break;
    case "file_moved": {
      // Two-line entry: keep both paths visible. We carry the source as
      // a "moved" action with no LoC delta, and the destination as the
      // jump target for the latest action on either path.
      const display = `${entry.from} → ${entry.to}`;
      touchFile(display, "move", entry.id, 0, 0);
      toolCounts.set("file_move", (toolCounts.get("file_move") || 0) + 1);
      break;
    }
    case "glob":
      toolCounts.set("glob", (toolCounts.get("glob") || 0) + 1);
      break;
    case "grep":
      toolCounts.set("grep", (toolCounts.get("grep") || 0) + 1);
      break;
    case "cell_exec":
      toolCounts.set("cell_run", (toolCounts.get("cell_run") || 0) + 1);
      break;
    case "agent_turn":
      if (entry.input_tokens != null) metrics.tokensIn += entry.input_tokens;
      if (entry.output_tokens != null) metrics.tokensOut += entry.output_tokens;
      if (entry.duration_ms != null) metrics.agentMs += entry.duration_ms;
      if (entry.model) metrics.model = entry.model;
      break;
    case "permission_decision":
      if (entry.decision === "deny") metrics.approvalsDenied += 1;
      else metrics.approvalsAllowed += 1;
      break;
  }
};

const fmtNum = (n) => n.toLocaleString();
const fmtMs = (ms) => {
  if (ms < 1000) return `${ms}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const m = Math.floor(ms / 60_000);
  const s = Math.round((ms % 60_000) / 1000);
  return `${m}m${s.toString().padStart(2, "0")}s`;
};

const refreshOverview = () => {
  if (drawerTab !== "overview" || !drawerOpen) {
    updateDrawerSummary();
    return;
  }
  overviewBodyEl.replaceChildren();

  // Stats block.
  const stats = document.createElement("div");
  stats.className = "overview-section";
  const head = document.createElement("h4");
  head.textContent = "context";
  stats.appendChild(head);
  const rows = document.createElement("div");
  rows.className = "overview-stats";
  const addRow = (k, v) => {
    const row = document.createElement("div");
    row.className = "row";
    const ke = document.createElement("span");
    ke.className = "k";
    ke.textContent = k;
    const ve = document.createElement("span");
    ve.className = "v";
    ve.textContent = v;
    row.append(ke, ve);
    rows.appendChild(row);
  };
  addRow("model", metrics.model || "—");
  addRow("autonomy", autonomy);
  addRow(
    "tokens",
    metrics.tokensIn || metrics.tokensOut
      ? `${fmtNum(metrics.tokensIn)} in · ${fmtNum(metrics.tokensOut)} out`
      : "—",
  );
  addRow("agent time", metrics.agentMs ? fmtMs(metrics.agentMs) : "—");
  addRow("reads", `${metrics.reads}`);
  addRow(
    "approvals",
    `${metrics.approvalsAllowed} allowed · ${metrics.approvalsDenied} denied`,
  );
  stats.appendChild(rows);
  overviewBodyEl.appendChild(stats);

  // Files.
  const filesSection = document.createElement("div");
  filesSection.className = "overview-section";
  const fh = document.createElement("h4");
  fh.textContent = `files (${filesTouched.size})`;
  filesSection.appendChild(fh);
  if (filesTouched.size === 0) {
    const empty = document.createElement("div");
    empty.className = "overview-empty";
    empty.textContent = "no files touched";
    filesSection.appendChild(empty);
  } else {
    // Sort by lastEntryId descending (most recent first; ULIDs are k-sortable).
    const sorted = Array.from(filesTouched.entries()).sort((a, b) =>
      b[1].lastEntryId.localeCompare(a[1].lastEntryId),
    );
    for (const [path, info] of sorted) {
      const row = document.createElement("div");
      row.className = "file-row";
      row.title = path;
      row.addEventListener("click", () => {
        const target = document.getElementById(entryCardId(info.lastEntryId));
        if (target) {
          target.scrollIntoView({ behavior: "smooth", block: "center" });
          target.classList.add("flash");
          setTimeout(() => target.classList.remove("flash"), 1200);
        }
      });
      const pathEl = document.createElement("span");
      pathEl.className = "path";
      pathEl.textContent = path;
      row.appendChild(pathEl);
      if (info.added) {
        const a = document.createElement("span");
        a.className = "added";
        a.textContent = `+${info.added}`;
        row.appendChild(a);
      }
      if (info.removed) {
        const r = document.createElement("span");
        r.className = "removed";
        r.textContent = `-${info.removed}`;
        row.appendChild(r);
      }
      const act = document.createElement("span");
      act.className = "action";
      act.textContent = info.lastAction;
      row.appendChild(act);
      filesSection.appendChild(row);
    }
  }
  overviewBodyEl.appendChild(filesSection);

  // Tools.
  const toolsSection = document.createElement("div");
  toolsSection.className = "overview-section";
  const th = document.createElement("h4");
  th.textContent = "tools";
  toolsSection.appendChild(th);
  if (toolCounts.size === 0) {
    const empty = document.createElement("div");
    empty.className = "overview-empty";
    empty.textContent = "no tool calls yet";
    toolsSection.appendChild(empty);
  } else {
    const line = document.createElement("div");
    line.className = "overview-empty";
    line.style.fontStyle = "normal";
    line.style.color = "var(--fg)";
    const parts = Array.from(toolCounts.entries())
      .sort((a, b) => b[1] - a[1])
      .map(([k, v]) => `${k} ${v}`);
    line.textContent = parts.join(" · ");
    toolsSection.appendChild(line);
  }
  overviewBodyEl.appendChild(toolsSection);

  updateDrawerSummary();
};

const renderEntry = (entry) => {
  recordMetrics(entry);
  switch (entry.type) {
    case "cell_started": {
      const card = renderCellStarted(entry);
      if (!card.isConnected) entriesEl.appendChild(card);
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "cell_exec": {
      const exists = !!document.getElementById(cellCardId(entry.cell_id));
      finalizeCell(entry);
      if (!exists) setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "user_intent": {
      entriesEl.appendChild(renderUserIntent(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "agent_text": {
      // Replace the streaming placeholder, if any.
      closeAgentStream();
      entriesEl.appendChild(renderAgentText(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "agent_turn": {
      entriesEl.appendChild(renderAgentTurn(entry));
      setCount(count + 1);
      setRunning({ agent: false });
      scrollIfAtBottom();
      return;
    }
    case "doom_loop": {
      entriesEl.appendChild(renderDoomLoop(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "file_read": {
      entriesEl.appendChild(renderFileRead(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "glob": {
      entriesEl.appendChild(renderGlob(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "grep": {
      entriesEl.appendChild(renderGrep(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "file_created": {
      entriesEl.appendChild(renderFileCreated(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "file_edited": {
      entriesEl.appendChild(renderFileEdited(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "file_deleted": {
      entriesEl.appendChild(renderFileDeleted(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "file_moved": {
      entriesEl.appendChild(renderFileMoved(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "permission_request": {
      entriesEl.appendChild(renderPermissionRequest(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "permission_decision": {
      const card = renderPermissionDecision(entry);
      if (card) {
        entriesEl.appendChild(card);
        setCount(count + 1);
      }
      scrollIfAtBottom();
      return;
    }
    case "autonomy_changed": {
      entriesEl.appendChild(renderAutonomyChanged(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "error": {
      entriesEl.appendChild(renderError(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    default: {
      entriesEl.appendChild(renderGeneric(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
  }
};

// --- debug drawer rendering --------------------------------------------

const debugPairKey = (turn, attempt) => `${turn}:${attempt}`;

const renderDebugPair = (key) => {
  const pair = debugPairs.get(key);
  if (!pair) return null;
  let card = document.getElementById(`debug-${key}`);
  const fresh = !card;
  if (fresh) {
    card = document.createElement("div");
    card.id = `debug-${key}`;
    card.className = "debug-pair pending";
  }

  const req = pair.request;
  const resp = pair.response;
  const status = resp
    ? resp.error
      ? "error"
      : "done"
    : "pending";
  card.className = `debug-pair ${status}`;

  card.replaceChildren();

  const head = document.createElement("div");
  head.className = "debug-pair-head";
  if (req) {
    const turn = document.createElement("span");
    turn.className = "turn";
    turn.textContent = `turn ${req.turn}`;
    head.appendChild(turn);
    if (req.attempt > 1) {
      const att = document.createElement("span");
      att.className = "attempt";
      att.textContent = `attempt ${req.attempt}`;
      head.appendChild(att);
    }
    const model = document.createElement("span");
    model.textContent = req.model;
    head.appendChild(model);
  }
  if (resp) {
    const dur = document.createElement("span");
    dur.textContent = `${resp.duration_ms}ms`;
    head.appendChild(dur);
    if (resp.input_tokens != null) {
      const tok = document.createElement("span");
      tok.textContent = `in ${resp.input_tokens}`;
      head.appendChild(tok);
    }
    if (resp.output_tokens != null) {
      const tok = document.createElement("span");
      tok.textContent = `out ${resp.output_tokens}`;
      head.appendChild(tok);
    }
    if (resp.stop_reason) {
      const stop = document.createElement("span");
      stop.className = "stop";
      stop.textContent = resp.stop_reason;
      head.appendChild(stop);
    }
    if (resp.error) {
      const err = document.createElement("span");
      err.style.color = "var(--err)";
      err.textContent = "error";
      head.appendChild(err);
    }
  }
  card.appendChild(head);

  if (req) {
    appendDetails(card, "system", req.system);
    appendDetails(card, `messages (${(req.messages || []).length})`, JSON.stringify(req.messages, null, 2));
    appendDetails(card, `tools (${(req.tools || []).length})`, JSON.stringify(req.tools, null, 2));
  }
  if (resp) {
    if (resp.text) appendDetails(card, "response text", resp.text, true);
    if (resp.tool_uses && resp.tool_uses.length) {
      appendDetails(card, `tool_uses (${resp.tool_uses.length})`, JSON.stringify(resp.tool_uses, null, 2), true);
    }
    if (resp.error) {
      appendDetails(card, "error", resp.error, true);
    }
  }

  if (fresh) {
    debugListEl.appendChild(card);
    debugCallCount++;
    debugCountEl.textContent = `${debugCallCount} call${debugCallCount === 1 ? "" : "s"}`;
    debugListEl.scrollTop = debugListEl.scrollHeight;
  }
  return card;
};

const appendDetails = (parent, summaryText, body, openByDefault = false) => {
  const det = document.createElement("details");
  if (openByDefault) det.open = true;
  const sum = document.createElement("summary");
  sum.textContent = summaryText;
  det.appendChild(sum);
  const pre = document.createElement("pre");
  pre.textContent = body || "";
  det.appendChild(pre);
  parent.appendChild(det);
};

const handleDebugRequest = (ev) => {
  const key = debugPairKey(ev.turn, ev.attempt);
  debugPairs.set(key, { request: ev, response: null });
  renderDebugPair(key);
};

const handleDebugResponse = (ev) => {
  const key = debugPairKey(ev.turn, ev.attempt);
  const existing = debugPairs.get(key) || { request: null, response: null };
  existing.response = ev;
  debugPairs.set(key, existing);
  renderDebugPair(key);
};

// --- event dispatch -----------------------------------------------------

const handleEvent = (ev) => {
  switch (ev.event) {
    case "welcome":
      sessionEl.textContent = ev.session_id;
      break;
    case "notebook_entry":
      renderEntry(ev.entry);
      refreshOverview();
      break;
    case "cell_stdout":
      appendLiveCell(ev.cell_id, "stdout", ev.chunk);
      break;
    case "cell_stderr":
      appendLiveCell(ev.cell_id, "stderr", ev.chunk);
      break;
    case "agent_token":
      appendAgentToken(ev.delta);
      break;
    case "agent_provider_request":
      handleDebugRequest(ev);
      break;
    case "agent_provider_response":
      handleDebugResponse(ev);
      break;
    case "permission_pending":
      // The PermissionRequest notebook entry also arrives; rendering
      // happens there. We use this live signal only to update header
      // status if we wanted; today it's a no-op.
      break;
    case "permission_resolved":
      // Same: the PermissionDecision entry updates the card.
      break;
    case "autonomy_changed":
      setAutonomy(ev.level);
      break;
    case "subscribed":
      break;
    case "error":
      console.warn("server error:", ev);
      if (ev.op === "cell_run") setRunning({ cell: null });
      if (ev.op === "agent_run") setRunning({ agent: false });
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
    setRunning({ cell: null, agent: false });
    closeAgentStream();
    setTimeout(connect, 1500);
  };
};

// --- composer -----------------------------------------------------------

const submit = () => {
  const text = input.value;
  if (!text.trim()) return;
  if (mode === "code") {
    const cellId = newClientCellId();
    setRunning({ cell: cellId });
    send({ op: "cell_run", cell_id: cellId, language: "python", code: text });
  } else {
    setRunning({ agent: true });
    send({ op: "agent_run", prompt: text });
  }
  input.value = "";
};

composer.addEventListener("submit", (e) => {
  e.preventDefault();
  submit();
});

input.addEventListener("keydown", (e) => {
  if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
    e.preventDefault();
    submit();
  }
});

cancelBtn.addEventListener("click", () => {
  if (activeCellId) send({ op: "cell_cancel", cell_id: activeCellId });
  if (agentRunning) send({ op: "agent_cancel" });
});

setMode("ask");
applyDrawer();
connect();
