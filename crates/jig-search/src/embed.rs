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
        for run in words(text) {
            let parts = split_camel(&run);
            let whole = fold(&run);
            if whole.chars().count() >= 2 && !is_stopword(&whole) {
                add(fnv(0, &whole), 1.0);
            }
            if parts.len() > 1 {
                for part in &parts {
                    let part = fold(part);
                    if part.chars().count() >= 2 && !is_stopword(&part) {
                        add(fnv(0, &part), 0.6);
                    }
                }
            }
            let chars: Vec<char> = whole.chars().collect();
            if (4..=24).contains(&chars.len()) && !is_stopword(&whole) {
                let padded: Vec<char> = std::iter::once('^')
                    .chain(chars.iter().copied())
                    .chain(std::iter::once('$'))
                    .collect();
                for tri in padded.windows(3) {
                    let s: String = tri.iter().collect();
                    add(fnv(1, &s), 0.25);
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

/// FNV-1a over `s`, seeded by a namespace byte so a word and a trigram never share a feature.
fn fnv(space: u8, s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ u64::from(space);
    h = h.wrapping_mul(0x0100_0000_01b3);
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    // One more round so the low bits (the index) and the sign bit depend on every byte.
    h ^= h >> 29;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^ (h >> 32)
}

/// Runs of letters and digits.
fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
}

/// `parseHttpRequest` -> `parse`, `Http`, `Request`; `HTTPServer` -> `HTTP`, `Server`.
fn split_camel(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    let mut parts = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let boundary = i > 0
            && ((c.is_uppercase() && chars[i - 1].is_lowercase())
                || (c.is_uppercase()
                    && chars[i - 1].is_uppercase()
                    && chars.get(i + 1).is_some_and(|n| n.is_lowercase()))
                || (c.is_ascii_digit() != chars[i - 1].is_ascii_digit()));
        if boundary && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

/// Lowercase with the Spanish accents removed, so `calcúlo` and `calculo` meet.
fn fold(word: &str) -> String {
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
        })
        .collect()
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

    #[test]
    fn empty_text_is_a_zero_vector() {
        let v = HashEmbedder::default().vector("   ¿? ");
        assert!(v.iter().all(|x| *x == 0.0));
    }
}
