//! What the server program writes when it starts with its output going to a pipe, as it
//! does under systemd and Docker, where that output is a log that is kept.

mod common;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use common::Scratch;

const PROGRAM: &str = env!("CARGO_BIN_EXE_deaddropd");
const PUBLIC: &str = "203.0.113.7:7443";

/// Starts the server on `db` with its output piped, and returns everything it wrote up
/// to the line that says it is listening. The server is stopped again.
fn start_unwatched(db: &Path) -> String {
    let mut server = Command::new(PROGRAM)
        .args(["serve", "--listen", "127.0.0.1:0", "--public", PUBLIC, "--db"])
        .arg(db)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut written = String::new();
    let mut listening = false;
    for line in BufReader::new(server.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        written.push_str(&line);
        written.push('\n');
        if line.starts_with("deaddropd listening") {
            listening = true;
            break;
        }
    }
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(listening, "the server started:\n{written}");
    written
}

/// Whether `token` is the server's unused operator token.
fn is_waiting(db: &Path, token: &str) -> bool {
    let db = rusqlite::Connection::open(db).unwrap();
    deaddropd::state::is_operator_token(&db, token).unwrap()
}

#[test]
fn an_operator_token_is_not_made_for_a_server_that_was_never_started() {
    // A mistyped --db must not make a new database and key, and a link to nothing.
    let scratch = Scratch::new();
    let db = scratch.0.join("deaddrop.db");
    let made = Command::new(PROGRAM).args(["operator-token", "--public", PUBLIC, "--db"]).arg(&db).output().unwrap();
    assert!(!made.status.success());
    assert!(made.stdout.is_empty(), "nothing is printed as a token");
    assert!(String::from_utf8(made.stderr).unwrap().contains("there is no database at"));
    assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 0, "and no file is made");
}

#[test]
fn a_start_nobody_is_watching_writes_no_operator_token() {
    let scratch = Scratch::new();
    let db = scratch.0.join("deaddrop.db");

    // A new server, started as a service would start it. Nothing it writes is a token
    // or a link holding one. It says how to make the token instead, with its own options.
    let written = start_unwatched(&db);
    assert!(!written.contains("Operator token"), "no token in:\n{written}");
    assert!(!written.contains("&t="), "no link holding a token in:\n{written}");
    assert!(written.contains("Nobody runs this server yet"), "it says why in:\n{written}");
    let command = format!("deaddropd operator-token --db {} --public {PUBLIC}", db.display());
    assert!(written.contains(&command), "it gives the command in:\n{written}");
    // Nor did it make a token that nobody was shown.
    let stored: Option<String> = rusqlite::Connection::open(&db)
        .unwrap()
        .query_row("SELECT (SELECT value FROM meta WHERE key = 'operator_token')", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, None);

    // The command it names prints the token, and a link holding it, to whoever ran it.
    let made = Command::new(PROGRAM).args(["operator-token", "--public", PUBLIC, "--db"]).arg(&db).output().unwrap();
    assert!(made.status.success());
    let made = String::from_utf8(made.stdout).unwrap();
    let mut lines = made.lines();
    assert!(lines.next().unwrap().starts_with("Operator token"));
    let token = lines.next().unwrap().trim().to_owned();
    assert!(made.contains(&format!("&t={token}")), "the link holds the token in:\n{made}");
    assert!(is_waiting(&db, &token));

    // The service restarts before the phone has used the token. It still writes no
    // token, and the one made on the machine is still the one that works.
    let written = start_unwatched(&db);
    assert!(!written.contains("Operator token") && !written.contains(&token), "no token in:\n{written}");
    assert!(written.contains("Nobody runs this server yet"));
    assert!(is_waiting(&db, &token));
}
