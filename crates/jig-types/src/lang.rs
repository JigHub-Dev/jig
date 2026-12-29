//! The two languages jig speaks, which one is in force, and how a text is written in both.
//!
//! `msg!(es: "…", en: "…")` is a fixed text ([`Text`], usable in a `const`); `tr!(es: "…", en: "…", …)`
//! is a `format!` in the language in force. A text missing either language does not compile.
//!
//! The library default is Spanish. The `jig` client sets the language of its process once; a server
//! sets the language of each request from its `lang` field and never looks at its own environment.
//! What is stored (a motive, a record, a ledger) is never written with these: it must not depend on
//! who asked.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

/// A language of jig's texts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    /// Spanish.
    Es,
    /// English.
    En,
}

impl Lang {
    /// The code of the `lang` field and of `jig config lang`.
    pub fn code(self) -> &'static str {
        match self {
            Lang::Es => "es",
            Lang::En => "en",
        }
    }

    /// Exactly `es` or `en`.
    pub fn parse(text: &str) -> Option<Lang> {
        match text {
            "es" => Some(Lang::Es),
            "en" => Some(Lang::En),
            _ => None,
        }
    }
}

/// A fixed text in both languages.
#[derive(Debug, Clone, Copy)]
pub struct Text {
    /// Spanish.
    pub es: &'static str,
    /// English.
    pub en: &'static str,
}

impl Text {
    /// The text in the language in force.
    pub fn get(self) -> &'static str {
        match current() {
            Lang::Es => self.es,
            Lang::En => self.en,
        }
    }
}

/// A fixed text in both languages: a [`Text`].
#[macro_export]
macro_rules! msg {
    (es: $es:expr, en: $en:expr $(,)?) => {
        $crate::lang::Text { es: $es, en: $en }
    };
}

/// `format!` in the language in force. Both strings take the same arguments.
#[macro_export]
macro_rules! tr {
    (es: $es:literal, en: $en:literal $(, $($arg:tt)*)?) => {
        match $crate::lang::current() {
            $crate::lang::Lang::Es => ::std::format!($es $(, $($arg)*)?),
            $crate::lang::Lang::En => ::std::format!($en $(, $($arg)*)?),
        }
    };
}

/// The first line of a reason, cut to fit a notice.
fn short(reason: &str) -> String {
    let line = reason.trim().lines().next().unwrap_or("");
    let mut kept: String = line.chars().filter(|c| !c.is_control()).collect();
    if let Some((at, _)) = kept.char_indices().nth(60) {
        kept.truncate(at);
        kept.push('…');
    }
    kept
}

/// What a dry run says of a `land` still waiting: it was not sent.
pub fn waiting_unsent(reason: &str) -> String {
    let reason = short(reason);
    tr!(es: "hay un envío pendiente «{reason}» y este ensayo no lo ha enviado: un jig land sin --dry-run lo envía primero", en: "a land is still waiting “{reason}” and this dry run did not send it: a jig land without --dry-run sends it first")
}

/// What a `land` says when one still waiting entered before it: that change and, when this one
/// entered too, both, each with the first line of its reason. Here because the server of a copy and
/// the command say it alike.
pub fn waiting_landed(waiting: (u64, &str), ours: Option<(u64, &str)>) -> String {
    let (a, ra) = (waiting.0, short(waiting.1));
    match ours {
        Some((b, reason)) => {
            let rb = short(reason);
            tr!(es: "entraron dos cambios: @{a} «{ra}» (el envío que estaba pendiente) y @{b} «{rb}» (el de esta orden)", en: "two changes landed: @{a} “{ra}” (the land that was waiting) and @{b} “{rb}” (this command’s)")
        }
        None => {
            tr!(es: "@{a} «{ra}» (el envío que estaba pendiente) sí entró; lo demás es sobre el cambio de esta orden", en: "@{a} “{ra}” (the land that was waiting) did land; the rest is about this command’s change")
        }
    }
}

/// Adds `said` to the `notices` of `holder`: an answer, or the details of a refusal.
pub fn add_notice(holder: &mut Value, said: &str) {
    if !(holder.is_object() || holder.is_null()) {
        return;
    }
    match holder["notices"].as_array_mut() {
        // The command and `jigd` may both say the same.
        Some(list) if list.iter().any(|old| old == said) => {}
        Some(list) => list.push(Value::from(said)),
        None => holder["notices"] = Value::from(vec![said]),
    }
}

static PROCESS_ENGLISH: AtomicBool = AtomicBool::new(false);

thread_local! {
    static REQUEST: Cell<Option<Lang>> = const { Cell::new(None) };
}

/// The language in force: that of the request this thread serves, else that of the process.
pub fn current() -> Lang {
    REQUEST.get().unwrap_or_else(|| {
        if PROCESS_ENGLISH.load(Ordering::Relaxed) {
            Lang::En
        } else {
            Lang::Es
        }
    })
}

/// Sets the language of the whole process. Only a client does this, from its `main`; a test uses
/// [`enter`], which stays in its thread.
pub fn set_process(lang: Lang) {
    PROCESS_ENGLISH.store(lang == Lang::En, Ordering::Relaxed);
}

/// Puts the previous language of the thread back when dropped.
#[must_use]
pub struct Entered(Option<Lang>);

impl Drop for Entered {
    fn drop(&mut self) {
        REQUEST.set(self.0);
    }
}

/// Speaks `lang` on this thread until the guard is dropped; `None` changes nothing. A thread started
/// to serve a request does not inherit its language: hand it [`current`] and enter it there.
pub fn enter(lang: Option<Lang>) -> Entered {
    let before = REQUEST.get();
    REQUEST.set(lang.or(before));
    Entered(before)
}

/// The `lang` a request carries, if it is one of the two.
pub fn of_request(request: &Value) -> Option<Lang> {
    request
        .get("lang")
        .and_then(Value::as_str)
        .and_then(Lang::parse)
}

/// Adds `lang` to a request about to be sent. A request without it is answered in Spanish, so only
/// the other language is written.
pub fn stamp(request: &mut Value) {
    if current() == Lang::En
        && let Some(map) = request.as_object_mut()
    {
        map.insert("lang".into(), Value::from(Lang::En.code()));
    }
}

/// The language saved by `jig config lang` in the home `home`, if any.
pub fn saved_in(home: &std::path::Path) -> Option<String> {
    let config = std::fs::read_to_string(home.join("config")).ok()?;
    config
        .lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == "lang")
        .map(|(_, v)| v.trim().to_string())
}

/// The language of a client: `JIG_LANG`, else the saved preference, else the locale (`LC_ALL`,
/// `LC_MESSAGES`, `LANG`: the first that is set), else English.
pub fn choose(jig_lang: Option<&str>, saved: Option<&str>, locale: [Option<&str>; 3]) -> Lang {
    if let Some(chosen) = jig_lang
        .and_then(Lang::parse)
        .or_else(|| saved.and_then(Lang::parse))
    {
        return chosen;
    }
    match locale.into_iter().flatten().find(|v| !v.is_empty()) {
        Some(v) if v.starts_with("es") => Lang::Es,
        _ => Lang::En,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_variable_wins_then_the_saved_choice_then_the_locale_then_english() {
        let es = Some("es_ES.UTF-8");
        assert_eq!(choose(Some("en"), Some("es"), [es, None, None]), Lang::En);
        assert_eq!(choose(Some("fr"), Some("en"), [es, None, None]), Lang::En);
        assert_eq!(choose(None, None, [None, None, es]), Lang::Es);
        assert_eq!(choose(None, None, [Some("C"), None, es]), Lang::En);
        assert_eq!(choose(None, None, [Some(""), es, None]), Lang::Es);
        assert_eq!(choose(None, None, [None, None, None]), Lang::En);
    }

    #[test]
    fn a_request_language_stays_in_its_thread_and_is_put_back() {
        let say = || tr!(es: "hola {n}", en: "hello {n}", n = 2);
        assert_eq!(say(), "hola 2");
        {
            let _english = enter(Some(Lang::En));
            assert_eq!(say(), "hello 2");
            assert_eq!(msg!(es: "sí", en: "yes").get(), "yes");
            let _same = enter(None);
            assert_eq!(current(), Lang::En);
            let mut request = serde_json::json!({"op": "ping"});
            stamp(&mut request);
            assert_eq!(of_request(&request), Some(Lang::En));
        }
        let mut request = serde_json::json!({"op": "ping"});
        stamp(&mut request);
        assert_eq!(request, serde_json::json!({"op": "ping"}));
    }
}
