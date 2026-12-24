//! A measurement, not a test: indexes a directory with the lexical embedder and times the pieces.
//! `cargo run --release -p jig-search --example bench -- <dir> [copies]`

use std::path::Path;
use std::time::Instant;

use jig_search::{Embedder, HashEmbedder, ItemKind, SourceFile, is_indexable_path, update};

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if !rel.starts_with("target") && !rel.starts_with(".jig") && !rel.starts_with(".claude")
            {
                walk(root, &p, out);
            }
        } else if e.file_type().is_ok_and(|t| t.is_file()) && is_indexable_path(&rel) {
            out.push(rel);
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let root = std::path::PathBuf::from(args.next().expect("dir"));
    let copies: usize = args.next().and_then(|c| c.parse().ok()).unwrap_or(1);
    let mut paths = Vec::new();
    walk(&root, &root, &mut paths);
    let mut files = Vec::new();
    let mut bytes = 0usize;
    for c in 0..copies {
        for p in &paths {
            let data = std::fs::read(root.join(p)).unwrap_or_default();
            bytes += data.len();
            let name = if c == 0 {
                p.clone()
            } else {
                format!("copy{c}/{p}")
            };
            files.push(SourceFile {
                path: name,
                hash: blake3::hash(&data).to_hex().to_string(),
            });
        }
    }
    let read = |p: &str| {
        let p = p
            .rsplit_once("copy")
            .map_or(p, |(_, r)| r.split_once('/').map_or(p, |(_, rest)| rest));
        std::fs::read(root.join(p)).ok()
    };
    let e = HashEmbedder::default();
    let dir = tempfile_dir();
    let t = Instant::now();
    let (index, stats) = update(&dir, None, &e, &files, &read, &[], 1, &|_, _| {}).unwrap();
    println!(
        "files={} bytes={:.1}MB rows={} embedded={}",
        files.len(),
        bytes as f64 / 1e6,
        index.rows(),
        stats.embedded
    );
    println!("index from scratch: {:?}", t.elapsed());

    let t = Instant::now();
    let (index, stats) = update(&dir, Some(&index), &e, &files, &read, &[], 1, &|_, _| {}).unwrap();
    println!(
        "incremental, nothing changed: {:?} (embedded {}, rows {})",
        t.elapsed(),
        stats.embedded,
        index.rows()
    );

    let t = Instant::now();
    let loaded = jig_search::load(&dir, &e.id(), e.dim());
    println!(
        "load from disk: {:?} ({})",
        t.elapsed(),
        matches!(loaded, jig_search::Loaded::Ready(_))
    );

    let queries = [
        "dónde se calcula el hash del contenido",
        "cómo entra un cambio por lotes",
        "resolver conflictos de merge",
        "índice de búsqueda",
        "aprobación pendiente de una persona",
    ];
    let vs: Vec<Vec<f32>> = queries.iter().map(|q| e.vector(q)).collect();
    let t = Instant::now();
    let reps = 200;
    for _ in 0..reps {
        for v in &vs {
            let _ = std::hint::black_box(index.search(v, Some(ItemKind::Code), 8, 2));
        }
    }
    let per = t.elapsed() / (reps * vs.len() as u32);
    println!(
        "search (brute force, {} rows x {} dims): {:?} per query",
        index.rows(),
        index.dim(),
        per
    );
    let t = Instant::now();
    for q in queries {
        std::hint::black_box(e.vector(q));
    }
    println!("embed a query: {:?}", t.elapsed() / queries.len() as u32);
    for q in &queries[..2] {
        let hits = index
            .search(&e.vector(q), Some(ItemKind::Code), 3, 1)
            .unwrap();
        println!(
            "{q:?} -> {:?}",
            hits.iter()
                .map(|h| format!(
                    "{}:{}-{} {:.2}",
                    index.items()[h.row].p,
                    index.items()[h.row].s,
                    index.items()[h.row].e,
                    h.score
                ))
                .collect::<Vec<_>>()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn tempfile_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("jig-search-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}
