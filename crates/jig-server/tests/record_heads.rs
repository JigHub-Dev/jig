//! What is asked over and over does not parse the trunk's records each time.

use jig_server::Server;
use serde_json::{Value, json};

#[test]
fn trunks_and_board_asked_again_parse_no_whole_record() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), "a\n").unwrap();
    let server = Server::open(&dir.path().join("home"), &dir.path().join("work")).unwrap();
    let ask = |op: &str| -> Value {
        let args = match op {
            "import" => json!({"project": "p", "dir": source}),
            _ => json!({"project": "p"}),
        };
        let answer = server.handle_value(json!({"id": op, "op": op, "args": args}));
        assert_eq!(answer["ok"], true, "{answer}");
        answer["result"].clone()
    };
    ask("import");
    let first = (ask("trunks"), ask("board"));
    let read = server.record_reads();
    let again = (ask("trunks"), ask("board"));
    assert_eq!(server.record_reads(), read);
    assert_eq!(again.1["recent"], first.1["recent"]);
}
