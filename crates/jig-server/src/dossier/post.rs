//! Notes added after a change entered (contract F6 §2.4): an append-only log, `u32 len | u32 crc32 | JSON`
//! per entry, like the trunk log. Nothing here rewrites a change; a concern is closed by a later entry.

// lang:file

use jig_types::{msg, tr};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use jig_types::JigError;
use serde::{Deserialize, Serialize};

use crate::caller::Person;
use crate::util::{Result, lock, now_ms};

/// The longest text of one note.
pub const NOTE_MAX_BYTES: usize = 64 * 1024;
/// The kinds a note can have.
pub const KINDS: [&str; 3] = ["info", "review-ok", "review-concern"];

/// One note about a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// `N1`, `N2`, ... in order of arrival.
    pub id: String,
    /// The change it is about.
    pub tx: u64,
    /// `info`, `review-ok` or `review-concern`.
    pub kind: String,
    /// Who wrote it (the agent name the caller gave).
    pub agent: String,
    /// The verified person behind the note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<Person>,
    /// Time, milliseconds since the Unix epoch.
    pub time_unix_ms: u64,
    /// The text (untrusted: an agent wrote it).
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Entry {
    Note(Note),
    Resolve {
        id: String,
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        person: Option<Person>,
        time_unix_ms: u64,
    },
}

/// Who closed a concern, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closing {
    /// The agent that closed it.
    pub agent: String,
    /// The person behind the closing, as in [`Note::person`].
    pub person: Option<Person>,
    /// Time, milliseconds since the Unix epoch.
    pub time_unix_ms: u64,
}

#[derive(Debug, Default)]
struct State {
    loaded: bool,
    notes: Vec<Note>,
    /// Concern id -> who closed it.
    closed: BTreeMap<String, Closing>,
}

/// The post-notes log of one project.
#[derive(Debug)]
pub struct PostNotes {
    path: PathBuf,
    state: Mutex<State>,
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

impl PostNotes {
    /// The log at `<store dir>/dossier/postnotes.log` (created on the first note).
    pub fn new(store_dir: &std::path::Path) -> PostNotes {
        PostNotes {
            path: store_dir.join("dossier").join("postnotes.log"),
            state: Mutex::new(State::default()),
        }
    }

    fn load(&self, st: &mut State) -> Result<()> {
        if st.loaded {
            return Ok(());
        }
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let mut pos = 0usize;
        while pos + 8 <= bytes.len() {
            let len =
                u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                    as usize;
            let crc = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]);
            let end = pos + 8 + len;
            if len == 0 || end > bytes.len() || crc32fast::hash(&bytes[pos + 8..end]) != crc {
                break;
            }
            let Ok(entry) = serde_json::from_slice::<Entry>(&bytes[pos + 8..end]) else {
                break;
            };
            match entry {
                Entry::Note(n) => st.notes.push(n),
                Entry::Resolve {
                    id,
                    agent,
                    person,
                    time_unix_ms,
                } => {
                    let closing = Closing {
                        agent,
                        person,
                        time_unix_ms,
                    };
                    st.closed.insert(id, closing);
                }
            }
            pos = end;
        }
        if pos < bytes.len() {
            // A cut-short or damaged tail: keep its bytes aside (never lose them) and go on with the good prefix.
            let aside = self.path.with_extension(format!("damaged-{}", now_ms()));
            std::fs::write(&aside, &bytes[pos..])?;
            let f = std::fs::OpenOptions::new().write(true).open(&self.path)?;
            f.set_len(pos as u64)?;
            jig_fs::full_fsync(&f)?;
        }
        st.loaded = true;
        Ok(())
    }

    fn append(&self, entry: &Entry) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let payload = serde_json::to_vec(entry)?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let end = f.metadata()?.len();
        let written = f
            .write_all(&frame(&payload))
            .and_then(|()| jig_fs::full_fsync(&f));
        if let Err(e) = written {
            // Half a note left here would hide every one written after it.
            let _ = f.set_len(end);
            return Err(e.into());
        }
        Ok(())
    }

    /// Adds a note about `tx`; returns it.
    pub fn add(
        &self,
        tx: u64,
        kind: &str,
        agent: &str,
        person: Option<&Person>,
        text: &str,
    ) -> Result<Note> {
        if !KINDS.contains(&kind) {
            return Err(JigError::invalid(tr!(
                    es: "tipo de nota desconocido: {kind} (usa info, review-ok o review-concern)",
                    en: "unknown note kind: {kind} (use info, review-ok or review-concern)"
            )));
        }
        let text = text.trim();
        if text.is_empty() {
            return Err(JigError::invalid(
                msg!(es: "la nota no puede estar vacía", en: "the note cannot be empty").get(),
            ));
        }
        if text.len() > NOTE_MAX_BYTES {
            return Err(JigError::invalid(tr!(
                    es: "la nota pesa {} bytes; el tope es {NOTE_MAX_BYTES}",
                    en: "the note is {} bytes; the limit is {NOTE_MAX_BYTES}",
                text.len()
            )));
        }
        let mut st = lock(&self.state);
        self.load(&mut st)?;
        let note = Note {
            id: format!("N{}", st.notes.len() + 1),
            tx,
            kind: kind.to_string(),
            agent: agent.to_string(),
            person: person.cloned(),
            time_unix_ms: now_ms(),
            text: text.to_string(),
        };
        self.append(&Entry::Note(note.clone()))?;
        st.notes.push(note.clone());
        Ok(note)
    }

    /// Closes the concern `id`. `Ok(false)` when it was already closed.
    pub fn resolve(&self, id: &str, agent: &str, person: Option<&Person>) -> Result<(Note, bool)> {
        let mut st = lock(&self.state);
        self.load(&mut st)?;
        let note = st
            .notes
            .iter()
            .find(|n| n.id == id)
            .cloned()
            .ok_or_else(|| {
                JigError::not_found(
                    tr!(es: "la nota {id} no existe", en: "note {id} does not exist"),
                )
            })?;
        if note.kind != "review-concern" {
            return Err(JigError::invalid(tr!(
                    es: "{id} no es una review-concern; solo esas se cierran",
                    en: "{id} is not a review-concern; only those can be closed"
            )));
        }
        if st.closed.contains_key(id) {
            return Ok((note, false));
        }
        let closing = Closing {
            agent: agent.to_string(),
            person: person.cloned(),
            time_unix_ms: now_ms(),
        };
        self.append(&Entry::Resolve {
            id: id.to_string(),
            agent: closing.agent.clone(),
            person: closing.person.clone(),
            time_unix_ms: closing.time_unix_ms,
        })?;
        st.closed.insert(id.to_string(), closing);
        Ok((note, true))
    }

    /// Every note about `tx`, oldest first, with who closed it when it is a closed concern.
    pub fn for_tx(&self, tx: u64) -> Result<Vec<(Note, Option<Closing>)>> {
        let mut st = lock(&self.state);
        self.load(&mut st)?;
        Ok(st
            .notes
            .iter()
            .filter(|n| n.tx == tx)
            .map(|n| (n.clone(), st.closed.get(&n.id).cloned()))
            .collect())
    }

    /// The concerns nobody closed yet, oldest first.
    pub fn open_concerns(&self) -> Result<Vec<Note>> {
        let mut st = lock(&self.state);
        self.load(&mut st)?;
        Ok(st
            .notes
            .iter()
            .filter(|n| n.kind == "review-concern" && !st.closed.contains_key(&n.id))
            .cloned()
            .collect())
    }

    /// How many notes there are about each change that has any.
    pub fn counts(&self) -> Result<BTreeMap<u64, usize>> {
        let mut st = lock(&self.state);
        self.load(&mut st)?;
        let mut out = BTreeMap::new();
        for n in &st.notes {
            *out.entry(n.tx).or_insert(0) += 1;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_concerns_and_resolution_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let log = PostNotes::new(dir.path());
        let a = log
            .add(
                3,
                "review-concern",
                "revisor",
                Some(&person("ana")),
                "falta una prueba",
            )
            .unwrap();
        let b = log.add(3, "review-ok", "otro", None, "bien").unwrap();
        assert_eq!((a.id.as_str(), b.id.as_str()), ("N1", "N2"));
        assert_eq!(log.open_concerns().unwrap().len(), 1);
        assert!(log.resolve("N1", "autor", Some(&person("eva"))).unwrap().1);
        assert!(
            !log.resolve("N1", "autor", None).unwrap().1,
            "closing twice is a no-op"
        );
        assert!(
            log.resolve("N2", "autor", None).is_err(),
            "only concerns close"
        );
        assert!(log.resolve("N9", "autor", None).is_err());
        let again = PostNotes::new(dir.path());
        assert!(again.open_concerns().unwrap().is_empty());
        let notes = again.for_tx(3).unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].0.person, Some(person("ana")));
        assert_eq!(notes[1].0.person, None);
        let closing = notes[0].1.as_ref().unwrap();
        assert_eq!(closing.agent, "autor");
        assert_eq!(closing.person, Some(person("eva")));
        assert_eq!(again.add(4, "info", "x", None, "t").unwrap().id, "N3");
    }

    fn person(id: &str) -> Person {
        Person {
            issuer: Some("https://t.test".into()),
            id: id.into(),
            name: id.into(),
            act: None,
        }
    }

    #[test]
    fn entries_written_without_a_person_are_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dossier").join("postnotes.log");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let note = br#"{"type":"note","id":"N1","tx":2,"kind":"review-concern","agent":"a","time_unix_ms":5,"text":"x"}"#;
        let resolve = br#"{"type":"resolve","id":"N1","agent":"b","time_unix_ms":6}"#;
        std::fs::write(&path, [frame(note), frame(resolve)].concat()).unwrap();
        let notes = PostNotes::new(dir.path()).for_tx(2).unwrap();
        assert_eq!(notes[0].0.person, None);
        assert_eq!(notes[0].1.as_ref().unwrap().person, None);
    }

    #[test]
    fn a_cut_tail_is_set_aside_and_the_good_prefix_stays() {
        let dir = tempfile::tempdir().unwrap();
        let log = PostNotes::new(dir.path());
        log.add(1, "info", "a", None, "uno").unwrap();
        log.add(1, "info", "a", None, "dos").unwrap();
        let path = dir.path().join("dossier").join("postnotes.log");
        let full = std::fs::read(&path).unwrap();
        for cut in 1..8 {
            std::fs::write(&path, &full[..full.len() - cut]).unwrap();
            let reopened = PostNotes::new(dir.path());
            assert_eq!(reopened.for_tx(1).unwrap().len(), 1, "cut of {cut} bytes");
            assert_eq!(reopened.add(1, "info", "a", None, "tres").unwrap().id, "N2");
            std::fs::write(&path, &full).unwrap();
        }
    }

    #[test]
    fn empty_oversized_and_unknown_kind_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let log = PostNotes::new(dir.path());
        assert!(log.add(1, "info", "a", None, "  ").is_err());
        assert!(log.add(1, "bogus", "a", None, "x").is_err());
        assert!(
            log.add(1, "info", "a", None, &"x".repeat(NOTE_MAX_BYTES + 1))
                .is_err()
        );
    }
}
