// skope viewer/composer: connects to /ws, runs cells, talks to the agent,
// renders live + persisted journal entries.

// --- markdown ---------------------------------------------------------
//
// `marked` + `highlight.js` are loaded from /vendor/ before this file.
// We render markdown into the assistant/user/reasoning bodies and into
// the muted secondary lines of plan/backlog cards. Raw HTML in markdown
// is HTML-escaped (no DOMPurify, but the `html` renderer override is
// enough to neutralise <script>/<img onerror=…> from model output).
if (typeof marked !== "undefined") {
  marked.use({
    gfm: true,
    breaks: true,
    renderer: {
      // Block code: highlight via hljs when the language is known,
      // fall back to plaintext otherwise. `ignoreIllegals: true`
      // makes hljs forgiving when the language guess is wrong.
      code(code, lang) {
        const language =
          typeof hljs !== "undefined" && hljs.getLanguage(lang)
            ? lang
            : "plaintext";
        if (typeof hljs === "undefined") {
          const escaped = String(code)
            .replace(/&/g, "&amp;")
            .replace(/</g, "&lt;")
            .replace(/>/g, "&gt;");
          return `<pre><code class="hljs language-${language}">${escaped}</code></pre>`;
        }
        const out = hljs.highlight(code, {
          language,
          ignoreIllegals: true,
        }).value;
        return `<pre><code class="hljs language-${language}">${out}</code></pre>`;
      },
      // Strip raw HTML in markdown: turn it into escaped text instead
      // of passing it through. Cheap mitigation for untrusted model
      // output without pulling in DOMPurify.
      html(html) {
        return String(html)
          .replace(/&/g, "&amp;")
          .replace(/</g, "&lt;")
          .replace(/>/g, "&gt;");
      },
    },
  });
}

const renderMarkdown = (text) => {
  if (text == null) return "";
  if (typeof marked === "undefined") {
    // Fallback: vendor failed to load. Show plain text safely.
    return String(text)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;");
  }
  return marked.parse(String(text));
};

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
const planToggleBtn = document.getElementById("plan-toggle");
const backlogToggleBtn = document.getElementById("backlog-toggle");
const overviewToggleBtn = document.getElementById("overview-toggle");
const debugToggleBtn = document.getElementById("debug-toggle");
const drawerEl = document.getElementById("drawer");
const drawerTabs = document.querySelectorAll("button.drawer-tab");
const drawerSummaryEl = document.getElementById("drawer-summary");
const drawerCloseBtn = document.getElementById("drawer-close");
const debugListEl = document.getElementById("debug-list");
const overviewBodyEl = document.getElementById("overview-body");
const planBodyEl = document.getElementById("plan-body");
const backlogBodyEl = document.getElementById("backlog-body");
const planModalEl = document.getElementById("plan-modal");
const planModalBodyEl = document.getElementById("plan-modal-body");
const planModalEditorEl = document.getElementById("plan-modal-editor");
const planModalActionsEl = document.getElementById("plan-modal-actions");
const planModalSubEl = document.getElementById("plan-modal-sub");
const planModalCloseEl = document.getElementById("plan-modal-close");
const agentStatusEl = document.getElementById("agent-status");
const cellStatusEl = document.getElementById("cell-status");
const sessionBtn = document.getElementById("session-btn");
const sessionPopEl = document.getElementById("session-pop");
const sessionListEl = document.getElementById("session-list");
const sessionNewEl = document.getElementById("session-new");
const kernelResetBtn = document.getElementById("kernel-reset");
const kernelConfirmEl = document.getElementById("kernel-confirm");
const kernelResetYesBtn = document.getElementById("kernel-reset-yes");
const kernelResetNoBtn = document.getElementById("kernel-reset-no");
const toastEl = document.getElementById("toast");

let socket = null;
let count = 0;
let activeCellId = null;
let agentRunning = false;
// Current session id (for the picker's active marker + the tab title).
let currentSessionId = null;
// Last durable sequence seen. The reconnect cursor is exclusive.
let lastSequence = null;
// Sessions delivered by the most recent session_list reply.
let sessionsCache = [];
let sessionPopOpen = false;
// Journal-derived running state, correct for every connected client (the
// daemon broadcasts the driving entries to all). Mirrors the TUI's model:
// agent runs between `user_intent` and `agent_turn`; a cell runs between
// `cell_started` and `cell_exec`/`cell_aborted`. See src/tui/state.rs.
const runningCells = new Set();
// Scripts share the exec slot with cells; kept separate so the live-cell
// renderer never keys on a script id. See src/tui/state.rs.
const runningScripts = new Set();
let agentRunningInferred = false;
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
// Skills loaded via the `skill` tool: name -> { count, lastEntryId }.
const skillsLoaded = new Map();
const metrics = {
  tokensIn: 0,
  tokensOut: 0,
  agentMs: 0,
  reads: 0,
  approvalsAllowed: 0,
  approvalsDenied: 0,
  model: null,
};
// Latest-request context occupancy arrives separately from cumulative billing
// counters in AgentTurn entries.
let contextStatus = null;

// Drawer state: open boolean + active tab ("plan" | "overview" | "debug").
let drawerOpen = false;
let drawerTab = "overview";

// Latest plan + warnings from the daemon. `null` until the first
// plan_updated arrives (or a fresh attach replays one).
let currentPlan = null;
let currentPlanWarnings = [];
let currentBacklog = null;
let currentBacklogWarnings = [];

const updateDrawerSummary = () => {
  if (drawerTab === "debug") {
    drawerSummaryEl.textContent = `${debugCallCount} call${debugCallCount === 1 ? "" : "s"}`;
  } else if (drawerTab === "plan") {
    drawerSummaryEl.textContent = planSummary();
  } else if (drawerTab === "backlog") {
    drawerSummaryEl.textContent = backlogSummary();
  } else {
    const filesN = filesTouched.size;
    drawerSummaryEl.textContent = `${filesN} file${filesN === 1 ? "" : "s"}`;
  }
};

const backlogSummary = () => {
  if (!currentBacklog || (currentBacklog.items || []).length === 0) {
    return "empty";
  }
  const items = currentBacklog.items;
  const open = items.filter((i) => !i.dropped).length;
  const dropped = items.length - open;
  return dropped > 0 ? `${open} open · ${dropped} dropped` : `${open} open`;
};

const updateBacklogIndicator = () => {
  const open = (currentBacklog?.items || []).filter((i) => !i.dropped).length;
  if (open === 0) {
    backlogToggleBtn.textContent = "backlog";
    backlogToggleBtn.classList.remove("has-items");
    return;
  }
  backlogToggleBtn.classList.add("has-items");
  backlogToggleBtn.textContent = `backlog ${open}`;
};

const renderBacklogBody = () => {
  if (!currentBacklog || (currentBacklog.items || []).length === 0) {
    backlogBodyEl.innerHTML =
      '<p class="plan-empty muted">Backlog is empty. The agent will <code>backlog.add</code> when it parks an idea.</p>';
    return;
  }
  const escape = (s) =>
    (s || "").replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  const open = currentBacklog.items.filter((i) => !i.dropped);
  const dropped = currentBacklog.items.filter((i) => i.dropped);

  let html = "";
  if (open.length > 0) {
    html += '<section class="backlog-section"><h3>Open</h3>';
    for (const i of open) {
      html += '<article class="backlog-item backlog-open">';
      html += `<header><span class="backlog-id">${escape(i.id)}</span> <span class="md md-inline">${renderMarkdown(i.item)}</span></header>`;
      if (i.source)
        html += `<div class="backlog-meta">source: ${escape(i.source)}</div>`;
      if (i.added)
        html += `<div class="backlog-meta">added: ${escape(i.added)}</div>`;
      html += "</article>";
    }
    html += "</section>";
  }
  if (dropped.length > 0) {
    html += '<section class="backlog-section"><h3>Dropped</h3>';
    for (const i of dropped) {
      html += '<article class="backlog-item backlog-dropped">';
      html += `<header><span class="backlog-id">${escape(i.id)}</span> <span class="md md-inline">${renderMarkdown(i.item)}</span></header>`;
      if (i.reason)
        html += `<div class="backlog-meta">reason: ${escape(i.reason)}</div>`;
      if (i.dropped)
        html += `<div class="backlog-meta">dropped: ${escape(i.dropped)}</div>`;
      html += "</article>";
    }
    html += "</section>";
  }
  if (currentBacklogWarnings && currentBacklogWarnings.length) {
    html += '<section class="plan-warnings"><h3>Warnings</h3><ul>';
    for (const w of currentBacklogWarnings) {
      html += `<li><code>${escape(w.scope)}</code>: ${escape(w.message)}</li>`;
    }
    html += "</ul></section>";
  }
  backlogBodyEl.innerHTML = html;
};

const updatePlanIndicator = () => {
  if (!currentPlan || (currentPlan.steps || []).length === 0) {
    planToggleBtn.textContent = "plan";
    planToggleBtn.classList.remove("has-plan");
    return;
  }
  planToggleBtn.classList.add("has-plan");
  planToggleBtn.textContent = `plan ${planSummary()}`;
};

const planSummary = () => {
  if (!currentPlan || !currentPlan.steps || currentPlan.steps.length === 0) {
    return "no plan";
  }
  let done = 0,
    inP = 0;
  for (const s of currentPlan.steps) {
    if (s.status === "done") done++;
    else if (s.status === "in_progress") inP++;
  }
  return `${done}/${currentPlan.steps.length} done${inP ? `, ${inP} in progress` : ""}`;
};

const renderPlanBody = () => {
  if (!currentPlan || (!currentPlan.goal && (currentPlan.steps || []).length === 0)) {
    planBodyEl.innerHTML =
      '<p class="plan-empty muted">No plan yet. The agent will create one with <code>plan(op="create", ...)</code> on its first non-trivial action.</p>';
    return;
  }
  const p = currentPlan;
  const escape = (s) =>
    (s || "").replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  let html = '<section class="plan-status">';
  html += `<div class="plan-goal"><strong>Goal:</strong> <span class="md md-inline">${p.goal ? renderMarkdown(p.goal) : "—"}</span></div>`;
  if (p.created_at)
    html += `<div class="plan-meta">Created: ${escape(p.created_at)}</div>`;
  if (p.approved_at)
    html += `<div class="plan-meta">Approved: ${escape(p.approved_at)}</div>`;
  html += "</section>";

  if (p.steps && p.steps.length) {
    html += '<section class="plan-steps"><h3>Steps</h3>';
    for (const s of p.steps) {
      const statusClass = `plan-step plan-status-${s.status}`;
      html += `<article class="${statusClass}">`;
      html += `<header><span class="plan-step-id">${escape(s.id)}</span> <span class="plan-step-status">${escape(s.status)}</span></header>`;
      if (s.question)
        html += `<div class="plan-field"><strong>Question:</strong> <span class="md md-inline">${renderMarkdown(s.question)}</span></div>`;
      if (s.method)
        html += `<div class="plan-field"><strong>Method:</strong> <span class="md md-inline">${renderMarkdown(s.method)}</span></div>`;
      if (s.risks)
        html += `<div class="plan-field"><strong>Risks:</strong> <span class="md md-inline">${renderMarkdown(s.risks)}</span></div>`;
      if (s.result)
        html += `<div class="plan-field"><strong>Result:</strong> <span class="md md-inline">${renderMarkdown(s.result)}</span></div>`;
      if (s.refs && s.refs.length)
        html += `<div class="plan-field plan-refs"><strong>Refs:</strong> ${s.refs.map(escape).join(", ")}</div>`;
      if (s.reason)
        html += `<div class="plan-field"><strong>Reason:</strong> <span class="md md-inline">${renderMarkdown(s.reason)}</span></div>`;
      html += "</article>";
    }
    html += "</section>";
  }

  if (currentPlanWarnings && currentPlanWarnings.length) {
    html += '<section class="plan-warnings"><h3>Warnings</h3><ul>';
    for (const w of currentPlanWarnings) {
      html += `<li><code>${escape(w.scope)}</code>: ${escape(w.message)}</li>`;
    }
    html += "</ul></section>";
  }

  planBodyEl.innerHTML = html;
};

// --- plan approval modal -------------------------------------------------
//
// Plan approvals (plan.create / plan.finish) surface as a focused modal
// with Approve / Deny / Edit, separate from the generic permission card.
// The drawer keeps tracking the live plan; the modal is the approval +
// edit surface. See design/16-planning.md.

// request_id of the plan approval currently shown in the modal, or null.
let activePlanApproval = null;
// request_id -> last plan markdown seen for that approval (for "Review").
const lastPlanMarkdown = new Map();

// Best-effort markdown for the current plan, used if a "Review plan"
// click happens after the original markdown was dropped.
const planToMarkdownFallback = () => {
  const p = currentPlan;
  if (!p) return "# Plan\n";
  let md = `# Plan\n\n## Status\n- Goal: ${p.goal || ""}\n\n## Steps\n`;
  for (const s of p.steps || []) {
    md += `\n### ${s.id} — ${s.status}\n`;
    md += `**Question:** ${s.question || ""}\n`;
    md += `**Method:** ${s.method || ""}\n`;
    md += `**Risks:** ${s.risks || "—"}\n`;
  }
  return md;
};

const renderPlanMarkdownPreview = (markdown) => {
  // Reuse the markdown renderer for a readable preview of plan.md.
  return `<div class="md">${renderMarkdown(markdown || "")}</div>`;
};

const closePlanModal = () => {
  activePlanApproval = null;
  planModalEl.hidden = true;
  planModalEditorEl.hidden = true;
  planModalEditorEl.value = "";
  document.body.classList.remove("modal-open");
};

const showPlanModalReadView = (markdown) => {
  planModalEditorEl.hidden = true;
  planModalBodyEl.hidden = false;
  planModalBodyEl.innerHTML = renderPlanMarkdownPreview(markdown);

  planModalActionsEl.replaceChildren();
  const mkBtn = (label, cls, onClick) => {
    const b = document.createElement("button");
    b.type = "button";
    b.className = `modal-btn ${cls}`.trim();
    b.textContent = label;
    b.addEventListener("click", onClick);
    return b;
  };
  const reqId = activePlanApproval;
  planModalActionsEl.append(
    mkBtn("Deny", "danger", () => {
      send({ op: "approve_plan", request_id: reqId, action: "deny" });
      closePlanModal();
    }),
    mkBtn("Edit", "", () => showPlanModalEditView(markdown)),
    mkBtn("Approve", "primary", () => {
      send({ op: "approve_plan", request_id: reqId, action: "approve" });
      closePlanModal();
    }),
  );
};

const showPlanModalEditView = (markdown) => {
  planModalBodyEl.hidden = true;
  planModalEditorEl.hidden = false;
  planModalEditorEl.value = markdown || "";
  planModalEditorEl.focus();

  planModalActionsEl.replaceChildren();
  const reqId = activePlanApproval;
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.className = "modal-btn";
  cancel.textContent = "Cancel";
  cancel.addEventListener("click", () => showPlanModalReadView(markdown));
  const save = document.createElement("button");
  save.type = "button";
  save.className = "modal-btn primary";
  save.textContent = "Save";
  save.addEventListener("click", () => {
    // Non-terminal: write the plan but keep the approval pending. The
    // daemon broadcasts plan_updated; we return to the read view so the
    // user re-reviews and then Approves / Denies.
    const content = planModalEditorEl.value;
    send({ op: "edit_plan", request_id: reqId, content });
    lastPlanMarkdown.set(reqId, content);
    showPlanModalReadView(content);
  });
  planModalActionsEl.append(cancel, save);
};

const openPlanModal = (requestId, tool, markdown) => {
  activePlanApproval = requestId;
  planModalSubEl.textContent =
    tool === "plan.finish" ? "finish current plan" : "create new plan";
  planModalEl.hidden = false;
  document.body.classList.add("modal-open");
  showPlanModalReadView(markdown);
};

// Dismissing only hides the modal locally; any pending approval stays open
// on the daemon and the journal "Review plan" button reopens it.
planModalCloseEl.addEventListener("click", () => closePlanModal());
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !planModalEl.hidden) closePlanModal();
  if (e.key === "Escape" && sessionPopOpen) closeSessionPop();
  if (e.key === "Escape" && !kernelConfirmEl.hidden) disarmKernelReset();
});

const applyDrawer = () => {
  document.body.classList.toggle("drawer-open", drawerOpen);
  drawerEl.hidden = !drawerOpen;
  planBodyEl.classList.toggle("active", drawerOpen && drawerTab === "plan");
  backlogBodyEl.classList.toggle(
    "active",
    drawerOpen && drawerTab === "backlog",
  );
  overviewBodyEl.classList.toggle(
    "active",
    drawerOpen && drawerTab === "overview",
  );
  debugListEl.classList.toggle("active", drawerOpen && drawerTab === "debug");
  planToggleBtn.classList.toggle("active", drawerOpen && drawerTab === "plan");
  backlogToggleBtn.classList.toggle(
    "active",
    drawerOpen && drawerTab === "backlog",
  );
  overviewToggleBtn.classList.toggle(
    "active",
    drawerOpen && drawerTab === "overview",
  );
  debugToggleBtn.classList.toggle(
    "active",
    drawerOpen && drawerTab === "debug",
  );
  for (const btn of drawerTabs) {
    const active = drawerOpen && btn.dataset.tab === drawerTab;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-selected", active ? "true" : "false");
  }
  updateDrawerSummary();
  if (drawerOpen && drawerTab === "overview") refreshOverview();
  if (drawerOpen && drawerTab === "plan") renderPlanBody();
  if (drawerOpen && drawerTab === "backlog") renderBacklogBody();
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

planToggleBtn.addEventListener("click", () => openDrawer("plan"));
backlogToggleBtn.addEventListener("click", () => openDrawer("backlog"));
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
try {
  const savedTab = localStorage.getItem("skope.drawer.tab");
  if (
    savedTab === "plan" ||
    savedTab === "backlog" ||
    savedTab === "overview" ||
    savedTab === "debug"
  ) {
    drawerTab = savedTab;
  }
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
  refreshRunIndicators();
};

// Update the header `agent: running/idle` and `cell: running/idle` text.
// Running if inferred from the journal (any client) OR set optimistically
// for the locally-issued run, so the issuer lights up immediately.
const refreshRunIndicators = () => {
  const agentOn = agentRunningInferred || agentRunning;
  const cellOn = runningCells.size > 0 || runningScripts.size > 0 || !!activeCellId;
  const disabled = !!agentDisabledReason;
  agentStatusEl.classList.toggle("running", agentOn && !disabled);
  agentStatusEl.classList.toggle("disabled", disabled);
  cellStatusEl.classList.toggle("running", cellOn);
  agentStatusEl.querySelector('[data-role="state"]').textContent = disabled
    ? "disabled"
    : agentOn
    ? "running"
    : "idle";
  cellStatusEl.querySelector('[data-role="state"]').textContent = cellOn
    ? "running"
    : "idle";
  refreshTitle();
};

let agentDisabledReason = null;
let agentNotice = null;
const agentDisabledBannerEl = document.getElementById("agent-disabled-banner");
const agentBannerBadgeEl = document.getElementById("agent-banner-badge");
const agentDisabledReasonEl = document.getElementById("agent-disabled-reason");
// One footer banner, two severities: red "agent disabled" (provider
// nulled, runs fail fast) wins over the yellow rate-limit notice (agent
// still configured, last run refused).
const refreshBanner = () => {
  if (agentDisabledReason) {
    agentDisabledBannerEl.classList.remove("warn");
    agentBannerBadgeEl.textContent = "agent disabled";
    agentDisabledReasonEl.textContent = agentDisabledReason;
    agentDisabledBannerEl.hidden = false;
  } else if (agentNotice) {
    agentDisabledBannerEl.classList.add("warn");
    agentBannerBadgeEl.textContent = "rate limited";
    agentDisabledReasonEl.textContent = agentNotice;
    agentDisabledBannerEl.hidden = false;
  } else {
    agentDisabledBannerEl.hidden = true;
    agentDisabledReasonEl.textContent = "";
  }
};
const setAgentDisabled = (reason) => {
  agentDisabledReason = reason || null;
  refreshBanner();
  refreshRunIndicators();
};
const setAgentNotice = (msg) => {
  agentNotice = msg || null;
  refreshBanner();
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
  const body = document.createElement("div");
  body.className = "md";
  body.innerHTML = renderMarkdown(entry.text);
  li.appendChild(body);
  return li;
};

const renderAgentText = (entry) => {
  const li = document.createElement("li");
  li.className = "entry agent";
  li.id = entryCardId(entry.id);
  li.dataset.role = "agent_text";
  li.appendChild(makeHeader("agent", entry.ts, entry.id));
  const body = document.createElement("div");
  body.className = "md";
  body.innerHTML = renderMarkdown(entry.text);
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
  if (entry.cache_read_input_tokens != null)
    bits.push(`cache ${entry.cache_read_input_tokens}r`);
  if (entry.cache_creation_input_tokens != null)
    bits.push(`${entry.cache_creation_input_tokens}w`);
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

  // Plan approvals (plan.create / plan.finish) are decided in the modal,
  // not via the generic once/session/always buttons. Show a button that
  // (re)opens the modal; the live `permission_pending` event already
  // opened it on arrival.
  if (entry.tool === "plan.create" || entry.tool === "plan.finish") {
    const review = document.createElement("button");
    review.type = "button";
    review.className = "perm-btn";
    review.textContent = "Review plan";
    review.addEventListener("click", () => {
      if (activePlanApproval === entry.request_id || activePlanApproval === null) {
        // Reopen with whatever markdown we last saw, or the rendered plan.
        const md = lastPlanMarkdown.get(entry.request_id) || planToMarkdownFallback();
        openPlanModal(entry.request_id, entry.tool, md);
      }
    });
    actions.appendChild(review);
    li.appendChild(actions);
    pendingPermissionCards.set(entry.request_id, li);
    return li;
  }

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

const renderPlanEntry = (entry) => {
  const li = document.createElement("li");
  li.className = `entry plan plan-${entry.type}`;
  li.id = entryCardId(entry.id);
  const label = (() => {
    switch (entry.type) {
      case "plan_created":
        return entry.replaced_previous ? "plan replaced" : "plan created";
      case "plan_updated":
        return `step ${entry.step_id}: ${entry.from} → ${entry.to}`;
      case "plan_finished":
        return "plan finished";
      case "backlog_added":
        return `backlog ${entry.payload_id}`;
      case "backlog_dropped":
        return `backlog ${entry.payload_id} dropped`;
      default:
        return entry.type;
    }
  })();
  const headerLabel = entry.type.startsWith("backlog_") ? "backlog" : "plan";
  li.appendChild(makeHeader(headerLabel, entry.ts, entry.id));
  const info = document.createElement("div");
  info.className = "turn-info";
  info.textContent = label;
  li.appendChild(info);
  if (entry.type === "plan_created" && entry.goal) {
    const goal = document.createElement("div");
    goal.className = "plan-card-goal muted md md-inline";
    goal.innerHTML = renderMarkdown(entry.goal);
    li.appendChild(goal);
  }
  if (entry.type === "plan_updated" && entry.result) {
    const r = document.createElement("div");
    r.className = "plan-card-result muted md md-inline";
    r.innerHTML = renderMarkdown(entry.result);
    li.appendChild(r);
  }
  if (entry.type === "plan_finished" && entry.summary) {
    const s = document.createElement("div");
    s.className = "plan-card-result muted md md-inline";
    s.innerHTML = renderMarkdown(entry.summary);
    li.appendChild(s);
  }
  if (entry.type === "backlog_added" && entry.item) {
    const item = document.createElement("div");
    item.className = "plan-card-result muted md md-inline";
    const text = entry.source
      ? `${entry.item} — ${entry.source}`
      : entry.item;
    item.innerHTML = renderMarkdown(text);
    li.appendChild(item);
  }
  if (entry.type === "backlog_dropped" && entry.reason) {
    const r = document.createElement("div");
    r.className = "plan-card-result muted md md-inline";
    r.innerHTML = renderMarkdown(entry.reason);
    li.appendChild(r);
  }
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
  info.textContent = entry.key
    ? `${entry.repeats}× ${entry.tool} [${entry.key}]`
    : `${entry.repeats}× ${entry.tool}`;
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

// Small helper: build an <li> shell with a header. Most of the
// "summary-style" renderers below share this opening; factoring it out
// keeps them ~5 lines each.
const makeEntryCard = (entry, klass, headerLabel) => {
  const li = document.createElement("li");
  li.className = `entry ${klass}`;
  li.id = entryCardId(entry.id);
  li.appendChild(makeHeader(headerLabel, entry.ts, entry.id));
  return li;
};

const appendInfoLine = (li, text, extraClass) => {
  const info = document.createElement("div");
  info.className = "turn-info" + (extraClass ? ` ${extraClass}` : "");
  info.textContent = text;
  li.appendChild(info);
  return info;
};

const renderBacklogRead = (entry) => {
  const li = makeEntryCard(entry, "backlog-read", "backlog read");
  appendInfoLine(li, `${entry.open} open · ${entry.dropped} dropped`);
  return li;
};

const renderGitCommit = (entry) => {
  const li = makeEntryCard(entry, "git-commit", "commit");
  const info = document.createElement("div");
  info.className = "turn-info";
  const sha = document.createElement("strong");
  sha.className = "git-sha";
  sha.textContent = entry.short_sha || entry.sha?.slice(0, 7) || "";
  info.appendChild(sha);
  const rest = document.createElement("span");
  const kind = entry.kind || "";
  const step = entry.step_id ? ` · ${entry.step_id}` : "";
  rest.textContent = (kind ? ` ${kind}` : "") + step;
  info.appendChild(rest);
  li.appendChild(info);
  if (entry.message) {
    const subject = String(entry.message).split("\n", 1)[0];
    const msg = document.createElement("div");
    msg.className = "muted";
    msg.textContent = subject;
    msg.title = entry.message;
    li.appendChild(msg);
  }
  if (Array.isArray(entry.files) && entry.files.length > 0) {
    const details = document.createElement("details");
    const summary = document.createElement("summary");
    summary.className = "muted";
    summary.textContent = `${entry.files.length} file${entry.files.length === 1 ? "" : "s"}`;
    details.appendChild(summary);
    const ul = document.createElement("ul");
    ul.className = "git-files";
    for (const f of entry.files) {
      const item = document.createElement("li");
      item.textContent = f;
      ul.appendChild(item);
    }
    details.appendChild(ul);
    li.appendChild(details);
  }
  return li;
};

const renderGitCommitFailed = (entry) => {
  const li = makeEntryCard(entry, "git-commit-failed", "commit failed");
  const step = entry.step_id ? ` · ${entry.step_id}` : "";
  appendInfoLine(li, `${entry.kind || ""}${step} — ${entry.reason || ""}`);
  if (entry.details) {
    const details = document.createElement("details");
    const summary = document.createElement("summary");
    summary.className = "muted";
    summary.textContent = "show output";
    details.appendChild(summary);
    const pre = document.createElement("pre");
    pre.textContent = entry.details;
    details.appendChild(pre);
    li.appendChild(details);
  }
  return li;
};

const renderSkillLoaded = (entry) => {
  const li = makeEntryCard(entry, "skill-loaded", "skill");
  appendInfoLine(li, entry.name || "");
  return li;
};

const renderAgentReasoning = (entry) => {
  // Always collapsed — only shown when the user clicks. Reasoning can
  // be long and is supplementary to the visible agent_text.
  const li = makeEntryCard(entry, "agent-reasoning", "reasoning");
  const details = document.createElement("details");
  const summary = document.createElement("summary");
  summary.className = "muted";
  summary.textContent = "show reasoning";
  details.appendChild(summary);
  const body = document.createElement("div");
  body.className = "md";
  body.innerHTML = renderMarkdown(entry.text);
  details.appendChild(body);
  li.appendChild(details);
  return li;
};

const renderTurnBudgetReset = (entry) => {
  const li = makeEntryCard(entry, "turn-budget", "turn budget");
  const r = entry.resets_remaining ?? 0;
  appendInfoLine(
    li,
    `reset · used ${entry.iterations_used ?? 0} · ${r} reset${r === 1 ? "" : "s"} remaining`,
  );
  return li;
};

const renderTurnBudgetExhausted = (entry) => {
  const li = makeEntryCard(
    entry,
    "turn-budget-exhausted",
    "turn budget exhausted",
  );
  appendInfoLine(
    li,
    `total iterations: ${entry.total_iterations ?? 0} · ${entry.resets_used ?? 0} reset(s) used`,
  );
  return li;
};

const renderKernelRestarted = (entry) => {
  const li = makeEntryCard(entry, "kernel-restarted", "kernel restarted");
  appendInfoLine(
    li,
    "Kernel restarted. In-memory state from the previous session is gone.",
  );
  appendInfoLine(li, "Re-run the cells you need, or reload artifacts from disk.");
  return li;
};

const renderCellAborted = (entry) => {
  const li = makeEntryCard(entry, "cell-aborted", "cell aborted");
  const parts = [];
  if (entry.cell_id) parts.push(entry.cell_id);
  if (entry.reason) parts.push(entry.reason);
  appendInfoLine(li, parts.join(" — "));
  return li;
};

// Catch-all for legacy / unknown entry kinds. Avoids the old raw-JSON
// dump: render a header plus a collapsed <details> with the payload,
// so visitors get the entry kind at a glance and the full payload on
// click.
const renderGeneric = (entry) => {
  const li = makeEntryCard(entry, "generic", entry.type);
  const details = document.createElement("details");
  const summary = document.createElement("summary");
  summary.className = "muted";
  summary.textContent = "show payload";
  details.appendChild(summary);
  const pre = document.createElement("pre");
  const { id: _i, ts: _t, type: _ty, ...rest } = entry;
  pre.textContent = JSON.stringify(rest, null, 2);
  details.appendChild(pre);
  li.appendChild(details);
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
    case "skill_loaded": {
      const prev = skillsLoaded.get(entry.name) || { count: 0 };
      skillsLoaded.set(entry.name, {
        count: prev.count + 1,
        lastEntryId: entry.id,
      });
      break;
    }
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
  if (contextStatus) {
    const usage = contextStatus.observed_tokens == null
      ? "—"
      : `${fmtNum(contextStatus.observed_tokens)} / ${fmtNum(contextStatus.effective_limit_tokens)} (${((contextStatus.usage_ratio || 0) * 100).toFixed(1)}%)${contextStatus.estimated ? " estimated" : ""}`;
    addRow("context", usage);
    addRow("rollover", contextStatus.rollover_pending ? "pending" : "clear");
    addRow(
      "thresholds",
      `${(contextStatus.rollover_threshold * 100).toFixed(1)}% rollover · ${(contextStatus.compaction_threshold * 100).toFixed(1)}% compact`,
    );
  } else {
    addRow("context", "—");
  }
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

  // Skills loaded.
  const skillsSection = document.createElement("div");
  skillsSection.className = "overview-section";
  const sh = document.createElement("h4");
  sh.textContent = `skills (${skillsLoaded.size})`;
  skillsSection.appendChild(sh);
  if (skillsLoaded.size === 0) {
    const empty = document.createElement("div");
    empty.className = "overview-empty";
    empty.textContent = "no skills loaded yet";
    skillsSection.appendChild(empty);
  } else {
    const sorted = Array.from(skillsLoaded.entries()).sort((a, b) =>
      b[1].lastEntryId.localeCompare(a[1].lastEntryId),
    );
    for (const [name, info] of sorted) {
      const row = document.createElement("div");
      row.className = "skill-row";
      row.title = name;
      row.addEventListener("click", () => {
        const target = document.getElementById(entryCardId(info.lastEntryId));
        if (target) {
          target.scrollIntoView({ behavior: "smooth", block: "center" });
          target.classList.add("flash");
          setTimeout(() => target.classList.remove("flash"), 1200);
        }
      });
      const nameEl = document.createElement("span");
      nameEl.className = "name";
      nameEl.textContent = name;
      row.appendChild(nameEl);
      if (info.count > 1) {
        const c = document.createElement("span");
        c.className = "count";
        c.textContent = `×${info.count}`;
        row.appendChild(c);
      }
      skillsSection.appendChild(row);
    }
  }
  overviewBodyEl.appendChild(skillsSection);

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

// Normalise the wire form { id, ts, kind: { type, ... } } back to the
// flat shape the renderers expect: { id, ts, type, ... }. The envelope
// id/ts win: `id` is the entry ULID used for DOM anchors and overview
// jumps. A payload id (e.g. BacklogAdded.id = "B1") moves to
// `payload_id` so renderers can still label the card.
const flattenEntry = (raw) => {
  if (!raw || typeof raw !== "object") return raw;
  const { id, ts, kind } = raw;
  if (kind == null || typeof kind !== "object") {
    // Legacy or malformed shape — pass through.
    return raw;
  }
  const flat = { ...kind, id, ts };
  if ("id" in kind) flat.payload_id = kind.id;
  return flat;
};

const renderEntry = (rawEntry) => {
  // Wire shape is { id, ts, kind: { type, ...payload } }. The renderers
  // below were written when the payload was flattened into the entry
  // object itself, so we re-flatten once here at the boundary and the
  // downstream code keeps reading entry.type / entry.text / etc.
  const entry = flattenEntry(rawEntry);
  recordMetrics(entry);
  switch (entry.type) {
    case "cell_started": {
      runningCells.add(entry.cell_id);
      refreshRunIndicators();
      const card = renderCellStarted(entry);
      if (!card.isConnected) entriesEl.appendChild(card);
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "cell_exec": {
      runningCells.delete(entry.cell_id);
      refreshRunIndicators();
      const exists = !!document.getElementById(cellCardId(entry.cell_id));
      finalizeCell(entry);
      if (!exists) setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "user_intent": {
      agentRunningInferred = true;
      refreshRunIndicators();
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
      agentRunningInferred = false;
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
    case "plan_created":
    case "plan_updated":
    case "plan_finished":
    case "backlog_added":
    case "backlog_dropped": {
      entriesEl.appendChild(renderPlanEntry(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "backlog_read": {
      entriesEl.appendChild(renderBacklogRead(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "git_commit": {
      entriesEl.appendChild(renderGitCommit(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "git_commit_failed": {
      entriesEl.appendChild(renderGitCommitFailed(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "skill_loaded": {
      entriesEl.appendChild(renderSkillLoaded(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "agent_reasoning": {
      entriesEl.appendChild(renderAgentReasoning(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "turn_budget_reset": {
      entriesEl.appendChild(renderTurnBudgetReset(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "turn_budget_exhausted": {
      entriesEl.appendChild(renderTurnBudgetExhausted(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "cell_aborted": {
      runningCells.delete(entry.cell_id);
      // If this was the cell we submitted, re-enable the send button —
      // only cell_exec used to clear it, so an aborted cell wedged the
      // composer until reconnect.
      if (activeCellId === entry.cell_id) setRunning({ cell: null });
      refreshRunIndicators();
      entriesEl.appendChild(renderCellAborted(entry));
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
    case "kernel_restarted": {
      // A fresh kernel killed any in-flight cell; clear running state so
      // the run indicators don't stick.
      runningCells.clear();
      runningScripts.clear();
      refreshRunIndicators();
      entriesEl.appendChild(renderKernelRestarted(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "script_started": {
      runningScripts.add(entry.script_id);
      refreshRunIndicators();
      entriesEl.appendChild(renderGeneric(entry));
      setCount(count + 1);
      scrollIfAtBottom();
      return;
    }
    case "script_exec":
    case "script_aborted": {
      runningScripts.delete(entry.script_id);
      refreshRunIndicators();
      entriesEl.appendChild(renderGeneric(entry));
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
    if (resp.cache_read_input_tokens != null) {
      const tok = document.createElement("span");
      tok.textContent = `cache ${resp.cache_read_input_tokens}r`;
      head.appendChild(tok);
    }
    if (resp.cache_creation_input_tokens != null) {
      const tok = document.createElement("span");
      tok.textContent = `cache ${resp.cache_creation_input_tokens}w`;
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
    updateDrawerSummary();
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
      // Keep an existing transcript only when reconnecting to the same
      // session. A restarted daemon may have selected a different one.
      const continuingSession = currentSessionId === ev.session_id;
      if (!continuingSession) clearSessionUi();
      sessionEl.textContent = sessionLabel(ev.session_id);
      currentSessionId = ev.session_id;
      contextStatus = ev.context || null;
      refreshTitle();
      refreshOverview();
      if (ev.plan) {
        currentPlan = ev.plan;
        currentPlanWarnings = ev.plan_warnings || [];
        updatePlanIndicator();
        if (drawerOpen && drawerTab === "plan") renderPlanBody();
      }
      if (ev.backlog) {
        currentBacklog = ev.backlog;
        currentBacklogWarnings = ev.backlog_warnings || [];
        updateBacklogIndicator();
        if (drawerOpen && drawerTab === "backlog") renderBacklogBody();
      }
      send({
        op: "subscribe",
        session_id: ev.session_id,
        after_seq: continuingSession ? lastSequence : null,
      });
      break;
    case "session_record":
      if (ev.record && Number.isSafeInteger(ev.record.seq)) {
        lastSequence = ev.record.seq;
      }
      renderEntry(ev.record);
      refreshOverview();
      break;
    case "cell_stdout":
      appendLiveCell(ev.cell_id, "stdout", ev.chunk);
      break;
    case "cell_stderr":
      appendLiveCell(ev.cell_id, "stderr", ev.chunk);
      break;
    case "script_stdout":
      // For v0 the session view only renders the finalized
      // `script_exec` entry; we ignore the live stream rather than
      // build a parallel live card. This keeps the UI patch minimal
      // and behaviourally identical to today's cell handling for
      // users who don't subscribe to the live socket.
      break;
    case "script_stderr":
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
    case "context_status":
      contextStatus = ev.context || null;
      refreshOverview();
      break;
    case "permission_pending":
      // Plan approvals open the modal (Approve / Deny / Edit). Generic
      // tool approvals are rendered from the PermissionRequest journal
      // entry instead, so this is a no-op for them.
      if (ev.plan) {
        lastPlanMarkdown.set(ev.request_id, ev.plan_markdown || "");
        openPlanModal(ev.request_id, ev.tool, ev.plan_markdown || "");
      }
      break;
    case "permission_resolved":
      // Drop the plan modal if this resolves the approval it's showing.
      // Generic cards are updated by the PermissionDecision entry.
      lastPlanMarkdown.delete(ev.request_id);
      if (activePlanApproval && ev.request_id === activePlanApproval) {
        closePlanModal();
      }
      break;
    case "autonomy_changed":
      setAutonomy(ev.level);
      break;
    case "plan_updated":
      currentPlan = ev.plan || null;
      currentPlanWarnings = ev.warnings || [];
      updatePlanIndicator();
      if (drawerOpen && drawerTab === "plan") renderPlanBody();
      if (drawerOpen) updateDrawerSummary();
      // If an approval modal is open and showing the read view, refresh it
      // so a just-saved edit appears (approval stays pending). Prefer the
      // markdown we already hold (the user's saved edit) — the structured
      // fallback is lossy (drops Result/Refs/Reason) and must not
      // overwrite it.
      if (activePlanApproval && planModalEditorEl.hidden) {
        const md =
          lastPlanMarkdown.get(activePlanApproval) || planToMarkdownFallback();
        lastPlanMarkdown.set(activePlanApproval, md);
        showPlanModalReadView(md);
      }
      break;
    case "backlog_updated":
      currentBacklog = ev.backlog || null;
      currentBacklogWarnings = ev.warnings || [];
      updateBacklogIndicator();
      if (drawerOpen && drawerTab === "backlog") renderBacklogBody();
      if (drawerOpen) updateDrawerSummary();
      break;
    case "session_log_header":
    case "session_replay_complete":
      break;
    case "session_replay_rejected":
      showToast(`subscribe: ${ev.reason}`);
      break;
    case "session_list":
      sessionsCache = ev.sessions || [];
      if (sessionPopOpen) renderSessionPop();
      break;
    case "session_changed":
      // Daemon-wide switch: wipe local state and re-bootstrap onto the new
      // session (fresh welcome + full replay), exactly like a reconnect.
      currentSessionId = ev.session_id;
      sessionEl.textContent = sessionLabel(ev.session_id);
      refreshTitle();
      clearSessionUi();
      bootstrap();
      break;
    case "agent_provider_status": {
      // Banner only when the daemon has actually disabled the agent —
      // either no creds at boot or a Permanent probe error. Transient
      // probe failures (timeout / 5xx / 429) leave the provider alive and
      // `disabled=false`; showing "agent disabled" when prompts still
      // work is a lie. Daemon owns the reason string
      // (src/core/mod.rs::AGENT_DISABLED_HINT).
      const reason = ev.disabled ? ev.error || "agent disabled" : null;
      setAgentDisabled(reason);
      break;
    }
    case "agent_rate_limited":
      // Transcript card arrives via the journal `error` entry; this is
      // the persistent footer notice until the user tries again.
      setAgentNotice(ev.message || "rate limited");
      break;
    case "error":
      console.warn("server error:", ev);
      if (ev.op === "cell_run") setRunning({ cell: null });
      if (ev.op === "agent_run") setRunning({ agent: false });
      // Surface refusals (busy kernel_reset / session_switch, bad ops) that
      // would otherwise vanish into the console.
      showToast(ev.op ? `${ev.op}: ${ev.message}` : ev.message);
      break;
    default:
      break;
  }
};

// --- sessions + kernel reset -------------------------------------------

// Slug tail of a `YYYY-MM-DD-HHMMSS-slug` id (e.g. `calm-river`); falls
// back to the raw id for non-canonical shapes.
const sessionLabel = (id) => {
  if (!id) return "—";
  const parts = id.split("-");
  return parts.length > 4 ? parts.slice(4).join("-") : id;
};

// Coarse "time ago": now / 12m / 18h / 3d. Returns "—" on parse failure.
const relativeTime = (rfc3339) => {
  if (!rfc3339) return "—";
  const then = Date.parse(rfc3339);
  if (Number.isNaN(then)) return "—";
  const secs = Math.max(0, Math.floor((Date.now() - then) / 1000));
  if (secs < 60) return "now";
  if (secs < 3600) return `${Math.floor(secs / 60)}m`;
  if (secs < 86400) return `${Math.floor(secs / 3600)}h`;
  return `${Math.floor(secs / 86400)}d`;
};

// Reflect the session slug + run state in the browser tab title.
const refreshTitle = () => {
  const running = agentRunningInferred || agentRunning || activeCellId ||
    runningCells.size > 0 || runningScripts.size > 0;
  const slug = currentSessionId ? sessionLabel(currentSessionId) : null;
  document.title = `${running ? "▶ " : ""}skope${slug ? ` · ${slug}` : ""}`;
};

const renderSessionPop = () => {
  sessionListEl.replaceChildren();
  if (!sessionsCache.length) {
    const empty = document.createElement("div");
    empty.className = "session-row session-empty";
    empty.textContent = "loading…";
    sessionListEl.appendChild(empty);
    return;
  }
  for (const m of sessionsCache) {
    const row = document.createElement("button");
    row.type = "button";
    row.className = "session-row";
    row.dataset.id = m.id;
    if (m.id === currentSessionId) row.classList.add("current");
    row.title = m.id;
    const slug = document.createElement("span");
    slug.className = "session-slug";
    slug.textContent = sessionLabel(m.id);
    const meta = document.createElement("span");
    meta.className = "session-meta";
    meta.textContent = `${relativeTime(m.last_active)} · ${m.entries} entries`;
    const title = document.createElement("span");
    title.className = "session-title";
    title.textContent = m.title || "(no prompt yet)";
    row.append(slug, meta, title);
    row.addEventListener("click", () => {
      closeSessionPop();
      if (m.id !== currentSessionId) send({ op: "session_switch", session: m.id });
    });
    sessionListEl.appendChild(row);
  }
};

const openSessionPop = () => {
  sessionPopOpen = true;
  sessionPopEl.hidden = false;
  sessionBtn.setAttribute("aria-expanded", "true");
  sessionsCache = [];
  renderSessionPop();
  send({ op: "session_list" });
};
const closeSessionPop = () => {
  sessionPopOpen = false;
  sessionPopEl.hidden = true;
  sessionBtn.setAttribute("aria-expanded", "false");
};
sessionBtn.addEventListener("click", (e) => {
  e.stopPropagation();
  sessionPopOpen ? closeSessionPop() : openSessionPop();
});
sessionNewEl.addEventListener("click", () => {
  closeSessionPop();
  send({ op: "session_switch", session: null });
});
document.addEventListener("click", (e) => {
  if (sessionPopOpen && !e.target.closest(".session-menu")) closeSessionPop();
});

// Kernel reset: clicking "⟳ kernel" reveals explicit "reset"/"no" buttons.
// "reset" fires, "no" cancels; a 3s timer and Escape/outside-click also
// disarm. Feedback arrives as the kernel_restarted journal card; a busy
// refusal arrives as an error toast.
let kernelResetArmed = null;
const disarmKernelReset = () => {
  if (kernelResetArmed) clearTimeout(kernelResetArmed);
  kernelResetArmed = null;
  kernelConfirmEl.hidden = true;
  kernelResetBtn.hidden = false;
};
const armKernelReset = () => {
  kernelResetBtn.hidden = true;
  kernelConfirmEl.hidden = false;
  kernelResetArmed = setTimeout(disarmKernelReset, 3000);
};
kernelResetBtn.addEventListener("click", armKernelReset);
kernelResetYesBtn.addEventListener("click", () => {
  disarmKernelReset();
  send({ op: "kernel_reset" });
});
kernelResetNoBtn.addEventListener("click", disarmKernelReset);
document.addEventListener("click", (e) => {
  if (!kernelConfirmEl.hidden && !e.target.closest("#kernel-confirm") &&
      e.target !== kernelResetBtn) {
    disarmKernelReset();
  }
});

// Transient toast (server errors / busy refusals — otherwise invisible).
let toastTimer = null;
const showToast = (msg, kind = "error") => {
  toastEl.textContent = msg;
  toastEl.className = `toast show ${kind}`;
  toastEl.hidden = false;
  if (toastTimer) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    toastEl.className = "toast";
    toastEl.hidden = true;
  }, 4000);
};

const resetMetrics = () => {
  metrics.tokensIn = 0;
  metrics.tokensOut = 0;
  metrics.agentMs = 0;
  metrics.reads = 0;
  metrics.approvalsAllowed = 0;
  metrics.approvalsDenied = 0;
  metrics.model = null;
  contextStatus = null;
};

// Wipe all transcript-derived UI state. Shared by session_changed and the
// reconnect path so a replay never duplicates rows or double-counts
// metrics. Does NOT send — the caller follows with hello + subscribe.
const clearSessionUi = () => {
  entriesEl.replaceChildren();
  setCount(0);
  closeAgentStream();
  runningCells.clear();
  runningScripts.clear();
  agentRunningInferred = false;
  setRunning({ cell: null, agent: false });
  lastPlanMarkdown.clear();
  closePlanModal();
  currentPlan = null;
  currentPlanWarnings = [];
  currentBacklog = null;
  currentBacklogWarnings = [];
  updatePlanIndicator();
  updateBacklogIndicator();
  if (drawerOpen && drawerTab === "plan") renderPlanBody();
  if (drawerOpen && drawerTab === "backlog") renderBacklogBody();
  filesTouched.clear();
  toolCounts.clear();
  skillsLoaded.clear();
  resetMetrics();
  refreshOverview();
  debugPairs.clear();
  debugListEl.replaceChildren();
  debugCallCount = 0;
  if (drawerOpen) updateDrawerSummary();
  lastSequence = null;
};

const bootstrap = () => {
  send({ op: "hello", client: "web" });
};

// --- ws lifecycle -------------------------------------------------------

const connect = () => {
  setStatus("connecting");
  socket = new WebSocket(wsUrl());
  socket.onopen = () => {
    setStatus("connected");
    bootstrap();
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
    // Drop journal-derived running state; the replay on reconnect rebuilds
    // it from the sequence-based subscription replay.
    runningCells.clear();
    agentRunningInferred = false;
    setRunning({ cell: null, agent: false });
    closeAgentStream();
    disarmKernelReset();
    closeSessionPop();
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
    // A new prompt is the user saying "try again" — drop the
    // rate-limit notice from the previous run.
    setAgentNotice(null);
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
