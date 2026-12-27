//! A working folder on a Windows drive (WSL), where every file looks executable: what it lands does
//! not change permissions, and no new folder is made there. Against a real `jigd`, with the mount
//! simulated (only debug builds listen to the variable).

#![cfg(all(unix, debug_assertions))]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

const SIMULATE: &str = "JIG_SIMULATE_WINDOWS_MOUNT";

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn changed(status: &Value) -> u64 {
    status["draft"]["total"].as_u64().unwrap()
}

#[test]
fn a_land_from_a_windows_drive_changes_no_permissions() {
    let mut d = Daemon::launch();
    let p = synthetic_project(&[("run.sh", "echo uno\n"), ("nota.txt", "uno\n")]);
    chmod(&p.path().join("run.sh"), 0o755);
    d.import("p", p.path(), false);
    let (folder, path) = d.start("p", "editar", "ana");

    d.set_env(SIMULATE, path.to_str().unwrap());
    d.crash_and_restart();
    // What such a mount shows: every file executable.
    for name in ["run.sh", "nota.txt"] {
        chmod(&path.join(name), 0o777);
    }
    let args = json!({"folder": folder, "agent": "ana"});
    let status = d.ok("status", args.clone());
    assert_eq!(changed(&status), 0, "{status}");
    assert!(
        status["notices"].to_string().contains("docs/WSL.md"),
        "{status}"
    );
    let again = d.ok("status", args.clone());
    assert!(
        !again["notices"].to_string().contains("docs/WSL.md"),
        "{again}"
    );

    write(&path, "nota.txt", "dos\n");
    write(&path, "nuevo.txt", "nuevo\n");
    chmod(&path.join("nuevo.txt"), 0o777);
    std::fs::rename(path.join("run.sh"), path.join("corre.sh")).unwrap();
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "ana", "motive": "desde Windows"}),
    );
    assert_eq!(landed["landed"], true, "{landed}");

    // Read from the trunk by another folder, which is not on the mount.
    let (_, fresh) = d.start("p", "mirar", "eva");
    let executable = |name: &str| {
        std::fs::metadata(fresh.join(name))
            .unwrap()
            .permissions()
            .mode()
            & 0o111
            != 0
    };
    assert!(!executable("nota.txt"), "an edit gained the executable bit");
    assert!(!executable("nuevo.txt"), "a new file came in executable");
    assert!(executable("corre.sh"), "a moved script lost its bit");
}

#[test]
fn no_folder_is_started_on_a_windows_drive() {
    let mut d = Daemon::launch();
    let p = synthetic_project(&[]);
    d.import("p", p.path(), false);
    let work = d.work.path().to_path_buf();
    d.set_env(SIMULATE, work.to_str().unwrap());
    d.crash_and_restart();
    let refused = d.err(
        "start",
        json!({"project": "p", "task": "t", "agent": "ana"}),
    );
    assert!(
        refused.to_string().contains("No se ha creado nada"),
        "{refused}"
    );
    assert!(!work.join("p").exists(), "something was made: {refused}");
}
