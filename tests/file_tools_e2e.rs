//! Direct integration test of the file tools (read, glob, grep) using
//! the public `skope::files` API. Validates the module behavior on a real
//! filesystem; the agent dispatcher wrapping is tested via unit tests.

use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use skope::files::create;
use skope::files::delete;
use skope::files::edit;
use skope::files::glob;
use skope::files::grep;
use skope::files::movefile;
use skope::files::read;
use skope::files::read_cache::ReadRecord;
use skope::files::FileError;
use skope::files::ReadCache;
use skope::fs::daemon::bootstrap;
use skope::fs::session::{SessionId, WorkspacePaths};
use skope::snapshots::Snapshots;
use ulid::Ulid;

fn tmp_workspace() -> PathBuf {
    let mut p = env::temp_dir();
    p.push(format!("skope-ft-{}", Ulid::new()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn read_glob_grep_round_trip() {
    let root = tmp_workspace();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    println!(\"hello\");\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .unwrap();
    std::fs::write(root.join("README.md"), "# project\nhello world\n").unwrap();

    // glob
    let g = glob::execute(&root, "src/*.rs").unwrap();
    assert_eq!(g.matches, vec!["src/lib.rs", "src/main.rs"]);

    // grep
    let r = grep::execute(&root, "hello", None).unwrap();
    // hello appears in main.rs and README.md
    let paths: Vec<&String> = r.matches.iter().map(|m| &m.path).collect();
    assert!(paths.contains(&&"src/main.rs".to_string()));
    assert!(paths.contains(&&"README.md".to_string()));

    // read populates the cache
    let cache = Arc::new(ReadCache::new());
    let r = read::execute(&root, &cache, "src/main.rs", None).unwrap();
    assert_eq!(r.path_relative, "src/main.rs");
    assert!(r.content.contains("println!"));
    assert!(r.total_lines >= 3);
    assert!(!r.truncated);
    assert!(cache.was_read(&std::fs::canonicalize(root.join("src/main.rs")).unwrap()));
}

#[test]
fn read_with_range_works() {
    let root = tmp_workspace();
    let f = root.join("x.txt");
    std::fs::write(&f, "1\n2\n3\n4\n5\n").unwrap();
    let cache = Arc::new(ReadCache::new());
    let r = read::execute(
        &root,
        &cache,
        "x.txt",
        Some(read::ReadRange { start: 2, end: 4 }),
    )
    .unwrap();
    assert_eq!(r.content, "2\n3\n4");
    assert_eq!(r.returned_lines, 3);
}

#[test]
fn out_of_workspace_paths_rejected_everywhere() {
    let root = tmp_workspace();
    let cache = Arc::new(ReadCache::new());
    assert!(read::execute(&root, &cache, "../../etc/passwd", None).is_err());
    assert!(grep::execute(&root, "x", Some("../etc")).is_err());
}

#[test]
fn file_create_writes_file_and_snapshot() {
    let root = tmp_workspace();
    let ws = WorkspacePaths::new(root.clone());
    bootstrap(&ws).unwrap();
    let session = SessionId::new_now().unwrap();
    std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
    let snap = Snapshots::for_session(&ws, &session);

    let r = create::execute(
        &root,
        None,
        &snap,
        "experiments/baseline.py",
        "print('hi')\n",
    )
    .unwrap();
    assert_eq!(r.path_relative, "experiments/baseline.py");
    assert_eq!(r.bytes_written, 12);
    let content = std::fs::read_to_string(root.join("experiments/baseline.py")).unwrap();
    assert_eq!(content, "print('hi')\n");
    let manifest = snap.read_manifest(&r.snapshot_step).unwrap();
    assert_eq!(manifest.path, "experiments/baseline.py");
}

#[test]
fn file_create_rejects_outside_allow_list() {
    let root = tmp_workspace();
    let ws = WorkspacePaths::new(root.clone());
    bootstrap(&ws).unwrap();
    let session = SessionId::new_now().unwrap();
    std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
    let snap = Snapshots::for_session(&ws, &session);
    // A configured allow-list clamps writes; `data/` is outside it.
    let allow = [String::from("src/"), String::from("experiments/")];
    let err = create::execute(&root, Some(&allow), &snap, "data/secret.csv", "x").unwrap_err();
    assert!(matches!(
        err.downcast_ref::<FileError>(),
        Some(FileError::PathNotAllowed { .. })
    ));
}

#[test]
fn file_edit_read_then_edit_round_trip() {
    let root = tmp_workspace();
    let ws = WorkspacePaths::new(root.clone());
    bootstrap(&ws).unwrap();
    let session = SessionId::new_now().unwrap();
    std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
    let snap = Snapshots::for_session(&ws, &session);
    let cache = Arc::new(ReadCache::new());

    std::fs::create_dir_all(root.join("src")).unwrap();
    let p = root.join("src/foo.py");
    std::fs::write(&p, "x = 1\ny = 2\n").unwrap();

    // Read first.
    let _ = read::execute(&root, &cache, "src/foo.py", None).unwrap();

    let r = edit::execute(&root, None, &snap, &cache, "src/foo.py", "y = 2", "y = 999").unwrap();
    let after = std::fs::read_to_string(&p).unwrap();
    assert_eq!(after, "x = 1\ny = 999\n");
    assert_eq!(r.path_relative, "src/foo.py");
    // Snapshot pre-state preserved.
    let prev = snap
        .read_payload(&r.snapshot_step, "src/foo.py")
        .unwrap()
        .unwrap();
    assert_eq!(prev.as_slice(), b"x = 1\ny = 2\n");
}

#[test]
fn file_edit_without_read_is_rejected() {
    let root = tmp_workspace();
    let ws = WorkspacePaths::new(root.clone());
    bootstrap(&ws).unwrap();
    let session = SessionId::new_now().unwrap();
    std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
    let snap = Snapshots::for_session(&ws, &session);
    let cache = Arc::new(ReadCache::new());

    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/foo.py"), "a\n").unwrap();

    let err = edit::execute(&root, None, &snap, &cache, "src/foo.py", "a", "b").unwrap_err();
    assert!(matches!(
        err.downcast_ref::<FileError>(),
        Some(FileError::NotReadFirst { .. })
    ));
    // ReadRecord helper not used; ensure import resolves.
    let _ = ReadRecord {
        mtime: std::time::SystemTime::now(),
        size: 0,
    };
}

#[test]
fn file_delete_round_trip() {
    let root = tmp_workspace();
    let ws = WorkspacePaths::new(root.clone());
    bootstrap(&ws).unwrap();
    let session = SessionId::new_now().unwrap();
    std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
    let snap = Snapshots::for_session(&ws, &session);
    let cache = Arc::new(ReadCache::new());

    std::fs::create_dir_all(root.join("src")).unwrap();
    let p = root.join("src/zap.py");
    std::fs::write(&p, "bye\n").unwrap();
    let _ = read::execute(&root, &cache, "src/zap.py", None).unwrap();

    let r = delete::execute(&root, None, &snap, &cache, "src/zap.py").unwrap();
    assert!(!p.exists());
    assert_eq!(r.bytes_removed, 4);
    let prev = snap
        .read_payload(&r.snapshot_step, "src/zap.py")
        .unwrap()
        .unwrap();
    assert_eq!(prev, b"bye\n");
}

#[test]
fn file_move_round_trip() {
    let root = tmp_workspace();
    let ws = WorkspacePaths::new(root.clone());
    bootstrap(&ws).unwrap();
    let session = SessionId::new_now().unwrap();
    std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
    let snap = Snapshots::for_session(&ws, &session);
    let cache = Arc::new(ReadCache::new());

    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/a.py"), "stuff\n").unwrap();
    let _ = read::execute(&root, &cache, "src/a.py", None).unwrap();

    let r = movefile::execute(&root, None, &snap, &cache, "src/a.py", "src/b.py").unwrap();
    assert!(!root.join("src/a.py").exists());
    assert!(root.join("src/b.py").exists());
    assert_eq!(r.bytes, 6);
    // Source snapshot has the original bytes.
    let prev = snap
        .read_payload(&r.snapshot_step, "src/a.py")
        .unwrap()
        .unwrap();
    assert_eq!(prev, b"stuff\n");
}
