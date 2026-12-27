//! A small real disk that can be filled, for the tests of a full disk (macOS, no root needed).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

pub struct Volume {
    /// Holds the image and, under `m`, the mount point. Under `/tmp`: socket paths stay short.
    dir: TempDir,
}

fn hdiutil(args: &[&str]) {
    let status = Command::new("hdiutil")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "hdiutil {args:?}");
}

impl Volume {
    pub fn new() -> Volume {
        let dir = tempfile::Builder::new()
            .prefix("v")
            .tempdir_in("/tmp")
            .unwrap();
        let image = dir.path().join("d.dmg");
        let mount = dir.path().join("m");
        std::fs::create_dir(&mount).unwrap();
        let (image, mount) = (image.to_str().unwrap(), mount.to_str().unwrap());
        hdiutil(&["create", "-size", "40m", "-fs", "APFS", image]);
        hdiutil(&["attach", "-nobrowse", "-mountpoint", mount, image]);
        Volume { dir }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.path().join("m")
    }

    /// Takes every byte that is left.
    pub fn fill(&self) {
        for (name, step) in [("full", 64 * 1024), ("last", 512)] {
            // With nothing left not even the file is made.
            let Ok(mut file) = std::fs::File::create(self.path().join(name)) else {
                return;
            };
            // Not zeros, which a disk may keep in no room.
            let mut noise = vec![0u8; step];
            let mut x = 0x9e37_79b9_u32;
            for byte in &mut noise {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *byte = x as u8;
            }
            while file
                .write_all(&noise)
                .and_then(|()| file.sync_all())
                .is_ok()
            {}
        }
    }

    pub fn empty(&self) {
        for name in ["full", "last"] {
            let _ = std::fs::remove_file(self.path().join(name));
        }
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(Path::new(&self.path()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
