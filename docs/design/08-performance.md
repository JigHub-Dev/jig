# 08. Performance

The goal is a server that holds many projects and agents without growing with them. What is on disk is in
[04-storage.md](04-storage.md).

## Principle

What is on disk is the truth. What is in memory is a cache with a byte cap, or state that must be live. A
cache that lets something go reads it again from disk.

## What stays in memory

| What | Default cap | Where |
|---|---|---|
| Parsed manifests (trees), all projects together | 8 MiB, but at least 3 manifests stay whatever their size | `crates/jig-store/src/lib.rs`, `crates/jig-store/src/cache.rs` |
| Trees rebuilt while walking history | 6 MiB, at least 1 | `crates/jig-store/src/lib.rs` |
| Contents read from packs, all projects together | 32 MiB | `crates/jig-store/src/pack.rs` |
| Search indexes kept between searches | 128 MiB | `crates/jig-server/src/search.rs` |
| Folder scan results (stat cache) | Dropped when the folder is released or the server rests | `crates/jig-scan/src/cache.rs` |
| Recent events of each project | Dropped when nobody reads them; read back from the diary | `crates/jig-server/src/events.rs` |

`jigd.toml` sets two of these:

```toml
[memory]
manifest_cache_mb = 8    # parsed trees
index_cache_mb = 384     # search: a project whose index does not fit is not indexed
```

Building a search index takes more memory than keeping it. One index is built at a time on the whole server.
`JIG_SEARCH=off` turns search off.

## Giving memory back

A thread (`jig-idle`, `start_idle_release` in `crates/jig-server/src/server.rs`) lets go of what is not used:

- With no requests for 45 s, caches not used in that time are released, folder scan results too.
- On a server that is never quiet, what has not been used for three times as long is released.
- Freed pages are returned to the system (`jig_fs::trim_heap`): after a release, after slow requests, after
  opening the projects, and every 30 s while requests keep coming.
- On Linux with glibc, `jigd` limits the allocator to two arenas and fixes its thresholds.
- On macOS, `jigd` starts itself again with the allocator set to return freed memory: large blocks at once
  and the pages of small ones as they empty (`jig_fs::return_freed_memory`). Commands it runs do not get those
  settings.
- A trunk other than the first keeps of the tree it was born with only a digest of each path, not the tree.

The price is a slower first request after a pause (figures below).

## Threads do not grow with projects

- Background work of every trunk runs on shared threads (`crates/jig-server/src/background.rs`). One timer thread
  waits for the next due task. Workers exist only while there is work.
- Three lanes, so that a long job in one does not delay another: verification (1 worker, more while one only
  waits for a runner), approvals (4), search indexing (1).
- One verification battery runs at a time per `jigd` (`HeavyTurn` in `crates/jig-server/src/trunks.rs`). `principal`
  goes first, then maintenance trunks, then proposals.
- The `all=1` event stream is woken by appends instead of polling, and opens only the diaries with something
  new (`crates/jig-server/src/events.rs`,
  `crates/jig-server/src/net/all_events.rs`).
- The network runtime has 2 worker threads; blocking work goes to a capped pool (`crates/jig-net/src/serve.rs`).

## Disk and CPU

- Working folders are copy-on-write clones, so a new folder does not copy the project.
- A photo of a folder reads only files whose size or time changed.
- New content is written loose; packing into deltas and zstd happens later, by `jig gc --repack` or by the
  server itself when the machine is quiet (`[gc]` in `jigd.toml`, `crates/jig-server/src/autogc.rs`).

## Limits

Defaults. Passing one is an error that says which.

| Limit | Value |
|---|---|
| One request on the socket or the network | 4 MiB; bigger contents go in pieces (`blob_put`) |
| Connections | 256 |
| One source file (`[land] max_file_bytes`) | 10 MiB |
| New content in one `land` (`[intake] land_max_mb`) | 256 MB |
| One import (`[intake] import_max_mb`) | 2048 MB |
| Objects in one history upload (`[intake] history_objects_max`) | 200,000 (`jigd` takes about 1.1 KB of memory for each while it applies them) |
| One ignore file / all of a tree | 64 KiB / 256 KiB and 5000 patterns |
| Events kept per project | between 25 000 and 50 000 |

Network limits per identity, address and organization are under `[net.limits]`; see
[`docs/PROTOCOLO.md`](../PROTOCOLO.md). `jig health` reports disk use, queues and how long changes wait.

## How to measure

- **On macOS use `footprint` or `vmmap`, not RSS.** RSS is not what the process costs the machine.
- Measure a `jigd` under load, after the load, and after a few idle minutes. A figure without its state and
  version says little.
- Compare speeds with repeated runs, not one.
- `jig-sim` drives a real `jigd` with synthetic agents. Its measurement tests are `#[ignore]`d
  ([09-testing.md](09-testing.md)).

## Measured figures

`jigd` memory, macOS footprint, Apple Silicon Mac. Load: jig, a second large project and a project of
100 000 files, under a long load. jig 309 against `@595`:

| State | 309 | `@595` |
|---|---|---|
| Fresh start | 47.5 MB | 8.2 MB |
| Peak | 1.8 GB | 276 MB |
| After a burst | 1.6 GB | 171 MB |
| 5 minutes idle | 1.0 GB | 156 MB |

On `@600`, with a short load: idle 22.7 MB, peak 202 MB.

Cost of releasing, first `status` after idle on `@600`: from 19 to 160 ms on a mid-size project, from 110 to
964 ms on the 100 000-file one.

Linux, server kept busy for 4 minutes: 214 MB on `@600`, 43 MB on `@602`.

These are measurements of those versions, not promises about later ones.
