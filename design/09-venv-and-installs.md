# Venv and installs

The kernel runs inside the workspace's virtual environment. The agent installs packages through the workspace's package manager so the lockfile stays honest.

## v0 scope: uv only

Skope v0 assumes the workspace uses **uv**. Other managers (pixi, poetry, conda, pip+venv) come later.

This is a constraint. Document it; don't apologize for it.

## Abstraction

We define a trait so other managers slot in later without touching the agent core:

```rust
trait VenvManager {
    fn detect(workspace: &Path) -> Option<Self>;
    fn interpreter_path(&self) -> PathBuf;
    fn ensure_ready(&self) -> Result<()>;
    fn install(&self, pkgs: &[&str]) -> Result<()>;
    fn export_for_kernel(&self) -> KernelEnv;
}
```

v0 ships one implementation: `UvVenvManager`. v1+ adds pixi, poetry, conda as separate impls.

## Detection (v0)

On daemon startup:

1. If `.skope/config.toml` pins an interpreter, use it.
2. Else look for `pyproject.toml` + `uv.lock` → use uv.
3. Else `uv venv .venv && uv sync` to bootstrap.

If detection fails, daemon refuses to start and prints a clear error.

## Interpreter path

The kernel is spawned with the interpreter from `uv run --` or directly from `.venv/bin/python`. Skope writes the chosen path to:

```
.skope/config.toml
[python]
interpreter = ".venv/bin/python"
```

And (with user confirmation on first run) to:

```
.vscode/settings.json
{
  "python.defaultInterpreterPath": "${workspaceFolder}/.venv/bin/python"
}
```

This makes VS Code's Python extension analyze the same env the kernel executes in.

## Installing packages

The agent has a `package.install(pkgs, group?)` tool. It runs:

```
uv add <pkgs>           # default
uv add --dev <pkgs>     # group=dev
uv add --optional <g>   # group=<g>
```

This updates `pyproject.toml` and `uv.lock`. Kernel restart (or `uv sync`) picks up the new packages.

Note: install is **not** `pip install` inside the running kernel. We chose lockfile honesty over speed. The cost: install requires kernel reload to take effect. Worth it.

## Where the agent asks

The `package.install` tool is `ask` by default at L1 — installs modify the project's dependency graph. At L2+ it auto-approves within a whitelist (e.g. anything on PyPI). Outside the whitelist (private indexes, git URLs), always ask.

## Kernel restart on install

After a successful install:

1. Daemon emits `kernel_restart_required` event.
2. UI shows a banner: "X added. Restart kernel to use."
3. User clicks restart, or agent's next plan step proposes a restart.

Why explicit, not automatic? Restart loses in-memory state. The agent should propose it deliberately, not as a side effect.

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
3. **Bootstrap a fresh project.** When skope starts in a directory with no `pyproject.toml`, does it offer to `uv init`? (Lean: yes, prompt the user; default action is `uv init && uv add skore skrub scikit-learn`.)
