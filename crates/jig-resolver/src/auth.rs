//! Authentication of the model behind a resolver or repairer (contract F12 §4): the token a project
//! keeps in a file, read by the server (outside the sandbox) and handed to the command as an
//! environment variable, plus what keeps it out of every text jig stores or shows.

use jig_fs::os::MetadataExt;
use jig_types::{msg, tr};
use std::path::Path;

/// The variable the `claude` CLI reads for a long-lived token (`claude setup-token`).
pub const TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// What replaces a secret in a text.
pub const REDACTED: &str = "[secreto tachado]";
/// Values shorter than this are not treated as secrets (they would mangle ordinary text).
const MIN_SECRET: usize = 8;
/// The most bytes a token file may hold.
const MAX_TOKEN_BYTES: u64 = 4096;

// lang:begin
/// Reads the token in `path`. The file must be a regular file (not a link), owned by `owner_uid` and
/// with no permission for the group or others (`chmod 600`). Errors name the path and the problem, never
/// the contents.
pub fn read_token_file(path: &Path, owner_uid: u32) -> Result<String, String> {
    let shown = path.display();
    let link = std::fs::symlink_metadata(path)
        .map_err(|e| tr!(es: "auth_token_file {shown}: no se puede leer ({})", en: "auth_token_file {shown}: cannot be read ({})", e.kind()))?;
    if link.file_type().is_symlink() {
        return Err(
            tr!(es: "auth_token_file {shown}: es un enlace; pon el archivo real", en: "auth_token_file {shown}: it is a link; put the real file"
            ),
        );
    }
    if !link.is_file() {
        return Err(
            tr!(es: "auth_token_file {shown}: no es un archivo regular", en: "auth_token_file {shown}: not a regular file"),
        );
    }
    if link.uid() != owner_uid {
        return Err(
            tr!(es: "auth_token_file {shown}: no es del usuario que corre jigd", en: "auth_token_file {shown}: does not belong to the user that runs jigd"
            ),
        );
    }
    if link.mode() & 0o077 != 0 {
        return Err(
            tr!(es: "auth_token_file {shown}: los permisos son {:o}; deben ser 600 (chmod 600 {shown})", en: "auth_token_file {shown}: its permissions are {:o}; they must be 600 (chmod 600 {shown})",
                link.mode() & 0o777
            ),
        );
    }
    if link.len() > MAX_TOKEN_BYTES {
        return Err(
            tr!(es: "auth_token_file {shown}: es demasiado grande", en: "auth_token_file {shown}: too large"),
        );
    }
    let raw = std::fs::read(path)
        .map_err(|e| tr!(es: "auth_token_file {shown}: no se puede leer ({})", en: "auth_token_file {shown}: cannot be read ({})", e.kind()))?;
    let text = String::from_utf8(raw)
        .map_err(|_| tr!(es: "auth_token_file {shown}: no es texto", en: "auth_token_file {shown}: not text"))?
        .trim()
        .to_string();
    if text.is_empty() {
        return Err(
            tr!(es: "auth_token_file {shown}: está vacío", en: "auth_token_file {shown}: it is empty"),
        );
    }
    if text.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(
            tr!(es: "auth_token_file {shown}: debe contener solo el token, en una línea", en: "auth_token_file {shown}: it must hold only the token, on one line"
            ),
        );
    }
    Ok(text)
}

/// Whether an environment variable name holds a secret by its name.
pub fn is_secret_name(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    ["TOKEN", "KEY", "SECRET", "PASSWORD", "CREDENTIAL"]
        .iter()
        .any(|w| up.contains(w))
}

/// `text` with every one of `secrets` replaced by [`REDACTED`].
pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        if s.len() >= MIN_SECRET && out.contains(s) {
            out = out.replace(s, REDACTED);
        }
    }
    out
}

// lang:end

/// Whether the output of a model command says it could not authenticate.
pub fn auth_failure_hint(output: &str) -> bool {
    let low = output.to_ascii_lowercase();
    if [
        "not logged in",
        "/login",
        "invalid api key",
        "authentication_error",
        "oauth token has expired",
    ]
    .iter()
    .any(|s| low.contains(s))
    {
        return true;
    }
    // A bare 401 (not part of a longer number).
    let b = low.as_bytes();
    low.match_indices("401").any(|(i, _)| {
        let before = i == 0 || !b[i - 1].is_ascii_digit();
        let after = i + 3 >= b.len() || !b[i + 3].is_ascii_digit();
        before && after
    })
}

/// The explanation jig gives when [`auth_failure_hint`] holds.
pub const AUTH_FAILURE_TEXT: &str = "el modelo no pudo autenticarse dentro del sandbox: configura auth_token_file (resolvers/README.md); el Llavero no se abre al sandbox";

/// How much of the command's output the diagnostic keeps.
pub const DIAG_TAIL: usize = 4096;

/// What is always kept of a resolver or repairer run, even when its package is deleted (contract F12 §5).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RunDiag {
    /// Exit code of the command (`-1` when a signal killed it).
    pub exit_code: i32,
    /// Wall time.
    pub duration_ms: u64,
    /// Killed for exceeding its limit.
    pub timed_out: bool,
    /// The last bytes of stdout and stderr, secrets struck out.
    pub output_tail: String,
    /// What the script said the run cost (`cost.json`), when it said.
    pub cost_usd: Option<f64>,
    /// The output says the model could not authenticate.
    pub auth_failure: bool,
}

/// The last `max` bytes of `text`, cut at a character boundary.
pub fn tail_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut from = text.len() - max;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..]
}

impl RunDiag {
    /// The diagnostic of a finished run; `cost_file` is the script's optional `cost.json`.
    pub fn of(out: &crate::exec::ExecOutcome, cost_file: &Path) -> RunDiag {
        let cost_usd = std::fs::read(cost_file)
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .and_then(|v| v["usd"].as_f64().or_else(|| v["total_cost_usd"].as_f64()));
        RunDiag {
            exit_code: out.exit_code,
            duration_ms: out.duration_ms,
            timed_out: out.timed_out,
            output_tail: tail_bytes(&out.output, DIAG_TAIL).to_string(),
            cost_usd,
            auth_failure: auth_failure_hint(&out.output),
        }
    }

    // lang:begin
    /// One line for a person: exit code, time, cost.
    pub fn line(&self) -> String {
        let mut s = tr!(es: "código {} en {:.1} s{}", en: "exit code {} in {:.1} s{}",
            self.exit_code,
            self.duration_ms as f64 / 1000.0,
            if self.timed_out {
                msg!(es: " (plazo agotado)", en: " (time limit reached)").get()
            } else {
                ""
            }
        );
        match self.cost_usd {
            Some(c) => s.push_str(&tr!(es: ", costo {c:.2} USD", en: ", cost {c:.2} USD")),
            None => s.push_str(msg!(es: ", costo no informado", en: ", cost not reported").get()),
        }
        s
    }
}
// lang:end

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use jig_fs::os::PermissionsExt;

    #[cfg(unix)]
    fn uid(dir: &Path) -> u32 {
        std::fs::metadata(dir).unwrap().uid()
    }

    #[cfg(unix)]
    fn file(dir: &Path, mode: u32, body: &str) -> std::path::PathBuf {
        let p = dir.join("token");
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_of_the_user_is_read_and_trimmed() {
        let d = tempfile::tempdir().unwrap();
        let p = file(d.path(), 0o600, "sk-ant-oat01-FAKEFAKEFAKE\n");
        assert_eq!(
            read_token_file(&p, uid(d.path())).unwrap(),
            "sk-ant-oat01-FAKEFAKEFAKE"
        );
    }

    #[cfg(unix)]
    #[test]
    fn loose_permissions_other_owners_links_and_junk_are_refused_without_the_contents() {
        let d = tempfile::tempdir().unwrap();
        let u = uid(d.path());
        let p = file(d.path(), 0o644, "sk-ant-oat01-SECRETSECRET");
        let e = read_token_file(&p, u).unwrap_err();
        assert!(e.contains("600") && !e.contains("SECRETSECRET"), "{e}");
        let p = file(d.path(), 0o600, "sk-ant-oat01-SECRETSECRET");
        let e = read_token_file(&p, u + 1).unwrap_err();
        assert!(
            e.contains("no es del usuario") && !e.contains("SECRETSECRET"),
            "{e}"
        );
        let link = d.path().join("link");
        jig_fs::os::symlink(&p, &link).unwrap();
        assert!(read_token_file(&link, u).unwrap_err().contains("enlace"));
        let p = file(d.path(), 0o600, "  \n");
        assert!(read_token_file(&p, u).unwrap_err().contains("vacío"));
        let p = file(d.path(), 0o600, "two words");
        let e = read_token_file(&p, u).unwrap_err();
        assert!(e.contains("solo el token") && !e.contains("two"), "{e}");
        assert!(read_token_file(&d.path().join("none"), u).is_err());
    }

    #[test]
    fn a_diagnostic_keeps_the_end_of_the_output_the_cost_and_the_auth_hint() {
        let d = tempfile::tempdir().unwrap();
        let cost = d.path().join("cost.json");
        std::fs::write(&cost, r#"{"usd": 0.25, "turns": 3}"#).unwrap();
        let big = format!("{}\nNot logged in", "x".repeat(10_000));
        let out = crate::exec::ExecOutcome {
            exit_code: 1,
            output: big,
            duration_ms: 1500,
            timed_out: false,
            sandbox: "on",
        };
        let diag = RunDiag::of(&out, &cost);
        assert_eq!(diag.output_tail.len(), DIAG_TAIL);
        assert!(diag.output_tail.ends_with("Not logged in") && diag.auth_failure);
        assert_eq!(diag.cost_usd, Some(0.25));
        assert!(diag.line().contains("código 1 en 1.5 s, costo 0.25 USD"));
        let none = RunDiag::of(&out, &d.path().join("none.json"));
        assert!(none.line().contains("costo no informado"));
    }

    #[test]
    fn secrets_are_redacted_and_auth_failures_recognised() {
        assert_eq!(
            redact("a SECRETSECRET b", &["SECRETSECRET"]),
            format!("a {REDACTED} b")
        );
        assert_eq!(
            redact("short abc", &["abc"]),
            "short abc",
            "tiny values are left alone"
        );
        assert!(auth_failure_hint(
            "Error: Not logged in · Please run /login"
        ));
        assert!(auth_failure_hint("HTTP 401 Unauthorized"));
        assert!(!auth_failure_hint("took 14012 ms, 1401 items"));
        assert!(!auth_failure_hint("test foo FAILED"));
        assert!(is_secret_name("CLAUDE_CODE_OAUTH_TOKEN") && is_secret_name("ANTHROPIC_API_KEY"));
        assert!(!is_secret_name("PATH"));
    }
}
