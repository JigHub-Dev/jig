# 04. Storage

What is on disk, how it is written, and what survives a crash or a power cut.

Code: `crates/jig-store` (content, packs, trunk log, backup), `crates/jig-fs` (atomic writes, flushes, locks),
`crates/jig-server` (folder cards, events, request ledger, gc). Terms are defined in [03-concepts](03-concepts.md).

## The jig home

The home is `$JIG_HOME`, or `~/.jig` when unset (`jig_store::default_home`). `jigd` creates it with mode 0700 and takes an
exclusive lock on `jigd.lock`, so one `jigd` serves one home.

```
<home>/
  jigd.sock  jigd.lock          local socket and its lock
  jigd.toml                     server configuration (optional)
  jigd.err                      stderr of a jigd started by the CLI
  activity.log[.1..]            one JSON line per request, rotated by size
  access.log                    network requests (only with the network on)
  requests/<aa>/<hash>.json     remembered answers, for retries (the ledger)
  search/<project>/             search index
  uploads/                      unfinished uploads
  cuts/                         client-side failures reported to the server
  remotes/<server>/             home of a clone: its own projects and session
  backups-before-delete/        copy taken before a project is deleted
  projects/<name>/
    project.json                name, project_id, format_version
    server.json                 server-side settings of this project
    log/trunk.log               the trunk log
    log/trunk.log.group         intent of records that must enter together, while they are written
    blobs/                      all content (shared by every trunk)
    folders/<id>.json           one card per working folder
    cache/<id>.json             stat cache of each folder
    events/events.log[.1]       the event diary
    approvals/ verify/ receipts/ dossier/ repair/ markers/
    trunks/<slug>/              extra trunks: own log, cards and state
    git-mirror/                 Git export mirror
```

Working folders are not in the home. They live under the work root of the server (`jigd --work`, by default
`~/jig-work`), as `<work>/<project>/<project>-NN`. The verifier and the batch use `.verify` and `.batch` folders there.
The exception is the [main folder](03-concepts.md#main-folder): it is wherever the person has it, and its card
(`<project>-00`) records that path.

Inside a working folder, `.jig/` holds jig's own files. Two of them are unanswered `land` requests, kept so that a
retry uses the same request id:

```
<folder>/.jig/
  land-request.json             written by the CLI until it has the answer
  pending.json                  in a clone: the request sent to the server
```

A project is created in a hidden staging directory `.<name>.<pid>-<n>.stage` and renamed into place
(`Store::stage`, `Store::publish`). Project names may not differ only in letter case. `clean_staging` removes leftovers
at start-up.

## Content: blobs

A blob is a file's content, named by the BLAKE3 of its bytes. Loose blobs are `blobs/<aa>/<rest of the hash>`, mode 0444.
They are never rewritten (`BlobStore` in `blobs.rs`).

`put_file` first clones the source into `blobs/.tmp` (copy-on-write where the filesystem allows), hashes that snapshot,
and renames it to its final name. A source that changes meanwhile cannot corrupt the store. Reads check the hash
(`BlobStore::read`); a mismatch is `Corrupt`.

`blobs/.tmp` is emptied when the project is opened, after the log lock is held.

## Content: manifests

A manifest is the list of entries of a tree (path, kind, content hash, size, mode). Its name is the BLAKE3 of its
canonical JSON.

On disk it is usually a binary record (`mlist.rs`, magic `JML1`): the changes against a base manifest, zstd-compressed
when that helps, with a whole list every 200 links (`FULL_EVERY`). Records are loose under `blobs/manifests/`, and later
inside packs. Anyone who reads a manifest gets the tree; the storage form is invisible outside `jig-store`.

## Packs

New content is written loose, so `land` stays cheap. `gc --repack` moves old loose blobs into packs (`pack.rs`).
The first copy of a clone is the exception: each content is checked against its hash as it arrives and written straight
into a pack (contents bigger than a page stay loose), with one wait for the disk per pack.

```
blobs/packs/<name>.pack   JIGPACK2 + records (whole content or delta, optionally zstd)
blobs/packs/<name>.idx    JIGPIDX1: pack length and hash, entries sorted by hash, checksum
```

- A record can be a delta against another blob. Chains are at most 50 long by default (`DEFAULT_MAX_DEPTH`).
- zstd is level 3, one frame per record. Content above 64 MiB stays raw (`zframe.rs`).
- The index stays on disk. Memory keeps only a fanout table (`packidx.rs`).
- **The index is the commit point.** A new pack is written to a temporary name, flushed, every blob read back and
  checked (a clone's packs, whose contents were checked on arrival, are not read back), then renamed, then the index is
  written atomically. Loose blobs and old packs are deleted last. A crash leaves
  every blob readable, at worst stored twice. A pack without a valid index is ignored and cleaned up.

`jigd` also collects by itself (`[gc]` in `jigd.toml`, `autogc.rs`), one project at a time, when the machine is quiet.
`gc.rs` marks and packs while the project keeps working, and closes the project only to swap packs in and delete.

## Format version

`project.json` carries `format_version`: 1 (plain), 2 (packs), 3 (extra trunks), 4 (compressed records and manifest
records). Writing any manifest record raises it to 4. An older `jigd` refuses to open a newer format instead of reporting
content as missing.

## The trunk log

`log/trunk.log` is the history of one trunk (`log.rs`). Append-only:

```
header   "JIGLOG\0\0" + u32 version
record   u32 length | u32 CRC-32 | JSON (TxRecord)
```

Each record has `id` = previous + 1, `parent` = previous, the manifest hash of the tree after it, and the changes. A
record is at most 256 MiB. `Store::append` also refuses a record whose manifest blob is missing.

Several records that must enter together (a grouped `land`, an imported history) are written after an intent file
`trunk.log.group` naming the byte range and its CRC. On open, a partial group is cut off whole.

When the log is opened:

- a torn or damaged tail is truncated;
- damage followed by a valid record, a broken id chain, or a missing manifest is `Corrupt` (nothing is cut);
- the tip's manifest is read from disk and every content it names must exist with the right size;
- the file stays locked, so a second process gets `Busy`.

## Folder state

A folder card (`card.rs`) holds: state, task, agent, base manifest, base `@N`, photos, and any conflict marks. A card
is written atomically and durably, after the blobs it names are flushed (`FolderCtx::save`). The card keeps at least the
last 50 photos, and any photo younger than seven days.

Writing files into a folder is preceded by a `PendingApply` entry in the card. If the server dies midway, the write is
finished the next time the folder is used (`finish_pending`).

The stat cache (`jig-scan`, `StatCache`) remembers mtime, ctime, inode, size and hash of each file, so a scan reads only
what changed. It is a cache: losing it only makes the next scan slower.

## Held changes

A change held for approval is one JSON file, `approvals/A<n>.json`, per trunk. It keeps the card of the change and,
besides, where it comes from, as the engine knows it when it holds it (never taken from the motive or from the caller):

- `provenance_v` (`1`): written on every record by an engine that knows the two fields below.
- `grafted_from`: `{trunk, from, to, squash, exact}` of a graft; left out otherwise.
- `reverts`: the `@N` a revert undoes; left out otherwise.

Reclaimed changes keep where they come from. `reclaim` notes on the record the folder and time (`reclaimed_into`), and
a change that comes out of a recovered one takes its `grafted_from` or `reverts`. When the engine cannot establish them it
writes `provenance_unknown: true` and leaves both out.

So, with `provenance_v` and without `provenance_unknown`, a field left out means the change is not that. Without it the record says nothing about it: it
was written by an earlier engine, and it is read as it is, never rewritten to add them. An earlier engine ignores the
three fields; if it decides on such a record it writes it back without them, and the record then reads as an earlier one.

## A copy with its history

A clone keeps the tree it was made from and what entered since: earlier records are stand-ins. A copy that has brought
the history down says so in `history_full.json`, in the directory of the trunk (for the first trunk, the project's,
beside `remote.json`):

```json
{"version":1,"upto":830}
```

`upto` is a change number: the records `@1..=@830` are the server's, and every content their changes name and every tree
they record is stored. The file is written after all of that is durable and removed before any of it is taken away. It
says nothing of later changes. No file, another `version` or an `upto` beyond the tip mean no history.

`jig history get` writes it (`replica/full_history.rs`). The server's records and their trees replace the stand-ins (the
log is rewritten whole, by rename), then the contents come with `trunk_history` (PROTOCOLO) and are stored loose, then
they are packed, the versions of a path one after another, and then the mark. The records name the contents before they arrive, so a cleanup keeps what has come and a second `get` asks only for
what is missing. After that the copy brings what enters in the background. The rewrite holds the cleanup's lock and empties
its memory of the log, which otherwise counts on the log only growing. `jig history drop` removes the mark first, puts
stand-ins back up to the oldest base of an open folder, and frees what only the history named. An earlier engine reads the
same files: it ignores the mark, appends to the log after it, and what it appends is completed by the next engine that
keeps the history. A backup does not carry the mark: a restored copy asks for the history again.

## The event diary

`events/events.log` is one JSON object per line, each with a `seq` that only grows (`events.rs`). It keeps between 25,000
and 50,000 events per trunk, in two generations. It records what happened; it is not the history. Events are not flushed
one by one, so a power cut can lose the latest ones. The diary notices this and tells stream readers to resynchronise
(see [06-protocol](06-protocol.md)).

## Indexes and caches

| What | Where | Rebuildable from |
|---|---|---|
| Search index (rows and vectors, append-only, per generation) | `search/<project>/` | the trunk (`jig-search/src/index.rs`) |
| Stat caches | `projects/<p>/cache/` | the folder |
| Git mirror | `projects/<p>/git-mirror/` | the trunk log |
| Parsed manifests | memory only | blobs |

A damaged search index is thrown away and built again. Once an hour the server also drops the indexes of projects
that are gone, those of an older format, those nobody has searched in 14 days and, above 512 MiB in all, the least
recently searched; the next search builds what it needs.

## Backups

`jig backup [<dest>] [--project P] [--keep N] [--quick] [--full]` runs while `jigd` serves (`backup.rs`). This works because the log
is append-only and blobs never change:

1. read the log without the server's lock and pin the end of its last complete record;
2. copy the log up to there, then the blobs (cloned when the volume can);
3. prove it: every manifest and content of every pinned record is in the copy; unless `--quick`, hash every blob. What the
   last backup here verified (`CHECKED.json`) and the home has not touched since is not read again, however long ago that
   was. It all is when the note is missing, does not hold or is of another home, when something noted is gone or changed, and
   with `--full`; `restore` always reads everything;
4. rename `.jig-backup-<time>.partial` to `jig-backup-<time>`.

Each backup has a `MANIFEST.json`. It includes small project state (receipts, verify, dossier, repair, folder cards) and
home-level rules. It does not include what the server rebuilds (search index, Git mirrors, stat caches, ledger, activity
log).

`restore` verifies the whole backup first, builds the new home in a staging directory, opens each project with ordinary
recovery, compares it with the manifest, and only then renames it into place. It refuses to write over a non-empty home.

## What a power cut can and cannot take

Flushes go through `jig-fs`. On macOS a durable flush is `F_FULLFSYNC` (the drive empties its cache); elsewhere `fsync`.
Concurrent flushes share one drive flush.

The order for a change is: blobs written and flushed, then the record appended and flushed. Only then is the change
answered.

| Situation | Result |
|---|---|
| `land` answered "entered" | The record and all its content survive. |
| Cut during a `land` | The record is there whole or not at all. The retry, with the same request id, does not add it twice. |
| Cut during a repack | Every blob stays readable. |
| Cut while writing a card or `project.json` | The old file or the new one, never half (`write_atomic`, below). |
| Cut while writing files into a folder | The card says the write was pending; it is finished later. |
| Latest events of the diary | May be lost; readers are told to resync. |
| Stat cache, search index, activity log | May be lost or stale; rebuilt or ignored. |

`write_atomic` writes a temporary file, does a **barrier flush** on it, then renames it over the old one. A barrier
flush (`F_BARRIERFSYNC` on macOS, `barrier_fsync` in `crates/jig-fs/src/sys.rs`) keeps the drive from reordering:
the data reaches the disk before anything written later, such as the rename. It is much cheaper than a full flush
and does not by itself make the new file survive. A durable write also flushes the directory. On Linux it is a
plain `fsync`.

Crash behaviour is tested by killing the server at named points (`JIG_FAULT`, `crash_point`); see
[09-testing](09-testing.md). A real power cut is not simulated.
