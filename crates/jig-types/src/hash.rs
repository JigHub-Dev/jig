use std::fmt;
use std::str::FromStr;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

use crate::error::JigError;

/// BLAKE3 digest of some content; hexadecimal in text and JSON.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash(pub [u8; 32]);

impl Hash {
    /// Hashes `bytes` with BLAKE3.
    pub fn of(bytes: &[u8]) -> Hash {
        Hash(*blake3::hash(bytes).as_bytes())
    }

    /// Hashes all `reader` gives, a piece at a time.
    pub fn of_reader(reader: impl std::io::Read) -> std::io::Result<Hash> {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(reader)?;
        Ok(Hash(*hasher.finalize().as_bytes()))
    }

    /// The 64-character lowercase hexadecimal form.
    pub fn to_hex(&self) -> String {
        self.hex_digits().iter().map(|b| *b as char).collect()
    }

    /// The bytes of [`Hash::to_hex`].
    pub(crate) fn hex_digits(&self) -> [u8; 64] {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0; 64];
        for (pair, b) in out.as_chunks_mut::<2>().0.iter_mut().zip(self.0) {
            pair[0] = DIGITS[(b >> 4) as usize];
            pair[1] = DIGITS[(b & 15) as usize];
        }
        out
    }

    /// Parses exactly 64 hexadecimal characters (either case).
    pub fn from_hex(s: &str) -> Result<Hash, JigError> {
        let bytes = s.as_bytes();
        if bytes.len() != 64 {
            return Err(JigError::invalid(format!(
                "hash must have 64 hex digits, got {}",
                bytes.len()
            )));
        }
        let mut out = [0u8; 32];
        // Every entry of every tree read passes here: no `Result` for each digit.
        let mut bad = 0u8;
        for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let (hi, lo) = (NIBBLES[pair[0] as usize], NIBBLES[pair[1] as usize]);
            bad |= hi | lo;
            out[i] = (hi << 4) | lo;
        }
        match bad < 16 {
            true => Ok(Hash(out)),
            false => Err(JigError::invalid("hash contains a non-hex character")),
        }
    }
}

/// The value of each hex digit; `0xff` for what is none.
const NIBBLES: [u8; 256] = {
    let mut table = [0xff; 256];
    let mut i = 0;
    while i < 16 {
        table[b"0123456789abcdef"[i] as usize] = i as u8;
        table[b"0123456789ABCDEF"[i] as usize] = i as u8;
        i += 1;
    }
    table
};

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({})", self.to_hex())
    }
}

impl FromStr for Hash {
    type Err = JigError;
    fn from_str(s: &str) -> Result<Hash, JigError> {
        Hash::from_hex(s)
    }
}

impl Serialize for Hash {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Hash {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Hash, D::Error> {
        struct Hex;
        impl de::Visitor<'_> for Hex {
            type Value = Hash;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Hash, E> {
                Hash::from_hex(s).map_err(|e| E::custom(e.message))
            }
        }
        d.deserialize_str(Hex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let h = Hash::of(b"hello");
        assert_eq!(Hash::from_hex(&h.to_hex()).unwrap(), h);
        assert_eq!(h.to_hex().len(), 64);
        assert_eq!(h.to_string(), h.to_hex());
        assert_eq!(Hash::from_hex(&h.to_hex().to_uppercase()).unwrap(), h);
    }

    #[test]
    fn known_vector() {
        assert_eq!(
            Hash::of(b"").to_hex(),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
    }

    #[test]
    fn rejects_bad_input() {
        assert!(Hash::from_hex("abc").is_err());
        assert!(Hash::from_hex(&"g".repeat(64)).is_err());
        assert!(Hash::from_hex(&"a".repeat(65)).is_err());
    }

    #[test]
    fn json_is_a_hex_string() {
        let h = Hash::of(b"x");
        let s = serde_json::to_string(&h).unwrap();
        assert_eq!(s, format!("\"{}\"", h.to_hex()));
        assert_eq!(serde_json::from_str::<Hash>(&s).unwrap(), h);
        assert!(serde_json::from_str::<Hash>("\"zz\"").is_err());
    }
}
