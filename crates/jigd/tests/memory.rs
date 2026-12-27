//! On macOS `jigd` starts itself again so that the allocator gives freed memory back, and what it
//! runs does not get that setting.
#![cfg(target_os = "macos")]

use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Ends the server also when an assertion fails.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_server_runs_with_the_allocator_returning_memory_under_the_same_pid() {
    let dir = std::env::temp_dir().join(format!("jigd-mem-{}", std::process::id()));
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // `jigd` runs `kill -0` every second for `JIG_DIE_WITH_PID`: this one writes what it was given.
    let seen = dir.join("child-env");
    let fake = dir.join("kill");
    let script = format!(
        "#!/bin/sh\n/usr/bin/env > '{0}.part'\n/bin/mv '{0}.part' '{0}'\n",
        seen.display()
    );
    std::fs::write(&fake, script).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_jigd"))
        .arg("--home")
        .arg(&home)
        .arg("--work")
        .arg(dir.join("work"))
        .env_remove("MallocLargeCache")
        .env_remove("MallocSpaceEfficient")
        .env_remove("JIG_MALLOC_SET")
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let child = Running(child);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut shown = String::new();
    while Instant::now() < deadline && !shown.contains("MallocLargeCache=0") {
        std::thread::sleep(Duration::from_millis(50));
        let ps = Command::new("ps")
            .args(["eww", "-o", "command=", "-p"])
            .arg(child.0.id().to_string())
            .output()
            .unwrap();
        shown = String::from_utf8_lossy(&ps.stdout).into_owned();
    }
    while Instant::now() < deadline && !seen.exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    let inherited = std::fs::read_to_string(&seen).unwrap_or_default();
    drop(child);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(shown.contains("MallocLargeCache=0"), "{shown:.200}");
    // Without it a quiet server keeps the pages of every small block it once freed.
    assert!(shown.contains("MallocSpaceEfficient=1"), "{shown:.200}");
    assert!(inherited.contains("PATH="), "no child ran");
    assert!(!inherited.contains("MallocLargeCache"), "a child got it");
    assert!(
        !inherited.contains("MallocSpaceEfficient"),
        "a child got it"
    );
    assert!(
        !inherited.contains("JIG_MALLOC_SET"),
        "a child got the mark"
    );
}
