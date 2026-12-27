//! A jig home that lives on its own copy-on-write volume (`jig disco`).
//!
//! The record of the volume is a file **beside** the home (`~/.jig.volumen` for `~/.jig`), so it is
//! readable whether or not the volume is mounted. The volume carries a marker with the same id in the
//! home and in the folder of the working folders. A record without its marker means the volume is not
//! mounted: opening that home would start an empty store over the real one.

// lang:file

use jig_types::tr;
use std::io;
use std::path::{Path, PathBuf};

/// Name of the marker file in the home and in the folder of the working folders.
pub const VOLUME_MARKER: &str = ".jig-volume";

/// What `jig disco` wrote about the volume of a home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Id shared with the markers inside the volume.
    pub id: String,
    /// The disk file.
    pub image: PathBuf,
    /// Where the disk file is mounted; the home and the work folder are bind mounts of its subfolders.
    pub mountpoint: PathBuf,
    /// The jig home.
    pub home: PathBuf,
    /// The folder of the working folders.
    pub work: PathBuf,
    /// `xfs` or `btrfs`.
    pub fs: String,
}

/// `<home>.<suffix>`, beside the home.
pub fn beside(home: &Path, suffix: &str) -> PathBuf {
    let mut name = home.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    home.with_file_name(name)
}

/// Where the record of the volume of `home` is.
pub fn record_path(home: &Path) -> PathBuf {
    beside(home, "volumen")
}

impl Volume {
    /// The text of the record.
    pub fn to_record(&self) -> String {
        format!(
            "id={}\nimage={}\nmountpoint={}\nhome={}\nwork={}\nfs={}\n",
            self.id,
            self.image.display(),
            self.mountpoint.display(),
            self.home.display(),
            self.work.display(),
            self.fs
        )
    }

    /// Reads a record back; `None` when a field is missing.
    pub fn from_record(text: &str) -> Option<Volume> {
        let field = |key: &str| {
            text.lines()
                .filter_map(|l| l.split_once('='))
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
                .filter(|v| !v.is_empty())
        };
        Some(Volume {
            id: field("id")?,
            image: field("image")?.into(),
            mountpoint: field("mountpoint")?.into(),
            home: field("home")?.into(),
            work: field("work")?.into(),
            fs: field("fs")?,
        })
    }

    /// The record of `home`, if it has one. A record that cannot be read or understood is an error.
    pub fn of(home: &Path) -> io::Result<Option<Volume>> {
        let path = record_path(home);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        Volume::from_record(&text).map(Some).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                tr!(es: "{} está incompleto", en: "{} is incomplete", path.display()),
            )
        })
    }

    /// Whether the home and the work folder show the volume's markers.
    pub fn mounted(&self) -> bool {
        [&self.home, &self.work].iter().all(|dir| {
            std::fs::read_to_string(dir.join(VOLUME_MARKER)).is_ok_and(|id| id.trim() == self.id)
        })
    }
}

/// `Err` with what to do when `home` belongs on a volume that is not mounted.
pub fn check_volume(home: &Path) -> Result<(), String> {
    match Volume::of(home) {
        Ok(None) => Ok(()),
        Ok(Some(v)) if v.mounted() => Ok(()),
        Ok(Some(v)) => Err(
            tr!(es: "el volumen de jig no está montado: {} y {} viven en el disco {}. No se abre un almacén vacío en su lugar. Móntalo con `sudo mount {}`, `sudo mount {}` y `sudo mount {}` (o `jig disco` para ver su estado).", en: "the jig volume is not mounted: {} and {} live on disk {}. No empty store is opened in its place. Mount it with `sudo mount {}`, `sudo mount {}` and `sudo mount {}` (or `jig disco` to see its state).",
                v.home.display(),
                v.work.display(),
                v.image.display(),
                v.mountpoint.display(),
                v.home.display(),
                v.work.display(),
            ),
        ),
        Err(e) => Err(
            tr!(es: "no se puede leer el registro del volumen de jig ({}): {e}. No se abre el hogar sin saber dónde está.", en: "cannot read the record of the jig volume ({}): {e}. The home is not opened without knowing where it is.",
                record_path(home).display()
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(root: &Path) -> Volume {
        Volume {
            id: "abc".into(),
            image: root.join(".jig.img"),
            mountpoint: root.join(".jig.disco"),
            home: root.join(".jig"),
            work: root.join("jig-work"),
            fs: "xfs".into(),
        }
    }

    #[test]
    fn a_home_with_no_record_opens() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(check_volume(&root.path().join(".jig")), Ok(()));
    }

    #[test]
    fn a_record_without_its_markers_refuses_until_both_are_there() {
        let root = tempfile::tempdir().unwrap();
        let v = volume(root.path());
        std::fs::write(record_path(&v.home), v.to_record()).unwrap();
        assert_eq!(Volume::of(&v.home).unwrap(), Some(v.clone()));
        // Not even the folders are there.
        assert!(
            check_volume(&v.home)
                .unwrap_err()
                .contains("no está montado")
        );
        std::fs::create_dir_all(&v.home).unwrap();
        std::fs::create_dir_all(&v.work).unwrap();
        std::fs::write(v.home.join(VOLUME_MARKER), "abc\n").unwrap();
        // The home is mounted and the work folder is not.
        assert!(check_volume(&v.home).is_err());
        std::fs::write(v.work.join(VOLUME_MARKER), "otro").unwrap();
        assert!(check_volume(&v.home).is_err());
        std::fs::write(v.work.join(VOLUME_MARKER), "abc").unwrap();
        assert_eq!(check_volume(&v.home), Ok(()));
    }

    #[test]
    fn a_record_that_cannot_be_understood_refuses() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join(".jig");
        std::fs::write(record_path(&home), "id=abc\n").unwrap();
        assert!(check_volume(&home).is_err());
    }
}
