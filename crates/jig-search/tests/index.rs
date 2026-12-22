//! The index end to end with the deterministic embedder: build, find, update by hash, survive damage.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use jig_search::{
    Card, Embedder, HashEmbedder, Index, ItemKind, Loaded, Result, Role, SourceFile, UpdateStats,
    load, update,
};

/// A `HashEmbedder` that counts the texts it is asked for.
struct Counting {
    inner: HashEmbedder,
    texts: AtomicUsize,
}

impl Counting {
    fn new() -> Counting {
        Counting {
            inner: HashEmbedder::default(),
            texts: AtomicUsize::new(0),
        }
    }
}

impl Embedder for Counting {
    fn id(&self) -> String {
        self.inner.id()
    }
    fn dim(&self) -> usize {
        self.inner.dim()
    }
    fn is_semantic(&self) -> bool {
        false
    }
    fn embed(&self, texts: &[String], role: Role) -> Result<Vec<Vec<f32>>> {
        self.texts.fetch_add(texts.len(), Ordering::SeqCst);
        self.inner.embed(texts, role)
    }
}

const IP: &str = "/// Where the client address comes from.\nfn client_ip(req: &Request) -> IpAddr {\n    // Trust X-Forwarded-For only behind our proxy.\n    let forwarded = req.header(\"x-forwarded-for\");\n    forwarded.unwrap_or(req.peer_addr())\n}\n";
const INVOICE: &str = "struct Invoice {\n    total_cents: i64,\n    due_date: Date,\n}\n\nfn invoice_total(items: &[Item]) -> i64 {\n    items.iter().map(|i| i.price_cents * i.quantity).sum()\n}\n";
const WARN: &str = "const WARNING_CAP: usize = 20;\n\nfn warn_limit_reached(n: usize) -> bool {\n    n >= WARNING_CAP\n}\n";

struct Tree(BTreeMap<String, String>);

impl Tree {
    fn files(&self) -> Vec<SourceFile> {
        self.0
            .iter()
            .map(|(p, t)| SourceFile {
                path: p.clone(),
                hash: blake3::hash(t.as_bytes()).to_hex().to_string(),
            })
            .collect()
    }
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.0.get(path).map(|t| t.clone().into_bytes())
    }
}

fn project() -> Tree {
    Tree(
        [
            ("src/net.rs", IP),
            ("src/billing.rs", INVOICE),
            ("src/limits.rs", WARN),
            (
                "docs/README.md",
                "# Notes\n\nNothing about addresses here, only how to build.\n",
            ),
            ("assets/logo.png", "not text"),
            ("Cargo.lock", "# generated"),
        ]
        .into_iter()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect(),
    )
}

fn run(
    dir: &std::path::Path,
    prev: Option<&Index>,
    e: &Counting,
    t: &Tree,
    cards: &[Card],
) -> (Index, UpdateStats) {
    update(
        dir,
        prev,
        e,
        &t.files(),
        &|p| t.read(p),
        cards,
        7,
        &|_, _| {},
    )
    .unwrap()
}

fn paths(index: &Index, hits: &[jig_search::Hit]) -> Vec<String> {
    hits.iter()
        .map(|h| index.items()[h.row].p.clone())
        .collect()
}

fn ask(index: &Index, q: &str, kind: Option<ItemKind>) -> Vec<jig_search::Hit> {
    let v = HashEmbedder::default().vector(q);
    index.search(&v, kind, 5, 2)
}

#[test]
fn indexes_a_small_project_and_finds_the_expected_file() {
    let dir = tempfile::tempdir().unwrap();
    let e = Counting::new();
    let t = project();
    let (index, stats) = run(dir.path(), None, &e, &t, &[]);
    assert_eq!(stats.files_changed, 4, "png and lock files are not indexed");
    assert_eq!(index.file_count(), 4);
    assert_eq!(index.tip(), 7);

    let hits = ask(
        &index,
        "¿dónde se calcula la IP del cliente?",
        Some(ItemKind::Code),
    );
    assert_eq!(paths(&index, &hits)[0], "src/net.rs");
    let hits = ask(&index, "invoice total price", Some(ItemKind::Code));
    assert_eq!(paths(&index, &hits)[0], "src/billing.rs");
    let hits = ask(
        &index,
        "tope de avisos warning cap limit",
        Some(ItemKind::Code),
    );
    assert_eq!(paths(&index, &hits)[0], "src/limits.rs");
    let first = &index.items()[hits[0].row];
    assert!(first.s >= 1 && first.e >= first.s);
}

#[test]
fn an_update_recomputes_only_what_changed() {
    let dir = tempfile::tempdir().unwrap();
    let e = Counting::new();
    let mut t = project();
    let (index, first) = run(dir.path(), None, &e, &t, &[]);
    assert_eq!(first.embedded, index.rows());

    // Nothing changed: nothing is read or embedded.
    e.texts.store(0, Ordering::SeqCst);
    let (index, same) = run(dir.path(), Some(&index), &e, &t, &[]);
    assert_eq!(
        (same.embedded, same.files_changed, same.files_kept),
        (0, 0, 4)
    );
    assert_eq!(e.texts.load(Ordering::SeqCst), 0);

    // One file edited, one removed, one added.
    t.0.insert("src/limits.rs".into(), WARN.replace("20", "30"));
    t.0.remove("src/billing.rs");
    t.0.insert("src/new.rs".into(), "fn brand_new_feature() {}\n".into());
    e.texts.store(0, Ordering::SeqCst);
    let (index, stats) = run(dir.path(), Some(&index), &e, &t, &[]);
    assert_eq!(stats.files_changed, 2);
    assert_eq!(stats.files_kept, 2);
    assert_eq!(stats.files_removed, 1);
    assert_eq!(stats.embedded, 2, "{stats:?}");
    assert_eq!(e.texts.load(Ordering::SeqCst), 2);
    assert!(index.items().iter().all(|i| i.p != "src/billing.rs"));

    // The file written back to its old text finds its old vectors again only if still indexed; here the
    // identical text of a moved file is reused without calling the embedder.
    let moved = t.0.get("src/net.rs").unwrap().clone();
    t.0.insert("src/net.rs".into(), format!("{moved}\n"));
    e.texts.store(0, Ordering::SeqCst);
    let (_, stats) = run(dir.path(), Some(&index), &e, &t, &[]);
    assert_eq!(stats.files_changed, 1);
}

#[test]
fn change_cards_are_found_and_refreshed_by_text() {
    let dir = tempfile::tempdir().unwrap();
    let e = Counting::new();
    let t = project();
    let cards = vec![
        Card {
            tx: 3,
            text: "Raise the warning cap from 20 to 30\ntask: limits\nbecause agents were silenced too early".into(),
        },
        Card {
            tx: 4,
            text: "Fix invoice rounding of total cents".into(),
        },
    ];
    let (index, stats) = run(dir.path(), None, &e, &t, &cards);
    assert_eq!(stats.cards_new, 2);
    let hits = ask(
        &index,
        "qué cambio tocó el tope de aviso (warning cap)",
        Some(ItemKind::Change),
    );
    assert_eq!(index.items()[hits[0].row].t, 3);
    assert!(
        hits.iter()
            .all(|h| index.items()[h.row].k == ItemKind::Change)
    );

    // The same cards again cost nothing; a card with new text (a note arrived) is embedded once.
    e.texts.store(0, Ordering::SeqCst);
    let (index, stats) = run(dir.path(), Some(&index), &e, &t, &cards);
    assert_eq!((stats.embedded, stats.cards_new), (0, 0));
    let mut again = cards.clone();
    again[1]
        .text
        .push_str("\nnote: the cents were truncated, not rounded");
    let (index, stats) = run(dir.path(), Some(&index), &e, &t, &again[1..]);
    assert_eq!((stats.embedded, stats.cards_new), (1, 1));
    assert_eq!(
        index.count(ItemKind::Change),
        2,
        "cards not listed are kept"
    );
}

#[test]
fn a_damaged_or_missing_index_is_reported_and_rebuilt_from_scratch() {
    let dir = tempfile::tempdir().unwrap();
    let id = HashEmbedder::default().id();
    assert!(matches!(load(dir.path(), &id, 256), Loaded::Missing));

    let e = Counting::new();
    let t = project();
    let (built, _) = run(dir.path(), None, &e, &t, &[]);
    let Loaded::Ready(loaded) = load(dir.path(), &id, 256) else {
        panic!("a freshly written index must load");
    };
    assert_eq!(loaded.rows(), built.rows());
    assert_eq!(loaded.vector(0), built.vector(0));
    assert!(matches!(
        load(dir.path(), "other-model", 256),
        Loaded::Missing
    ));
    assert!(matches!(load(dir.path(), &id, 128), Loaded::Missing));

    // One flipped byte in the matrix.
    let vectors = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("vectors."))
        .unwrap()
        .path();
    let mut raw = std::fs::read(&vectors).unwrap();
    raw[10] ^= 0xff;
    std::fs::write(&vectors, &raw).unwrap();
    assert!(matches!(load(dir.path(), &id, 256), Loaded::Damaged(_)));
    // Truncated matrix.
    std::fs::write(&vectors, &raw[..raw.len() / 2]).unwrap();
    assert!(matches!(load(dir.path(), &id, 256), Loaded::Damaged(_)));
    // Garbage metadata.
    std::fs::write(dir.path().join("meta.json"), "{ not json").unwrap();
    assert!(matches!(load(dir.path(), &id, 256), Loaded::Damaged(_)));

    // Rebuilding with no previous index writes a good one over the wreck.
    e.texts.store(0, Ordering::SeqCst);
    let (rebuilt, stats) = run(dir.path(), None, &e, &t, &[]);
    assert_eq!(stats.embedded, rebuilt.rows());
    assert!(matches!(load(dir.path(), &id, 256), Loaded::Ready(_)));
}

#[test]
fn search_is_deterministic_and_limits_chunks_per_file() {
    let dir = tempfile::tempdir().unwrap();
    let e = Counting::new();
    let mut t = project();
    let big: String = (0..300)
        .map(|i| format!("let ip_{i} = client_ip(request);\n"))
        .collect();
    t.0.insert("src/many.rs".into(), big);
    let (index, _) = run(dir.path(), None, &e, &t, &[]);
    let a = ask(&index, "client ip", Some(ItemKind::Code));
    let b = ask(&index, "client ip", Some(ItemKind::Code));
    assert_eq!(a, b);
    let from_many = paths(&index, &a)
        .iter()
        .filter(|p| *p == "src/many.rs")
        .count();
    assert!(from_many <= 2, "{from_many}");
    assert!(a.windows(2).all(|w| w[0].score >= w[1].score));
}
