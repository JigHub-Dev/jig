// lang:file
//! Which language this `jig` speaks, and `jig config`.

use std::path::Path;

use jig_types::lang::{self, Lang};
use jig_types::{msg, tr};

use crate::discover::default_home;
use crate::{EXIT_OTHER, EXIT_USAGE, err, out, style};

/// The file of the home that holds what the person chose (`update_url` lives there too).
const CONFIG: &str = "config";
/// The key of it that `jigd` reads for its automatic photos.
const AUTO_PHOTOS: &str = "auto_photos";

/// Sets the language of the process: `JIG_LANG`, the saved choice, the locale, English.
pub(crate) fn apply(home_flag: Option<&str>) {
    let var = |name: &str| std::env::var(name).ok();
    let chosen = default_home(home_flag).and_then(|home| lang::saved_in(&home));
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut locale = [var("LC_ALL"), var("LC_MESSAGES"), var("LANG")];
    // Windows says its language in no variable.
    #[cfg(windows)]
    if locale.iter().all(Option::is_none) && jig_fs::ui_is_spanish() {
        locale[2] = Some("es".into());
    }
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

/// `config` with the line of `key` set, the other lines as they were.
fn with_line(config: &str, key: &str, value: &str) -> String {
    let mut text: String = config
        .lines()
        .filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != key))
        .map(|l| format!("{l}\n"))
        .collect();
    text.push_str(&format!("{key} = {value}\n"));
    text
}

fn save(home: &Path, key: &str, value: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    let path = home.join(CONFIG);
    let before = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    std::fs::write(path, with_line(&before, key, value))
}

/// `jig config auto-photos [on|off]`.
pub(crate) fn auto_photos(set: Option<bool>, home_flag: Option<&str>, json: bool) -> u8 {
    let Some(home) = default_home(home_flag) else {
        let word = msg!(es: "Falta JIG_HOME", en: "No JIG_HOME").get();
        let why = msg!(es: "no se pudo determinar; define JIG_HOME", en: "could not work it out; set JIG_HOME").get();
        err(&style::head(style::bad(word), why));
        return EXIT_USAGE;
    };
    if let Some(on) = set
        && let Err(e) = save(&home, AUTO_PHOTOS, if on { "on" } else { "off" })
    {
        let word = msg!(es: "No guardado", en: "Not saved").get();
        err(&style::head(
            style::bad(word),
            &tr!(
                es: "ajuste, en {path}: {e}",
                en: "setting, in {path}: {e}",
                path = home.join(CONFIG).display()
            ),
        ));
        return EXIT_OTHER;
    }
    let on = set.unwrap_or_else(|| {
        let config = std::fs::read_to_string(home.join(CONFIG)).unwrap_or_default();
        !config
            .lines()
            .filter_map(|l| l.split_once('='))
            .any(|(k, v)| k.trim() == AUTO_PHOTOS && v.trim() == "off")
    });
    if json {
        out(&format!("{}\n", serde_json::json!({"auto_photos": on})));
        return 0;
    }
    let (state, said, change) = if on {
        (
            msg!(es: "encendidas", en: "on").get(),
            msg!(es: "jigd guarda una foto de cada carpeta abierta cuando deja de cambiar; nada sale de esta máquina", en: "jigd keeps a snapshot of each open folder when it stops changing; nothing leaves this computer").get(),
            msg!(es: "apagar: jig config auto-photos off", en: "turn off: jig config auto-photos off").get(),
        )
    } else {
        (
            msg!(es: "apagadas", en: "off").get(),
            msg!(es: "las fotos de tus órdenes se siguen guardando", en: "the snapshots of your commands are still kept").get(),
            msg!(es: "encender: jig config auto-photos on", en: "turn on: jig config auto-photos on").get(),
        )
    };
    let word = msg!(es: "Fotos automáticas", en: "Automatic snapshots").get();
    out(&(style::head(style::good(word), state) + &style::detail(said) + &style::detail(change)));
    0
}

/// `jig config lang [en|es]`.
pub(crate) fn run(set: Option<Lang>, home_flag: Option<&str>, json: bool) -> u8 {
    let Some(home) = default_home(home_flag) else {
        let word = msg!(es: "Falta JIG_HOME", en: "No JIG_HOME").get();
        let why = msg!(es: "no se pudo determinar; define JIG_HOME", en: "could not work it out; set JIG_HOME").get();
        err(&style::head(style::bad(word), why));
        return EXIT_USAGE;
    };
    if let Some(chosen) = set {
        if let Err(e) = save(&home, "lang", chosen.code()) {
            let word = msg!(es: "No guardado", en: "Not saved").get();
            err(&style::head(
                style::bad(word),
                &tr!(
                    es: "idioma, en {path}: {e}",
                    en: "language, in {path}: {e}",
                    path = home.join(CONFIG).display()
                ),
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
        (Some(chosen), Some(forced)) if chosen != forced => Some(
            msg!(
                es: "guardado, pero JIG_LANG manda mientras esté definida",
                en: "saved, but JIG_LANG wins while it is set"
            )
            .get(),
        ),
        _ => None,
    };
    let word = match set {
        Some(_) => msg!(es: "Guardado", en: "Saved").get(),
        None => msg!(es: "Idioma", en: "Language").get(),
    };
    let mut text = style::head(
        style::good(word),
        &tr!(es: "español ({code})", en: "English ({code})"),
    );
    if let Some(note) = note {
        text.push_str(&style::plain(note));
    }
    text.push_str(&style::detail(
        msg!(es: "cambiar: jig config lang <en|es>", en: "change it: jig config lang <en|es>")
            .get(),
    ));
    out(&text);
    0
}

#[cfg(test)]
mod tests {
    use super::with_line;

    #[test]
    fn saving_a_setting_keeps_the_rest_of_the_config() {
        assert_eq!(with_line("", "lang", "en"), "lang = en\n");
        assert_eq!(
            with_line("update_url = https://a.dev\nlang = en", "lang", "es"),
            "update_url = https://a.dev\nlang = es\n"
        );
    }
}
