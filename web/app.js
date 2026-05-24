// skope minimal viewer: connects to /ws, replays + streams notebook entries.

const statusEl = document.getElementById("status");
const sessionEl = document.getElementById("session");
const countEl = document.getElementById("count");
const entriesEl = document.getElementById("entries");
const composer = document.getElementById("composer");
const textInput = document.getElementById("text");

let socket = null;
let count = 0;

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

const send = (op) => {
  if (socket && socket.readyState === WebSocket.OPEN) {
    socket.send(JSON.stringify(op));
  }
};

const renderEntry = (entry) => {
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
  header.appendChild(type);
  header.appendChild(ts);
  header.appendChild(id);

  const body = document.createElement("pre");
  // Skip the three fields already shown in the header for clarity.
  const { id: _i, ts: _t, type: _ty, ...rest } = entry;
  body.textContent = JSON.stringify(rest, null, 2);

  li.appendChild(header);
  li.appendChild(body);
  entriesEl.appendChild(li);

  // Auto-scroll to bottom unless the user has scrolled up.
  const main = document.querySelector("main");
  const atBottom =
    main.scrollHeight - main.scrollTop - main.clientHeight < 80;
  if (atBottom) main.scrollTop = main.scrollHeight;
};

const handleEvent = (ev) => {
  switch (ev.event) {
    case "welcome":
      sessionEl.textContent = ev.session_id;
      break;
    case "notebook_entry":
      renderEntry(ev.entry);
      setCount(count + 1);
      break;
    case "subscribed":
      // replay finished; count already updated per entry.
      break;
    case "error":
      console.warn("server error:", ev);
      break;
    default:
      // pong, status, …
      break;
  }
};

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
    // Try to reconnect after a short backoff.
    setTimeout(connect, 1500);
  };
  socket.onerror = () => {
    // The close handler will fire too; nothing else to do here.
  };
};

composer.addEventListener("submit", (e) => {
  e.preventDefault();
  const text = textInput.value.trim();
  if (!text) return;
  send({
    op: "append",
    entry: { type: "user_intent", text },
  });
  textInput.value = "";
});

connect();
