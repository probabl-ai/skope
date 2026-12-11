# Venv and installs

> First-run behavior was finalized in [27](27-first-run-and-provider-setup.md).
> Pixi markers select pixi; every other workspace defaults to uv. An empty
> workspace runs `uv init --no-workspace` followed by `uv sync`.

The kernel runs inside the workspace's virtual environment. The agent installs packages through the workspace's package manager so the lockfile stays honest.

## v0 scope: uv and pixi

Skope v0 supports two workspace package managers: **uv** (default) and
**pixi**. Other managers (poetry, conda, plain pip+venv) come later.

The choice is auto-detected from on-disk markers; the user never picks.
A workspace can only be in one manager regime at a time — mixing uv and
pixi in the same directory is rejected at startup with a clear error.

## Abstraction

A trait so additional managers slot in without touching the agent core:

```rust
trait VenvManager {
    /// Stable identifier used in journal entries and logs ("uv", "pixi").
    fn kind(&self) -> &'static str;
    fn interpreter_path(&self) -> PathBuf;
    fn site_packages_paths(&self) -> Vec<PathBuf>;
    fn ensure_ready(&self) -> Result<()>;
    fn install(&self, pkgs: &[&str], group: Option<&str>) -> Result<()>;
    fn remove(&self, pkgs: &[&str]) -> Result<()>;
    fn export_for_kernel(&self) -> KernelEnv;
}
```

v0 ships two implementations: `UvVenvManager` and `PixiVenvManager`.
Selection is done by a free function `venv::detect(workspace) -> Box<dyn VenvManager>`.

## Detection (v0)

On daemon startup, in order:

1. If `daemon/config.toml` pins a manager + interpreter, use it.
2. Else if `pixi.toml` (or `pyproject.toml` with a `[tool.pixi]` section)
   plus `pixi.lock` exist → use **pixi**.
3. Else if `pyproject.toml` plus `uv.lock` exist → use **uv**.
4. Else if `pyproject.toml` exists but no lock → use **uv**, run
   `uv lock` to materialize one.
5. Else (empty workspace) → bootstrap with **uv**:
   `uv init --no-workspace && uv add skore skrub scikit-learn`. `--no-workspace`
   keeps a workspace nested inside another project standalone instead of
   letting uv add it to the parent's `pyproject.toml`.

If both `uv.lock` *and* `pixi.lock` exist, daemon refuses to start with
an error pointing at the conflict. The user picks one.

## Interpreter path

The kernel is spawned directly from the venv's interpreter (no `uv run` /
`pixi run` wrapper — those add startup latency and a parent process we'd
have to track).

- **uv**: `<workspace>/.venv/bin/python`.
- **pixi**: `<workspace>/.pixi/envs/default/bin/python`.

On Windows these are `<workspace>\.venv\Scripts\python.exe` and
`<workspace>\.pixi\envs\default\python.exe`.

VS Code interpreter wiring is deferred (see `design/11`).

## Installing and removing packages

The agent has two tools, `package_install` and `package_remove`. Both
delegate to the active `VenvManager`; the tool itself is
manager-agnostic.

`package_install(packages, group?)` runs:

```
# uv
uv add <pkgs>                # default
uv add --dev <pkgs>          # group=dev
uv add --optional <g> <pkgs> # group=<g>

# pixi
pixi add <pkgs>              # default
pixi add --feature <g> <pkgs> # group=<g>
```

`package_remove(packages)` runs:

```
# uv
uv remove <pkgs>

# pixi
pixi remove <pkgs>
```

Both update `pyproject.toml` / `pixi.toml` and the lockfile. Installs
are **never** `pip install` inside the running kernel — lockfile
honesty wins over speed.

## Where the agent asks

`package_install` and `package_remove` are `ask` at L1 (installs modify
the dependency graph). At L2+ they auto-approve for PyPI / conda-forge
package names. Git URLs, file paths, and private indexes always ask.

## Picking up new packages without restarting

Skope avoids the cost of kernel restart by reloading the venv's
site-packages in place.

After a successful `package_install` / `package_remove`:

1. Daemon calls `VenvManager::site_packages_paths()` to get the
   refreshed paths.
2. Daemon sends a `reload_site` control op to the kernel.
3. The kernel runs:
   ```python
   import importlib, site
   for p in paths:
       site.addsitedir(p)
   importlib.invalidate_caches()
   ```
4. Daemon appends a `site_reloaded` entry to `journal.jsonl`.

This makes **new imports** of newly installed packages work without
restart. Caveats, surfaced to the agent in the tool's return value:

- Modules already imported keep the old version (Python's import
  cache). Upgrading an in-use package still requires kernel restart.
- C-extension modules likewise cannot be re-imported in the same
  process.

When the agent needs a fresh version of an already-imported module, it
can explicitly call the kernel-restart control op. That is a deliberate
choice — restart loses in-memory state.

## What's exported to the kernel

```rust
struct KernelEnv {
    interpreter: PathBuf,
    venv_root: PathBuf,
    env_vars: HashMap<String, String>,   // PATH, VIRTUAL_ENV, etc.
    extra_paths: Vec<PathBuf>,           // additional PYTHONPATH entries
}
```

Skope-runtime (the embedded helper module) is added to `extra_paths` so `import skope` works in every kernel.

## Open questions

1. **Cache uv globally vs per-workspace.** uv handles this itself; skope doesn't intervene. Default uv behavior is fine.
2. **Lock manager when multiple skope sessions touch the same workspace.** v0: one daemon per workspace prevents this. Multi-daemon coordination is later.
3. **Pixi features beyond `default`.** v0 only operates on the default
   environment; passing `--feature` selects a feature for `add` but
   environment activation stays on `default`. Multi-environment
   workflows come later.
