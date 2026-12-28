//! What jig writes down is always written in Spanish; it is translated when a person is shown it.
//!
//! [`MOTIVES`] and [`FIXED`] are the texts that are stored as they stand (they are not in any `tr!`).
//! What a `tr!` or a `msg!` said and was then stored (an error message, a detail) is translated with the
//! table the build makes from the sources (`messages_gen.rs`), which `jig` shows and a server, the other
//! way round, writes down. A text that is not recognized stays as it is, so what an older jig wrote
//! reads as it was written. `--json` carries the stored value.
//!
//! A pattern is a text with variable parts between braces, `{name}`; `{{` and `}}` are braces. How a
//! part is carried over says its mark: `{name}` as it is, `{*name}` translated in turn, `{&name}` the
//! list of changes of a resolver's line.

use std::borrow::Cow;
use std::sync::{OnceLock, PoisonError, RwLock};

use serde_json::Value;

use crate::lang::{self, Lang};

/// A stored text or pattern: Spanish and English.
pub type Pair = (&'static str, &'static str);

/// Motives jig writes, and the suffixes it adds to the motive a person wrote. Nothing else of a motive
/// is ever translated.
pub const MOTIVES: &[Pair] = &[
    ("{*m} (injerto de {a}..{b})", "{*m} (graft of {a}..{b})"),
    ("{*m} (injerto de {a})", "{*m} (graft of {a})"),
    ("{*m} (revierte @{n})", "{*m} (reverts @{n})"),
    (
        "{*m}\n[resuelto por el resolutor ({r}): choque en {&w}]",
        "{*m}\n[resolved by the resolver ({r}): clash in {&w}]",
    ),
    (
        "reparado tras la reversión @{n}: {*m}",
        "repaired after revert @{n}: {*m}",
    ),
    (
        "importación desde git ({b} @ {s}): {m}",
        "imported from git ({b} @ {s}): {m}",
    ),
    ("importación inicial", "initial import"),
    ("revertido: {w} (@{n}: {*m})", "reverted: {w} (@{n}: {*m})"),
    // Cut to its size limit, without the closing parenthesis.
    ("revertido: {w} (@{n}: {m}", "reverted: {w} (@{n}: {m}"),
    ("proyecto creado", "project created"),
    ("copia del tronco {t} de {u}", "copy of trunk {t} from {u}"),
    (
        "(la historia está en el servidor: jig log)",
        "(the history is on the server: jig log)",
    ),
    ("(sin mensaje)", "(no message)"),
    ("(sin motivo)", "(no reason)"),
    ("motivo no publicado", "reason not published"),
];

/// The tasks jig names and the words of the markers it moves by a rule.
pub const NAMES: &[Pair] = &[
    // Tasks jig names.
    ("primer cambio", "first change"),
    ("revertir", "revert"),
    ("injerto", "graft"),
    ("subida desde git", "upload from git"),
    ("verificación", "verification"),
    ("lotes", "batches"),
    ("en línea", "inline"),
    // Markers moved by a rule.
    ("regla:{n}", "rule:{n}"),
    (
        "sigue a @{f} con al menos {a}",
        "follows @{f}, at least {a} old",
    ),
    ("sigue a @{f}", "follows @{f}"),
];

/// The other texts jig writes as they stand. The first that matches wins: the more specific go first.
pub const FIXED: &[Pair] = &[
    // Approvals.
    ("ya estaba en el tronco", "it was already in the trunk"),
    (
        "el tronco ya tenía este contenido",
        "the trunk already had this content",
    ),
    (
        "el resolutor resolvió el choque",
        "the resolver resolved the clash",
    ),
    // History, uploads and what may not go out.
    ("sin cambios", "no changes"),
    ("no publicado", "not published"),
    ("nota no publicada", "note not published"),
    (
        "nota no disponible en el origen",
        "note not available at the origin",
    ),
    ("nota interna de trabajo", "internal work note"),
    ("clave privada", "private key"),
    ("cadena de mucha entropía", "high-entropy string"),
    ("IP pública", "public IP"),
    ("ruta de una cuenta", "path of an account"),
    ("nombre de persona", "person’s name"),
    ("caracteres de control", "control characters"),
    ("demasiado largo", "too long"),
    ("título repetido", "repeated title"),
    ("enlace simbólico", "symbolic link"),
    ("[secreto tachado]", "[secret redacted]"),
    ("[… salida omitida …]", "[… output omitted …]"),
    // The record of cuts.
    ("(sin comando)", "(no command)"),
    (
        "jig verify --accept-rules @{t} --reason \"motivo\"",
        "jig verify --accept-rules @{t} --reason \"reason\"",
    ),
    (
        "[verify] full_every = {e} no se aplica con green = \"{g}\": no hay completos periódicos (jig verify --now --full pide uno)",
        "[verify] full_every = {e} does not apply with green = \"{g}\": there are no periodic full runs (jig verify --now --full asks for one)",
    ),
    // The notes of what `jig push` sends.
    ("Tarea completa", "Full task"),
    ("Motivo completo", "Full reason"),
    ("(conexión)", "(connection)"),
    (
        "demasiadas conexiones abiertas (límite {n})",
        "too many open connections (limit {n})",
    ),
    (
        "Too many open files al aceptar una conexión",
        "Too many open files while accepting a connection",
    ),
    // The verdicts of a resolver or a repairer.
    ("resuelto", "resolved"),
    ("no puedo", "cannot"),
    ("contradictorio", "contradictory"),
    // The verifier: what `busy_when` came to.
    ("no se pudo ejecutar: {e}", "could not run: {e}"),
    ("superó su tiempo máximo", "ran past its time limit"),
    (
        "no se encontró o no es ejecutable (código {c})",
        "not found or not executable (code {c})",
    ),
    ("lo mató una señal", "killed by a signal"),
    // Who said what of a change under suspicion.
    ("solo cambia jig.toml", "only jig.toml changes"),
    (
        "todos los runners comparten responsable; ver `trust_own_org_runners`",
        "all runners have the same responsible party; see `trust_own_org_runners`",
    ),
    (
        "nadie más puede confirmar el árbol con el cambio",
        "nobody else can confirm the tree with the change",
    ),
    (
        "nadie más puede confirmar el árbol sin el cambio",
        "nobody else can confirm the tree without the change",
    ),
    (
        "{*r} no lo confirma: el árbol con el cambio {*w}",
        "{*r} does not confirm it: the tree with the change {*w}",
    ),
    (
        "{*r} no lo confirma: el árbol sin el cambio {*w}",
        "{*r} does not confirm it: the tree without the change {*w}",
    ),
    ("{*r}: árbol {h} {*w}", "{*r}: tree {h} {*w}"),
    ("no corrió nada", "ran nothing"),
    ("pasa", "passes"),
    ("falla (código {c})", "fails (code {c})"),
    ("falla", "fails"),
    ("un runner", "a runner"),
    ("el servidor", "the server"),
    (
        "el resultado del runner no corresponde al trabajo",
        "the runner’s result does not match the job",
    ),
    (
        "el runner se perdió varias veces",
        "the runner was lost several times",
    ),
    (
        "no hay batería que correr (ni [verify] command ni [commands] test) y las reglas en vigor piden más que compilar: no hay verde ({*c})",
        "there is no test suite to run (neither [verify] command nor [commands] test) and the rules in force ask for more than building: there is no green ({*c})",
    ),
    (
        "@{t} no pasa con las reglas anteriores al cambio de jig.toml @{c}. Si ese cambio las arregla o deben dejar de valer, lo acepta una persona: {*cmd}",
        "@{t} does not pass under the rules from before the jig.toml change @{c}. If that change fixes them or they should no longer apply, a person accepts it: {*cmd}",
    ),
    // What a green proves and what it did not run.
    (
        "{*k} [verificado con las reglas anteriores al cambio de jig.toml]",
        "{*k} [verified with the rules from before the jig.toml change]",
    ),
    ("{*k}; saltado: {l}", "{*k}; skipped: {l}"),
    (
        "verde completo (batería entera)",
        "full green (whole test suite)",
    ),
    (
        "verde completo por comprobante (no corrió ahora)",
        "full green by receipt (it did not run now)",
    ),
    (
        "verde por lo tocado: 1 paquete",
        "green for what was touched: 1 package",
    ),
    (
        "verde por lo tocado: {n} paquetes",
        "green for what was touched: {n} packages",
    ),
    ("verde por lo tocado", "green for what was touched"),
    (
        "verde por compilar (no corrió ninguna prueba)",
        "green for building (no test ran)",
    ),
    (
        "verde sin nada nuevo que probar",
        "green with nothing new to test",
    ),
    ("verde ({s})", "green ({s})"),
    ("grupo {n}", "group {n}"),
    (
        "nada cambió bajo {p} desde @{b}",
        "nothing changed under {p} since @{b}",
    ),
    ("las pruebas", "the tests"),
    (
        "[verify] green = \"check\": solo se compila",
        "[verify] green = \"check\": it only builds",
    ),
    (
        "los cambios no tocan ningún paquete según [verify] affected",
        "the changes touch no package according to [verify] affected",
    ),
    (
        "el selector [verify] affected solo eligió: {p}",
        "the [verify] affected selector only picked: {p}",
    ),
    ("el resto de la batería", "the rest of the test suite"),
    ("la batería", "the test suite"),
    (
        "los cambios desde el último verde no tocan nada con pruebas",
        "the changes since the last green touch nothing with tests",
    ),
    ("los completos periódicos", "the periodic full runs"),
    // The steps of a round and why a failure was set aside.
    ("batería", "test suite"),
    ("repetición entera", "full repeat"),
    ("repetición", "repeat"),
    ("confirmación", "confirmation"),
    ("búsqueda", "search"),
    ("sobre el último verde", "on the last green"),
    (
        "sobre el primer cambio con pruebas",
        "on the first change with tests",
    ),
    (
        "repetir el primero que falla",
        "repeating the first that fails",
    ),
    (
        "el culpable con solo parte de lo anterior",
        "the culprit with only part of what came before",
    ),
    ("sin el culpable", "without the culprit"),
    (
        "las dos corridas fallaron en pruebas distintas",
        "the two runs failed in different tests",
    ),
    (
        "ningún cambio desde el verde toca lo que se compila o prueba",
        "no change since the green touches what is built or tested",
    ),
    (
        "fallaron en la búsqueda pruebas distintas de las de la punta",
        "the search failed in tests other than those of the tip",
    ),
    (
        "las pruebas también fallan sobre el último verde",
        "the tests also fail on the last green",
    ),
    (
        "el candidato no toca nada de lo que se compila o prueba",
        "the candidate touches nothing that is built or tested",
    ),
    (
        "olvidado a mano (jig verify --forget-receipts)",
        "forgotten by hand (jig verify --forget-receipts)",
    ),
    // Why a change could not be undone.
    (
        "el tronco ya no contiene el cambio",
        "the trunk no longer contains the change",
    ),
    (
        "choca con cambios posteriores en {p}",
        "it clashes with later changes in {p}",
    ),
    ("la regeneración falló: {*m}", "regeneration failed: {*m}"),
    ("check falló con código {c}", "check failed with code {c}"),
    (
        "el resultado dejaría un jig.toml inválido: {*m}",
        "the result would leave an invalid jig.toml: {*m}",
    ),
    (
        "{o}\n[no se pudo deshacer limpio: {*w}]",
        "{o}\n[could not be undone cleanly: {*w}]",
    ),
    // Failures of the tests.
    ("sin salida", "no output"),
    (
        "no se identificó ninguna prueba que fallara",
        "no failing test was identified",
    ),
    // Repairs.
    (
        "[repair] se apagó antes de empezar",
        "[repair] was turned off before it started",
    ),
    (
        "el servidor se reinició mientras se reparaba; no se reintenta solo",
        "the server restarted while repairing; it is not retried on its own",
    ),
    (
        "el verificador no identificó la prueba que falló",
        "the verifier did not identify the failing test",
    ),
    (
        "ya hubo {n} reparaciones automáticas en las últimas 24 h (max_runs_per_day = {m})",
        "there were already {n} automatic repairs in the last 24 h (max_runs_per_day = {m})",
    ),
    (
        "no se pudo reconstruir la base del intento {o}: @{f} ya no se reaplica sobre @{t}",
        "the base of attempt {o} could not be rebuilt: @{f} no longer reapplies on @{t}",
    ),
    (
        "no hubo cupo para recomprobar en el plazo",
        "there was no free slot to recheck in time",
    ),
    (
        "ni [verify] rerun ni [commands] test: no hay con qué repetir las pruebas",
        "neither [verify] rerun nor [commands] test: there is nothing to repeat the tests with",
    ),
    ("no hay comando de reparación", "there is no repair command"),
    (
        "reaplicar @{o} sobre el tronco @{t} choca en {p}; no se lanzó al reparador. A mano: jig reapply @{f}",
        "reapplying @{o} on trunk @{t} clashes in {p}; the repairer was not started. By hand: jig reapply @{f}",
    ),
    (
        "el tronco @{t} ya contiene lo que hacía @{o}",
        "trunk @{t} already contains what @{o} did",
    ),
    (
        "no hubo cupo para el reparador en el plazo",
        "there was no free slot for the repairer in time",
    ),
    (
        "el reparador superó el límite de {n} s y se detuvo",
        "the repairer ran past the {n} s limit and was stopped",
    ),
    (
        "el comando terminó con código {c} ({d}): {o}",
        "the command ended with code {c} ({d}): {o}",
    ),
    (
        "{w}; jig repair muestra el final de su salida",
        "{w}; jig repair shows the end of its output",
    ),
    (
        "el reparador declara que la prueba está mal o contradice el cambio: {e}",
        "the repairer says the test is wrong or contradicts the change: {e}",
    ),
    (
        "el reparador dice que no puede: {e}",
        "the repairer says it cannot: {e}",
    ),
    (
        "el tronco ya tiene ese contenido",
        "the trunk already has that content",
    ),
    (
        "(diff de {n} bytes omitido: léelo con jig diff @N {p})",
        "(diff of {n} bytes omitted: read it with jig diff @N {p})",
    ),
    (
        "(más archivos omitidos: jig diff @N)",
        "(more files omitted: jig diff @N)",
    ),
    (
        "no se pudo leer el paquete: {*m}",
        "the package could not be read: {*m}",
    ),
    (
        "el reparador cambió archivos de reglas de ignorar: {p}",
        "the repairer changed ignore rule files: {p}",
    ),
    (
        "el reparador tocó {p}, que no es suyo",
        "the repairer touched {p}, which is not its own",
    ),
    (
        "{p} quedó como enlace simbólico u otra cosa que no es un archivo",
        "{p} was left as a symbolic link or something else that is not a file",
    ),
    (
        "el resultado es idéntico al tronco @{t}: no queda nada que entrar",
        "the result is identical to trunk @{t}: nothing is left to land",
    ),
    (
        "el resultado ya no toca ninguna de las rutas del cambio original",
        "the result no longer touches any path of the original change",
    ),
    (
        "el resultado cambió mientras corrían el check o las pruebas",
        "the result changed while the check or the tests were running",
    ),
    (
        "{p} contiene una prueba que falló y el resultado lo borra",
        "{p} contains a failing test and the result deletes it",
    ),
    ("{p} añade {a}", "{p} adds {a}"),
    (
        "«{t}» ya no aparece en {f}: la prueba se quitó o se renombró",
        "“{t}” no longer appears in {f}: the test was removed or renamed",
    ),
    ("nada con pruebas cambió", "nothing with tests changed"),
    (
        "todo el proyecto: la batería completa y sus grupos la corre el verificador tras entrar (full_verify = false)",
        "whole project: the verifier runs the full test suite and its groups after landing (full_verify = false)",
    ),
    (
        "todo el proyecto: la batería completa la corre el verificador tras entrar (full_verify = false)",
        "whole project: the verifier runs the full test suite after landing (full_verify = false)",
    ),
    (
        "no hay run_affected ni comando de pruebas",
        "there is no run_affected nor test command",
    ),
    (
        "start no devolvió la carpeta",
        "start did not return the folder",
    ),
    (
        "el tronco avanzó y el resultado choca en {p}",
        "the trunk moved and the result clashes in {p}",
    ),
    (
        "la carpeta de la reparación tenía restos de otro intento",
        "the repair folder had leftovers of another attempt",
    ),
    (
        "Reparación automática de @{o}, revertido en @{r} por el verificador.\n\nMotivo del cambio original: {m}\nPruebas que fallaron: {*t}\n\nLo que comprobó el servidor sobre este resultado está en la ficha (jig show, «server_saw»): check, repetición de las pruebas que fallaron y las afectadas, y que no se borró ni se saltó ninguna prueba.\n",
        "Automatic repair of @{o}, reverted in @{r} by the verifier.\n\nReason of the original change: {m}\nTests that failed: {*t}\n\nWhat the server checked of this result is in the record (jig show, “server_saw”): check, a repeat of the failed and affected tests, and that no test was deleted or skipped.\n",
    ),
    ("(no identificadas)", "(not identified)"),
    (
        "`{c}` superó su plazo: {o}",
        "`{c}` ran past its time limit: {o}",
    ),
    (
        "`{c}` terminó con código {n}: {o}",
        "`{c}` ended with code {n}: {o}",
    ),
    ("superó su plazo\n{o}", "ran past its time limit\n{o}"),
    ("terminó con código {n}\n{o}", "ended with code {n}\n{o}"),
    // Short and loose: last.
    ("{a} y {n} más", "{a} and {n} more"),
    ("{o}\n[{*w}]", "{o}\n[{*w}]"),
];

enum Part {
    Text(String),
    Var { mark: Option<char>, name: String },
}

fn parse(pattern: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                text.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                text.push('}');
            }
            '{' => {
                if !text.is_empty() {
                    parts.push(Part::Text(std::mem::take(&mut text)));
                }
                let mark = chars.next_if(|c| matches!(c, '*' | '&'));
                let name = chars.by_ref().take_while(|c| *c != '}').collect();
                parts.push(Part::Var { mark, name });
            }
            c => text.push(c),
        }
    }
    if !text.is_empty() {
        parts.push(Part::Text(text));
    }
    parts
}

/// The variable parts of `text` if it is `parts`.
fn captures<'a, 't>(parts: &'a [Part], text: &'t str) -> Option<Vec<(&'a str, &'t str)>> {
    let mut found = Vec::new();
    let mut rest = text;
    let mut open: Option<&'a str> = None;
    for (i, part) in parts.iter().enumerate() {
        match part {
            Part::Var { name, .. } => {
                if let Some(before) = open.replace(name) {
                    found.push((before, ""));
                }
            }
            Part::Text(literal) => {
                let last = i + 1 == parts.len();
                match open.take() {
                    None => rest = rest.strip_prefix(literal.as_str())?,
                    Some(name) if last => {
                        found.push((name, rest.strip_suffix(literal.as_str())?));
                        rest = "";
                    }
                    Some(name) => {
                        let at = rest.find(literal.as_str())?;
                        found.push((name, &rest[..at]));
                        rest = &rest[at + literal.len()..];
                    }
                }
            }
        }
    }
    match open {
        Some(name) => found.push((name, rest)),
        None if !rest.is_empty() => return None,
        None => {}
    }
    Some(found)
}

/// A pair in one of its directions; each side is taken apart the first time it is needed.
struct Pattern {
    /// What a text must start with: the pattern up to its first brace.
    head: &'static str,
    from: &'static str,
    into: &'static str,
    /// The parts of `from`, and the length of its fixed text: no shorter text is one.
    read: OnceLock<(Vec<Part>, usize)>,
    written: OnceLock<Vec<Part>>,
}

impl Pattern {
    /// The variable parts of `text` if it is this pattern.
    fn captures<'t>(&self, text: &'t str) -> Option<Vec<(&str, &'t str)>> {
        // Cheap refusals: a text starts with the head, holds all the fixed text and ends with what
        // closes the pattern.
        if !text.starts_with(self.head) {
            return None;
        }
        let (parts, shortest) = self.read.get_or_init(|| {
            let parts = parse(self.from);
            let fixed = |p: &Part| match p {
                Part::Text(t) => t.len(),
                Part::Var { .. } => 0,
            };
            let shortest = parts.iter().map(fixed).sum();
            (parts, shortest)
        });
        if text.len() < *shortest
            || matches!(parts.last(), Some(Part::Text(end)) if !text.ends_with(end.as_str()))
        {
            return None;
        }
        captures(parts, text)
    }
}

/// A table indexed for one language. The positions keep the order of the table.
struct Prepared {
    patterns: Vec<Pattern>,
    /// The patterns whose head starts with each byte.
    by_first: [Vec<u32>; 256],
    /// The patterns with no head: any text may be one.
    headless: Vec<u32>,
}

impl Prepared {
    fn new(table: &'static [Pair], to: Lang) -> Self {
        let mut prepared = Prepared {
            patterns: Vec::with_capacity(table.len()),
            by_first: std::array::from_fn(|_| Vec::new()),
            headless: Vec::new(),
        };
        for (at, (es, en)) in (0..).zip(table) {
            let (from, into) = match to {
                Lang::En => (*es, *en),
                Lang::Es => (*en, *es),
            };
            let head = from.split(['{', '}']).next().unwrap_or("");
            match head.as_bytes().first() {
                Some(&byte) => prepared.by_first[usize::from(byte)].push(at),
                None => prepared.headless.push(at),
            }
            prepared.patterns.push(Pattern {
                head,
                from,
                into,
                read: OnceLock::new(),
                written: OnceLock::new(),
            });
        }
        prepared
    }

    /// The first pattern of the table that `text` is, and its variable parts.
    fn find<'t>(&self, text: &'t str) -> Option<(&Pattern, Vec<(&str, &'t str)>)> {
        let mut headed: &[u32] = text
            .as_bytes()
            .first()
            .map_or(&[], |&byte| &self.by_first[usize::from(byte)]);
        let mut headless: &[u32] = &self.headless;
        // Both lists are in the order of the table: read together, so is what they hold.
        loop {
            let from_headed = match (headed.first(), headless.first()) {
                (Some(a), Some(b)) => a < b,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => return None,
            };
            let list = if from_headed {
                &mut headed
            } else {
                &mut headless
            };
            let pattern = &self.patterns[list[0] as usize];
            *list = &list[1..];
            if let Some(found) = pattern.captures(text) {
                return Some((pattern, found));
            }
        }
    }
}

/// `table` indexed for `to`, once in the life of the process. A table is in the binary, so there
/// are few of them and what is kept does not grow.
fn prepared(table: &'static [Pair], to: Lang) -> &'static Prepared {
    type Kept = Vec<((usize, usize, bool), &'static Prepared)>;
    static KEPT: RwLock<Kept> = RwLock::new(Vec::new());
    let key = (table.as_ptr() as usize, table.len(), to == Lang::En);
    let held = |kept: &Kept| kept.iter().find(|(k, _)| *k == key).map(|k| k.1);
    if let Some(found) = held(&KEPT.read().unwrap_or_else(PoisonError::into_inner)) {
        return found;
    }
    let mut kept = KEPT.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(found) = held(&kept) {
        return found;
    }
    let built: &'static Prepared = Box::leak(Box::new(Prepared::new(table, to)));
    kept.push((key, built));
    built
}

/// `text` in the language `to`, read with the first pair of `tables` it matches; `None` when none does.
pub fn translate(tables: &[&'static [Pair]], to: Lang, text: &str) -> Option<String> {
    for table in tables {
        let Some((pattern, found)) = prepared(table, to).find(text) else {
            continue;
        };
        let mut out = String::new();
        for part in pattern.written.get_or_init(|| parse(pattern.into)) {
            match part {
                Part::Text(literal) => out.push_str(literal),
                Part::Var { mark, name } => {
                    let value = found.iter().find(|(n, _)| n == name).map_or("", |f| f.1);
                    match mark {
                        Some('*') => match translate(tables, to, value) {
                            Some(inner) => out.push_str(&inner),
                            None => out.push_str(value),
                        },
                        Some('&') => {
                            let (was, is) = match to {
                                Lang::En => ("» (agente ", "» (agent "),
                                Lang::Es => ("» (agent ", "» (agente "),
                            };
                            out.push_str(&value.replace(was, is));
                        }
                        _ => out.push_str(value),
                    }
                }
            }
        }
        return Some(out);
    }
    None
}

fn read<'a>(tables: &[&'static [Pair]], to: Lang, stored: &'a str) -> Cow<'a, str> {
    match to {
        Lang::Es => Cow::Borrowed(stored),
        Lang::En => translate(tables, to, stored).map_or(Cow::Borrowed(stored), Cow::Owned),
    }
}

/// A stored text of jig's, for a person who reads `to`.
pub fn shown_in(to: Lang, stored: &str) -> Cow<'_, str> {
    read(&[MOTIVES, NAMES, FIXED], to, stored)
}

/// [`shown_in`] the language in force.
pub fn shown(stored: &str) -> Cow<'_, str> {
    shown_in(lang::current(), stored)
}

/// A task or the reason of a marker, which a person may have written: only what jig names is read.
pub fn shown_name_in(to: Lang, stored: &str) -> Cow<'_, str> {
    read(&[NAMES], to, stored)
}

/// [`shown_name_in`] the language in force.
pub fn shown_name(stored: &str) -> Cow<'_, str> {
    shown_name_in(lang::current(), stored)
}

/// Reads in `to` what an answer carries as jig wrote it down, by the key that holds it. `messages`
/// are the tables for what may be anything jig says. An answer for `--json` never passes here.
pub fn read_answer(answer: &mut Value, to: Lang, messages: &[&'static [Pair]]) {
    if to == Lang::Es {
        return;
    }
    match answer {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(text) => {
                        let tables: &[&'static [Pair]] = match key.as_str() {
                            "motive" | "last_motive" | "purpose" => &[MOTIVES],
                            "task" => &[NAMES],
                            // A code, a person's words, or what a rule writes of a marker.
                            "reason" | "by" => &[NAMES],
                            "summary" | "why" | "what" | "detail" | "note" | "message"
                            | "report" | "kind" | "green_kind" | "verdict" | "op" => messages,
                            // Output of tests, with what the verifier adds at its end.
                            "output" | "output_tail" => &[FIXED],
                            _ => continue,
                        };
                        if let Some(read) = translate(tables, to, text) {
                            *text = read;
                        }
                    }
                    Value::Array(lines) if key == "said" => {
                        for line in lines {
                            if let Value::String(text) = line
                                && let Some(read) = translate(messages, to, text)
                            {
                                *text = read;
                            }
                        }
                    }
                    _ => read_answer(value, to, messages),
                }
            }
        }
        Value::Array(list) => list.iter_mut().for_each(|v| read_answer(v, to, messages)),
        _ => {}
    }
}

/// A stored motive: only what jig itself writes of one is translated.
pub fn shown_motive_in(to: Lang, stored: &str) -> Cow<'_, str> {
    read(&[MOTIVES], to, stored)
}

/// [`shown_motive_in`] the language in force.
pub fn shown_motive(stored: &str) -> Cow<'_, str> {
    shown_motive_in(lang::current(), stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A text of the pattern, with its own name in each variable part.
    fn sample(pattern: &str) -> String {
        parse(pattern)
            .iter()
            .map(|p| match p {
                Part::Text(t) => t.clone(),
                Part::Var { name, .. } => format!("7{name}7"),
            })
            .collect()
    }

    #[test]
    fn every_entry_is_read_in_english_and_back() {
        for (es, en) in MOTIVES.iter().chain(NAMES).chain(FIXED) {
            let (spanish, english) = (sample(es), sample(en));
            assert_eq!(shown_in(Lang::En, &spanish), english, "{es}");
            assert_eq!(shown_in(Lang::Es, &spanish), spanish);
        }
    }

    #[test]
    fn a_persons_motive_stays_and_what_jig_added_to_it_is_read() {
        assert_eq!(
            shown_motive_in(Lang::En, "grupo de pagos (revierte @4)"),
            "grupo de pagos (reverts @4)"
        );
        assert_eq!(
            shown_motive_in(Lang::En, "importación inicial (injerto de principal@5)"),
            "initial import (graft of principal@5)"
        );
        assert_eq!(
            shown_motive_in(Lang::En, "grupo de pagos"),
            "grupo de pagos"
        );
        assert_eq!(
            shown_in(Lang::En, "written by an old jig"),
            "written by an old jig"
        );
    }
}
