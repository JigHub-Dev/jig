//! The refusals a server makes before it reads a request, by their `details.reason`, so that a client
//! says them in its language even when the server did not.

// lang:file

use serde_json::Value;

use crate::lang::Text;
use crate::{msg, tr};

/// The step where a server takes no `land` from a copy, as the `no_land` of an answer of `jigd` says
/// it: to propose the change to whoever runs the project. `None` where it takes one.
pub fn propose_step(answer: &Value) -> Option<String> {
    let no_land = &answer["no_land"];
    let url = no_land["server"].as_str()?;
    Some(if no_land["session"] == true {
        tr!(es: "propón tu cambio a quien lleva el proyecto (jig diff lo muestra); con una cuenta que tenga permiso de escritura: jig login {url}", en: "propose your change to whoever runs the project (jig diff shows it); with an account that has write permission: jig login {url}")
    } else {
        tr!(es: "propón tu cambio a quien lleva el proyecto (jig diff lo muestra); con permiso de escritura: jig login {url}", en: "propose your change to whoever runs the project (jig diff shows it); with write permission: jig login {url}")
    })
}

/// A code and the text it comes with; a code with several texts lists the most general first.
const REFUSALS: &[(&str, Text)] = &[
    (
        "unauthenticated",
        msg!(es: "no autenticado", en: "not authenticated"),
    ),
    (
        "dpop_proofs",
        msg!(es: "demasiadas pruebas DPoP recientes; espera y reintenta", en: "too many recent DPoP proofs; wait and retry"),
    ),
    (
        "requests",
        msg!(es: "demasiadas peticiones a la vez", en: "too many requests at once"),
    ),
    (
        "identity_requests",
        msg!(es: "tienes demasiadas peticiones a la vez", en: "you have too many requests at once"),
    ),
    (
        "identity_requests",
        msg!(es: "esta identidad tiene demasiadas peticiones a la vez", en: "this identity has too many requests at once"),
    ),
    (
        "streams",
        msg!(es: "demasiados flujos abiertos", en: "too many open streams"),
    ),
    (
        "identity_streams",
        msg!(es: "tienes demasiados flujos abiertos", en: "you have too many open streams"),
    ),
    (
        "identity_streams",
        msg!(es: "esta identidad tiene demasiados flujos abiertos", en: "this identity has too many open streams"),
    ),
    (
        "org_requests",
        msg!(es: "tu organización tiene demasiadas peticiones a la vez", en: "your organization has too many requests at once"),
    ),
    (
        "org_streams",
        msg!(es: "tu organización tiene demasiados flujos abiertos", en: "your organization has too many open streams"),
    ),
    (
        "stream_rate",
        msg!(es: "demasiados flujos abiertos en poco tiempo", en: "too many streams opened in a short time"),
    ),
    (
        "reads",
        msg!(es: "demasiadas lecturas a la vez", en: "too many reads at once"),
    ),
    (
        "ip",
        msg!(es: "demasiado a la vez desde esta dirección", en: "too much at once from this address"),
    ),
    (
        "ip",
        msg!(es: "demasiadas peticiones sin cuenta a la vez desde esta dirección", en: "too many requests without an account at once from this address"),
    ),
    (
        "body_too_large",
        msg!(es: "la petición supera el tamaño máximo", en: "the request is over the size limit"),
    ),
    (
        "body_timeout",
        msg!(es: "el cuerpo tardó demasiado", en: "the body took too long"),
    ),
    (
        "body_unreadable",
        msg!(es: "no se pudo leer el cuerpo", en: "could not read the body"),
    ),
    (
        "method_not_allowed",
        msg!(es: "método no permitido", en: "method not allowed"),
    ),
    (
        "unknown_route",
        msg!(es: "ruta desconocida", en: "unknown route"),
    ),
    (
        "internal_error",
        msg!(es: "error interno al atender la petición", en: "internal error while serving the request"),
    ),
];

/// The message of the `error` of an answer in the language in force; `None` when it is not one of
/// these, and it is shown as it came. A server from before the codes is known by its text.
pub fn said(error: &Value) -> Option<&'static str> {
    let reason = error["details"]["reason"].as_str();
    let message = error["message"].as_str().unwrap_or_default();
    REFUSALS
        .iter()
        .find(|(code, text)| {
            reason.is_none_or(|r| r == *code) && (text.es == message || text.en == message)
        })
        .or_else(|| REFUSALS.iter().find(|(code, _)| reason == Some(*code)))
        .map(|(_, text)| text.get())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::lang::{Lang, enter};

    #[test]
    fn a_known_code_is_said_in_the_language_of_the_client() {
        let _english = enter(Some(Lang::En));
        let with = |reason: &str, message: &str| {
            said(&json!({"message": message, "details": {"reason": reason}}))
        };
        assert_eq!(with("unauthenticated", "x"), Some("not authenticated"));
        assert_eq!(
            with(
                "identity_requests",
                "esta identidad tiene demasiadas peticiones a la vez"
            ),
            Some("this identity has too many requests at once")
        );
        assert_eq!(with("scope", "x"), None);
        // A server from before the codes.
        let old = json!({"message": "no autenticado", "details": null});
        assert_eq!(said(&old), Some("not authenticated"));
    }
}
