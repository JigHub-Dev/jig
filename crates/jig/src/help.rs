// lang:file
//! `jig help [tema]`: short, in Spanish and English, with the next step (contract F6 §1.4).

use jig_types::lang::Text;
use jig_types::{msg, tr};

use crate::cli::{USAGE, USAGE_EN};

/// The topics `jig help <tema>` knows.
pub const TOPICS: [&str; 16] = [
    "ciclo",
    "choques",
    "conflictos",
    "revertidos",
    "aprobaciones",
    "notas",
    "ficha",
    "pruebas",
    "codigos",
    "kit",
    "subagentes",
    "buscar",
    "git",
    "troncos",
    "operacion",
    "claves",
];

/// A command line that is written the same in both languages.
const fn same(text: &'static str) -> Text {
    msg!(es: text, en: text)
}

/// Every command: its name, how it is written, what it does, and the topic that says more.
const COMMANDS: &[(&str, Text, Text, &str)] = &[
    (
        "init",
        msg!(es: "jig init [<carpeta>] [--project <nombre>] [--template]", en: "jig init [<folder>] [--project <name>] [--template]"),
        msg!(es: "crea un proyecto con lo que hay en la carpeta (por omisión, la actual; puede estar vacía), que queda como su carpeta principal.", en: "creates a project from what is in the folder (the current one by default; it may be empty), which becomes its main folder."),
        "ciclo",
    ),
    (
        "start",
        msg!(es: "jig start \"tarea\" [--project P] [--trunk T] [--link D]", en: "jig start \"task\" [--project P] [--trunk T] [--link D]"),
        msg!(es: "te da una carpeta propia en la punta del tronco; la primera línea es su ruta.", en: "gives you a folder of your own at the tip of the trunk; the first line is its path."),
        "ciclo",
    ),
    (
        "main",
        msg!(es: "jig main [<carpeta>] [--project P] | --follow on|off | --guard on|off | --forget", en: "jig main [<folder>] [--project P] | --follow on|off | --guard on|off | --forget"),
        msg!(es: "la carpeta principal del proyecto, la tuya: se pone al día sola y jig nunca la borra. Con <carpeta> la adopta sin cambiar tus archivos (vacía, la rellena); sin nada, informa; --guard off deja que los agentes escriban en ella (solo una persona en una terminal); --forget la separa sin borrar nada.", en: "the main folder of the project, yours: it updates itself and jig never deletes it. With <folder> adopts it without changing your files (empty, fills it); with nothing, reports; --guard off lets agents write in it (only a person at a terminal); --forget detaches it without deleting anything."),
        "ciclo",
    ),
    (
        "open",
        msg!(es: "jig open [<carpeta o tarea>] [--code]", en: "jig open [<folder or task>] [--code]"),
        msg!(es: "dice la ruta de tu carpeta o de la que nombres; con --code la abre en VS Code (o en $EDITOR).", en: "says the path of your folder or of the one you name; with --code opens it in VS Code (or in $EDITOR)."),
        "ciclo",
    ),
    (
        "status",
        same("jig status [--no-photo] [--detail]"),
        msg!(es: "borrador, choques y distancia al tronco.", en: "draft, clashes and distance to the trunk."),
        "ciclo",
    ),
    (
        "projects",
        same("jig projects"),
        msg!(es: "los proyectos que puedes ver.", en: "the projects you can see."),
        "ciclo",
    ),
    (
        "discard",
        msg!(es: "jig discard <ruta>... | --all", en: "jig discard <path>... | --all"),
        msg!(es: "devuelve archivos de tu carpeta a tu base, con una foto antes.", en: "puts files of your folder back to your base, taking a snapshot first."),
        "ciclo",
    ),
    (
        "land",
        msg!(es: "jig land \"por qué\" [--release] [--paths <rutas>] [--notes -] [--follows|--fixes|--relates @N]", en: "jig land \"why\" [--release] [--paths <paths>] [--notes -] [--follows|--fixes|--relates @N]"),
        msg!(es: "tu cambio entra en el tronco como @N; --release suelta la carpeta si entró. En una copia, lo de los demás lo trae jig sync.", en: "your change lands on the trunk as @N; --release frees the folder if it landed. In a copy, jig sync brings the others' changes."),
        "ficha",
    ),
    (
        "test",
        msg!(es: "jig test [--full] [-- comando]", en: "jig test [--full] [-- command]"),
        msg!(es: "comando manual de personas: corre el check del proyecto en tu carpeta.", en: "manual command for people: runs the project's check in your folder."),
        "pruebas",
    ),
    (
        "sync",
        same("jig sync [--detail]"),
        msg!(es: "trae el tronco a tu carpeta y marca lo que choca.", en: "brings the trunk into your folder and marks what clashes."),
        "choques",
    ),
    (
        "resolve",
        msg!(es: "jig resolve <ruta>... [--theirs|--mine]", en: "jig resolve <path>... [--theirs|--mine]"),
        msg!(es: "cierra archivos en conflicto.", en: "closes files in conflict."),
        "choques",
    ),
    (
        "undo",
        msg!(es: "jig undo <foto> [<ruta>...]", en: "jig undo <snapshot> [<path>...]"),
        msg!(es: "vuelve tu carpeta, o solo esas rutas, a un estado anterior (jig photos).", en: "takes your folder, or only those paths, back to an earlier state (jig photos)."),
        "ciclo",
    ),
    (
        "photos",
        same("jig photos"),
        msg!(es: "los estados guardados de tu carpeta.", en: "the saved states of your folder."),
        "ciclo",
    ),
    (
        "release",
        msg!(es: "jig release [<carpeta>] [--discard] [--drop-pending]", en: "jig release [<folder>] [--discard] [--drop-pending]"),
        msg!(es: "suelta tu carpeta al terminar; <carpeta> (id o ruta) suelta otra tuya, sin --discard. --drop-pending además olvida un land sin respuesta y borra los lands en cola.", en: "releases your folder when you are done; <folder> (id or path) releases another of yours, without --discard. --drop-pending also forgets a land with no answer and drops the queued lands."),
        "ciclo",
    ),
    (
        "log",
        msg!(es: "jig log [@A..@B] [ruta] [-n N] [--agent A] [--since 2h] [--text T] [--trunk T]", en: "jig log [@A..@B] [path] [-n N] [--agent A] [--since 2h] [--text T] [--trunk T]"),
        msg!(es: "los cambios del tronco; --text busca en motivos y tareas.", en: "the changes of the trunk; --text searches reasons and tasks."),
        "ficha",
    ),
    (
        "events",
        same("jig events [--after N] [-n N] [--follow]"),
        msg!(es: "el diario del servidor.", en: "the server's journal."),
        "operacion",
    ),
    (
        "mark",
        same("jig mark create|move|delete|list|show"),
        msg!(es: "nombres para un cambio del tronco (las etiquetas de Git).", en: "names for a change of the trunk (Git's tags)."),
        "git",
    ),
    (
        "blame",
        msg!(es: "jig blame [@N] <ruta> [--follow]", en: "jig blame [@N] <path> [--follow]"),
        msg!(es: "qué cambio escribió cada línea.", en: "which change wrote each line."),
        "ficha",
    ),
    (
        "queue",
        same("jig queue"),
        msg!(es: "quién espera para entrar.", en: "who is waiting to land."),
        "ciclo",
    ),
    (
        "tests",
        same("jig tests [@N] [--detail]"),
        msg!(es: "cómo cubrió el verificador un cambio.", en: "how the verifier covered a change."),
        "pruebas",
    ),
    (
        "runs",
        same("jig runs [--before N] [-n N]"),
        msg!(es: "las corridas del verificador.", en: "the verifier's runs."),
        "pruebas",
    ),
    (
        "zones",
        msg!(es: "jig zones [<ruta>]", en: "jig zones [<path>]"),
        msg!(es: "las zonas que piden aprobación.", en: "the zones that ask for approval."),
        "aprobaciones",
    ),
    (
        "tree",
        msg!(es: "jig tree [@N] [<carpeta>]", en: "jig tree [@N] [<folder>]"),
        msg!(es: "lo que hay en una carpeta de un cambio.", en: "what is in a folder of a change."),
        "ficha",
    ),
    (
        "show",
        same("jig show [@N] [--full|--diff]"),
        msg!(es: "la ficha de un cambio.", en: "the card of a change."),
        "ficha",
    ),
    (
        "diff",
        msg!(es: "jig diff [@N | @A..@B] [ruta...] [--stat|--all]", en: "jig diff [@N | @A..@B] [path...] [--stat|--all]"),
        msg!(es: "tu borrador contra su base, o el diff de cambios.", en: "your draft against its base, or the diff of changes."),
        "ficha",
    ),
    (
        "why",
        msg!(es: "jig why <ruta>[:línea]", en: "jig why <path>[:line]"),
        msg!(es: "por qué el código es como es.", en: "why the code is the way it is."),
        "ficha",
    ),
    (
        "search",
        msg!(es: "jig search \"pregunta\" [--changes|--code]", en: "jig search \"question\" [--changes|--code]"),
        msg!(es: "busca por significado en el código y los cambios.", en: "searches the code and the changes by meaning."),
        "buscar",
    ),
    (
        "note",
        msg!(es: "jig note @N \"texto\" [--kind K] | --resolve N3", en: "jig note @N \"text\" [--kind K] | --resolve N3"),
        msg!(es: "añade una nota de revisión a un cambio.", en: "adds a review note to a change."),
        "notas",
    ),
    (
        "cat",
        msg!(es: "jig cat [@N] <ruta>", en: "jig cat [@N] <path>"),
        msg!(es: "el contenido de un archivo en un cambio.", en: "the content of a file in a change."),
        "ficha",
    ),
    (
        "export",
        msg!(es: "jig export [@N | --green] <carpeta>", en: "jig export [@N | --green] <folder>"),
        msg!(es: "escribe el árbol de un cambio en una carpeta.", en: "writes the tree of a change into a folder."),
        "pruebas",
    ),
    (
        "push",
        msg!(es: "jig push <url> <destino> [--new] [--dry-run | --check-tip | --confirm <id>] [--allow-tip-omissions]", en: "jig push <url> <destination> [--new] [--dry-run | --check-tip | --confirm <id>] [--allow-tip-omissions]"),
        msg!(es: "sube el proyecto a otro servidor jig, sin Git. La primera vez (y si cambian las reglas): --dry-run y repite con --confirm <id>; después, jig push <url> <destino> sube solo lo nuevo.", en: "pushes the project to another jig server, without Git. The first time (and if the rules change): --dry-run and repeat with --confirm <id>; after that, jig push <url> <destination> pushes only what is new."),
        "operacion",
    ),
    (
        "git",
        msg!(es: "jig git export <carpeta> | jig git import <repo> --project <nombre>", en: "jig git export <folder> | jig git import <repo> --project <name>"),
        msg!(es: "el puente con Git, opcional: si vienes de Git o quieres seguir usándolo.", en: "the bridge to Git, optional: if you come from Git or want to keep using it."),
        "git",
    ),
    (
        "folders",
        same("jig folders"),
        msg!(es: "las carpetas de trabajo del proyecto; primero las que tienen lands en cola parados o esperando conexión.", en: "the work folders of the project; first those with queued lands that stopped or wait for the connection."),
        "subagentes",
    ),
    (
        "verify",
        same("jig verify [--now [--full] [--wait]]"),
        msg!(es: "estado de la verificación y del verde.", en: "state of the verification and of green."),
        "pruebas",
    ),
    (
        "reapply",
        same("jig reapply @N"),
        msg!(es: "trae un cambio revertido como borrador.", en: "brings a reverted change back as a draft."),
        "revertidos",
    ),
    (
        "remove",
        same("jig remove @N [@M|@A..@B] [--prepare [--grown]] [--all]"),
        msg!(es: "quita un cambio viejo sin perder lo posterior. Sin --prepare solo informa; con él, deja una carpeta con lo que se puede quitar solo ya hecho y la lista del resto. Nada entra solo: termina, prueba y haz land. Si la función creció, pregunta a la persona antes de usar --grown.", en: "takes an old change out without losing what came later. Without --prepare it only reports; with it, it leaves a folder with what can go on its own already done and the list of the rest. Nothing lands on its own: finish, test and land. If the feature grew, ask the person before using --grown."),
        "revertidos",
    ),
    (
        "revert",
        msg!(es: "jig revert @N --reason \"motivo\" [--dry-run]", en: "jig revert @N --reason \"reason\" [--dry-run]"),
        msg!(es: "deshace un cambio que ya entró; --reason es obligatorio (no hace falta con --dry-run).", en: "undoes a change that already landed; --reason is required (not needed with --dry-run)."),
        "revertidos",
    ),
    (
        "repair",
        same("jig repair @N [--once|--recheck] [--wait]"),
        msg!(es: "pide que se repare un cambio revertido.", en: "asks for a reverted change to be repaired."),
        "revertidos",
    ),
    (
        "gc",
        same("jig gc [--dry-run] [--repack] [--verify-blobs]"),
        msg!(es: "recupera disco del almacén; --verify-blobs relee todo y dice qué contenido está dañado.", en: "reclaims disk from the store; --verify-blobs reads everything again and says which content is damaged."),
        "operacion",
    ),
    (
        "leftovers",
        same("jig leftovers"),
        msg!(es: "cuenta los restos de subidas rechazadas.", en: "counts what rejected uploads left behind."),
        "operacion",
    ),
    (
        "board",
        same("jig board"),
        msg!(es: "lo pendiente del proyecto de un vistazo.", en: "what is pending in the project at a glance."),
        "ciclo",
    ),
    (
        "approvals",
        same("jig approvals"),
        msg!(es: "los cambios que esperan aprobación.", en: "the changes waiting for approval."),
        "aprobaciones",
    ),
    (
        "approve",
        same("jig approve A3"),
        msg!(es: "aprueba un cambio (personas).", en: "approves a change (people)."),
        "aprobaciones",
    ),
    (
        "reject",
        same("jig reject A3"),
        msg!(es: "rechaza un cambio (personas).", en: "rejects a change (people)."),
        "aprobaciones",
    ),
    (
        "reclaim",
        same("jig reclaim A3"),
        msg!(es: "trae de vuelta un cambio rechazado.", en: "brings a rejected change back."),
        "aprobaciones",
    ),
    (
        "dash",
        same("jig dash"),
        msg!(es: "el tablero web.", en: "the web board."),
        "operacion",
    ),
    (
        "copy",
        msg!(es: "jig copy <origen> --as <nuevo>", en: "jig copy <source> --as <new>"),
        msg!(es: "copia un proyecto con su historia.", en: "copies a project with its history."),
        "operacion",
    ),
    (
        "derivatives",
        msg!(es: "jig derivatives [<proyecto>]", en: "jig derivatives [<project>]"),
        msg!(es: "quién se copió de quién.", en: "who was copied from whom."),
        "operacion",
    ),
    (
        "project",
        msg!(es: "jig project show|public|server-exec|group|unlink [<proyecto>]", en: "jig project show|public|server-exec|group|unlink [<project>]"),
        msg!(es: "ajustes de un proyecto en el servidor.", en: "settings of a project on the server."),
        "operacion",
    ),
    (
        "backup",
        msg!(es: "jig backup [<destino>] [--list]", en: "jig backup [<destination>] [--list]"),
        msg!(es: "respaldo sin parar el servidor.", en: "backup without stopping the server."),
        "operacion",
    ),
    (
        "restore",
        msg!(es: "jig restore <respaldo> <hogar-nuevo> | --check <respaldo>", en: "jig restore <backup> <new-home> | --check <backup>"),
        msg!(es: "restaura un respaldo (no es `git restore`).", en: "restores a backup (it is not `git restore`)."),
        "operacion",
    ),
    (
        "health",
        same("jig health [--json]"),
        msg!(es: "estado del servidor.", en: "state of the server."),
        "operacion",
    ),
    (
        "service",
        same("jig service install|uninstall|status|print"),
        msg!(es: "jigd como servicio del sistema.", en: "jigd as a system service."),
        "operacion",
    ),
    (
        "disco",
        same("jig disco [estado | crear --gb N | ampliar --gb N | deshacer]"),
        msg!(es: "en Linux sin reflink (ext4): hogar y carpetas en un volumen copy-on-write propio.", en: "on Linux without reflink (ext4): home and folders on a copy-on-write volume of their own."),
        "operacion",
    ),
    (
        "stats",
        same("jig stats [--since 30d] [--by agent,model|human|task]"),
        msg!(es: "tasa de reversión por agente y modelo, y lo que ocupa el proyecto frente a su tope.", en: "revert rate by agent and model, and what the project takes up against its cap."),
        "operacion",
    ),
    (
        "cuts",
        same("jig cuts [<id>] [--all]"),
        msg!(es: "los tropiezos de los agentes con jig.", en: "where agents have stumbled with jig."),
        "operacion",
    ),
    (
        "import",
        msg!(es: "jig import <carpeta> --project <nombre> [--template]", en: "jig import <folder> --project <name> [--template]"),
        msg!(es: "crea un proyecto desde una carpeta, que no toca (jig init la deja además como principal; después, jig main <carpeta>).", en: "creates a project from a folder, which it leaves alone (jig init also makes it the main folder; afterwards, jig main <folder>)."),
        "ciclo",
    ),
    (
        "agent-kit",
        same(
            "jig agent-kit install [--global | --cursor | --print-permissions] | uninstall [--global] | show",
        ),
        msg!(es: "las instrucciones y hooks para agentes.", en: "the instructions and hooks for agents."),
        "kit",
    ),
    (
        "split",
        msg!(es: "jig split --paths <ruta>... --motive \"por qué\" [--then …]", en: "jig split --paths <path>... --motive \"why\" [--then …]"),
        msg!(es: "un borrador mezclado entra como varios cambios.", en: "a mixed draft lands as several changes."),
        "subagentes",
    ),
    (
        "adopt",
        msg!(es: "jig adopt <carpeta-hija>", en: "jig adopt <child-folder>"),
        msg!(es: "toma el borrador de la carpeta de un subagente.", en: "takes the draft of a subagent's folder."),
        "subagentes",
    ),
    (
        "trunk",
        same("jig trunk create|list|show|close"),
        msg!(es: "más de un tronco por proyecto.", en: "more than one trunk per project."),
        "troncos",
    ),
    (
        "graft",
        msg!(es: "jig graft v1@12 \"motivo\" [--squash]", en: "jig graft v1@12 \"reason\" [--squash]"),
        msg!(es: "lleva un cambio de un tronco a otro.", en: "takes a change from one trunk to another."),
        "troncos",
    ),
    (
        "watch",
        same("jig watch"),
        msg!(es: "muestra los cambios nuevos según entran.", en: "shows new changes as they land."),
        "ciclo",
    ),
    (
        "trust",
        msg!(es: "jig trust [--hash <huella> | --always | --revoke]", en: "jig trust [--hash <hash> | --always | --revoke]"),
        msg!(es: "aprueba las órdenes de un proyecto clonado.", en: "approves the commands of a cloned project."),
        "pruebas",
    ),
    (
        "login",
        msg!(es: "jig login <https://servidor>", en: "jig login <https://server>"),
        msg!(es: "entra en el servidor de otra máquina.", en: "signs in to another machine's server."),
        "operacion",
    ),
    (
        "clone",
        msg!(es: "jig clone <https://servidor/proyecto>", en: "jig clone <https://server/project>"),
        msg!(es: "copia un proyecto de un servidor para trabajar aquí.", en: "copies a project of a server to work here."),
        "operacion",
    ),
    (
        "history",
        same("jig history get | drop"),
        msg!(es: "en una copia, get baja la historia entera para que why, blame y log funcionen también sin red, y la mantiene al día; drop la quita y libera el disco.", en: "in a copy, get brings the whole history so that why, blame and log work without a network too, and keeps it up to date; drop takes it out and frees the disk."),
        "operacion",
    ),
    (
        "runner",
        same("jig runner allow|deny|revoke <iss-url> <id>"),
        msg!(es: "qué runners atienden este proyecto.", en: "which runners serve this project."),
        "operacion",
    ),
    (
        "hook",
        msg!(es: "jig hook <evento>", en: "jig hook <event>"),
        msg!(es: "lo llama Claude Code; no es para personas.", en: "Claude Code calls it; not for people."),
        "kit",
    ),
    (
        "config",
        same("jig config lang [en|es] | auto-photos [on|off]"),
        msg!(es: "tus ajustes: el idioma de jig y las fotos automáticas (en un clon, tras reiniciar el equipo vuelven con tu siguiente orden de jig); sin valor, dice cuál es.", en: "your settings: the language of jig and automatic snapshots (in a clone, after the computer restarts they come back with your next jig command); with no value, says which it is."),
        "operacion",
    ),
    (
        "version",
        same("jig --version"),
        msg!(es: "la versión de jig y la del servidor, si responde.", en: "the version of jig and of the server, if it answers."),
        "operacion",
    ),
    (
        "update",
        same("jig update [--check] [--json]"),
        msg!(es: "instala un jig más nuevo desde la dirección que configures (firmado; no hay ninguna por omisión).", en: "installs a newer jig from the address you configure (signed; there is none by default)."),
        "operacion",
    ),
    (
        "help",
        msg!(es: "jig help [tema o comando]  ·  jig <comando> --help", en: "jig help [topic or command]  ·  jig <command> --help"),
        msg!(es: "esta ayuda.", en: "this help."),
        "ciclo",
    ),
];

/// The help of one command.
pub fn command(name: &str) -> Option<String> {
    COMMANDS
        .iter()
        .find(|c| c.0 == name)
        .map(|(_, usage, what, topic)| {
            let (usage, what) = (usage.get(), what.get());
            tr!(
                es: "{usage}\n  {what}\nMás: jig help {topic}. Con --json, la respuesta como objeto.\n",
                en: "{usage}\n  {what}\nMore: jig help {topic}. With --json, the answer as an object.\n"
            )
        })
}

const OVERVIEW: jig_types::lang::Text = msg!(es: "jig es el control de versiones de este proyecto (no hay Git). El ciclo:
  1. jig start \"tarea\"     te da una carpeta propia (la primera línea es su ruta)
  2. edita ahí              con tus herramientas de siempre
  3. jig land \"por qué\"    entra tu cambio como @N; el servidor lo une con el tronco
Proyecto nuevo: jig init (desde su carpeta). jig open dice dónde está tu carpeta. De otra máquina: jig login y jig clone.
La carpeta de jig init o jig clone es la principal: siempre al día; la persona trabaja ahí y entra con jig land, y cada agente usa jig start (jig help main).
Subir el proyecto a otro servidor jig: jig push <url> <destino> (jig help push). No hace falta Git.
jig <comando> --help explica cada comando; jig --version, la versión. ¿Vienes de Git o quieres seguir usándolo? jig help git.
El servidor verifica lo que entra, después de entrar, según el modo del proyecto (jig verify lo dice), y solo si el proyecto tiene verificación ([verify] en jig.toml); con [verify] agents_test = false no corras pruebas: las corre el servidor.
En una copia de un servidor, jig avisa al terminar una orden si hay cambios nuevos; jig watch los muestra según entran, mientras corra.
jig diff muestra tu borrador contra su base; jig diff @N (o jig show @N --diff) el diff por archivo de un cambio; jig diff @A..@B (o @A..) la diferencia neta entre dos estados del tronco. --stat: solo la lista con +/-; --all: todo el texto (sin el tope de 120 KB).
Cuando algo falla, la salida dice el siguiente paso. Temas: jig help <tema>, con tema = ",
en: "jig is the version control of this project (there is no Git). The cycle:
  1. jig start \"task\"     gives you a folder of your own (the first line is its path)
  2. edit there            with your usual tools
  3. jig land \"why\"       your change lands as @N; the server merges it with the trunk
New project: jig init (from its folder). jig open says where your folder is. From another machine: jig login and jig clone.
The folder of jig init or jig clone is the main one: always up to date; the person works there and lands with jig land, and each agent uses jig start (jig help main).
Push the project to another jig server: jig push <url> <destination> (jig help push). Git is not needed.
jig <command> --help explains each command; jig --version, the version. Coming from Git, or want to keep using it? jig help git.
The server verifies what lands, after it lands, as the project's mode says (jig verify tells), and only if the project has verification ([verify] in jig.toml); with [verify] agents_test = false do not run tests: the server runs them.
In a copy of a server's project, jig says at the end of a command whether there are new changes; jig watch shows them as they land, while it runs.
jig diff shows your draft against its base; jig diff @N (or jig show @N --diff) the diff per file of one change; jig diff @A..@B (or @A..) the net difference between two states of the trunk. --stat: only the list with +/-; --all: the whole text (without the 120 KB cap).
When something fails, the output says the next step. Topics: jig help <topic>, with topic = ");

/// The text of `jig help [topic]`.
pub fn text(topic: Option<&str>) -> String {
    match topic {
                None => format!(
            "{}\n\n{}{}.\n",
            msg!(es: USAGE, en: USAGE_EN).get(),
            OVERVIEW.get(),
            TOPICS.join(", ")
        ),
                Some("ciclo") => msg!(es: "El ciclo: jig start \"tarea\" → editar en tu carpeta → jig land \"por qué\" → jig release al terminar (jig land no libera tu carpeta; jig land \"por qué\" --release entra y la suelta; jig release se niega si algo no entró, y --discard lo suelta: el borrador queda en una foto).
jig status dice qué llevas (borrador, choques, distancia al tronco); --no-photo no guarda foto de la carpeta (para programas que refrescan a menudo). jig sync trae lo nuevo del tronco.
jig projects lista los proyectos que puedes ver.
La carpeta principal (la de jig init o jig clone, o la que adoptes con jig main <carpeta>) es de la persona: se pone al día sola cuando no hay nada a medias, no se suelta con jig release y jig nunca la borra. A los agentes, el gancho de su herramienta les impide escribir en ella (jig help kit; jig main dice si está encendido).
Deshacer en tu carpeta: jig discard <ruta>... (o --all) devuelve archivos a tu base (como git restore / git checkout -- .) y guarda antes una foto;
jig photos / jig undo <foto> vuelven a un estado anterior (como git reset --hard a una foto); jig cat --base <ruta> enseña cómo estaba. Además, jigd guarda solo una foto cuando tu carpeta deja de cambiar (en jig photos, «automática»; jig config auto-photos off las apaga). En un clon, tras reiniciar el equipo vuelve a guardarlas desde tu siguiente orden de jig. Lo ya
entrado se deshace con jig revert @N --reason \"motivo\". Nunca edites fuera de tu carpeta.
Para un cambio que merezca explicación: jig land \"motivo corto\" --notes - --follows @N <<'EOF' … EOF (la nota por la entrada estándar; jig help ficha).
Un motivo de más de 500 caracteres no se rechaza: lo que no cabe queda entero al principio de las notas.
Siguiente paso: jig start \"tarea\".\n", en: "The cycle: jig start \"task\" → edit in your folder → jig land \"why\" → jig release when done (jig land does not release your folder; jig land \"why\" --release lands and releases it; jig release refuses if something did not land, and --discard lets it go: the draft stays in a snapshot).
jig status says what you carry (draft, clashes, distance to the trunk); --no-photo takes no snapshot of the folder (for programs that refresh often). jig sync brings what is new in the trunk.
jig projects lists the projects you can see.
The main folder (that of jig init or jig clone, or the one you adopt with jig main <folder>) is the person's: it updates itself when nothing is half done, jig release does not release it and jig never deletes it. The hook of their tool keeps agents from writing in it (jig help kit; jig main says whether it is on).
Undoing in your folder: jig discard <path>... (or --all) puts files back to your base (like git restore / git checkout -- .) and takes a snapshot first;
jig photos / jig undo <snapshot> go back to an earlier state (like git reset --hard to a snapshot); jig cat --base <path> shows how it was. jigd also keeps a snapshot by itself when your folder stops changing (“automatic” in jig photos; jig config auto-photos off turns them off). In a clone, after the computer restarts it takes them again from your next jig command. What has
already landed is undone with jig revert @N --reason \"reason\". Never edit outside your folder.
For a change that deserves an explanation: jig land \"short reason\" --notes - --follows @N <<'EOF' … EOF (the note on standard input; jig help ficha).
A reason over 500 characters is not refused: what does not fit stays whole at the start of the notes.
Next step: jig start \"task\".\n").get()
            .to_string(),
        Some("trust") => msg!(es: "jig trust [--hash <huella> | --always | --revoke]
Aprueba las órdenes que el jig.toml de un proyecto clonado quiere correr en esta máquina. Se piden en una terminal.
  jig trust                 las muestra y pregunta
  jig trust --hash <huella> lo mismo, solo si el conjunto sigue siendo ese; única forma cuando las órdenes no caben en la pantalla
  jig trust --always        no volver a preguntar para ese servidor y proyecto
  jig trust --revoke        quitar las aprobaciones
Alcance: impide que un SERVIDOR haga que tu máquina ejecute órdenes. NO impide nada a un agente que corre con tu usuario:
puede aprobar por ti.\n", en: "jig trust [--hash <hash> | --always | --revoke]
Approves the commands that the jig.toml of a cloned project wants to run on this machine. They are asked for in a terminal.
  jig trust                 shows them and asks
  jig trust --hash <hash>   the same, only if the set is still that one; the only way when the commands do not fit on the screen
  jig trust --always        do not ask again for that server and project
  jig trust --revoke        remove the approvals
Scope: it keeps a SERVER from making your machine run commands. It does NOT keep an agent running as your user from anything:
it can approve for you.\n").get()
            .to_string(),
        Some("claves") => msg!(es: "El filtro de claves viene apagado: sin [scan] en jig.toml, jig land, push, git upload, import y clone no frenan .env, archivos de clave ni claves escritas, y un proyecto público no avisa.
Para encenderlo, copia esto en el jig.toml del proyecto y entra ese cambio con jig land \"encender el filtro de claves\":

[scan]
env = \"block\"
keys = \"block\"

Cada clase es \"off\", \"warn\" (entra y avisa) o \"block\" (no entra): env, keys, email, ip, home, people. Lo que [scan] no diga queda apagado.
Para dejar pasar un archivo, con su razón:

[[scan.allow]]
class = \"keys\"
path = \"tests/**\"
reason = \"claves inventadas de las pruebas\"

El aviso de proyecto público va con env o keys en \"warn\" o \"block\"; public_warning = true o false lo fija.
Encenderlo no saca lo que ya entró: una clave que entró queda en la historia y hay que cambiarla.\n", en: "The secrets filter is off by default: without [scan] in jig.toml, jig land, push, git upload, import and clone do not stop .env files, key files or keys written out, and a public project gives no notice.
To turn it on, copy this into the project's jig.toml and land that change with jig land \"turn on the secrets filter\":

[scan]
env = \"block\"
keys = \"block\"

Each class is \"off\", \"warn\" (lands with a notice) or \"block\" (does not land): env, keys, email, ip, home, people. What [scan] does not say stays off.
To let a file through, with its reason:

[[scan.allow]]
class = \"keys\"
path = \"tests/**\"
reason = \"made-up keys of the tests\"

The public project notice goes with env or keys on \"warn\" or \"block\"; public_warning = true or false fixes it.
Turning it on does not take out what already landed: a key that landed stays in the history and has to be changed.\n").get()
            .to_string(),
        Some("choques" | "conflictos") => msg!(es: "Si jig land dice Conflict (código 3) otro cambió lo mismo.
Si la primera línea dice «Dejé las marcas en …», tus archivos ya las tienen (el resto de la carpeta no se tocó)
y empiezas en el paso 2. Antes se guardó una foto. Si no lo dice, empieza en el 1:
  1. jig sync        trae el tronco y separa «llegó del tronco», «tuyo» y «en conflicto». En cada archivo de texto que choca
                     deja lo ya unido y marca solo los tramos que chocan: <<<<<<< mine (lo tuyo) · ||||||| base (como estaba antes) · ======= · >>>>>>> theirs (lo del tronco)
  2. edita cada tramo marcado: deja solo el texto final y borra TODAS las líneas de marca (<<<<<<<, |||||||, =======, >>>>>>>)
  3. jig resolve <ruta>   cierra el archivo con tu edición (se niega si quedan marcas)
  4. jig land \"por qué\" otra vez
Último recurso, para borrados, binarios o si no quieres nada de un lado: jig resolve <ruta> --theirs (el archivo entero del tronco; pierdes TODOS tus
cambios en él) o --mine (el tuyo; pierdes los del tronco). La salida dice cuántas líneas descartó.
Antes de decidir: jig why <ruta> y jig show @N explican por qué el código del tronco es como es; jig diff @N muestra lo que cambió.\n", en: "If jig land says Conflict (code 3) someone else changed the same thing.
If the first line says “I left the marks in …”, your files already have them (the rest of the folder was not touched)
and you start at step 2. A snapshot was saved first. If it does not say so, start at 1:
  1. jig sync        brings the trunk and separates “came from the trunk”, “yours” and “in conflict”. In each text file that clashes
                     it leaves what is already merged and marks only the stretches that clash: <<<<<<< mine (yours) · ||||||| base (as it was before) · ======= · >>>>>>> theirs (the trunk's)
  2. edit each marked stretch: leave only the final text and delete ALL the mark lines (<<<<<<<, |||||||, =======, >>>>>>>)
  3. jig resolve <path>   closes the file with your edit (it refuses if marks remain)
  4. jig land \"why\" again
Last resort, for deletions, binaries or if you want nothing from one side: jig resolve <path> --theirs (the trunk's whole file; you lose ALL your
changes in it) or --mine (yours; you lose the trunk's). The output says how many lines it discarded.
Before deciding: jig why <path> and jig show @N explain why the trunk's code is the way it is; jig diff @N shows what changed.\n").get()
            .to_string(),
        Some("revertidos") => msg!(es: "Si el servidor revierte tu cambio (jig status lo avisa): rompía el tronco según las pruebas que corre él.
  jig show @N        el informe: qué pruebas fallaron y su salida
  jig reapply @N     trae tu cambio como borrador a una carpeta nueva
  arréglalo y jig land \"por qué\" --fixes @N
Si jig status dice «@N retenido», nadie lo revirtió todavía: jig revert @N --reason \"motivo\" (antes enseña qué deshace y qué cambios
posteriores tocan lo mismo; --dry-run solo enseña) o entra un arreglo.
Si el proyecto tiene reparador, puede que uno reintente tu cambio solo: jig verify dice cómo va («reparación de @N»); si entra o
está en marcha, no lo rehagas a la vez. jig repair @N [--once] [--wait] lo pide a mano; si el servidor rechazó el arreglo del modelo y el paquete se conservó, jig repair @N --recheck lo vuelve a comprobar sin llamar al modelo.
Si el tronco tiene un incidente que no es tuyo, sigue trabajando y entrando cambios: no tienes que arreglarlo.\n", en: "If the server reverts your change (jig status says so): it broke the trunk according to the tests it runs.
  jig show @N        the report: which tests failed and their output
  jig reapply @N     brings your change as a draft into a new folder
  fix it and jig land \"why\" --fixes @N
If jig status says “@N held”, nobody has reverted it yet: jig revert @N --reason \"reason\" (it first shows what it undoes and which later
changes touch the same; --dry-run only shows) or land a fix.
If the project has a repairer, it may retry your change by itself: jig verify says how it goes (“repair of @N”); if it lands or
is running, do not redo it at the same time. jig repair @N [--once] [--wait] asks for it by hand; if the server rejected the model's fix and the package was kept, jig repair @N --recheck checks it again without calling the model.
If the trunk has an incident that is not yours, keep working and landing changes: you do not have to fix it.\n").get()
            .to_string(),
        Some("aprobaciones") => msg!(es: "Un land que toca una zona delicada sale con código 6: «pendiente de aprobación» (A3). Lo decide una persona.
  Tu carpeta queda libre: sigue con otra cosa.
  jig approvals          dice cuándo hubo decisión
  jig reclaim A3         si lo rechazaron, trae el cambio de vuelta a tu carpeta
Aprobar o rechazar (jig approve, jig reject) es de personas; no lo hagas tú.
Pedir revisión aunque ninguna zona la exija:
  jig land \"por qué\" --review [--review-reason \"qué mirar\"]   (también jig graft … --review)
  jig approvals          el id (A3); jig diff A3 [ruta] enseña lo pendiente
  jig reject A3 \"lo retiro\" retira tu propia petición\n", en: "A land that touches a sensitive zone exits with code 6: “pending approval” (A3). A person decides.
  Your folder is free: go on with something else.
  jig approvals          says when there was a decision
  jig reclaim A3         if it was rejected, brings the change back to your folder
Approving or rejecting (jig approve, jig reject) is for people; do not do it yourself.
To ask for a review even if no zone requires it:
  jig land \"why\" --review [--review-reason \"what to look at\"]   (also jig graft … --review)
  jig approvals          the id (A3); jig diff A3 [path] shows what is pending
  jig reject A3 \"I withdraw it\" withdraws your own request\n").get()
            .to_string(),
        Some("notas") => msg!(es: "Notas después de entrar (revisión independiente):
  jig note @N \"texto\" --kind review-ok|review-concern|info [--notes-file f]
  jig note @N --resolve N3      cierra una review-concern
Una review-concern abierta aparece en jig status del autor y en jig board. No reescribe el cambio: solo se añade a su ficha.\n", en: "Notes after landing (independent review):
  jig note @N \"text\" --kind review-ok|review-concern|info [--notes-file f]
  jig note @N --resolve N3      closes a review-concern
An open review-concern shows in the author's jig status and in jig board. It does not rewrite the change: it is only added to its card.\n").get()
            .to_string(),
        Some("ficha") => msg!(es: "La ficha de un cambio (jig show @N): lo que dice el agente (motivo, notas, enlaces) aparte de lo que comprobó el servidor
(check, zonas, verificación, reversión, aprobación). Al entrar:
  jig land \"motivo\" --notes - <<'EOF' … EOF   (la forma preferida: la nota por la entrada estándar, sin archivo en la carpeta)
  (--notes-file nota.md también vale; si nota.md está dentro de la carpeta, jig lo deja fuera del cambio y lo borra)
                     --follows @N --fixes @N --relates @N   (enlaces; el servidor añade reverts, reapplies, batch-with...)
                     --author \"Ana <ana@x.com>\"   (el cambio lo escribió otra persona: exige permiso act_as; la ficha guarda el autor declarado y quién lo unió, comprobado)
Consultar: jig show @N (jig show @N --diff o jig diff @N [ruta]: el diff por archivo; jig diff @A..@B [ruta]: el neto de un rango; --stat resumen, --all todo el texto), jig log <ruta> --agent <a> --since 2h (una carpeta lista lo de dentro), jig why <ruta>[:línea] (en tu carpeta, o con --folder <carpeta>, habla de tu borrador: las líneas tuyas salen «sin entrar todavía»). Todo acepta --json; jig show @N --diff --json trae la ficha y el diff por tramos en una respuesta.\n", en: "The card of a change (jig show @N): what the agent says (reason, notes, links) apart from what the server checked
(check, zones, verification, revert, approval). When landing:
  jig land \"reason\" --notes - <<'EOF' … EOF   (the preferred way: the note on standard input, with no file in the folder)
  (--notes-file note.md also works; if note.md is inside the folder, jig leaves it out of the change and deletes it)
                     --follows @N --fixes @N --relates @N   (links; the server adds reverts, reapplies, batch-with...)
                     --author \"Ana <ana@x.com>\"   (someone else wrote the change: needs the act_as permission; the card keeps the declared author and who landed it, checked)
To look: jig show @N (jig show @N --diff or jig diff @N [path]: the diff per file; jig diff @A..@B [path]: the net of a range; --stat summary, --all the whole text), jig log <path> --agent <a> --since 2h (a folder lists what is inside), jig why <path>[:line] (in your folder, or with --folder <folder>, it speaks of your draft: your lines show as “not landed yet”). Everything accepts --json; jig show @N --diff --json brings the card and the diff by hunks in one answer.\n").get()
            .to_string(),
        Some("pruebas") => msg!(es: "Quién prueba: el servidor, después de entrar («unir primero, probar después»), según el modo del proyecto (en manual, solo con jig verify --now). Solo si el proyecto tiene verificación; sin ella nada se prueba solo.
  Con [verify] agents_test = false los agentes pueden compilar y correr la comprobación o el lint del proyecto,
  pero no pruebas.
  jig trust           aprueba las órdenes de jig.toml de un proyecto clonado antes de que corran aquí (--always, --revoke)
  jig test            comando manual de personas: pone al día y corre el check o [commands] agent_test si el proyecto los declara
  jig test --full     corre la batería completa (solo si una persona lo pide)
  jig verify          estado de la verificación (@verde y @verde-completo); con el tronco en rojo, el tramo del registro que falló; jig verify --now pide una corrida
  Si sale «Sin verde en @N» porque nunca hubo un verde, no se culpa a nadie: arregla las pruebas de la punta con un cambio nuevo (jig land) y pide jig verify --now.
  Con [verify] full_when_idle = true, el servidor corre la batería completa sobre una punta en verde rápido cuando no hay nada más que hacer (una vez por punta; un cambio nuevo la corta).
  jig verify --now --full [--wait]   pide la batería completa aunque la punta ya esté en verde rápido
  jig verify --forget-receipts [@N]   un verde por comprobante reusa la corrida de ese mismo árbol; con esto vuelve a correr
  jig verify --accept-rules @N --reason \"…\"   solo una persona, en su terminal: dejan de valer las reglas de verde anteriores a @N
    (--wait y export --verify vuelven si no hay runner; --queue-timeout <s> limita la espera a que uno la tome, 600)
  jig verify --cancel   mata la corrida en marcha (también la búsqueda de culpable) sin culpar ni revertir a nadie
  jig export --include-private <carpeta>    también lo que [export] private de jig.toml reserva (sin ello, falla)
  jig export --skip-export-scan <carpeta>   sin las reglas de contenido; no va con --push y queda en events
  jig export --green [--verify] <carpeta>   exporta el último verde que pide [verify] green (full por defecto; affected; check); con --verify lo consigue antes. --green=full y --green=fast lo fuerzan
Las zonas delicadas y los cambios revertidos exigen pruebas, pero las corre el servidor dentro del land.\n", en: "Who tests: the server, after landing (“merge first, test later”), as the project's mode says (in manual, only with jig verify --now). Only if the project has verification; without it nothing is tested by itself.
  With [verify] agents_test = false agents may compile and run the project's check or lint,
  but no tests.
  jig trust           approves the jig.toml commands of a cloned project before they run here (--always, --revoke)
  jig test            manual command for people: brings you up to date and runs the check or [commands] agent_test if the project declares them
  jig test --full     runs the full suite (only if a person asks)
  jig verify          state of the verification (@verde and @verde-completo); with the trunk red, the part of the log that failed; jig verify --now asks for a run
  If it says “No green at @N” because there has never been a green, nobody is blamed: fix the tip's tests with a new change (jig land) and ask for jig verify --now.
  With [verify] full_when_idle = true, the server runs the full suite on a fast-green tip when there is nothing else to do (once per tip; a new change cuts it off).
  jig verify --now --full [--wait]   asks for the full suite even if the tip is already fast green
  jig verify --forget-receipts [@N]   a green by receipt reuses the run of that very tree; this makes it run again
  jig verify --accept-rules @N --reason \"…\"   only a person, in their terminal: the green rules older than @N stop applying
    (--wait and export --verify return if there is no runner; --queue-timeout <s> limits the wait for one to take it, 600)
  jig verify --cancel   kills the run in progress (also the culprit search) without blaming or reverting anyone
  jig export --include-private <folder>    also what [export] private of jig.toml holds back (without it, it fails)
  jig export --skip-export-scan <folder>   without the content rules; does not go with --push and is kept in events
  jig export --green [--verify] <folder>   exports the last green that [verify] green asks for (full by default; affected; check); with --verify gets it first. --green=full and --green=fast force it
Sensitive zones and reverted changes require tests, but the server runs them within the land.\n").get()
            .to_string(),
        Some("codigos") => msg!(es: "Códigos de salida: 0 bien · 1 otro error · 2 argumento inválido o no es una carpeta de jig · 3 Conflict (jig help choques)
· 4 rechazado por check o zona (arregla y jig land otra vez) · 5 reintentable (repite el comando) · 6 pendiente de aprobación (jig help aprobaciones)
· 7 nada que entrar · 8 no se puede (Unsupported; jig test con [verify] agents_test = false: no corras pruebas; las corre el servidor antes del release) · 9 Gone (el cursor ya no está) · 10 Forbidden (falta un permiso: la salida dice cuál) · 11 Closed (tronco cerrado) · 12 TrunkLimit (demasiados troncos abiertos) · 13 sin espacio (QuotaExceeded: el proyecto pasó su tope de disco; o el disco está lleno: libera espacio y repite) · 14 esperando aprobación humana (jig trust: no reintentes, pídelo a tu persona).\n", en: "Exit codes: 0 fine · 1 other error · 2 invalid argument or not a jig folder · 3 Conflict (jig help choques)
· 4 rejected by check or zone (fix it and jig land again) · 5 retryable (repeat the command) · 6 pending approval (jig help aprobaciones)
· 7 nothing to land · 8 not possible (Unsupported; jig test with [verify] agents_test = false: do not run tests; the server runs them before the release) · 9 Gone (the cursor is no longer there) · 10 Forbidden (a permission is missing: the output says which) · 11 Closed (trunk closed) · 12 TrunkLimit (too many open trunks) · 13 no space (QuotaExceeded: the project passed its disk cap; or the disk is full: free some space and run it again) · 14 waiting for human approval (jig trust: do not retry, ask your person).\n").get()
            .to_string(),
        Some("buscar") => msg!(es: "Búsqueda por significado, en lenguaje natural y local (nada sale de la máquina):
  jig search \"¿dónde se calcula la IP del cliente?\"     archivos con líneas (ruta:inicio-fin) y cambios @N parecidos
  jig search \"...\" --code | --changes                   solo código o solo cambios (motivo, tarea, notas)
  jig search \"...\" -n 5 --json                          cuántos por lista; --json trae un objeto estable
  jig search --status                                    estado del índice (tras la primera pregunta, cada land entra en él en segundo plano)
  jig search --reindex                                   lo reconstruye desde cero (siempre se puede)
Sin modelo de vectores instalado responde con búsqueda léxica (palabras y trozos de palabra parecidos, no sinónimos) y lo dice en la
primera línea; con modelo, por significado. Después lee lo hallado con jig cat <ruta> o jig show @N.
Lo que va tras -- es la pregunta, aunque empiece por --: jig search -- \"--release\".
Para el modelo (lo hace quien administra la máquina), desde el código fuente de jig:
  cd embed && cargo build --release --features metal      metal usa la GPU de macOS; sin él, CPU
  cp target/release/jig-embed ~/.jig/bin/                 (o la ruta en JIG_EMBED_BIN)
  y config.json, tokenizer.json y model.safetensors de huggingface.co/intfloat/multilingual-e5-small en
  ~/.jig/models/embed (o la carpeta de JIG_EMBED_MODEL_DIR).\n", en: "Search by meaning, in natural language and local (nothing leaves the machine):
  jig search \"where is the client's IP worked out?\"   files with lines (path:start-end) and similar @N changes
  jig search \"...\" --code | --changes                   only code or only changes (reason, task, notes)
  jig search \"...\" -n 5 --json                          how many per list; --json brings a stable object
  jig search --status                                    state of the index (after the first question, each land goes into it in the background)
  jig search --reindex                                   rebuilds it from scratch (always possible)
Without a vector model installed it answers with lexical search (similar words and pieces of words, not synonyms) and says so on the
first line; with a model, by meaning. Then read what was found with jig cat <path> or jig show @N.
What follows -- is the question, even when it starts with --: jig search -- \"--release\".
For the model (whoever administers the machine does it), from jig's source code:
  cd embed && cargo build --release --features metal      metal uses the macOS GPU; without it, CPU
  cp target/release/jig-embed ~/.jig/bin/                 (or the path in JIG_EMBED_BIN)
  and config.json, tokenizer.json and model.safetensors of huggingface.co/intfloat/multilingual-e5-small in
  ~/.jig/models/embed (or the folder of JIG_EMBED_MODEL_DIR).\n").get()
            .to_string(),
        Some("troncos") => msg!(es: "Varios troncos por proyecto (petición P1). Un proyecto tiene `principal` y los troncos con nombre y propósito que se creen
(pocos: [trunks] max, 8 por defecto). Cada uno es lineal, con su @1, @2…, su verde, su cola y su enjambre. Un cambio de otro tronco se escribe
tronco@N (v1@12, v1@verde, v1@10..20); un @N pelado es del tronco de tu carpeta, o de principal.
  jig trunk create v1 --from principal@50 --purpose \"mantenimiento 1.x\"    nace con el árbol de ese cambio; no copia contenido
  jig trunk list · jig trunk show v1      qué hay y qué falta por injertar
  jig start \"tarea\" --trunk v1           carpeta atada a v1 (cambiar de tronco = jig release y jig start)
  jig graft v1@12 \"motivo\" [--squash]    desde una carpeta del destino: lleva v1@12 (o v1@10..v1@20, cambio por cambio o en uno)
                                          como un land normal con enlace al origen; si choca, jig resolve <ruta> y jig land
  jig trunk close v1 [--grafted-to principal]    cierra: solo lecturas (Closed, salida 11); no se reabre
Un tronco external o propuesta/* sin cambios ni carpetas durante [trunks] idle_close (14d; por prefijo con idle_close_by) se cierra solo. Crear, cerrar e injertar piden el
permiso trunk (Forbidden, salida 10); superar el máximo es TrunkLimit (salida 12). Siguiente paso: jig trunk list.\n", en: "Several trunks per project (request P1). A project has `principal` and the trunks with a name and a purpose that are created
(few: [trunks] max, 8 by default). Each one is linear, with its @1, @2…, its green, its queue and its swarm. A change of another trunk is written
trunk@N (v1@12, v1@verde, v1@10..20); a bare @N is of the trunk of your folder, or of principal.
  jig trunk create v1 --from principal@50 --purpose \"1.x maintenance\"    starts with the tree of that change; copies no content
  jig trunk list · jig trunk show v1      what there is and what is left to graft
  jig start \"task\" --trunk v1            folder tied to v1 (changing trunk = jig release and jig start)
  jig graft v1@12 \"reason\" [--squash]     from a folder of the destination: takes v1@12 (or v1@10..v1@20, change by change or in one)
                                          as a normal land with a link to the origin; if it clashes, jig resolve <path> and jig land
  jig trunk close v1 [--grafted-to principal]    closes: reads only (Closed, exit 11); it is not reopened
An external or propuesta/* trunk with no changes or folders for [trunks] idle_close (14d; by prefix with idle_close_by) closes by itself. Creating, closing and grafting need the
trunk permission (Forbidden, exit 10); going over the maximum is TrunkLimit (exit 12). Next step: jig trunk list.\n").get()
            .to_string(),
        Some("operacion") => msg!(es: "Operación del servidor (para quien lo administra, no para agentes):
  jig copy <origen> --as <nuevo> [--until @N] [--no-notes] [--share-store=clone|link|none]   copia un proyecto con su historia y sus notas
        (un derivado); los @N hasta el corte son los mismos cambios. clone (reflink) es lo normal; link enlaza los blobs; none copia los bytes.
        No copia carpetas, aprobaciones ni verde. Necesita leer el origen y poder crear proyectos.
  jig derivatives [<proyecto>] · jig project show [<proyecto>]   quién se copió de quién y con quién comparte contenidos
  jig project public [<proyecto>] [--off]   deja leer el proyecto sin token (solo lectura, con límites de uso); privado por defecto
  jig project server-exec <proyecto> on|off  permite (o no) que el servidor ejecute los comandos del proyecto; uno creado por red nace en off (con on, quien pueda hacer land ejecuta código en el servidor)
  jig project unlink <proyecto>             un proyecto que recibe subidas (jig push) deja de recibirlas y admite land; no se puede deshacer
  jig project group <proyecto> [<grupo>]   de qué grupo son los runners que trabajan en él (administración); sin él, ninguno salvo `jig runner allow`
  jig runner revoke <iss-url> <sub>   deja de atender a ese runner de ese emisor
  jig backup [<destino>] [--project P] [--keep N] [--quick] [--full]   respaldo consistente sin parar jigd: fija el registro en un punto, copia (clona
        si el disco puede) blobs y estado, y lo verifica (cada registro por su CRC, cada blob por su hash BLAKE3). Destino por omisión:
        $JIG_BACKUPS o ~/.jig-backups. --keep N conserva solo los N más nuevos. --list los muestra. Programable: docs/PUESTA-EN-SERVICIO.md.
        Lo que el último respaldo de este destino ya comprobó y no cambió no se vuelve a leer, pase el tiempo que pase (restore sí
        verifica todo). Se relee entero si ese apunte falta o no cuadra, si falta o cambió algo de lo apuntado, y con --full.
  jig restore <respaldo> <hogar-nuevo> [--project P] [--no-folders] [--server-exec on] [--revoked-from H]   verifica todo el respaldo y solo entonces escribe; nunca sobre un hogar
        existente. jig restore --check <respaldo> solo verifica. <respaldo> puede ser la carpeta de respaldos (toma el más reciente).
        Un proyecto de un respaldo que no dice server_exec queda en off; --server-exec on lo deja en on (un off guardado se conserva).
  jig update [--check]                  instala (--check: solo dice si hay) un jig y un jigd más nuevos. Dirección: update_url en
        <hogar>/config o JIG_UPDATE_URL (sin ella no hace nada). Exige la firma ed25519 del manifiesto (update_key o JIG_UPDATE_KEY, o la
        compilada) y el sha256 de cada binario; lo anterior queda como .old y solo reinicia jigd si lo lleva jig service.
  jig login <https://servidor>          entra en el servidor de otra máquina; después --server <url> o JIG_REMOTE para log, show, diff, cat
  jig push <url> <destino> [--new]      sube el proyecto a otro servidor jig, sin Git: primero --dry-run y repite con --confirm <id>; luego, solo lo nuevo
  jig clone <https://servidor/proyecto> [<carpeta>]   copia del proyecto para trabajar aquí (start, sync, land, release); el land entra en el servidor; uno público se clona sin jig login, de solo lectura
        <carpeta> (nueva o vacía; sin ella, ./<proyecto>, solo en una terminal y sin JIG_AGENT) queda como carpeta principal: cd ahí, edita, jig land.
  jig history get | drop                en una copia: baja la historia entera (why, blame y log funcionan entonces sin red) o la quita; get dice antes cuánto falta y, si se corta, repetirlo sigue por donde iba.
  jig service install|uninstall|status|print [--label L] [--work D] [--dash P] [--takeover] [--no-start] [--system] [--linger]
        jigd como servicio: LaunchAgent en macOS, unidad de systemd en Linux, con reinicio automático y logs en <hogar>/jigd.out y jigd.err.
  jig health [--json] [--backups <carpeta>] [--max-backup-age 36h]   servidor, proyectos, cola de land, @verde y @verde-completo con su edad,
        verificación pendiente, disco y almacén. Código de salida 0 sano, 1 atención, 2 crítico o caído. Con --dash, GET /healthz responde solo ok o crit; los avisos, aquí.
  jig stats [@A..@B] [--since 30d] [--by agent,model|human|task] [--detail] [--agent A] [--model M] [--human H] [--task T]
        [--recent 7d --previous 30d | --every N] [-n N] [--json]   tasa de reversión: por agente y por modelo, cuántos cambios entraron,
        cuántos revirtió el verificador, incidentes en que fue el culpable, reaplicados y la tendencia (7 días contra los 30 anteriores, o por
        bloques de N cambios). El agente se agrupa por su sesión; --detail separa los subagentes (sesión/subagente).
  jig cuts [<id>] [--all | --resolved] [--order recent] [--since 7d] [--op OP] [-n N] [--detail]   los tropiezos de los agentes con jig
        (errores del servidor y del cliente: tiempo agotado, Too many open files, servidor caído, comando mal usado), agrupados por firma con
        su cuenta. jig cuts resolve <id> @N lo marca arreglado por ese cambio; si reaparece en un binario nuevo se reabre solo.
        jig cuts reopen <id> lo abre a mano.\n", en: "Server operation (for whoever administers it, not for agents):
  jig copy <source> --as <new> [--until @N] [--no-notes] [--share-store=clone|link|none]   copies a project with its history and its notes
        (a derivative); the @N up to the cut are the same changes. clone (reflink) is the norm; link links the blobs; none copies the bytes.
        It copies no folders, approvals or green. It needs to read the source and be able to create projects.
  jig derivatives [<project>] · jig project show [<project>]   who was copied from whom and whom it shares contents with
  jig project public [<project>] [--off]   lets the project be read without a token (read only, with usage limits); private by default
  jig project server-exec <project> on|off  lets (or not) the server run the project's commands; one created over the network starts off (with on, whoever can land runs code on the server)
  jig project unlink <project>             a project that receives uploads (jig push) stops receiving them and takes land; it cannot be undone
  jig project group <project> [<group>]   which group the runners that work on it belong to (administration); without one, none unless `jig runner allow`
  jig runner revoke <iss-url> <sub>   stops serving that runner of that issuer
  jig backup [<destination>] [--project P] [--keep N] [--quick] [--full]   consistent backup without stopping jigd: it fixes the record at a point, copies (clones
        if the disk can) blobs and state, and verifies it (each record by its CRC, each blob by its BLAKE3 hash). Default destination:
        $JIG_BACKUPS or ~/.jig-backups. --keep N keeps only the N newest. --list shows them. Schedulable: docs/PUESTA-EN-SERVICIO.md.
        What the last backup of this destination already checked and did not change is not read again, however long ago (restore does
        verify everything). It is all reread if that note is missing or does not add up, if something noted is missing or changed, and with --full.
  jig restore <backup> <new-home> [--project P] [--no-folders] [--server-exec on] [--revoked-from H]   verifies the whole backup and only then writes; never over an existing
        home. jig restore --check <backup> only verifies. <backup> may be the backups folder (takes the most recent).
        A project of a backup that does not say server_exec stays off; --server-exec on leaves it on (a saved off is kept).
  jig update [--check]                  installs (--check: only says whether there is one) a newer jig and jigd. Address: update_url in
        <home>/config or JIG_UPDATE_URL (without it nothing happens). It requires the ed25519 signature of the manifest (update_key or JIG_UPDATE_KEY, or the
        built-in one) and the sha256 of each binary; the previous one stays as .old and it only restarts jigd if jig service runs it.
  jig login <https://server>            signs in to another machine's server; then --server <url> or JIG_REMOTE for log, show, diff, cat
  jig push <url> <destination> [--new]  pushes the project to another jig server, without Git: first --dry-run and repeat with --confirm <id>; then, only what is new
  jig clone <https://server/project> [<folder>]   copy of the project to work here (start, sync, land, release); the land goes to the server; a public one is cloned without jig login, read only
        <folder> (new or empty; without it, ./<project>, only in a terminal and without JIG_AGENT) becomes the main folder: cd there, edit, jig land.
  jig history get | drop                in a copy: bring the whole history here (why, blame and log then work without a network) or take it out; get says first how much is coming, and running it again goes on where it was.
  jig service install|uninstall|status|print [--label L] [--work D] [--dash P] [--takeover] [--no-start] [--system] [--linger]
        jigd as a service: LaunchAgent on macOS, systemd unit on Linux, with automatic restart and logs in <home>/jigd.out and jigd.err.
  jig health [--json] [--backups <folder>] [--max-backup-age 36h]   server, projects, land queue, @verde and @verde-completo with their age,
        pending verification, disk and store. Exit code 0 healthy, 1 attention, 2 critical or down. With --dash, GET /healthz answers only ok or crit; the notices, here.
  jig stats [@A..@B] [--since 30d] [--by agent,model|human|task] [--detail] [--agent A] [--model M] [--human H] [--task T]
        [--recent 7d --previous 30d | --every N] [-n N] [--json]   revert rate: by agent and by model, how many changes landed,
        how many the verifier reverted, incidents where it was the culprit, reapplied ones and the trend (7 days against the 30 before, or by
        blocks of N changes). The agent is grouped by its session; --detail separates the subagents (session/subagent).
  jig cuts [<id>] [--all | --resolved] [--order recent] [--since 7d] [--op OP] [-n N] [--detail]   where agents have stumbled with jig
        (errors of the server and of the client: timed out, Too many open files, server down, command misused), grouped by signature with
        their count. jig cuts resolve <id> @N marks it fixed by that change; if it shows up again in a new binary it reopens by itself.
        jig cuts reopen <id> opens it by hand.\n").get()
            .to_string(),
        Some("git") => msg!(es: "Si vienes de Git o quieres seguir usándolo. jig no depende de Git: nada de lo de abajo hace falta para trabajar ni para subir
(subir a otro servidor jig es jig push).
De Git a jig: init → jig init · clone → jig clone · add y commit → jig land · push → jig land (a otro servidor: jig push) · pull → jig sync ·
checkout/switch → jig start y jig open · branch → carpetas y troncos · merge/rebase → jig sync · stash → otra carpeta o jig undo ·
restore/reset → jig discard · tag → jig mark · status, diff, log y blame existen igual.

Espejo Git de solo salida (una confirmación por cada @N del tronco):
  jig git export <dir>                  crea o pone al día un repositorio Git en <dir> (rama main); repetirlo solo añade los @N nuevos
  jig git export @N <dir>               solo hasta @N · --green[=full|fast]: solo hasta el último verde
  jig git export --push <remoto> <dir>  además empuja main con las credenciales de Git ya configuradas (nunca fuerza)
  jig --server <url> --project <p> git export <dir>   lo mismo desde un servidor que no está clonado aquí: baja la historia y la
                                        escribe en esta máquina; necesita leer el proyecto, y no sale si lleva rutas privadas
                                        (private_paths) o rompe las reglas de contenido (private_content). Sin --green ni --markers all
Cada confirmación lleva el motivo y los trailers Jig-Tx, Jig-Task, Jig-Agent, Jig-Model, Jig-Human, Jig-Manifest y Jig-Reverts. Es determinista:
el mismo tronco da siempre los mismos SHA, así que se puede rehacer desde cero. Git solo guarda modos 644/755 y enlaces, y no guarda
carpetas vacías: en el espejo no existen (jig export sí las conserva). No edites ni hagas commit en el espejo: jig es el origen.
Se hace con git fast-import, así que necesita git instalado. Dentro de una carpeta de jig no uses git: esto es otra cosa.

Traer lo nuevo de un remoto (con tu git y tus credenciales; solo en la máquina del servidor):
  jig git pull <url o ruta> [--branch <rama>] [--dry-run]   un @N por confirmación nueva; no repite lo que salió de jig;
                                        si las historias divergieron, para y lista cada lado sin tocar el tronco

Espejo a un remoto, apagado mientras no lo enciendas; lo empuja tu jig, nunca el servidor, y nunca fuerza:
  jig git mirror set <url o ruta> [--when land|green] [--branch <rama>]   solo una persona, en su terminal: dice a
                                        dónde empujaría y pregunta
  jig git mirror run                    empuja lo pendiente
  jig git mirror status · jig git mirror off

Entrada desde Git:
  jig git upload <repo local> --project <nombre> --dry-run [--json]   base común y qué tiene cada lado; no sube nada,
                                        y sale con el código que daría la subida rechazada (3 si jig va por delante, 1 por secretos)
  jig git upload <repo local> --project <nombre> [--branch <rama>]   sube la historia de un repositorio de TU máquina, también
                                        a un servidor remoto: proyecto nuevo (@1..@N) o solo avance directo sobre el que hay.
                                        Los secretos (.env, *.pem, …) se quedan fuera; si el servidor no sabe filtrar, se
                                        rechaza y no se envía nada (--include-secrets los envía igual, también en git import)
  jig git import --history <repo> --project <nombre>   proyecto nuevo con un @N por confirmación (primer padre de main; --branch <rama>)
  jig git import <repo> --project <nombre>             sin historia: un solo @1 con el árbol de la punta
  git clone jig::<proyecto> · git fetch · git push origin main   (git-remote-jig; el push entra como un land por confirmación)
Las fusiones se aplanan; el autor jig es quien sube o importa (lo de Git queda como «según git»); el espejo reproduce los SHA de lo importado
o empujado en historia lineal. Un push solo avanza sobre el último @N que viste: si el tronco avanzó, git fetch y rebase. Un rechazo
(check, choque) vuelve como «remote rejected» con el mensaje de jig. Lo que Git no guarda (carpetas vacías, permisos finos) no se borra.\n", en: "If you come from Git or want to keep using it. jig does not depend on Git: none of what follows is needed to work or to push
(pushing to another jig server is jig push).
From Git to jig: init → jig init · clone → jig clone · add and commit → jig land · push → jig land (to another server: jig push) · pull → jig sync ·
checkout/switch → jig start and jig open · branch → folders and trunks · merge/rebase → jig sync · stash → another folder or jig undo ·
restore/reset → jig discard · tag → jig mark · status, diff, log and blame exist just the same.

One-way Git mirror (one commit for each @N of the trunk):
  jig git export <dir>                  creates or updates a Git repository in <dir> (main branch); repeating it only adds the new @N
  jig git export @N <dir>               only up to @N · --green[=full|fast]: only up to the last green
  jig git export --push <remote> <dir>  also pushes main with the Git credentials already set up (never forces)
  jig --server <url> --project <p> git export <dir>   the same from a server that is not cloned here: downloads the history and
                                        writes it on this machine; needs to read the project, and does not come out if it has private paths
                                        (private_paths) or breaks the content rules (private_content). Without --green or --markers all
Each commit carries the reason and the trailers Jig-Tx, Jig-Task, Jig-Agent, Jig-Model, Jig-Human, Jig-Manifest and Jig-Reverts. It is deterministic:
the same trunk always gives the same SHAs, so it can be redone from scratch. Git only keeps modes 644/755 and links, and does not keep
empty folders: they do not exist in the mirror (jig export does keep them). Do not edit or commit in the mirror: jig is the origin.
It is done with git fast-import, so it needs git installed. Inside a jig folder do not use git: this is something else.

Bringing what is new from a remote (with your git and your credentials; only on the server's machine):
  jig git pull <url or path> [--branch <branch>] [--dry-run]   one @N per new commit; does not repeat what came out of jig;
                                        if the histories diverged, it stops and lists each side without touching the trunk

Mirror to a remote, off until you turn it on; your jig pushes it, never the server, and never forces:
  jig git mirror set <url or path> [--when land|green] [--branch <branch>]   only a person, in their terminal: says
                                        where it would push and asks
  jig git mirror run                    pushes what is pending
  jig git mirror status · jig git mirror off

Coming in from Git:
  jig git upload <local repo> --project <name> --dry-run [--json]   common base and what each side has; uploads nothing,
                                        and exits with the code the rejected upload would give (3 if jig is ahead, 1 for secrets)
  jig git upload <local repo> --project <name> [--branch <branch>]   uploads the history of a repository of YOUR machine, also
                                        to a remote server: new project (@1..@N) or only a fast-forward on what there is.
                                        Secrets (.env, *.pem, …) stay out; if the server cannot filter, it is
                                        refused and nothing is sent (--include-secrets sends them anyway, also in git import)
  jig git import --history <repo> --project <name>   new project with one @N per commit (first parent of main; --branch <branch>)
  jig git import <repo> --project <name>             without history: a single @1 with the tree of the tip
  git clone jig::<project> · git fetch · git push origin main   (git-remote-jig; the push lands as one land per commit)
Merges are flattened; the jig author is whoever uploads or imports (Git's stays as “according to git”); the mirror reproduces the SHAs of what was imported
or pushed in linear history. A push only goes forward over the last @N you saw: if the trunk moved on, git fetch and rebase. A rejection
(check, clash) comes back as “remote rejected” with jig's message. What Git does not keep (empty folders, fine permissions) is not deleted.\n").get()
            .to_string(),
        Some("subagentes") => msg!(es: "Varios agentes en una sesión (petición P14). Cada tarea tiene su carpeta y, con [subagents] enabled = true en jig.toml,
cada subagente de Claude Code recibe una carpeta propia, hermana de la de quien lo lanzó, que nace con su borrador sin entrar.
  Subagente: trabaja SOLO en su carpeta (cd <carpeta> && …, el cd no persiste) y entra con jig land \"por qué\": solo entra lo suyo.
  Quien lo lanzó: jig status lista las hijas con trabajo sin entrar; jig adopt <carpeta> toma su borrador; jig land \"por qué\" --folder <carpeta>.
  Un borrador que mezcla tareas: jig split --paths a/ b.rs --task B --motive \"por qué\" [--then --paths …] (--dry-run ensaya);
  jig land \"por qué\" --paths <rutas> entra solo esas y deja el resto. jig land --task T avisa si T no es la tarea de la carpeta.
  Carpeta compartida ([subagents] mode = \"shared\"): jig land \"por qué\" --mine [--as <ruta del agente>] [--with-shared] [--dry-run] entra solo lo que ese agente escribió él solo (lo tocado por varios queda hasta --with-shared; lo que escribió un comando Bash no se atribuye y se entra con --paths).
  jig hook probe --setup <carpeta> prepara la prueba que muestra qué entrega Claude Code a los hooks.
Siguiente paso: jig status.\n", en: "Several agents in one session (request P14). Each task has its folder and, with [subagents] enabled = true in jig.toml,
each Claude Code subagent gets a folder of its own, a sibling of the one that launched it, which starts with its draft not landed.
  Subagent: works ONLY in its folder (cd <folder> && …, the cd does not persist) and lands with jig land \"why\": only its own lands.
  Whoever launched it: jig status lists the children with work not landed; jig adopt <folder> takes its draft; jig land \"why\" --folder <folder>.
  A draft that mixes tasks: jig split --paths a/ b.rs --task B --motive \"why\" [--then --paths …] (--dry-run rehearses);
  jig land \"why\" --paths <paths> lands only those and leaves the rest. jig land --task T warns if T is not the folder's task.
  Shared folder ([subagents] mode = \"shared\"): jig land \"why\" --mine [--as <agent path>] [--with-shared] [--dry-run] lands only what that agent wrote by itself (what several touched waits for --with-shared; what a Bash command wrote is not attributed and lands with --paths).
  jig hook probe --setup <folder> prepares the test that shows what Claude Code hands to the hooks.
Next step: jig status.\n").get()
            .to_string(),
        Some("kit") => msg!(es: "El kit para agentes lo instala jig en cada carpeta: instrucciones (.claude/rules/jig-agent-kit.md y AGENTS.md o AGENTS.jig.md),
hooks de Claude Code (jig hook ...) y la skill jig. Nada de eso entra al tronco. Se configura en [agent_kit] de jig.toml.
Con [memory] file_card = true (apagado de fábrica), el hook avisa antes de escribir si vas a borrar o redefinir algo que otro añadió hace poco, o a usar algo que quitó.
  jig agent-kit install      lo reinstala en esta carpeta
  jig agent-kit install --cursor   además, la regla y el hook de Cursor (solos si la carpeta ya tiene .cursor/)
  jig agent-kit install --print-permissions   imprime las reglas de permiso propuestas; no escribe nada
  jig agent-kit uninstall    quita de esta carpeta lo que jig generó y nadie cambió
  jig agent-kit install --global   lo instala en ~/.claude (lo hace la persona, no un agente) y pone en tu configuración de usuario el gancho que frena a Cursor, Codex, Gemini CLI, GitHub Copilot CLI y OpenCode, si los encuentra
  jig agent-kit uninstall --global   lo quita todo (solo una persona en una terminal)
  jig agent-kit show         imprime el bloque de instrucciones
Carpeta principal: un agente solo se frena donde su herramienta tiene el gancho de jig. Claude Code lo lleva en la carpeta; las demás lo reciben con install --global (Codex además pide aprobarlo con /hooks). Otra herramienta (Windsurf, Devin...) no se puede frenar: ahí la carpeta deja de ponerse al día sola mientras tenga algo sin entrar y no se pierde nada. No es un candado: un programa que escriba por su cuenta pasa.\n", en: "jig installs the agent kit in each folder: instructions (.claude/rules/jig-agent-kit.md and AGENTS.md or AGENTS.jig.md),
Claude Code hooks (jig hook ...) and the jig skill. None of that goes into the trunk. It is configured in [agent_kit] of jig.toml.
With [memory] file_card = true (off by default), the hook warns before writing if you are about to delete or redefine something another added recently, or to use something it removed.
  jig agent-kit install      reinstalls it in this folder
  jig agent-kit install --cursor   also the Cursor rule and hook (automatic if the folder already has .cursor/)
  jig agent-kit install --print-permissions   prints the proposed permission rules; writes nothing
  jig agent-kit uninstall    removes from this folder what jig generated and nobody changed
  jig agent-kit install --global   installs it in ~/.claude (the person does it, not an agent) and puts in your user configuration the hook that stops Cursor, Codex, Gemini CLI, GitHub Copilot CLI and OpenCode, if it finds them
  jig agent-kit uninstall --global   removes all of it (only a person at a terminal)
  jig agent-kit show         prints the block of instructions
Main folder: an agent is only stopped where its tool has jig's hook. Claude Code carries it in the folder; the others get it with install --global (Codex also asks you to approve it with /hooks). Any other tool (Windsurf, Devin...) cannot be stopped: there the folder stops updating itself while it has something not landed, and nothing is lost. It is not a lock: a program that writes on its own gets through.\n").get()
            .to_string(),
                Some(other) => command(other).unwrap_or_else(|| {
            tr!(
                es: "No hay ayuda para «{other}». Temas: {}. jig help sin argumentos da el resumen.\n",
                en: "There is no help for “{other}”. Topics: {}. jig help with no arguments gives the overview.\n",
                TOPICS.join(", ")
            )
        }),
            }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_topic_has_text_and_a_next_step_or_command() {
        for t in TOPICS {
            let h = text(Some(t));
            assert!(!h.starts_with("No hay ayuda"), "{t}");
            assert!(h.contains("jig "), "{t}");
        }
        assert!(text(Some("nada")).contains("Temas:"));
        assert_eq!(text(Some("conflictos")), text(Some("choques")));
        assert!(text(Some("conflictos")).contains("jig resolve <ruta>   cierra"));
        assert!(text(None).contains("jig diff"));
        assert!(text(Some("ficha")).contains("--notes - <<'EOF'"));
        for said in [text(None), text(Some("pruebas"))] {
            let forbids = ["No compiles", "no compilan"]
                .iter()
                .any(|w| said.contains(w));
            assert!(!forbids, "{said}");
        }
    }

    #[test]
    fn every_command_of_the_usage_line_has_its_help() {
        let names = USAGE
            .split_once('<')
            .and_then(|(_, rest)| rest.split_once('>'))
            .map(|(names, _)| names)
            .unwrap();
        for name in names.split('|') {
            let h = command(name).unwrap_or_else(|| panic!("sin ayuda: {name}"));
            assert!(h.contains("jig "), "{name}");
        }
        for (name, _, _, topic) in COMMANDS {
            assert!(TOPICS.contains(topic), "{name}: {topic}");
        }
        assert!(text(Some("land")).starts_with("jig land"));
    }

    #[test]
    fn the_test_policy_is_stated_the_same_way_everywhere() {
        for h in [text(None), text(Some("pruebas"))] {
            assert!(h.contains("después de entrar"));
            assert!(!h.contains("prueba concreta"));
        }
    }
}
