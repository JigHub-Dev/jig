// lang:file
//! Which language this `jig` speaks, and `jig config lang`.

use std::path::Path;

use jig_types::lang::{self, Lang};
use jig_types::{msg, tr};

use crate::discover::default_home;
use crate::{EXIT_OTHER, EXIT_USAGE, err, out};

/// The file of the home that holds what the person chose (`update_url` lives there too).
const CONFIG: &str = "config";

fn saved(home: &Path) -> Option<String> {
    let config = std::fs::read_to_string(home.join(CONFIG)).ok()?;
    config
        .lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == "lang")
        .map(|(_, v)| v.trim().to_string())
}

/// Sets the language of the process: `JIG_LANG`, the saved choice, the locale, English.
pub(crate) fn apply(home_flag: Option<&str>) {
    let var = |name: &str| std::env::var(name).ok();
    let chosen = default_home(home_flag).and_then(|home| saved(&home));
    let locale = [var("LC_ALL"), var("LC_MESSAGES"), var("LANG")];
    lang::set_process(lang::choose(
        var("JIG_LANG").as_deref(),
        chosen.as_deref(),
        [
            locale[0].as_deref(),
            locale[1].as_deref(),
            locale[2].as_deref(),
        ],
    ));
}

/// `config` with its `lang` line set, the other lines as they were.
fn with_lang(config: &str, chosen: Lang) -> String {
    let mut text: String = config
        .lines()
        .filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != "lang"))
        .map(|l| format!("{l}\n"))
        .collect();
    text.push_str(&format!("lang = {}\n", chosen.code()));
    text
}

fn save(home: &Path, chosen: Lang) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    let path = home.join(CONFIG);
    let before = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    std::fs::write(path, with_lang(&before, chosen))
}

/// `jig config lang [en|es]`.
pub(crate) fn run(set: Option<Lang>, home_flag: Option<&str>, json: bool) -> u8 {
    let Some(home) = default_home(home_flag) else {
        err(&tr!(
            es: "No se pudo determinar JIG_HOME (define JIG_HOME).\n",
            en: "Could not work out JIG_HOME (set JIG_HOME).\n"
        ));
        return EXIT_USAGE;
    };
    if let Some(chosen) = set {
        if let Err(e) = save(&home, chosen) {
            err(&tr!(
                es: "No se pudo guardar el idioma en {path}: {e}\n",
                en: "Could not save the language in {path}: {e}\n",
                path = home.join(CONFIG).display()
            ));
            return EXIT_OTHER;
        }
        apply(home_flag);
    }
    let code = lang::current().code();
    if json {
        out(&format!("{}\n", serde_json::json!({"lang": code})));
        return 0;
    }
    // The variable wins over what was just saved: said, so that the choice does not look ignored.
    let forced = std::env::var("JIG_LANG").ok().and_then(|v| Lang::parse(&v));
    let note = match (set, forced) {
        (Some(chosen), Some(forced)) if chosen != forced => msg!(
            es: " Guardado, pero JIG_LANG manda mientras esté definida.",
            en: " Saved, but JIG_LANG wins while it is set."
        )
        .get(),
        _ => "",
    };
    out(&tr!(
        es: "Idioma: español ({code}).{note} Para cambiarlo: jig config lang <en|es>.\n",
        en: "Language: English ({code}).{note} To change it: jig config lang <en|es>.\n"
    ));
    0
}

#[cfg(test)]
mod tests {
    use super::{Lang, with_lang};

    #[test]
    fn saving_the_language_keeps_the_rest_of_the_config() {
        assert_eq!(with_lang("", Lang::En), "lang = en\n");
        assert_eq!(
            with_lang("update_url = https://a.dev\nlang = en", Lang::Es),
            "update_url = https://a.dev\nlang = es\n"
        );
    }
}
