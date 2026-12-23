//! `jig_server::REF_KEYS` and `is_ref_key`, for a transport outside this crate.

#[test]
fn the_arguments_that_name_a_change() {
    assert!(jig_server::REF_KEYS.contains(&"tx") && jig_server::REF_KEYS.contains(&"since"));
}

#[test]
fn the_after_of_a_tree_is_an_entry_name() {
    assert!(!jig_server::is_ref_key("tree", "after"));
    assert!(jig_server::is_ref_key("log", "after"));
}
