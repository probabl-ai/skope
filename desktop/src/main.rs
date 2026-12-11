//! Desktop shell: starts the skope daemon for a workspace and frames its web UI.
//! See `design/34-desktop-app.md`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use tauri::{AppHandle, Manager, RunEvent, Url};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

const READY_TIMEOUT: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The daemon child process, shared between the launcher thread and exit.
struct Daemon(Mutex<Option<Child>>);

fn main() -> Result<()> {
    tracing_subscriber::fmt().init();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Daemon(Mutex::new(None)))
        .setup(|app| {
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                if let Err(error) = launch(&handle) {
                    tracing::error!(error = %format!("{error:#}"), "launch failed");
                    handle
                        .dialog()
                        .message(format!("{error:#}"))
                        .title("skope")
                        .kind(MessageDialogKind::Error)
                        .blocking_show();
                    handle.exit(1);
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .context("build the desktop app")?
        .run(|app, event| {
            if let RunEvent::Exit = event {
                stop_daemon(&app.state::<Daemon>());
            }
        });
    Ok(())
}

/// Pick a workspace, start its daemon, and point the window at it.
fn launch(handle: &AppHandle) -> Result<()> {
    let workspace = pick_workspace(handle)?;
    let skope = find_skope()?;
    require_env_manager(&workspace)?;
    let port = free_port()?;
    tracing::info!(workspace = %workspace.display(), skope = %skope.display(), port, "starting daemon");

    let child = Command::new(&skope)
        .arg("daemon")
        .arg("--workspace")
        .arg(&workspace)
        .arg("--http")
        .arg(format!("127.0.0.1:{port}"))
        .current_dir(&workspace)
        .env("PATH", search_path()?)
        .stdin(Stdio::null())
        .spawn()
        .with_context(|| format!("start `{}`", skope.display()))?;
    let daemon = handle.state::<Daemon>();
    *daemon
        .0
        .lock()
        .map_err(|_| anyhow!("daemon state poisoned"))? = Some(child);

    wait_ready(&daemon, port)?;

    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).context("parse daemon url")?;
    handle
        .get_webview_window("main")
        .context("main window is missing")?
        .navigate(url)
        .context("open the skope web UI")?;
    Ok(())
}

/// First CLI argument, else a native folder picker. Cancelling quits.
fn pick_workspace(handle: &AppHandle) -> Result<PathBuf> {
    if let Some(arg) = std::env::args_os().nth(1) {
        return Ok(PathBuf::from(arg));
    }
    let Some(picked) = handle.dialog().file().blocking_pick_folder() else {
        handle.exit(0);
        bail!("no workspace selected");
    };
    picked.into_path().context("read the selected folder")
}

/// Where `uv tool install`, Homebrew and cargo put executables. An app started
/// from Finder or the Dock gets only a minimal `PATH`, so these are added
/// explicitly, ahead of whatever `PATH` the app inherited.
fn tool_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let mut dirs: Vec<PathBuf> = home
        .map(PathBuf::from)
        .into_iter()
        .flat_map(|home| {
            [
                home.join(".local/bin"),
                home.join(".cargo/bin"),
                home.join(".pixi/bin"),
            ]
        })
        .collect();
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    dirs
}

fn search_dirs() -> Vec<PathBuf> {
    let inherited = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_default();
    tool_dirs().into_iter().chain(inherited).collect()
}

/// `PATH` for the daemon, so it can find `uv` and friends.
fn search_path() -> Result<std::ffi::OsString> {
    std::env::join_paths(search_dirs()).context("build PATH for the daemon")
}

/// `SKOPE_BIN`, else next to this executable, else the search path.
fn find_skope() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("SKOPE_BIN") {
        return Ok(PathBuf::from(path));
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(exe_name("skope"))));
    beside
        .filter(|path| path.is_file())
        .or_else(|| find_on_search_path("skope"))
        .ok_or_else(|| {
            anyhow!(
                "`skope` was not found. Install it with `uv tool install skope`, or set SKOPE_BIN."
            )
        })
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn find_on_search_path(name: &str) -> Option<PathBuf> {
    let file = exe_name(name);
    search_dirs()
        .into_iter()
        .map(|dir| dir.join(&file))
        .find(|candidate| candidate.is_file())
}

/// The manager the daemon will use for this workspace: pixi when it has pixi
/// markers, otherwise uv (design 09).
fn env_manager(workspace: &Path) -> &'static str {
    if workspace.join("pixi.toml").is_file() || workspace.join("pixi.lock").is_file() {
        "pixi"
    } else {
        "uv"
    }
}

/// Fail early, with an install hint, if the workspace's environment manager is
/// missing; the daemon would otherwise exit with a terse error.
fn require_env_manager(workspace: &Path) -> Result<()> {
    let manager = env_manager(workspace);
    if find_on_search_path(manager).is_some() {
        return Ok(());
    }
    let docs = match manager {
        "pixi" => "https://pixi.sh",
        _ => "https://docs.astral.sh/uv/",
    };
    bail!(
        "`{manager}` was not found. skope uses it to create the workspace's Python environment.\n\n\
         Install it (for example `brew install {manager}`; see {docs}), then reopen skope."
    )
}

fn free_port() -> Result<u16> {
    let listener =
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("reserve a loopback port")?;
    Ok(listener
        .local_addr()
        .context("read the reserved port")?
        .port())
}

/// Wait for the daemon's port to accept connections, failing if it exits first.
fn wait_ready(daemon: &Daemon, port: u16) -> Result<()> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        {
            let mut guard = daemon
                .0
                .lock()
                .map_err(|_| anyhow!("daemon state poisoned"))?;
            let child = guard.as_mut().context("daemon was not started")?;
            if let Some(status) = child.try_wait().context("check the daemon")? {
                bail!("the skope daemon exited early ({status}); see the log output");
            }
        }
        if TcpStream::connect_timeout(&addr, POLL_INTERVAL).is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "the skope daemon did not start within {} s",
                READY_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn stop_daemon(daemon: &Daemon) {
    let Ok(mut guard) = daemon.0.lock() else {
        return;
    };
    let Some(mut child) = guard.take() else {
        return;
    };
    terminate(&child);
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Ask the daemon to shut down so it can stop its Python kernel.
fn terminate(child: &Child) {
    #[cfg(unix)]
    // SAFETY: plain signal to a child pid we own.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = child;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_port_is_bindable() {
        let port = free_port().unwrap();
        assert_ne!(port, 0);
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    }

    #[test]
    fn find_skope_prefers_skope_bin() {
        let path = std::env::current_exe().unwrap();
        std::env::set_var("SKOPE_BIN", &path);
        assert_eq!(find_skope().unwrap(), path);
        std::env::remove_var("SKOPE_BIN");
    }

    #[test]
    fn pixi_markers_select_pixi_otherwise_uv() {
        let dir = std::env::temp_dir().join(format!("skope-desktop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(env_manager(&dir), "uv");
        std::fs::write(dir.join("pixi.toml"), "").unwrap();
        assert_eq!(env_manager(&dir), "pixi");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn search_path_lists_tool_dirs_before_inherited_path() {
        let dirs = search_dirs();
        let tool = tool_dirs();
        assert_eq!(&dirs[..tool.len()], tool.as_slice());
    }

    #[cfg(unix)]
    #[test]
    fn wait_ready_fails_when_daemon_exits_early() {
        let child = Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap();
        let daemon = Daemon(Mutex::new(Some(child)));
        let port = free_port().unwrap();
        let error = wait_ready(&daemon, port).unwrap_err();
        assert!(format!("{error:#}").contains("exited early"), "{error:#}");
    }
}
