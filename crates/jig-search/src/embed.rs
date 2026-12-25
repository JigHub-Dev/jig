//! The embedder trait and the deterministic one that needs no model.

use std::collections::HashMap;

use crate::Result;

/// What a text is for; some models embed queries and passages differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The question an agent asks.
    Query,
    /// A chunk of code or a change card.
    Passage,
}

/// Turns texts into L2-normalized vectors of a fixed dimension.
pub trait Embedder: Send + Sync {
    /// Stable identity of the vectors: it changes whenever the vectors a text gets would change
    /// (another model, another dimension, another algorithm). An index built with another id is not used.
    fn id(&self) -> String;
    /// Length of every vector.
    fn dim(&self) -> usize;
    /// `true` when the vectors capture meaning (a model); `false` for the lexical fallback.
    fn is_semantic(&self) -> bool;
    /// One vector per text, in order.
    fn embed(&self, texts: &[String], role: Role) -> Result<Vec<Vec<f32>>>;
}

/// Hashed bag of words, sub-words and character trigrams, signed and normalized. Deterministic across
/// machines and runs, needs no model and no network: the lexical fallback and the embedder of the tests.
#[derive(Debug, Clone)]
pub struct HashEmbedder {
    dim: usize,
}

/// Default dimension of [`HashEmbedder`].
pub const HASH_DIM: usize = 256;

impl Default for HashEmbedder {
    fn default() -> Self {
        HashEmbedder { dim: HASH_DIM }
    }
}

impl HashEmbedder {
    /// An embedder of `dim` dimensions (at least 16).
    pub fn new(dim: usize) -> HashEmbedder {
        HashEmbedder { dim: dim.max(16) }
    }

    /// The vector of one text.
    pub fn vector(&self, text: &str) -> Vec<f32> {
        let mut features: HashMap<u64, (f32, u32)> = HashMap::new();
        let mut add = |hash: u64, weight: f32| {
            let e = features.entry(hash).or_insert((weight, 0));
            e.1 += 1;
        };
        // Reused by every word: building an index goes through millions of them, and an allocator
        // that gives memory back at once makes each allocation dearer.
        let (mut whole, mut piece) = (String::new(), String::new());
        let (mut chars, mut parts) = (Vec::new(), Vec::new());
        for run in words(text) {
            split_camel(run, &mut parts);
            fold_into(run, &mut whole);
            let length = whole.chars().count();
            let stop = is_stopword(&whole);
            if length >= 2 && !stop {
                add(fnv(0, whole.as_bytes()), 1.0);
            }
            if parts.len() > 1 {
                for part in &parts {
                    fold_into(part, &mut piece);
                    if piece.chars().count() >= 2 && !is_stopword(&piece) {
                        add(fnv(0, piece.as_bytes()), 0.6);
                    }
                }
            }
            if (4..=24).contains(&length) && !stop {
                chars.clear();
                chars.push('^');
                chars.extend(whole.chars());
                chars.push('$');
                for tri in chars.windows(3) {
                    let mut bytes = [0u8; 12];
                    let mut len = 0;
                    for c in tri {
                        len += c.encode_utf8(&mut bytes[len..]).len();
                    }
                    add(fnv(1, &bytes[..len]), 0.25);
                }
            }
        }
        let mut v = vec![0f32; self.dim];
        for (hash, (weight, count)) in features {
            let idx = (hash % self.dim as u64) as usize;
            let sign = if (hash >> 40) & 1 == 0 { 1.0 } else { -1.0 };
            v[idx] += sign * weight * (1.0 + (count as f32).ln());
        }
        normalize(&mut v);
        v
    }
}

impl Embedder for HashEmbedder {
    fn id(&self) -> String {
        format!("hash-v1-{}", self.dim)
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn is_semantic(&self) -> bool {
        false
    }

    fn embed(&self, texts: &[String], _role: Role) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.vector(t)).collect())
    }
}

/// Scales `v` to unit length (a zero vector stays zero).
pub(crate) fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v {
            *x /= norm;
        }
    }
}

/// FNV-1a over `bytes`, seeded by a namespace byte so a word and a trigram never share a feature.
fn fnv(space: u8, bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ u64::from(space);
    h = h.wrapping_mul(0x0100_0000_01b3);
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    // One more round so the low bits (the index) and the sign bit depend on every byte.
    h ^= h >> 29;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^ (h >> 32)
}

/// Runs of letters and digits.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

/// `parseHttpRequest` -> `parse`, `Http`, `Request`; `HTTPServer` -> `HTTP`, `Server`.
fn split_camel<'a>(word: &'a str, parts: &mut Vec<&'a str>) {
    parts.clear();
    let (mut from, mut before) = (0, None::<char>);
    let mut chars = word.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        let boundary = before.is_some_and(|b| {
            (c.is_uppercase() && b.is_lowercase())
                || (c.is_uppercase() && b.is_uppercase() && next.is_some_and(|n| n.is_lowercase()))
                || (c.is_ascii_digit() != b.is_ascii_digit())
        });
        if boundary {
            parts.push(&word[from..at]);
            from = at;
        }
        before = Some(c);
    }
    if from < word.len() {
        parts.push(&word[from..]);
    }
}

/// Lowercase with the Spanish accents removed, so `calcúlo` and `calculo` meet.
fn fold_into(word: &str, out: &mut String) {
    out.clear();
    out.extend(
        word.chars()
            .flat_map(char::to_lowercase)
            .map(|c| match c {
                'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => 'a',
                'é' | 'è' | 'ë' | 'ê' => 'e',
                'í' | 'ì' | 'ï' | 'î' => 'i',
                'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
                'ú' | 'ù' | 'ü' | 'û' => 'u',
                'ñ' => 'n',
                'ç' => 'c',
                other => other,
            }),
    );
}

fn is_stopword(w: &str) -> bool {
    const STOP: &[&str] = &[
        "de", "la", "el", "en", "y", "a", "los", "las", "un", "una", "que", "se", "por", "con",
        "para", "del", "al", "es", "lo", "como", "mas", "su", "sus", "o", "no", "si", "donde",
        "cual", "cuales", "quien", "cuando", "esta", "este", "the", "of", "and", "to", "in", "is",
        "it", "for", "on", "with", "as", "an", "at", "by", "or", "be", "are", "was", "this",
        "that", "from", "where", "what", "which", "who", "how", "when", "does", "do",
    ];
    STOP.contains(&w)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dot(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }

    #[test]
    fn vectors_are_deterministic_and_unit_length() {
        let e = HashEmbedder::default();
        let a = e.vector("fn client_ip(req: &Request) -> IpAddr");
        let b = e.vector("fn client_ip(req: &Request) -> IpAddr");
        assert_eq!(a, b);
        assert_eq!(a.len(), HASH_DIM);
        assert!((dot(&a, &a) - 1.0).abs() < 1e-4);
        assert_eq!(e.id(), "hash-v1-256");
    }

    #[test]
    fn related_texts_score_higher_than_unrelated_ones() {
        let e = HashEmbedder::default();
        let q = e.vector("¿dónde se calcula la IP del cliente?");
        let near = e.vector("fn calcula_ip_cliente(req) { forwarded for header client ip }");
        let far = e.vector("struct Invoice { total_cents: i64, due_date: Date }");
        assert!(dot(&q, &near) > dot(&q, &far) + 0.05);
    }

    #[test]
    fn camel_case_accents_and_plurals_meet() {
        let e = HashEmbedder::default();
        let a = e.vector("parseHttpRequest");
        let b = e.vector("parse http request");
        assert!(dot(&a, &b) > 0.6, "{}", dot(&a, &b));
        let c = e.vector("calculó");
        let d = e.vector("calculo");
        assert!(dot(&c, &d) > 0.99);
    }

    /// The vectors are stored: the same text must keep getting the same one under this id.
    #[test]
    fn the_features_of_a_text_are_those_the_stored_vectors_were_made_from() {
        let e = HashEmbedder::default();
        // Words, camel case, digits, accents, a stop word and characters of several bytes.
        let got = e.vector("parseHTTPServer2 calculó de ñandú x ÉTÉ");
        let mut want = vec![0f32; HASH_DIM];
        let mut add = |space: u8, feature: &str, weight: f32| {
            let hash = fnv(space, feature.as_bytes());
            let sign = if (hash >> 40) & 1 == 0 { 1.0 } else { -1.0 };
            want[(hash % HASH_DIM as u64) as usize] += sign * weight;
        };
        for word in ["parsehttpserver2", "calculo", "nandu", "ete"] {
            add(0, word, 1.0);
            if word.chars().count() < 4 {
                continue;
            }
            let padded: Vec<char> = format!("^{word}$").chars().collect();
            for tri in padded.windows(3) {
                add(1, &tri.iter().collect::<String>(), 0.25);
            }
        }
        for part in ["parse", "http", "server"] {
            add(0, part, 0.6);
        }
        normalize(&mut want);
        for (got, want) in got.iter().zip(&want) {
            assert!((got - want).abs() < 1e-6, "{got} {want}");
        }
    }

    #[test]
    fn empty_text_is_a_zero_vector() {
        let v = HashEmbedder::default().vector("   ¿? ");
        assert!(v.iter().all(|x| *x == 0.0));
    }
}
