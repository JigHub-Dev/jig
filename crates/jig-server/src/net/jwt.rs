//! JSON Web Tokens and keys: the algorithm table, JWK parsing, thumbprints and signature checks.
//!
//! The list of accepted algorithms is configuration, not code: each issuer names its own, every name is
//! looked up in [`Alg::from_name`] (a table of full identifiers, RFC 9864 for `Ed25519`), and a name with
//! no verifier compiled in stops the server at start. `none` is not in the table, so it can never be
//! listed. Signatures are checked with `ring` (no OpenSSL).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::digest;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, ED25519, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey,
    VerificationAlgorithm,
};
use serde_json::Value;

/// A refusal; the text is for the server's log and is never sent to the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Denied(pub String, pub Option<Busy>);

/// A refusal for a cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Busy {
    /// When to come back.
    pub after_s: u64,
    /// Whether this one goes to the record.
    pub record: bool,
}

impl Denied {
    pub(crate) fn new(reason: impl Into<String>) -> Denied {
        Denied(reason.into(), None)
    }

    /// Not a bad credential: a cap, to come back after `after_s` seconds.
    pub(crate) fn busy(reason: impl Into<String>, after_s: u64, record: bool) -> Denied {
        Denied(reason.into(), Some(Busy { after_s, record }))
    }
}

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) type Check<T> = std::result::Result<T, Denied>;

/// Kind of key a JWK holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyKind {
    /// `OKP` with curve `Ed25519`.
    Okp,
    /// `EC` with curve `P-256`.
    Ec,
    /// `RSA`.
    Rsa,
}

/// A signature algorithm that has a verifier compiled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alg {
    /// RFC 9864 fully specified Ed25519.
    Ed25519,
    /// The ambiguous `EdDSA` of RFC 8037, restricted to the Ed25519 curve (external issuers only).
    EdDsa,
    Es256,
    Rs256,
}

impl Alg {
    /// The table of algorithm identifiers. `None` for anything not compiled in (`none`, `ML-DSA-65`, `HS256`…).
    pub(crate) fn from_name(name: &str) -> Option<Alg> {
        match name {
            "Ed25519" => Some(Alg::Ed25519),
            "EdDSA" => Some(Alg::EdDsa),
            "ES256" => Some(Alg::Es256),
            "RS256" => Some(Alg::Rs256),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Alg::Ed25519 => "Ed25519",
            Alg::EdDsa => "EdDSA",
            Alg::Es256 => "ES256",
            Alg::Rs256 => "RS256",
        }
    }

    pub(crate) fn key_kind(self) -> KeyKind {
        match self {
            Alg::Ed25519 | Alg::EdDsa => KeyKind::Okp,
            Alg::Es256 => KeyKind::Ec,
            Alg::Rs256 => KeyKind::Rsa,
        }
    }

    fn verifier(self) -> &'static dyn VerificationAlgorithm {
        match self {
            Alg::Ed25519 | Alg::EdDsa => &ED25519,
            Alg::Es256 => &ECDSA_P256_SHA256_FIXED,
            Alg::Rs256 => &RSA_PKCS1_2048_8192_SHA256,
        }
    }
}

pub(crate) fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn unb64(text: &str) -> Check<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(text.as_bytes())
        .map_err(|_| Denied::new("base64url inválido"))
}

pub(crate) fn sha256(data: &[u8]) -> Vec<u8> {
    digest::digest(&digest::SHA256, data).as_ref().to_vec()
}

/// A public key ready for `ring`, with the RFC 7638 thumbprint of its JWK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublicKey {
    pub kind: KeyKind,
    /// The key in the form `ring` takes: 32 bytes (Ed25519), `04||x||y` (P-256), DER `RSAPublicKey` (RSA).
    pub bytes: Vec<u8>,
    /// Base64url SHA-256 of the canonical JWK (RFC 7638).
    pub thumbprint: String,
}

/// A key of a JWKS: its `kid`, the algorithm its member `alg` pins (if any) and the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Jwk {
    pub kid: Option<String>,
    pub alg: Option<String>,
    pub key: PublicKey,
}

fn member<'a>(jwk: &'a Value, name: &str) -> Check<&'a str> {
    jwk.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| Denied::new(format!("a la clave le falta '{name}'")))
}

fn trim_zeros(mut bytes: &[u8]) -> &[u8] {
    while bytes.len() > 1 && bytes[0] == 0 {
        bytes = &bytes[1..];
    }
    bytes
}

fn der_len(out: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
}

fn der_integer(out: &mut Vec<u8>, value: &[u8]) {
    let value = trim_zeros(value);
    let pad = value.first().is_some_and(|b| b & 0x80 != 0);
    out.push(0x02);
    der_len(out, value.len() + usize::from(pad));
    if pad {
        out.push(0);
    }
    out.extend_from_slice(value);
}

/// DER `RSAPublicKey ::= SEQUENCE { modulus INTEGER, publicExponent INTEGER }`.
fn rsa_public_key(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    der_integer(&mut body, n);
    der_integer(&mut body, e);
    let mut out = vec![0x30];
    der_len(&mut out, body.len());
    out.extend_from_slice(&body);
    out
}

impl Jwk {
    /// Reads a JWK. A key with private members (`d`, `p`, `q`…) is refused: a JWKS or a proof must
    /// carry only public keys.
    pub(crate) fn parse(value: &Value) -> Check<Jwk> {
        for private in ["d", "p", "q", "dp", "dq", "qi", "k"] {
            if value.get(private).is_some() {
                return Err(Denied::new("la clave trae miembros privados"));
            }
        }
        let kid = value.get("kid").and_then(Value::as_str).map(str::to_string);
        let alg = value.get("alg").and_then(Value::as_str).map(str::to_string);
        let key = match member(value, "kty")? {
            "OKP" => {
                if member(value, "crv")? != "Ed25519" {
                    return Err(Denied::new("curva OKP no admitida"));
                }
                let x = unb64(member(value, "x")?)?;
                if x.len() != 32 {
                    return Err(Denied::new("clave Ed25519 de tamaño incorrecto"));
                }
                let thumb = format!(r#"{{"crv":"Ed25519","kty":"OKP","x":"{}"}}"#, b64(&x));
                PublicKey {
                    kind: KeyKind::Okp,
                    bytes: x,
                    thumbprint: b64(&sha256(thumb.as_bytes())),
                }
            }
            "EC" => {
                if member(value, "crv")? != "P-256" {
                    return Err(Denied::new("curva EC no admitida"));
                }
                let x = unb64(member(value, "x")?)?;
                let y = unb64(member(value, "y")?)?;
                if x.len() != 32 || y.len() != 32 {
                    return Err(Denied::new("clave P-256 de tamaño incorrecto"));
                }
                let thumb = format!(
                    r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
                    b64(&x),
                    b64(&y)
                );
                let mut bytes = vec![4];
                bytes.extend_from_slice(&x);
                bytes.extend_from_slice(&y);
                PublicKey {
                    kind: KeyKind::Ec,
                    bytes,
                    thumbprint: b64(&sha256(thumb.as_bytes())),
                }
            }
            "RSA" => {
                let n = unb64(member(value, "n")?)?;
                let e = unb64(member(value, "e")?)?;
                let (n, e) = (trim_zeros(&n), trim_zeros(&e));
                let thumb = format!(r#"{{"e":"{}","kty":"RSA","n":"{}"}}"#, b64(e), b64(n));
                PublicKey {
                    kind: KeyKind::Rsa,
                    bytes: rsa_public_key(n, e),
                    thumbprint: b64(&sha256(thumb.as_bytes())),
                }
            }
            _ => return Err(Denied::new("tipo de clave no admitido")),
        };
        Ok(Jwk { kid, alg, key })
    }

    /// Reads a JWKS (`{"keys": [...]}`) or a single JWK. A key that does not parse is skipped, but a
    /// set with no usable key is an error.
    pub(crate) fn parse_set(text: &str) -> Check<Vec<Jwk>> {
        let value: Value =
            serde_json::from_str(text).map_err(|e| Denied::new(format!("JWKS inválido: {e}")))?;
        let keys = match value.get("keys").and_then(Value::as_array) {
            Some(list) => list.iter().filter_map(|k| Jwk::parse(k).ok()).collect(),
            None => vec![Jwk::parse(&value)?],
        };
        if keys.is_empty() {
            return Err(Denied::new("el JWKS no tiene ninguna clave utilizable"));
        }
        Ok(keys)
    }
}

/// A token split in its three parts, decoded but not verified.
pub(crate) struct Parts<'a> {
    pub header: Value,
    pub payload: Value,
    /// `header.payload` exactly as received: what the signature covers.
    pub signing_input: &'a str,
    pub signature: Vec<u8>,
}

/// Splits and decodes a compact JWT. Refuses a token over `max_len` bytes.
pub(crate) fn split(token: &str, max_len: usize) -> Check<Parts<'_>> {
    if token.len() > max_len {
        return Err(Denied::new("el token es demasiado grande"));
    }
    let mut pieces = token.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (pieces.next(), pieces.next(), pieces.next(), pieces.next())
    else {
        return Err(Denied::new("el token no tiene tres partes"));
    };
    let json = |text: &str, what: &str| -> Check<Value> {
        let value: Value = serde_json::from_slice(&unb64(text)?)
            .map_err(|_| Denied::new(format!("{what} del token no es JSON")))?;
        if value.is_object() {
            Ok(value)
        } else {
            Err(Denied::new(format!("{what} del token no es un objeto")))
        }
    };
    Ok(Parts {
        header: json(h, "la cabecera")?,
        payload: json(p, "el cuerpo")?,
        signing_input: &token[..h.len() + 1 + p.len()],
        signature: unb64(s)?,
    })
}

/// Checks the signature of `signing_input` with `key` under `alg`. The key type must be the one the
/// algorithm needs: a token never chooses a different kind of key than the one the set declares.
pub(crate) fn verify(
    alg: Alg,
    key: &PublicKey,
    signing_input: &str,
    signature: &[u8],
) -> Check<()> {
    if key.kind != alg.key_kind() {
        return Err(Denied::new("el tipo de clave no corresponde al algoritmo"));
    }
    UnparsedPublicKey::new(alg.verifier(), &key.bytes)
        .verify(signing_input.as_bytes(), signature)
        .map_err(|_| Denied::new("firma inválida"))
}
