//! Resolve and prepare the workspace's uv or pixi Python environment.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Result};

use crate::kernel::PythonPath;

pub fn resolve(workspace: &Path) -> Result<PythonPath> {
    let uv_lock = workspace.join("uv.lock").is_file();
    let pixi_lock = workspace.join("pixi.lock").is_file();
    if uv_lock && pixi_lock {
        bail!("both uv.lock and pixi.lock exist; choose one environment manager");
    }

    if pixi_lock || workspace.join("pixi.toml").is_file() || pyproject_uses_pixi(workspace) {
        run_manager("pixi", ["install"], workspace)?;
        return interpreter(workspace, Manager::Pixi);
    }

    if !workspace.join("pyproject.toml").is_file() {
        // Without --no-workspace, uv adopts a workspace nested inside another
        // project as a member of it and edits the parent's pyproject.toml.
        run_manager("uv", ["init", "--no-workspace"], workspace)?;
    }
    run_manager("uv", ["sync"], workspace)?;
    interpreter(workspace, Manager::Uv)
}

fn pyproject_uses_pixi(workspace: &Path) -> bool {
    std::fs::read_to_string(workspace.join("pyproject.toml"))
        .map(|text| {
            text.lines()
                .any(|line| line.trim_start().starts_with("[tool.pixi"))
        })
        .unwrap_or(false)
}

fn run_manager<const N: usize>(name: &str, args: [&str; N], workspace: &Path) -> Result<()> {
    let status = Command::new(name)
        .args(args)
        .current_dir(workspace)
        .status()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("environment manager `{name}` was not found on PATH")
            } else {
                anyhow::Error::new(error).context(format!("start environment manager `{name}`"))
            }
        })?;
    if !status.success() {
        bail!("environment manager `{name}` exited with {status}");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Manager {
    Uv,
    Pixi,
}

fn interpreter(workspace: &Path, manager: Manager) -> Result<PythonPath> {
    let path: PathBuf = match (manager, cfg!(windows)) {
        (Manager::Uv, true) => workspace.join(".venv/Scripts/python.exe"),
        (Manager::Uv, false) => workspace.join(".venv/bin/python"),
        (Manager::Pixi, true) => workspace.join(".pixi/envs/default/python.exe"),
        (Manager::Pixi, false) => workspace.join(".pixi/envs/default/bin/python"),
    };
    if !path.is_file() {
        bail!(
            "environment interpreter was not created at {}",
            path.display()
        );
    }
    Ok(PythonPath(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pixi_pyproject_section() {
        let root = std::env::temp_dir().join(format!("skope-env-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("pyproject.toml"),
            "[tool.pixi.project]\nname='x'\n",
        )
        .unwrap();
        assert!(pyproject_uses_pixi(&root));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn bootstrap_inside_another_uv_project_stays_standalone() {
        if Command::new("uv").arg("--version").output().is_err() {
            return;
        }
        let parent = std::env::temp_dir().join(format!("skope-env-{}", ulid::Ulid::new()));
        let child = parent.join("nested");
        std::fs::create_dir_all(&child).unwrap();
        let parent_pyproject = "[project]\nname = \"parent\"\nversion = \"0.0.0\"\n";
        std::fs::write(parent.join("pyproject.toml"), parent_pyproject).unwrap();

        let python = resolve(&child).unwrap();

        assert!(python.0.starts_with(&child));
        assert_eq!(
            std::fs::read_to_string(parent.join("pyproject.toml")).unwrap(),
            parent_pyproject
        );
        let _ = std::fs::remove_dir_all(parent);
    }
}
