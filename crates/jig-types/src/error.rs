// lang:file

use crate::{msg, tr};
use std::fmt;

use serde::{Deserialize, Serialize};

/// Stable machine-readable error category shared by the protocol and the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    /// The requested object does not exist.
    NotFound,
    /// A request argument is malformed or out of range.
    InvalidArgument,
    /// Two changes to the same path cannot be joined.
    Conflict,
    /// The project's `check` command failed or timed out, so the land was rejected.
    CheckFailed,
    /// The path matches a security block rule.
    BlockedPath,
    /// Two paths differ only in letter case.
    CaseCollision,
    /// The resource is busy; retrying later may succeed.
    Busy,
    /// The operation cannot answer for this object (a binary file, a file over the limit); the
    /// message says why.
    Unsupported,
    /// A cursor or reference points at something that is no longer kept; the details say where to
    /// resynchronise from.
    Gone,
    /// The caller's identity may not do this (an `act_as`, `trunk` or approval permission it lacks);
    /// the details say which permission and what to do next.
    Forbidden,
    /// The trunk is closed (P1): it only answers reads.
    Closed,
    /// The project already has as many open trunks as `[trunks] max` allows.
    TrunkLimit,
    /// The project takes more disk than its quota: no new content enters.
    QuotaExceeded,
    /// The project behind the name is not the one the request expects (`expect_project_id`).
    ProjectMismatch,
    /// `release` of a folder whose draft has not entered; `details.unlanded` lists it.
    Unlanded,
    /// The change replaces most of an existing file (someone else's content) and the file was not
    /// named in `replace`; `details.files`.
    Clobber,
    /// The server does not take this request now and the same one will be answered soon;
    /// `details.reason` (`shutting_down`) and `details.retry_after_s` say why and when.
    Unavailable,
    /// The credentials stopped being good before the write was applied (`details.reason`:
    /// `token_expired`, after which the same request goes again with a renewed token, or
    /// `token_revoked`). Only over the network.
    Unauthenticated,
    /// Stored data failed an integrity check.
    Corrupt,
    /// An operating-system I/O error.
    Io,
    /// A bug or an unexpected state.
    Internal,
}

impl ErrorCode {
    /// The stable name of the code, as it appears on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::NotFound => "NotFound",
            ErrorCode::InvalidArgument => "InvalidArgument",
            ErrorCode::Conflict => "Conflict",
            ErrorCode::CheckFailed => "CheckFailed",
            ErrorCode::BlockedPath => "BlockedPath",
            ErrorCode::CaseCollision => "CaseCollision",
            ErrorCode::Busy => "Busy",
            ErrorCode::Unsupported => "Unsupported",
            ErrorCode::Gone => "Gone",
            ErrorCode::Forbidden => "Forbidden",
            ErrorCode::Closed => "Closed",
            ErrorCode::TrunkLimit => "TrunkLimit",
            ErrorCode::QuotaExceeded => "QuotaExceeded",
            ErrorCode::ProjectMismatch => "ProjectMismatch",
            ErrorCode::Unlanded => "Unlanded",
            ErrorCode::Clobber => "Clobber",
            ErrorCode::Unavailable => "Unavailable",
            ErrorCode::Unauthenticated => "Unauthenticated",
            ErrorCode::Corrupt => "Corrupt",
            ErrorCode::Io => "Io",
            ErrorCode::Internal => "Internal",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error type of every jig operation: a code, a message and structured details.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JigError {
    /// Stable category.
    pub code: ErrorCode,
    /// Human-readable description.
    pub message: String,
    /// Structured context (`null` when there is none).
    #[serde(default)]
    pub details: serde_json::Value,
    /// The paths of the server's disk written into `message` or `details`, exactly as written. What
    /// leaves by the network has these replaced, and nothing else of the text. Not serialized with
    /// the error: only the transports carry it, as far as the point that redacts.
    #[serde(skip)]
    pub server_paths: Vec<String>,
}

impl JigError {
    /// Builds an error with no details.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        JigError {
            code,
            message: message.into(),
            details: serde_json::Value::Null,
            server_paths: Vec::new(),
        }
    }

    /// Puts in `details.next` the command the message tells to run, unless one is there. Not for
    /// `NotFound` nor `Forbidden`: the CLI prints their `next`.
    pub fn with_next(mut self, next: impl Into<String>) -> Self {
        if self.details.is_null() {
            self.details = serde_json::json!({});
        }
        if let Some(details) = self.details.as_object_mut() {
            details
                .entry("next")
                .or_insert_with(|| serde_json::Value::String(next.into()));
        }
        self
    }

    /// Adds the paths of `from`, for an error that quotes its message or details.
    pub fn with_server_paths(mut self, from: &JigError) -> Self {
        self.server_paths.extend_from_slice(&from.server_paths);
        self
    }

    /// Records that `path`, a path of this disk, is written in the error.
    pub fn server_path(mut self, path: impl AsRef<std::path::Path>) -> Self {
        self.server_paths.push(path.as_ref().display().to_string());
        self
    }

    /// Names the file of the tree whose stored content is damaged.
    pub fn in_file(mut self, path: &str) -> Self {
        if self.code == ErrorCode::Corrupt {
            self.message = format!("{path}: {}", self.message);
        }
        self
    }

    /// Returns the error with `details` attached.
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = details;
        self
    }

    /// Shortcut for [`ErrorCode::InvalidArgument`].
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgument, message)
    }

    /// An operation nobody knows: `details.reason` is `unknown_op`.
    pub fn unknown_op(op: &str) -> Self {
        Self::invalid(tr!(es: "operación desconocida: {op}", en: "unknown operation: {op}"))
            .with_details(serde_json::json!({"reason": "unknown_op"}))
    }

    /// A required argument that did not come: `details` names it.
    pub fn missing_argument(key: &str) -> Self {
        Self::invalid(tr!(es: "falta el argumento '{key}'", en: "missing argument '{key}'"))
            .with_details(serde_json::json!({"reason": "missing_argument", "argument": key}))
    }

    /// Shortcut for [`ErrorCode::NotFound`].
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    /// Shortcut for [`ErrorCode::Forbidden`]; `needed` names the permission the caller lacks and
    /// `next` what it can do about it.
    pub fn forbidden(message: impl Into<String>, needed: &str, next: &str) -> Self {
        Self::new(ErrorCode::Forbidden, message)
            .with_details(serde_json::json!({"needed": needed, "next": next}))
    }

    /// Shortcut for [`ErrorCode::Corrupt`].
    pub fn corrupt(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Corrupt, message)
    }

    /// Something could not be written for lack of room on the disk: `details.reason` is `disk_full`.
    pub fn disk_full() -> Self {
        let message = msg!(
            es: "no queda sitio en el disco: libera espacio y repite lo mismo. No se ha borrado nada tuyo; lo que haya quedado a medias se termina entonces",
            en: "the disk is full: free some space and run the same again. Nothing of yours was deleted; whatever was left half-done is finished then"
        );
        Self::new(ErrorCode::Io, message.get())
            .with_details(serde_json::json!({"reason": "disk_full"}))
    }

    /// Shortcut for [`ErrorCode::Internal`].
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
}

impl fmt::Display for JigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for JigError {}

/// Whether `kind` says that a write found no room.
fn out_of_space(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

impl From<std::io::Error> for JigError {
    fn from(e: std::io::Error) -> Self {
        let code = match e.kind() {
            std::io::ErrorKind::NotFound => ErrorCode::NotFound,
            kind if out_of_space(kind) => {
                return JigError::disk_full();
            }
            // The system's refusal (not one jig words itself): what to do goes with it.
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                if e.raw_os_error().is_some() =>
            {
                return JigError::new(
                    ErrorCode::Io,
                    tr!(es: "sin permiso para leer o escribir en este equipo ({e}): revisa de quién es la carpeta donde trabajas (y ~/.jig) y sus permisos, y repite", en: "no permission to read or write on this computer ({e}): check who owns the folder you work in (and ~/.jig) and its permissions, then try again"),
                );
            }
            _ => ErrorCode::Io,
        };
        JigError::new(code, e.to_string())
    }
}

impl From<serde_json::Error> for JigError {
    fn from(e: serde_json::Error) -> Self {
        // A writer behind the serializer: the disk, not the JSON.
        if e.io_error_kind().is_some_and(out_of_space) {
            return Self::disk_full();
        }
        JigError::new(ErrorCode::Internal, format!("json: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_and_display() {
        let e = JigError::new(ErrorCode::Conflict, "two edits")
            .with_details(serde_json::json!({"paths": ["a.txt"]}));
        let s = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<JigError>(&s).unwrap(), e);
        assert_eq!(e.to_string(), "Conflict: two edits");
    }

    #[test]
    fn details_default_to_null() {
        let e: JigError = serde_json::from_str(r#"{"code":"Busy","message":"x"}"#).unwrap();
        assert_eq!(e.details, serde_json::Value::Null);
    }

    #[test]
    fn codes_serialize_as_their_stable_names() {
        for c in [
            ErrorCode::NotFound,
            ErrorCode::InvalidArgument,
            ErrorCode::Conflict,
            ErrorCode::CheckFailed,
            ErrorCode::BlockedPath,
            ErrorCode::CaseCollision,
            ErrorCode::Busy,
            ErrorCode::Unsupported,
            ErrorCode::Gone,
            ErrorCode::Forbidden,
            ErrorCode::Closed,
            ErrorCode::TrunkLimit,
            ErrorCode::QuotaExceeded,
            ErrorCode::ProjectMismatch,
            ErrorCode::Unlanded,
            ErrorCode::Unavailable,
            ErrorCode::Unauthenticated,
            ErrorCode::Corrupt,
            ErrorCode::Io,
            ErrorCode::Internal,
        ] {
            assert_eq!(
                serde_json::to_string(&c).unwrap(),
                format!("\"{}\"", c.as_str())
            );
        }
    }

    #[test]
    fn a_refusal_of_the_system_says_what_to_check() {
        // 13 is EACCES on Unix and ERROR_INVALID_DATA on Windows.
        if cfg!(unix) {
            let e: JigError = std::io::Error::from_raw_os_error(13).into();
            assert_eq!(e.code, ErrorCode::Io);
            assert!(e.message.contains("permisos"), "{e}");
            assert!(e.message.contains("os error 13"), "{e}");
        }
        let own = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "por qué");
        assert_eq!(JigError::from(own).message, "por qué");
    }

    #[test]
    fn io_errors_map_to_codes() {
        let nf: JigError = std::io::Error::from(std::io::ErrorKind::NotFound).into();
        assert_eq!(nf.code, ErrorCode::NotFound);
        let other: JigError = std::io::Error::from(std::io::ErrorKind::PermissionDenied).into();
        assert_eq!(other.code, ErrorCode::Io);
        let full: JigError = std::io::Error::from(std::io::ErrorKind::StorageFull).into();
        assert_eq!(full.code, ErrorCode::Io);
        assert_eq!(full.details["reason"], "disk_full");
        assert!(!full.message.contains("os error"), "{full}");
    }
}
