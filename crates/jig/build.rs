//! Names the code that decides what `jig push` sends (`JIG_PUSH_FILTER`): what a push keeps of a
//! walk is used again only under the same name. Made from the sources, so a change to the filter
//! cannot be forgotten, and a binary whose filter is the same goes on from what is kept.

include!("filter_print.rs");
include!("../jig-types/messages_table.rs");

fn main() {
    messages_table::write();
    let root = Path::new(".");
    // A directory is watched with everything under it, a new file too.
    for path in ["src", "filter_print.rs", LOCK]
        .into_iter()
        .chain(CRATES)
        .chain(FILES)
    {
        println!("cargo:rerun-if-changed={path}");
    }
    let lock = std::fs::read(root.join(LOCK)).unwrap_or_else(|e| panic!("{LOCK}: {e}"));
    let name = print(
        &sources(root),
        &dependencies(&String::from_utf8_lossy(&lock)),
    );
    println!("cargo:rustc-env=JIG_PUSH_FILTER={name}");
}
