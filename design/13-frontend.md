# Frontend

Embedded Svelte 5 SPA. Single binary at runtime. No Node at runtime; Node at build only.

## Stack

- **Svelte 5** — smallest mainstream framework, no virtual DOM, runes for state.
- **Vite** — produces static `dist/` (HTML + JS + CSS); we `include_bytes!` it into the Rust binary.
- **CodeMirror 6** — Python syntax highlighting + editing.
- **No router** in v0 — single page.
- **No CSS framework** — handwritten CSS variables for theming.

Build-time Node is acceptable. Runtime Node is forbidden. End users never install npm.

## Bundle layout

```
frontend/                       # developer-side
├── src/
│   ├── App.svelte
│   ├── lib/
│   │   ├── ws.ts                 # WebSocket client + reconnect
│   │   ├── notebook.ts           # state from notebook entries
│   │   └── components/
│   │       ├── Cell.svelte
│   │       ├── CodeEditor.svelte
│   │       ├── Envelope.svelte
│   │       ├── DataFramePreview.svelte
│   │       ├── ImageDisplay.svelte
│   │       ├── DiffView.svelte
│   │       ├── ApprovalModal.svelte
│   │       ├── PlanView.svelte
│   │       └── Sidebar.svelte
│   └── main.ts
├── package.json
└── vite.config.ts

crates/skope-web/
├── build.rs                      # runs `npm run build` in frontend/
└── src/lib.rs                    # serves embedded assets via skope's WS server
```

## Components (v0)

| Component | Purpose | Approx LOC |
|---|---|---|
| `App` | Top-level layout, WS connection | 80 |
| `Sidebar` | Notebook entry list, navigation | 100 |
| `Cell` | Header + code editor + output | 150 |
| `CodeEditor` | CodeMirror 6 wrapper, Python mode | 100 |
| `Envelope` | Dispatches on return type | 50 |
| `DataFramePreview` | Markdown table + "fetch full" | 80 |
| `ImageDisplay` | Image + zoom | 30 |
| `DiffView` | Side-by-side or unified diff | 80 |
| `ApprovalModal` | Diff/code preview + buttons | 120 |
| `PlanView` | Proposed steps + approve-all | 100 |

Total ~1000–1500 lines of Svelte for a complete v0.

## UX principles

- **Minimalist.** One accent color, neutral palette, plenty of whitespace.
- **Keyboard-first.** Enter approves, Esc cancels, Cmd-K command palette, j/k navigation.
- **Dark mode default**, light mode toggle.
- **Resizable panes.** Notebook | side panel (plan, skore reports, file tree).
- **Live status bar.** Kernel state, connection state, autonomy level, current cell.
- **Subtle animations.** Output streams smoothly; no jank, no flashes.

## What v0 ships

- Notebook view (cells + envelopes).
- Live streaming output from kernel.
- Code editor with Python highlighting.
- Approval modal with diff preview.
- Plan view (read-only initially; approve / approve-all buttons).
- DataFrame preview (markdown table).
- Image display.
- Status bar.
- Connection indicator.

## What v0 explicitly skips

- Notebook export (HTML/PDF/ipynb).
- Cell reordering.
- Drag-and-drop.
- Rich text editor.
- Plugin system.
- Mobile responsive.
- i18n.
- Theme customization beyond dark/light.

## Build invocation

`build.rs` in `crates/skope-web` runs:

```
npm ci   # only on dirty install
npm run build
```

Then `include_bytes!("../../frontend/dist/index.html")` etc. into the Rust binary. Cargo handles staleness via `cargo:rerun-if-changed=...` on the source files.

For developer-only iteration, `npm run dev` proxies to skope's daemon. We document this clearly so contributors don't suffer.

## Why not WASM/Dioxus/Leptos

- Bundle size: 300KB–1MB+ vs. Svelte's ~30–60KB.
- CodeMirror integration forces JS interop anyway.
- Slower first paint.
- Smaller ecosystem for notebook-style UX (virtual scrolling, resizable panes).

The "all Rust" appeal isn't worth the costs given the one-binary outcome is identical either way.

## Why not vanilla JS

Notebook UI has real state complexity (live streaming, approval modals, diff rendering). Svelte runes give us reactivity for ~5KB of runtime overhead. Hand-rolling this in vanilla JS would cost weeks.

## Open questions

1. **Build-time Node — really hard-no?** If yes, fall back to vanilla TS + a Rust bundler (`oxc`/`swc`). Bigger bundle, more code, worse DX. (Lean: build-time Node is fine; runtime Node is what matters.)
2. **CodeMirror 6 (~150KB) vs lighter editor.** (Lean: keep CodeMirror; editing UX matters.)
3. **Pane layout** — fixed two-pane vs. flexible grid (vscode-like). (Lean: two-pane v0; grid later.)
4. **Web component for cells** instead of Svelte — maximally embeddable. (Lean: no, Svelte for v0; revisit if embedding becomes a use case.)
