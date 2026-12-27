//! Makes the table of what jig says in both languages (`src/stored.rs`).

include!("../jig-types/messages_table.rs");

fn main() {
    messages_table::write();
}
