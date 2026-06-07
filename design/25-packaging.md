# Packaging & distribution

skope ships to Python users as a **PyPI wheel** so the install is one command in
the tooling they already have:

```sh
uv tool install skope     # or: pipx install skope / pip install skope
skope tui                  # on PATH

uvx skope tui              # zero-install trial
```

## Why a wheel works cleanly

skope is a **single self-contained binary**. The web SPA, vendored JS, and the
agent system prompt are all baked in via `include_bytes!`/`include_str!`
(`src/transport/tcp.rs`, `src/agent/context.rs`). At runtime it needs only:

1. A `python3`/`python` on PATH. `find_python()` (`src/kernel/process.rs`) tries
   `python3` then `python`. The kernel bootstrap (`src/kernel/bootstrap.py.txt`)
   imports **stdlib only**, so any Python 3 runs the kernel; user packages come
   from whatever interpreter is active when cells run.
2. Credentials via env var or `~/.skope/auth`.

So **distribution is decoupled from the cell interpreter.** We can drop skope
into an isolated tool environment without trapping the user's packages there.

## How: maturin with `bindings = "bin"`

`pyproject.toml` at the repo root uses maturin as the build backend with
`[tool.maturin] bindings = "bin"`. maturin builds the Cargo `[[bin]]` and places
the executable in the wheel's `*.data/scripts/` dir, so `pip`/`uv`/`pipx` put
`skope` on PATH. No Rust toolchain is needed by the installer.

- The `[lib]` is a plain rlib (not a cdylib), so it is not mistaken for a Python
  extension module.
- `dynamic = ["version"]` makes maturin read the version from `Cargo.toml` —
  one source of truth.
- The wheel is tagged `py3-none-<platform>`: Python-version-agnostic,
  platform-specific (it carries a native binary).

## Interpreter ergonomics

- `uv tool install` / `pipx` put only the `skope` shim on PATH. When skope looks
  up `python3` it resolves to the user's **active** environment (their venv,
  their packages) — what a notebook user wants.
- `uv run skope tui` activates the project venv first, so cells run against the
  project's deps automatically.
- `--python /path/to/python` overrides explicitly.
- With no venv active, `python3` is the bare system Python: the kernel still
  runs, but third-party imports won't resolve. Documented in the README as
  "activate your env, then run skope" / `uv run skope`.

A root `pyproject.toml` is build-time metadata for skope itself. It does not
affect a user's workspace, which skope detects independently (design 09). The
only overlap is dogfooding skope inside this repo; treat that as a dev edge case.

## Release pipeline

`.github/workflows/release.yml` builds with `PyO3/maturin-action` on tag push
(`v*`) and publishes to PyPI via trusted publishing (OIDC, no stored token):

- **macOS** `universal2` wheel (arm64 + x86_64) — v0 is macOS-only by design.
- **sdist** — lets anyone with a Rust toolchain `pip install` from source on
  platforms we don't yet ship wheels for.

Add manylinux + Windows wheel jobs when the macOS-only constraint lifts. Other
channels (Homebrew tap, conda-forge) can come later as secondary distribution;
the PyPI wheel is the primary, Python-native path.
