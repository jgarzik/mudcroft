//! The database file: one user at a time, and never half-made or lost

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use crate::harness::TestServer;

const MUDD: &str = env!("CARGO_BIN_EXE_mudd");
const MUDD_INIT: &str = env!("CARGO_BIN_EXE_mudd_init");
const MUDD_ADMIN: &str = env!("CARGO_BIN_EXE_mudd_admin");

fn run(program: &str, database: &Path, args: &[&str]) -> Output {
    let mut child = Command::new(program)
        .arg("--database")
        .arg(database)
        .args(args)
        .env_remove("MUDD_ADMIN_USERNAME")
        .env_remove("MUDD_ADMIN_PASSWORD")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run");
    // A server that should have refused to start would run forever
    for _ in 0..100 {
        if child.try_wait().expect("wait").is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    child.wait_with_output().expect("output")
}

fn create(database: &Path, args: &[&str]) -> Output {
    Command::new(MUDD_INIT)
        .arg("--database")
        .arg(database)
        .args(args)
        .env("MUDD_ADMIN_USERNAME", "admin")
        .env("MUDD_ADMIN_PASSWORD", "testpass123")
        .output()
        .expect("run mudd_init")
}

fn text(out: &Output) -> String {
    let (stdout, stderr) = (&out.stdout, &out.stderr);
    String::from_utf8_lossy(&[&stdout[..], &stderr[..]].concat()).into_owned()
}

/// While a server runs, nothing else uses its database: not a second server
/// (each would overwrite the other's log), and no offline tool
#[tokio::test]
async fn test_database_in_use() {
    let server = TestServer::start().await.expect("server");
    let database = &server.db_path;
    let attempts = [
        run(MUDD, database, &["--bind", "127.0.0.1:0"]),
        run(MUDD_INIT, database, &[]),
        create(database, &["--force"]),
        run(MUDD_ADMIN, database, &["set-level", "test_admin", "owner"]),
    ];
    for out in attempts {
        assert!(!out.status.success(), "{}", text(&out));
        assert!(text(&out).contains("in use"), "{}", text(&out));
    }
    let health = server.get("/health").await.unwrap();
    assert!(health.status().is_success());
}

/// `--force` that cannot make the new database leaves the old one
#[test]
fn test_force_keeps_the_old_until_the_new_is_complete() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("game.db");
    assert!(create(&database, &[]).status.success());
    let before = std::fs::read(&database).unwrap();

    // No credentials; then a mudlib that turns out to be unreadable
    let out = run(MUDD_INIT, &database, &["--force"]);
    assert!(!out.status.success(), "{}", text(&out));
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    std::fs::write(lib.join("broken.lua"), [0xff, 0xfe]).unwrap();
    let out = create(&database, &["--force", "--lib-dir", lib.to_str().unwrap()]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(std::fs::read(&database).unwrap() == before, "changed");

    let out = create(&database, &["--force"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(std::fs::read(&database).unwrap() != before, "not replaced");
}

/// Creation that fails part way leaves nothing that looks like a database:
/// the next run starts over
#[test]
fn test_failed_creation_can_be_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("game.db");
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    std::fs::write(lib.join("broken.lua"), [0xff, 0xfe]).unwrap();
    let out = create(&database, &["--lib-dir", lib.to_str().unwrap()]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!database.exists(), "half-made");

    // (and what a killed run was making is in nobody's way)
    std::fs::write(dir.path().join("game.db.new"), "half").unwrap();
    let out = create(&database, &[]);
    assert!(out.status.success(), "{}", text(&out));
    let out = run(MUDD_ADMIN, &database, &["set-level", "admin", "owner"]);
    assert!(out.status.success(), "{}", text(&out));
}
