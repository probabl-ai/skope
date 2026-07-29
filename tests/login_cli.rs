use std::io::Write as _;
use std::process::{Command, Stdio};

fn temp_home() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("skope-login-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn machine_login_reads_secret_from_stdin_and_returns_json() {
    let home = temp_home();
    let mut child = Command::new(env!("CARGO_BIN_EXE_skope"))
        .args(["login", "probabl", "--api-key-stdin"])
        .env("SKOPE_HOME", &home)
        .env("SKOPE_NONINTERACTIVE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"secret-value\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["provider"], "probabl");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret-value"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret-value"));

    let auth = std::fs::read_to_string(home.join("auth/probabl.json")).unwrap();
    assert!(auth.contains("secret-value"));
    let config = std::fs::read_to_string(home.join("config.json")).unwrap();
    assert!(config.contains(r#""default_provider": "probabl""#));
}

#[test]
fn bare_machine_login_fails_without_prompting() {
    let home = temp_home();
    let output = Command::new(env!("CARGO_BIN_EXE_skope"))
        .arg("login")
        .env("SKOPE_HOME", home)
        .env("SKOPE_NONINTERACTIVE", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["ok"], false);
    assert!(response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("provider is required"));
}
