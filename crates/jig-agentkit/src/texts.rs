//! The generated text: the instruction block, the marks around it and the idea of "renew only between marks".

use crate::scope::short_hash;
use crate::settings::Lang;

/// Start mark of the block jig maintains.
pub const BEGIN: &str = "<!-- jig:begin -->";
/// End mark of the block jig maintains.
pub const END: &str = "<!-- jig:end -->";
/// The fingerprint of what jig wrote: on the first mark of a block, on its own line in the skill.
const SUM: &str = "<!-- jig:sum ";

/// What the project lets agents run.
#[derive(Debug, Clone, Copy)]
pub struct Agents<'a> {
    /// `[verify] agents_test` (default true).
    pub may_test: bool,
    /// `[commands] check`.
    pub check: Option<&'a str>,
}

impl Default for Agents<'_> {
    fn default() -> Self {
        Agents {
            may_test: true,
            check: None,
        }
    }
}

/// The paragraph that replaces "build and test" where `agents_test = false`.
fn no_tests(lang: Lang, check: Option<&str>) -> String {
    let what = check.map_or_else(
        || match lang {
            Lang::Es => "por ejemplo `go vet`".to_string(),
            Lang::En => "for example `go vet`".to_string(),
        },
        |c| format!("`{c}`"),
    );
    match lang {
        Lang::Es => format!(
            "Puedes compilar y correr la comprobación o el lint que defina el proyecto ({what}), pero no corras pruebas (ni `jig test`): las corre el servidor antes del release."
        ),
        Lang::En => format!(
            "You may build and run the check or lint the project defines ({what}), but do not run tests (nor `jig test`): the server runs them before the release."
        ),
    }
}

/// All an agent is told in a person's main folder: when its session starts and when it tries to
/// write there.
pub fn main_folder(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => {
            "Esta es la carpeta principal de la persona: no escribas en ella.\nCorre `jig start \"tarea\"` y trabaja en la ruta que imprime."
        }
        Lang::En => {
            "This is the person's main folder: do not write in it.\nRun `jig start \"task\"` and work in the path it prints."
        }
    }
}

/// The instruction block, marks included, for a folder.
pub fn block(lang: Lang, block_tests: &[String], agents: Agents<'_>) -> String {
    let mut s = match lang {
        Lang::Es => BLOCK_ES.to_string(),
        Lang::En => BLOCK_EN.to_string(),
    };
    if !agents.may_test {
        let fixed = match lang {
            Lang::Es => "Compila y prueba como lo pida tu proyecto",
            Lang::En => "Build and test as your project asks",
        };
        s = s
            .lines()
            .map(|l| {
                if l.starts_with(fixed) {
                    // What follows about `@verde` after `land` stays true.
                    let after = match lang {
                        Lang::Es => "Tras `land`",
                        Lang::En => "After `land`",
                    };
                    let rest = l.find(after).map_or("", |at| &l[at..]);
                    format!("{} {rest}\n", no_tests(lang, agents.check))
                } else {
                    format!("{l}\n")
                }
            })
            .collect();
    }
    if !block_tests.is_empty() {
        let list = block_tests
            .iter()
            .map(|p| format!("`{p}`"))
            .collect::<Vec<_>>()
            .join(", ");
        s.push_str(&match lang {
            Lang::Es => format!(
                "\nEste proyecto bloquea estas baterías completas en los agentes: {list}. Entra con jig land.\n"
            ),
            Lang::En => format!(
                "\nThis project blocks these full batteries for agents: {list}. Enter with jig land.\n"
            ),
        });
    }
    s.push_str(END);
    s.push('\n');
    match s.split_once('\n') {
        Some((first, rest)) => format!("{first} {SUM}{} -->\n{rest}", short_hash(rest)),
        None => s,
    }
}

/// Whether `text` is a block jig wrote and nothing else: its fingerprint matches and nothing is
/// outside the marks. One from before the fingerprint counts when it is only the block.
pub fn block_is_kits(text: &str) -> bool {
    let Some((first, rest)) = text.split_once('\n') else {
        return false;
    };
    let Some(mark) = first.trim_end().strip_prefix(BEGIN) else {
        return false;
    };
    let only_block =
        rest.trim_end().ends_with(END) && rest.matches(END).count() == 1 && !rest.contains(BEGIN);
    only_block && (mark.is_empty() || mark == format!(" {SUM}{} -->", short_hash(rest)))
}

/// The skill file as the kit writes it: [`skill`] and its fingerprint.
pub fn skill_file(agents: Agents<'_>) -> String {
    skill_file_in(Lang::Es, agents)
}

/// [`skill_file`] in the language of the project's kit.
pub fn skill_file_in(lang: Lang, agents: Agents<'_>) -> String {
    let text = skill_in(lang, agents);
    let sum = short_hash(&text);
    format!("{text}{SUM}{sum} -->\n")
}

/// Whether `text` is a skill file of the kit's. One from before the fingerprint is, whatever it
/// says: older versions of `jig` wrote other texts, and it gets its fingerprint when renewed.
pub fn skill_is_kits(text: &str) -> bool {
    text.rfind(SUM)
        .is_none_or(|at| text[at..] == format!("{SUM}{} -->\n", short_hash(&text[..at])))
}

/// `text` without the marks and fingerprints of the kit, for a file that stopped being its own;
/// `None` when it has none.
pub fn unmarked(text: &str) -> Option<String> {
    let kept: String = text
        .split_inclusive('\n')
        .filter(|l| {
            !(l.starts_with(BEGIN)
                || l.trim_end() == END
                || l.starts_with(SUM)
                || l.starts_with("<!-- jig:generated "))
        })
        .collect();
    (kept != text).then_some(kept)
}

/// `existing` with the block replaced (or appended when it has no marks). Text outside the marks is untouched.
pub fn with_block(existing: &str, block: &str) -> String {
    if let (Some(a), Some(b)) = (existing.find(BEGIN), existing.find(END))
        && a < b
    {
        let end = b + END.len();
        let end = existing[end..].strip_prefix('\n').map_or(end, |_| end + 1);
        return format!("{}{}{}", &existing[..a], block, &existing[end..]);
    }
    if existing.trim().is_empty() {
        return block.to_string();
    }
    let sep = if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{existing}{sep}{block}")
}

/// `existing` without the marked block; `None` when nothing else is left.
pub fn without_block(existing: &str) -> Option<String> {
    let (Some(a), Some(b)) = (existing.find(BEGIN), existing.find(END)) else {
        return Some(existing.to_string());
    };
    if a >= b {
        return Some(existing.to_string());
    }
    let end = b + END.len();
    let end = existing[end..].strip_prefix('\n').map_or(end, |_| end + 1);
    let rest = format!("{}{}", &existing[..a], &existing[end..]);
    if rest.trim().is_empty() {
        None
    } else {
        Some(format!("{}\n", rest.trim_end()))
    }
}

const BLOCK_ES: &str = "<!-- jig:begin -->
# Control de versiones: jig (aquí no se usa Git)

Esta carpeta es de jig. No hay Git (ni add, commit, push, ramas ni stash): el servidor `jigd` une, verifica y revierte.

Ciclo, siempre dentro de tu carpeta (la que te dio `jig start`):
1. `jig start \"tarea\"` si todavía no tienes carpeta. Trabaja solo ahí; nunca edites fuera de ella. La tarea de `jig start` dice en pocas palabras qué cambia para quien usa el producto, sin nombres de archivos ni de funciones (mal: «aprobaciones: el motivo también cuenta en lo retenido»; bien: «Ver juntos todos los cambios de un encargo»), así se entiende al leer `jig log`. Los subagentes llevan delante el nombre del agente principal, `JIG_AGENT=<principal>/<nombre>`, para que su trabajo se vea junto.
2. Edita con tus herramientas de siempre.
3. `jig land \"por qué\"` entra tu cambio como `@N`. Si merece explicación, pasa la nota por la entrada estándar, sin crear un archivo en la carpeta: `jig land \"por qué\" --notes - <<'EOF'` (el porqué, decisiones, mediciones) y `EOF`; enlaces `--follows @N`, `--fixes @N`, `--relates @N`.
4. Al terminar la tarea, `jig release` libera tu carpeta: `jig land` no lo hace solo (`jig land \"por qué\" --release` entra y la libera). Si sigues trabajando, sigue editando y vuelve a entrar con `jig land`. `jig release` se niega (salida 16) si algo no entró; `--discard` lo suelta y el borrador queda en una foto.

Compila y prueba como lo pida tu proyecto. Además el servidor verifica lo que ya entró, según el modo del proyecto (`jig verify` lo dice; en manual, solo cuando alguien pide `jig verify --now`), y solo si el proyecto tiene verificación (`jig start` y `jig status` lo dicen; sin ella no des tu cambio por probado). Tras `land`, `sin verificar` no te pide nada.
`jig diff` muestra tu borrador contra su base y `jig diff @N` (o `jig show @N --diff`) el diff por archivo de un cambio entrado; `jig diff @A..@B` el neto entre dos estados del tronco. Siempre lista todos los archivos con sus +/-; `--stat` es solo esa lista y `--all` trae todo el texto (sin el tope de 120 KB).

Lee la salida de cada comando: dice el siguiente paso.
- `Conflict` (código 3): otro cambió lo mismo. `jig land` suele dejar las marcas él y lo dice en su primera línea; si no, `jig sync` deja marcados en cada archivo solo los tramos que chocan (lo demás ya está unido): `<<<<<<< mine` es lo tuyo, `||||||| base` como estaba antes y `>>>>>>> theirs` (tras `=======`) lo del tronco. Deja el texto final sin ninguna línea de marca y `jig resolve <ruta>`, luego `jig land` otra vez. `--theirs` (o `--mine`) descarta tu versión (o la del tronco) del archivo entero: último recurso.
- «revertido»: el servidor deshizo tu cambio porque rompía el tronco; `jig reapply @N` lo trae de vuelta a tu carpeta. Si tu cambio se revierte, puede que un reparador lo reintente solo: mira `jig verify` antes de rehacerlo.
- «pendiente de aprobación» (código 6): lo decide una persona; sigue con otra cosa (`jig approvals`).
- En una copia sin permiso para entrar, propón el cambio en vez de `jig land`.
- Antes de tocar código que no conoces: `jig why <ruta>[:línea]` dice qué cambio lo escribió y por qué.
- `jig note @N \"texto\" --kind review-concern` deja una observación sobre un cambio ya entrado.
- No sabes dónde está algo: `jig search \"pregunta en tus palabras\"` (`--code`, `--changes`, `--json`) halla archivos y cambios `@N` parecidos; sin modelo instalado es búsqueda léxica y lo dice.
Más: `jig help` y `jig help <tema>`.
";

const BLOCK_EN: &str = "<!-- jig:begin -->
# Version control: jig (Git is not used here)

This folder belongs to jig. There is no Git (no add, commit, push, branches or stash): the `jigd` server merges, verifies and reverts.

The cycle, always inside your folder (the one `jig start` gave you):
1. `jig start \"task\"` if you do not have a folder yet. Work only there; never edit outside it. The task of `jig start` says in a few words what changes for whoever uses the product, without names of files or functions (bad: “approvals: the reason also counts in what is held”; good: “See all the changes of one task together”), so it is understood when reading `jig log`. Sub-agents put the name of the main agent first, `JIG_AGENT=<main>/<name>`, so that their work shows together.
2. Edit with your usual tools.
3. `jig land \"why\"` enters your change as `@N`. If it deserves an explanation, pass the note on standard input, without creating a file in the folder: `jig land \"why\" --notes - <<'EOF'` (the why, decisions, measurements) and `EOF`; links `--follows @N`, `--fixes @N`, `--relates @N`.
4. When the task is done, `jig release` frees your folder: `jig land` does not do it by itself (`jig land \"why\" --release` lands and frees it). If you carry on, keep editing and `jig land` again. `jig release` refuses (exit 16) if anything did not land; `--discard` drops it and the draft stays in a photo.

Build and test as your project asks. The server also verifies what has entered, according to the project's mode (`jig verify` says which; in manual, only when someone asks for `jig verify --now`), and only if the project has verification (`jig start` and `jig status` say so; without it do not take your change as tested). After `land`, `unverified` asks nothing of you.
`jig diff` shows your draft against its base and `jig diff @N` (or `jig show @N --diff`) the per-file diff of a landed change; `jig diff @A..@B` the net difference between two trunk states. It always lists every file with its +/-; `--stat` is only that list and `--all` brings all the text (no 120 KB cap).

Read the output of every command: it names the next step.
- `Conflict` (exit code 3): someone changed the same thing. `jig land` usually leaves the marks itself and says so on its first line; if not, `jig sync` marks in each file only the stretches that clash (the rest is already merged): `<<<<<<< mine` is yours, `||||||| base` how it was before and `>>>>>>> theirs` (after `=======`) the trunk's. Leave the final text with no mark line at all, then `jig resolve <path>`, then `jig land` again. `--theirs` (or `--mine`) throws away your version (or the trunk's) of the whole file: last resort.
- \"reverted\": the server undid your change because it broke the trunk; `jig reapply @N` brings it back to your folder. If your change is reverted, a repairer may retry it by itself: look at `jig verify` before redoing it.
- \"pending approval\" (exit code 6): a person decides; carry on with something else (`jig approvals`).
- In a copy without permission to land, propose the change instead of `jig land`.
- Before touching code you do not know: `jig why <path>[:line]` says which change wrote it and why.
- `jig note @N \"text\" --kind review-concern` leaves an observation about a change that already entered.
- You do not know where something is: `jig search \"question in your own words\"` (`--code`, `--changes`, `--json`) finds similar files and `@N` changes; with no model installed it is lexical search and says so.
More: `jig help` and `jig help <topic>`.
";

/// The skill the kit installs (`.claude/skills/jig-agent-kit/SKILL.md`).
pub const SKILL: &str = include_str!("../../../agent-kit/skills/jig/SKILL.md");

/// [`SKILL`] in English.
pub const SKILL_EN: &str = include_str!("../../../agent-kit/skills/jig/SKILL.en.md");

/// The sentence of the skill that depends on the project.
const SKILL_BUILD: &str =
    "Compila y prueba como lo pida tu proyecto. Además el servidor verifica lo que ya entró.";
const SKILL_BUILD_EN: &str =
    "Build and test as your project asks. The server also verifies what has entered.";

/// [`SKILL`] as this project's agents must read it.
pub fn skill(agents: Agents<'_>) -> String {
    skill_in(Lang::Es, agents)
}

/// [`skill`] in the language of the project's kit.
pub fn skill_in(lang: Lang, agents: Agents<'_>) -> String {
    let (text, build) = match lang {
        Lang::Es => (SKILL, SKILL_BUILD),
        Lang::En => (SKILL_EN, SKILL_BUILD_EN),
    };
    if agents.may_test {
        text.to_string()
    } else {
        text.replace(build, &no_tests(lang, agents.check))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guide_follows_whether_agents_may_test() {
        let off = Agents {
            may_test: false,
            check: Some("go vet ./..."),
        };
        for (lang, old, new) in [
            (Lang::Es, "Compila y prueba como", "no corras pruebas"),
            (Lang::En, "Build and test as", "do not run tests"),
        ] {
            let b = block(lang, &[], off);
            assert!(!b.contains(old), "{b}");
            assert!(b.contains(new) && b.contains("`go vet ./...`"), "{b}");
            assert!(block(lang, &[], Agents::default()).contains(old));
        }
        let s = skill(off);
        assert!(!s.contains("Compila y prueba como") && s.contains("no corras pruebas"));
        assert_eq!(skill(Agents::default()), SKILL);
        let s = skill_in(Lang::En, off);
        assert!(!s.contains("Build and test as") && s.contains("do not run tests"));
        assert_eq!(skill_in(Lang::En, Agents::default()), SKILL_EN);
    }

    #[test]
    fn the_block_is_short_marked_and_says_the_cycle() {
        for lang in [Lang::Es, Lang::En] {
            let b = block(lang, &[], Agents::default());
            assert!(b.starts_with(BEGIN) && b.trim_end().ends_with(END));
            assert!(b.contains("jig land") && b.contains("jig start") && b.contains("jig help"));
            assert!(b.lines().count() < 32, "short");
        }
        assert!(block(Lang::Es, &["make test".into()], Agents::default()).contains("`make test`"));
        for text in [block(Lang::Es, &[], Agents::default()), SKILL.to_string()] {
            assert!(!text.contains("No compiles"), "{text}");
        }
        // F8: the note goes over stdin, `jig diff` is named, conflicts have marks.
        for lang in [Lang::Es, Lang::En] {
            let b = block(lang, &[], Agents::default());
            assert!(
                b.contains("--notes - <<'EOF'") && b.contains("jig diff @N"),
                "{b}"
            );
            assert!(b.contains("<<<<<<< mine"), "{b}");
        }
        assert!(block(Lang::Es, &[], Agents::default()).contains("el servidor verifica"));
        assert!(
            SKILL.contains("--notes -")
                && SKILL.contains("jig resolve <ruta>")
                && SKILL.contains("jig diff")
        );
        assert!(!block(Lang::En, &[], Agents::default()).contains("Do not compile"));
    }

    #[test]
    fn renewing_only_touches_what_is_between_the_marks() {
        let b1 = block(Lang::Es, &[], Agents::default());
        let b2 = block(Lang::En, &[], Agents::default());
        let mine = "# Mío\n\ntexto\n";
        let once = with_block(mine, &b1);
        assert!(once.starts_with(mine));
        let renewed = with_block(&once, &b2);
        assert!(
            renewed.starts_with(mine)
                && renewed.contains("Version control")
                && !renewed.contains("Control de versiones")
        );
        assert_eq!(renewed.matches(BEGIN).count(), 1);
        let after = format!("{once}\n## Después\nx\n");
        assert!(with_block(&after, &b2).ends_with("## Después\nx\n"));
        assert_eq!(without_block(&once).as_deref(), Some(mine));
        assert_eq!(without_block(&b1), None);
        assert_eq!(with_block("", &b1), b1);
    }

    #[test]
    fn the_skill_has_the_frontmatter_claude_code_reads() {
        assert!(SKILL.starts_with("---\n"));
        assert!(SKILL.contains("\nname: jig\n") && SKILL.contains("\ndescription: "));
        assert!(SKILL.lines().count() < 500);
    }
}
