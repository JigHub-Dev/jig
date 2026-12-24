//! What a person reads when `jigd` dies in the middle of their command.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::process::Command;

#[test]
fn a_dropped_reply_says_what_to_do_next() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap().join("home");
    std::fs::create_dir(&home).unwrap();
    let socket = jig_fs::socket_path(&home);
    if jig_fs::is_short_socket(&socket) {
        jig_fs::prepare_short_dir(&socket).unwrap();
    }
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut line = String::new();
            let _ = BufReader::new(&stream.unwrap()).read_line(&mut line);
        }
    });
    let out = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(["log", "--project", "demo"])
        .current_dir(tmp.path())
        .env("JIG_HOME", &home)
        .env("JIG_NO_AUTOSTART", "1")
        // A dropped reply is waited out like a restart: not for minutes here.
        .env("JIG_RETRY_S", "1")
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&socket);
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{said}");
    assert!(said.contains("No se pudo hablar con jigd"), "{said}");
    assert!(said.contains("tus cambios siguen en la carpeta"), "{said}");
    assert!(
        said.contains("jig status") && said.contains("repite"),
        "{said}"
    );
}
