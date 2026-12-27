//! Names of trunks and references to a change of a trunk (P1): `v1@12`, `principal@70`, `v1@verde`.

// lang:file

use crate::error::JigError;
use crate::tr;

/// The trunk every project has, and the one a request without a trunk means.
pub const PRINCIPAL: &str = "principal";

/// The longest name of a trunk.
pub const NAME_MAX: usize = 64;

/// Checks the name of a trunk: `[a-z0-9][a-z0-9._/-]*`, up to 64 characters, not made only of digits
/// (it would look like a `@N`), no `..` and no empty segment between slashes. `principal` is a valid
/// name (it is the first trunk); whoever creates a trunk refuses it.
pub fn valid_name(name: &str) -> Result<(), JigError> {
    let first_ok = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let ok = first_ok
        && name.len() <= NAME_MAX
        && name.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '/' | '-')
        })
        && !name.chars().all(|c| c.is_ascii_digit())
        && !name.contains("..")
        && !name.contains("//")
        && !name.ends_with('/')
        && name.split('/').all(|seg| !seg.starts_with('.'));
    if ok {
        Ok(())
    } else {
        Err(JigError::invalid(
            tr!(es: "nombre de tronco inválido {name:?}: usa 1 a {NAME_MAX} caracteres entre a-z, 0-9, '.', '_', '-' y '/', que empiece por letra minúscula o cifra, sin '..', sin segmentos vacíos y que no sean solo cifras (por ejemplo v1, mantenimiento-1.x o propuesta/ana-12)", en: "invalid trunk name {name:?}: use 1 to {NAME_MAX} characters among a-z, 0-9, '.', '_', '-' and '/', starting with a lowercase letter or a digit, without '..', without empty segments and not digits only (for example v1, maintenance-1.x or proposal/ana-12)"
            ),
        ))
    }
}

/// The directory name of a trunk: `/` becomes `+` (a character no name can have, so the mapping never
/// collides).
pub fn slug(name: &str) -> String {
    name.replace('/', "+")
}

/// A reference to a change: `@12` (the trunk of the context), `v1@12` or `v1@verde` (a trunk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxRef {
    /// The trunk, when the reference names one.
    pub trunk: Option<String>,
    /// What follows the `@`: a number, `tip` or a marker name.
    pub what: String,
}

impl TxRef {
    /// Reads `[trunk]@what`. `None` for text with no `@` or with an empty `what`; a trunk that is not a
    /// valid name is also `None`, so a marker such as `@v1.4` is never mistaken for a trunk.
    pub fn parse(text: &str) -> Option<TxRef> {
        let (left, what) = text.trim().split_once('@')?;
        if what.is_empty() || what.contains('@') {
            return None;
        }
        let trunk = if left.is_empty() {
            None
        } else {
            valid_name(left).ok()?;
            Some(left.to_string())
        };
        Some(TxRef {
            trunk,
            what: what.to_string(),
        })
    }

    /// `v1@12`, or `@12` when no trunk is named.
    pub fn render(&self) -> String {
        format!("{}@{}", self.trunk.as_deref().unwrap_or(""), self.what)
    }
}

/// How a change is written outside its trunk's own context: `@12` in the first trunk, `v1@12` elsewhere.
pub fn label(trunk: &str, tx: u64) -> String {
    if trunk == PRINCIPAL {
        format!("@{tx}")
    } else {
        format!("{trunk}@{tx}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_lowercase_words_that_never_look_like_a_change() {
        for ok in [
            "v1",
            "principal",
            "mantenimiento-1.x",
            "propuesta/ana-12",
            "a_b",
            "1a",
        ] {
            assert!(valid_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "V1",
            "12",
            "a..b",
            "a//b",
            "a/",
            ".a",
            "a/.b",
            "-a",
            "a b",
            "a@b",
            "a+b",
            "a~b",
            &"x".repeat(65),
        ] {
            assert!(valid_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn slugs_are_injective() {
        assert_eq!(slug("propuesta/ana-12"), "propuesta+ana-12");
        assert_ne!(slug("a/b"), slug("a-b"));
    }

    #[test]
    fn references_name_a_trunk_a_number_or_a_marker() {
        let r = TxRef::parse("v1@12").unwrap();
        assert_eq!((r.trunk.as_deref(), r.what.as_str()), (Some("v1"), "12"));
        assert_eq!(TxRef::parse("@12").unwrap().trunk, None);
        assert_eq!(
            TxRef::parse("propuesta/ana-3@verde")
                .unwrap()
                .trunk
                .as_deref(),
            Some("propuesta/ana-3")
        );
        assert_eq!(TxRef::parse("@v1.4").unwrap().what, "v1.4");
        for bad in ["12", "v1@", "V1@3", "a@b@c", ""] {
            assert!(TxRef::parse(bad).is_none(), "{bad}");
        }
        assert_eq!(label("principal", 3), "@3");
        assert_eq!(label("v1", 3), "v1@3");
        assert_eq!(TxRef::parse("v1@3").unwrap().render(), "v1@3");
    }
}
