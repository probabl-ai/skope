//! Direct integration test of the file tools (read, glob, grep) using
//! the public `skope::files` API. Validates the module behavior on a real
//! filesystem; the agent dispatcher wrapping is tested via unit tests.

use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use skope::files::glob;
use skope::files::grep;
use skope::files::read;
use skope::files::ReadCache;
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
