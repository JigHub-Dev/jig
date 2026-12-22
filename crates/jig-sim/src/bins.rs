//! Locating (and building, once per process) the `jig` and `jigd` binaries.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// The two executables the simulations drive.
#[derive(Debug)]
pub struct Bins {
    /// The `jig` client.
    pub jig: PathBuf,
    /// The `jigd` server.
    pub jigd: PathBuf,
}

/// The binaries of the profile the running test executable was built with.
///
/// They are built with `cargo build` the first time, so `cargo test -p jig-sim` alone is enough.
pub fn bins() -> &'static Bins {
    static BINS: OnceLock<Bins> = OnceLock::new();
    BINS.get_or_init(|| {
        // `JIG_SIM_BIN_DIR`: a directory that already holds `jig` and `jigd` (a custom profile, a PGO
        // build, a copy kept for a comparison); nothing is built then.
        if let Some(dir) = std::env::var_os("JIG_SIM_BIN_DIR") {
            let dir = PathBuf::from(dir);
            let (jig, jigd) = (dir.join("jig"), dir.join("jigd"));
            assert!(
                jig.is_file() && jigd.is_file(),
                "JIG_SIM_BIN_DIR must hold jig and jigd"
            );
            return Bins { jig, jigd };
        }
        let exe = std::env::current_exe().expect("current_exe");
        let profile_dir = exe
            .ancestors()
            .find(|d| {
                d.file_name()
                    .is_some_and(|n| n == "debug" || n == "release")
            })
            .expect("the test executable lives under target/debug or target/release")
            .to_path_buf();
        let profile = profile_dir
            .file_name()
            .and_then(|n| n.to_str())
            .expect("profile directory name")
            .to_string();
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jig", "-p", "jig-server", "--bins"])
            .arg("--manifest-path")
            .arg(&manifest);
        if profile == "release" {
            cmd.arg("--release");
        }
        let status = cmd.status().expect("could not run cargo build");
        assert!(status.success(), "could not build jig and jigd");
        let jig = profile_dir.join("jig");
        let jigd = profile_dir.join("jigd");
        assert!(jig.is_file(), "jig not found at {}", jig.display());
        assert!(jigd.is_file(), "jigd not found at {}", jigd.display());
        Bins { jig, jigd }
    })
}
