//! End-to-end check that the daemon initializes a git repo on startup.
//!
//! Per `design/18-git-integration.md`, `core::run` calls
//! `GitRepo::ensure()` before anything else writes to disk. This test
//! spawns a real daemon on a fresh workspace and verifies the repo +
//! baseline `.gitignore` materialize.

mod common;

use common::Daemon;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_bootstraps_git_repo() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    let root = daemon.paths.root();
    assert!(
        root.join(".git").exists(),
        "expected .git/ at {}",
        root.display(),
    );
    assert!(
        root.join(".gitignore").exists(),
        "expected .gitignore at {}",
        root.display(),
    );
    let gi = std::fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(gi.contains(".skope/"), "gitignore missing .skope/: {gi}");
    assert!(gi.contains(".venv/"), "gitignore missing .venv/: {gi}");
    assert!(gi.contains(".pixi/"), "gitignore missing .pixi/: {gi}");

    daemon.shutdown().await;
}
