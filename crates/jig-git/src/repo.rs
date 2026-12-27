//! Reading a Git repository: blobs, commit headers and raw changes.

// lang:file

use jig_types::tr;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use jig_types::limits::{AGENT_PATH_MAX, LABEL_MAX};
use jig_types::{ErrorCode, JigError, MAX_PATH_BYTES, Result, check_path_bounds};

use crate::mirror::{git, git_err};

/// The biggest blob read into memory: a small repository can hold one that expands without limit.
const MAX_BLOB: usize = 1 << 30;

/// The most files one commit may touch: a tree that repeats a subtree expands without limit.
const MAX_COMMIT_FILES: usize = 1_000_000;

/// The most bytes of one token of `git log` or `diff-tree` output held in memory: a commit (its
/// header and message). A path is bounded by [`MAX_PATH_BYTES`].
pub const MAX_TOKEN_BYTES: usize = 1 << 20;
/// The most bytes of all the paths one commit changes, held together.
const MAX_COMMIT_PATH_BYTES: usize = 128 << 20;
/// The most characters of the name of a Git identity: the longest a mirror writes (an agent path).
pub const IDENT_NAME_MAX: usize = AGENT_PATH_MAX;
/// The most characters of its e-mail: a mirror writes agent, `+`, model and `@jig.invalid`.
pub const IDENT_EMAIL_MAX: usize = AGENT_PATH_MAX + LABEL_MAX + 16;

/// `git cat-file --batch`: blobs by SHA, one round trip each.
pub struct CatFile {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    /// Bytes that may still be read.
    left: u64,
}

impl CatFile {
    pub fn open(repo: &Path) -> Result<CatFile> {
        CatFile::open_with(git(Some(repo)))
    }

    /// Like [`CatFile::open`] with a `git` the caller prepared (its directory and environment).
    pub fn open_with(mut cmd: Command) -> Result<CatFile> {
        cmd.arg("cat-file")
            .arg("--batch")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| {
            git_err(
                "cat-file",
                &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
            )
        })?;
        let stdin = child.stdin.take().expect("stdin was piped");
        let out = BufReader::with_capacity(1 << 16, child.stdout.take().expect("stdout was piped"));
        Ok(CatFile {
            child,
            stdin,
            out,
            left: u64::MAX,
        })
    }

    /// Reads at most `bytes` from now on, all blobs together: the next one over is refused before it
    /// is read.
    pub fn limit(&mut self, bytes: u64) {
        self.left = bytes;
    }

    pub fn read(&mut self, sha: &str) -> Result<Vec<u8>> {
        self.read_object(sha, "blob")
    }

    /// The raw bytes of the object `sha`, which must be of kind `kind`.
    pub fn read_object(&mut self, sha: &str, kind: &str) -> Result<Vec<u8>> {
        let size = self.ask(sha, kind)?;
        let mut bytes = vec![0u8; size + 1];
        self.out.read_exact(&mut bytes)?;
        bytes.pop();
        Ok(bytes)
    }

    /// The raw bytes of the tree `sha`, within the same limit as the blobs.
    pub fn read_tree(&mut self, sha: &str) -> Result<Vec<u8>> {
        self.read_object(sha, "tree")
    }

    /// Writes the blob into `out` a piece at a time and says how long it is.
    pub fn copy(&mut self, sha: &str, out: &mut dyn Write) -> Result<u64> {
        let size = self.ask(sha, "blob")? as u64;
        if std::io::copy(&mut (&mut self.out).take(size), out)? != size {
            return Err(git_err(
                "cat-file",
                &tr!(es: "el objeto {sha} llegó cortado", en: "object {sha} arrived cut short"),
            ));
        }
        self.out.read_exact(&mut [0u8])?;
        Ok(size)
    }

    /// Asks for the object of kind `wanted` and reads the line that says its size.
    fn ask(&mut self, sha: &str, wanted: &str) -> Result<usize> {
        writeln!(self.stdin, "{sha}")?;
        self.stdin.flush()?;
        let mut header = String::new();
        self.out.read_line(&mut header)?;
        let mut parts = header.split_whitespace();
        let (_, kind, size) = (parts.next(), parts.next(), parts.next());
        let (true, Some(size)) = (
            kind == Some(wanted),
            size.and_then(|s| s.parse::<usize>().ok()),
        ) else {
            return Err(git_err(
                "cat-file",
                &tr!(es: "el objeto {sha} no es un archivo legible: {}", en: "object {sha} is not a readable file: {}",
                    header.trim()
                ),
            ));
        };
        if size > MAX_BLOB {
            return Err(git_err(
                "cat-file",
                &tr!(es: "el objeto {sha} ocupa {size} bytes; el tope es {MAX_BLOB}", en: "object {sha} takes {size} bytes; the limit is {MAX_BLOB}"),
            ));
        }
        if size as u64 > self.left {
            return Err(JigError::new(
                ErrorCode::QuotaExceeded,
                tr!(es: "el contenido descomprimido pasa del tope de importación (objeto {sha})", en: "the decompressed content is over the import limit (object {sha})"),
            ));
        }
        self.left -= size as u64;
        Ok(size)
    }
}

/// `git cat-file --batch-check`: the sizes of objects, without their contents.
pub struct CatSizes {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
}

impl CatSizes {
    pub fn open_with(mut cmd: Command) -> Result<CatSizes> {
        cmd.arg("cat-file")
            .arg("--batch-check")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| {
            git_err(
                "cat-file",
                &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
            )
        })?;
        let stdin = child.stdin.take().expect("stdin was piped");
        let out = BufReader::new(child.stdout.take().expect("stdout was piped"));
        Ok(CatSizes { child, stdin, out })
    }

    /// The bytes of the blob `sha`.
    pub fn size(&mut self, sha: &str) -> Result<u64> {
        writeln!(self.stdin, "{sha}")?;
        self.stdin.flush()?;
        let mut header = String::new();
        self.out.read_line(&mut header)?;
        let mut parts = header.split_whitespace().skip(1);
        match (parts.next(), parts.next().and_then(|s| s.parse().ok())) {
            (Some("blob"), Some(size)) => Ok(size),
            _ => Err(git_err(
                "cat-file",
                &tr!(es: "el objeto {sha} no es un archivo legible: {}", en: "object {sha} is not a readable file: {}",
                    header.trim()
                ),
            )),
        }
    }
}

impl Drop for CatSizes {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for CatFile {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One line of `git diff-tree --raw`.
#[derive(Debug)]
pub struct Raw {
    pub old_mode: String,
    pub new_mode: String,
    pub new_sha: String,
    pub status: u8,
    pub path: String,
}

/// A commit as `git log` prints it with our format.
#[derive(Debug, Default)]
pub struct Header {
    pub sha: String,
    pub author: String,
    pub committer: String,
    pub message: String,
    /// The characters the message had, when it was cut to fit [`MAX_TOKEN_BYTES`].
    pub message_length: Option<u64>,
    /// The characters the author identity had, when its name or e-mail was cut (see
    /// [`IDENT_NAME_MAX`] and [`IDENT_EMAIL_MAX`]).
    pub author_length: Option<u64>,
    /// The same for the committer.
    pub committer_length: Option<u64>,
}

pub fn parse_header(token: &str) -> Result<Header> {
    let body = token.trim_start_matches('\u{1}');
    let mut f = body.splitn(4, '\u{1f}');
    let (Some(sha), Some(author), Some(committer), Some(message)) =
        (f.next(), f.next(), f.next(), f.next())
    else {
        return Err(git_err(
            "log",
            &tr!(es: "salida de git log ilegible", en: "unreadable git log output"),
        ));
    };
    Ok(Header {
        sha: sha.to_string(),
        author: author.to_string(),
        committer: committer.to_string(),
        message: message.to_string(),
        message_length: None,
        author_length: None,
        committer_length: None,
    })
}

/// Cuts the name and the e-mail of the identity `ident` (`Name <e-mail> seconds zone`) to their
/// limits, keeping the date; the second value is then the characters it had.
fn cut_identity(ident: String) -> (String, Option<u64>) {
    use jig_types::limits::cut;
    let (head, date) = ident.rsplit_once('>').unwrap_or((&ident, ""));
    let (name, email) = head.split_once('<').unwrap_or((head, ""));
    let name = name.trim_end();
    if name.chars().count() <= IDENT_NAME_MAX
        && email.chars().count() <= IDENT_EMAIL_MAX
        && date.len() <= 32
    {
        return (ident, None);
    }
    let kept = format!(
        "{} <{}>{}",
        cut(name, IDENT_NAME_MAX),
        cut(email, IDENT_EMAIL_MAX),
        cut(date, 32)
    );
    (kept, Some(ident.chars().count() as u64))
}

/// The log format both the import and the push read: a `\x01` marks the start of a commit.
pub const LOG_FORMAT: &str = "--format=%x01%H%x1f%an <%ae> %ad%x1f%cn <%ce> %cd%x1f%B";

pub fn parse_raw(status_token: &str, path: String) -> Option<Raw> {
    let t = status_token.trim_start_matches('\n');
    let t = t.strip_prefix(':')?;
    let mut f = t.split(' ');
    let old_mode = f.next()?.to_string();
    let new_mode = f.next()?.to_string();
    let _old_sha = f.next()?;
    let new_sha = f.next()?.to_string();
    let status = f.next()?.bytes().next()?;
    Some(Raw {
        old_mode,
        new_mode,
        new_sha,
        status,
        path,
    })
}

/// The next NUL-ended token. At most [`MAX_TOKEN_BYTES`] are held; the rest is read past, and the
/// second value is then the characters the whole token had.
fn read_token(r: &mut impl BufRead, buf: &mut Vec<u8>) -> Result<Option<(String, Option<u64>)>> {
    buf.clear();
    let n = r
        .by_ref()
        .take(MAX_TOKEN_BYTES as u64 + 1)
        .read_until(0, buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&0) {
        buf.pop();
    } else if buf.len() > MAX_TOKEN_BYTES {
        // Characters are the bytes that do not continue one.
        let count = |b: &[u8]| b.iter().filter(|b| (**b & 0xc0) != 0x80).count() as u64;
        let mut chars = count(buf);
        loop {
            let chunk = r.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            let end = chunk.iter().position(|b| *b == 0);
            chars += count(&chunk[..end.unwrap_or(chunk.len())]);
            let used = end.map_or(chunk.len(), |i| i + 1);
            r.consume(used);
            if end.is_some() {
                break;
            }
        }
        buf.truncate(MAX_TOKEN_BYTES);
        // Not in the middle of a character.
        if let Err(e) = std::str::from_utf8(buf)
            && e.error_len().is_none()
        {
            buf.truncate(e.valid_up_to());
        }
        let kept = String::from_utf8_lossy(buf).into_owned();
        return Ok(Some((kept, Some(chars))));
    }
    Ok(Some((String::from_utf8_lossy(buf).into_owned(), None)))
}

/// The token after the change line `change`: its path, which is never cut. No more than
/// [`MAX_PATH_BYTES`] of it are read before it is refused; a path that is not being deleted is also
/// held to the limits of each name and of depth.
fn read_path(r: &mut impl BufRead, buf: &mut Vec<u8>, change: &str, what: &str) -> Result<String> {
    buf.clear();
    let n = r
        .by_ref()
        .take(MAX_PATH_BYTES as u64 + 1)
        .read_until(0, buf)?;
    if n == 0 {
        return Err(git_err(
            what,
            &tr!(es: "ruta que falta en la salida de git", en: "a path is missing from the output of git"),
        ));
    }
    if buf.last() == Some(&0) {
        buf.pop();
    }
    let path = String::from_utf8_lossy(buf).into_owned();
    let deletion = change.split(' ').nth(4).is_some_and(|s| s.starts_with('D'));
    if path.len() > MAX_PATH_BYTES || !deletion {
        check_path_bounds(&path)?;
    }
    Ok(path)
}

/// The header of a commit; `length` is set when its token was cut.
fn commit_header(token: &str, length: Option<u64>) -> Result<Header> {
    let Some(chars) = length else {
        return parse_header(token);
    };
    let mut header = parse_header(token).map_err(|_| {
        JigError::invalid(tr!(es: "la cabecera de una confirmación (autor y confirmador) pasa de {MAX_TOKEN_BYTES} bytes", en: "the header of a commit (author and committer) is over {MAX_TOKEN_BYTES} bytes"
        ))
    })?;
    // What was before the message is not part of its length.
    let before = token.chars().count() - header.message.chars().count();
    header.message_length = Some(chars.saturating_sub(before as u64));
    Ok(header)
}

/// [`commit_header`] with its identities cut.
fn bounded_header(token: &str, length: Option<u64>) -> Result<Header> {
    let mut header = commit_header(token, length)?;
    (header.author, header.author_length) = cut_identity(std::mem::take(&mut header.author));
    (header.committer, header.committer_length) =
        cut_identity(std::mem::take(&mut header.committer));
    Ok(header)
}

/// Keeps `raw` unless the commit already changes `max` entries or too many bytes of paths.
fn push_capped(changes: &mut Vec<Raw>, raw: Raw, max: usize, path_bytes: &mut usize) -> Result<()> {
    let max = max.min(MAX_COMMIT_FILES);
    *path_bytes += raw.path.len();
    if changes.len() >= max || *path_bytes > MAX_COMMIT_PATH_BYTES {
        return Err(JigError::invalid(tr!(es: "una confirmación cambia más de {max} entradas, o {MAX_COMMIT_PATH_BYTES} bytes de rutas ([intake] entries_per_commit de jigd.toml)", en: "a commit changes more than {max} entries, or {MAX_COMMIT_PATH_BYTES} bytes of paths ([intake] entries_per_commit in jigd.toml)"
        ))
        .with_details(serde_json::json!({"reason": "too_many_entries", "max": max})));
    }
    changes.push(raw);
    Ok(())
}

/// The changes of a `git diff-tree -z` output, read as it comes and capped like those of one commit
/// of [`stream_commits`].
pub fn read_raws(stdout: impl Read, max_changes: usize) -> Result<Vec<Raw>> {
    let mut r = BufReader::with_capacity(1 << 16, stdout);
    let mut buf = Vec::new();
    let mut all = Vec::new();
    let mut path_bytes = 0;
    while let Some((token, _)) = read_token(&mut r, &mut buf)? {
        if token.trim_start_matches('\n').starts_with(':') {
            let path = read_path(&mut r, &mut buf, &token, "diff-tree")?;
            if let Some(raw) = parse_raw(&token, path) {
                push_capped(&mut all, raw, max_changes, &mut path_bytes)?;
            }
        }
    }
    Ok(all)
}

/// Streams `(header, changes)` of every commit of a `git log -z --raw` (or `git diff-tree -z`)
/// output, calling `each` as soon as one is complete.
pub fn stream_commits(
    stdout: impl Read,
    max_changes: usize,
    mut each: impl FnMut(Header, Vec<Raw>) -> Result<()>,
) -> Result<()> {
    let mut r = BufReader::with_capacity(1 << 20, stdout);
    let mut buf = Vec::new();
    let mut current: Option<(Header, Vec<Raw>)> = None;
    let mut path_bytes = 0;
    while let Some((token, length)) = read_token(&mut r, &mut buf)? {
        if token.starts_with('\u{1}') {
            if let Some((h, c)) = current.take() {
                each(h, c)?;
            }
            current = Some((bounded_header(&token, length)?, Vec::new()));
            path_bytes = 0;
        } else if token.trim_start_matches('\n').starts_with(':') {
            // A refusal names the commit.
            let sha = current.as_ref().map_or("", |(h, _)| h.sha.as_str());
            let short = sha[..12.min(sha.len())].to_string();
            let named = |mut e: JigError| {
                e.message =
                    tr!(es: "confirmación {short}: {}", en: "commit {short}: {}", e.message);
                e
            };
            let path = read_path(&mut r, &mut buf, &token, "log").map_err(named)?;
            if let (Some((_, changes)), Some(raw)) = (current.as_mut(), parse_raw(&token, path)) {
                push_capped(changes, raw, max_changes, &mut path_bytes).map_err(named)?;
            }
        }
    }
    if let Some((h, c)) = current.take() {
        each(h, c)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(message: &str) -> Vec<u8> {
        format!("\u{1}abc\u{1f}A <a> 0 +0000\u{1f}A <a> 0 +0000\u{1f}{message}\0").into_bytes()
    }

    #[test]
    fn a_message_over_the_token_cap_is_cut_and_its_length_kept() {
        let long = "é".repeat(MAX_TOKEN_BYTES);
        let mut out = commit(&long);
        out.extend(commit("short"));
        let mut seen = Vec::new();
        stream_commits(out.as_slice(), 10, |h, _| {
            seen.push((h.message, h.message_length));
            Ok(())
        })
        .unwrap();
        assert!(seen[0].0.len() <= MAX_TOKEN_BYTES);
        assert!(long.starts_with(&seen[0].0));
        assert_eq!(seen[0].1, Some(MAX_TOKEN_BYTES as u64));
        // The next commit is read from where it starts.
        assert_eq!(seen[1], ("short".to_string(), None));
    }

    #[test]
    fn a_path_over_the_token_cap_is_refused() {
        let mut out = b":000000 100644 0 1 A\0".to_vec();
        out.extend(vec![b'p'; MAX_TOKEN_BYTES + 1]);
        out.push(0);
        assert!(read_raws(out.as_slice(), 10).is_err());
    }

    fn change(mode: &str, path: &str) -> Vec<u8> {
        format!(":000000 {mode} 0 1 A\0{path}\0").into_bytes()
    }

    #[test]
    fn a_path_over_its_bounds_is_refused_as_it_is_read() {
        let deep = vec!["d"; 129].join("/");
        for path in ["p".repeat(MAX_PATH_BYTES + 1), "n".repeat(256), deep] {
            let e = read_raws(change("100644", &path).as_slice(), 10).unwrap_err();
            assert_eq!(e.details["reason"], "path_too_long", "{e:?}");
        }
        // What history already holds can still be deleted.
        let mut out = b":100644 000000 1 0 D\0".to_vec();
        out.extend(vec![b'n'; 256]);
        out.push(0);
        assert_eq!(read_raws(out.as_slice(), 10).unwrap().len(), 1);
    }

    #[test]
    fn the_changes_of_a_commit_are_capped_as_they_are_read() {
        let mut out = commit("m");
        for i in 0..3 {
            out.extend(change("100644", &format!("f{i}")));
        }
        let e = stream_commits(out.as_slice(), 2, |_, _| Ok(())).unwrap_err();
        assert_eq!(e.details["reason"], "too_many_entries", "{e:?}");
        assert!(e.message.starts_with("confirmación abc"), "{e:?}");
    }

    #[test]
    fn an_identity_over_its_limits_is_cut_and_keeps_its_date() {
        let name = "n".repeat(IDENT_NAME_MAX + 1);
        let out = format!("\u{1}abc\u{1f}{name} <a@b> 7 +0000\u{1f}A <a> 7 +0000\u{1f}m\0");
        stream_commits(out.as_bytes(), 1, |h, _| {
            let kept = format!("{} <a@b> 7 +0000", "n".repeat(IDENT_NAME_MAX));
            assert_eq!(h.author, kept);
            assert!(h.author_length.is_some());
            assert_eq!(h.committer_length, None);
            Ok(())
        })
        .unwrap();
    }
}
