//! `jigd` does not open a home whose volume is not mounted (`jig disco`).

use jig_server::Server;

#[test]
fn a_home_whose_volume_is_not_mounted_is_not_opened_and_nothing_is_written_in_it() {
    let root = tempfile::tempdir().unwrap();
    let (home, work) = (root.path().join(".jig"), root.path().join("jig-work"));
    std::fs::create_dir(&home).unwrap();
    let record = format!(
        "id=abc\nimage={r}/.jig.img\nmountpoint={r}/.jig.disco\nhome={h}\nwork={w}\nfs=xfs\n",
        r = root.path().display(),
        h = home.display(),
        w = work.display(),
    );
    std::fs::write(jig_fs::record_path(&home), record).unwrap();

    let refused = Server::open(&home, &work).err().expect("must refuse");
    assert!(refused.to_string().contains("no está montado"), "{refused}");
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);

    // With the markers of the volume in both folders it opens.
    std::fs::create_dir(&work).unwrap();
    for dir in [&home, &work] {
        std::fs::write(dir.join(jig_fs::VOLUME_MARKER), "abc").unwrap();
    }
    assert!(Server::open(&home, &work).is_ok());
}
