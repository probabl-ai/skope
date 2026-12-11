# Packaging & distribution

skope ships to Python users as a **PyPI wheel** so the install is one command in
the tooling they already have:

```sh
uv tool install skope     # or: pipx install skope / pip install skope
skope daemon               # on PATH

uvx skope daemon           # zero-install trial
```

## Closed source: wheel-only, no sdist

skope is **closed source**. That constrains the channel in two ways:

- **No sdist, ever.** An sdist is the full source tree in a tarball; uploading
  one to PyPI publishes the codebase. Only binary wheels leave the repo.
- **No source fallback.** On a platform without a wheel, `pip install skope`
  fails with "no matching distribution" instead of silently trying to build
  from source. That hard failure is the correct behavior here.

The wheel itself contains exactly two things: the compiled `skope` binary
(under `*.data/scripts/`, so it lands on PATH) and metadata. The metadata is
public surface — `pyproject.toml` points `readme` at `README.pypi.md` (a short
public-facing page, no links into the private repo) and declares a proprietary
license. Note the binary is still world-downloadable once published, and
embedded assets (web SPA, system prompt) can be extracted from it; closed
source is a licensing stance, not a secrecy mechanism.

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
- `uv run skope daemon` activates the project venv first, so cells run against the
  project's deps automatically.
- `--python /path/to/python` overrides explicitly.
- With no venv active, `python3` is the bare system Python: the kernel still
  runs, but third-party imports won't resolve. Documented in the README as
  "activate your env, then run skope" / `uv run skope`.

A root `pyproject.toml` is build-time metadata for skope itself. It does not
affect a user's workspace, which skope detects independently (design 09). The
only overlap is dogfooding skope inside this repo; treat that as a dev edge case.

## Release pipeline: build-only for now

`.github/workflows/release.yml` builds wheels with `PyO3/maturin-action` on tag
push (`v*`) or manual dispatch, and uploads them as **workflow artifacts**.
CI publishes nothing. `0.0.1` (macOS arm64 wheel only) was uploaded to PyPI
by hand with `uv publish`; automated publishing is the separate step below.

- **macOS** `universal2` wheel (arm64 + x86_64).
- **Linux** `manylinux` wheels for `x86_64` and `aarch64`. Cross-compile risk is
  low: reqwest uses rustls (no OpenSSL) and maturin-action's images carry the C
  cross-toolchains that the vendored `libgit2`/`zlib` builds need.

### Enabling publishing later

When the team decides to publish: claim the `skope` name on PyPI, configure a
PyPI **trusted publisher** (OIDC) for this repo plus a `pypi` GitHub
Environment, and append this job to `release.yml`:

```yaml
  publish:
    name: Publish to PyPI
    needs: [macos, linux]
    runs-on: ubuntu-latest
    if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/')
    environment: pypi
    permissions:
      # Trusted publishing (OIDC) — no API token stored in secrets.
      id-token: write
    steps:
      - uses: actions/download-artifact@v4
        with:
          path: dist
          merge-multiple: true
      - uses: pypa/gh-action-pypi-publish@release/v1
        with:
          packages-dir: dist
```

Windows wheels and other channels (Homebrew tap, conda-forge) can come later as
secondary distribution; the PyPI wheel stays the primary, Python-native path.
