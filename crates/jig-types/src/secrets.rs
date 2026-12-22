//! Which paths look like they hold a secret.

/// Whether a path looks like it holds a secret (shown, but flagged).
pub fn secret_like(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if lower == ".env" || (lower.starts_with(".env.") && lower != ".env.example") {
        return true;
    }
    if [".pem", ".key", ".p12", ".pfx", ".keystore"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    if [
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        ".npmrc",
        ".netrc",
        ".pgpass",
    ]
    .contains(&lower.as_str())
    {
        return true;
    }
    lower == "credentials" && path.split('/').any(|c| c == ".aws")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_like_paths_are_recognised() {
        for p in [
            ".env",
            "a/.env.local",
            "k/server.pem",
            "x/id_rsa",
            ".aws/credentials",
            "a/b.key",
        ] {
            assert!(secret_like(p), "{p}");
        }
        for p in [
            ".env.example",
            "src/main.rs",
            "credentials",
            "keys.md",
            "env",
        ] {
            assert!(!secret_like(p), "{p}");
        }
    }
}
