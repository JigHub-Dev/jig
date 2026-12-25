//! `jig help [tema]`: short, in Spanish, with the next step (contract F6 §1.4).

use crate::cli::USAGE;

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

/// Every command: its name, how it is written, what it does, and the topic that says more.
const COMMANDS: &[(&str, &str, &str, &str)] = &[
    (
        "init",
        "jig init [<carpeta>] [--project <nombre>] [--template]",
        "crea un proyecto con lo que hay en la carpeta (por omisión, la actual; puede estar vacía) y te da tu carpeta de trabajo.",
        "ciclo",
    ),
    (
        "start",
        "jig start \"tarea\" [--project P] [--trunk T] [--link D]",
        "te da una carpeta propia en la punta del tronco; la primera línea es su ruta.",
        "ciclo",
    ),
    (
        "open",
        "jig open [<carpeta o tarea>] [--code]",
        "dice la ruta de tu carpeta o de la que nombres; con --code la abre en VS Code (o en $EDITOR).",
        "ciclo",
    ),
    (
        "status",
        "jig status [--no-photo] [--detail]",
        "borrador, choques y distancia al tronco.",
        "ciclo",
    ),
    (
        "projects",
        "jig projects",
        "los proyectos que puedes ver.",
        "ciclo",
    ),
    (
        "discard",
        "jig discard <ruta>... | --all",
        "devuelve archivos de tu carpeta a tu base, con una foto antes.",
        "ciclo",
    ),
    (
        "land",
        "jig land \"por qué\" [--paths <rutas>] [--notes -] [--follows|--fixes|--relates @N]",
        "tu cambio entra en el tronco como @N.",
        "ficha",
    ),
    (
        "test",
        "jig test [--full] [-- comando]",
        "comando manual de personas: corre el check del proyecto en tu carpeta.",
        "pruebas",
    ),
    (
        "sync",
        "jig sync [--detail]",
        "trae el tronco a tu carpeta y marca lo que choca.",
        "choques",
    ),
    (
        "resolve",
        "jig resolve <ruta> [--theirs|--mine]",
        "cierra un archivo en conflicto.",
        "choques",
    ),
    (
        "undo",
        "jig undo <foto>",
        "vuelve tu carpeta a un estado anterior (jig photos).",
        "ciclo",
    ),
    (
        "photos",
        "jig photos",
        "los estados guardados de tu carpeta.",
        "ciclo",
    ),
    (
        "release",
        "jig release [--discard]",
        "suelta tu carpeta al terminar.",
        "ciclo",
    ),
    (
        "log",
        "jig log [@A..@B] [-n N] [--path P] [--agent A] [--since 2h] [--text T] [--trunk T]",
        "los cambios del tronco; --text busca en motivos y tareas.",
        "ficha",
    ),
    (
        "events",
        "jig events [--after N] [-n N] [--follow]",
        "el diario del servidor.",
        "operacion",
    ),
    (
        "mark",
        "jig mark create|move|delete|list|show",
        "nombres para un cambio del tronco (las etiquetas de Git).",
        "git",
    ),
    (
        "blame",
        "jig blame [@N] <ruta> [--follow]",
        "qué cambio escribió cada línea.",
        "ficha",
    ),
    ("queue", "jig queue", "quién espera para entrar.", "ciclo"),
    (
        "tests",
        "jig tests [@N] [--detail]",
        "cómo cubrió el verificador un cambio.",
        "pruebas",
    ),
    (
        "runs",
        "jig runs [--before N] [-n N]",
        "las corridas del verificador.",
        "pruebas",
    ),
    (
        "zones",
        "jig zones [<ruta>]",
        "las zonas que piden aprobación.",
        "aprobaciones",
    ),
    (
        "tree",
        "jig tree [@N] [<carpeta>]",
        "lo que hay en una carpeta de un cambio.",
        "ficha",
    ),
    (
        "show",
        "jig show [@N] [--full|--diff]",
        "la ficha de un cambio.",
        "ficha",
    ),
    (
        "diff",
        "jig diff [@N | @A..@B] [ruta] [--stat|--all]",
        "tu borrador contra su base, o el diff de cambios.",
        "ficha",
    ),
    (
        "why",
        "jig why <ruta>[:línea]",
        "por qué el código es como es.",
        "ficha",
    ),
    (
        "search",
        "jig search \"pregunta\" [--changes|--code]",
        "busca por significado en el código y los cambios.",
        "buscar",
    ),
    (
        "note",
        "jig note @N \"texto\" [--kind K] | --resolve N3",
        "añade una nota de revisión a un cambio.",
        "notas",
    ),
    (
        "cat",
        "jig cat [@N] <ruta>",
        "el contenido de un archivo en un cambio.",
        "ficha",
    ),
    (
        "export",
        "jig export [@N | --green] <carpeta>",
        "escribe el árbol de un cambio en una carpeta.",
        "pruebas",
    ),
    (
        "push",
        "jig push <url> <destino> [--new] [--dry-run | --check-tip | --confirm <id>] [--allow-tip-omissions]",
        "sube el proyecto a otro servidor jig, sin Git. La primera vez (y si cambian las reglas): --dry-run y repite con --confirm <id>; después, jig push <url> <destino> sube solo lo nuevo.",
        "operacion",
    ),
    (
        "git",
        "jig git export <carpeta> | jig git import <repo> --project <nombre>",
        "el puente con Git, opcional: si vienes de Git o quieres seguir usándolo.",
        "git",
    ),
    (
        "folders",
        "jig folders",
        "las carpetas de trabajo del proyecto.",
        "subagentes",
    ),
    (
        "verify",
        "jig verify [--now [--full] [--wait]]",
        "estado de la verificación y del verde.",
        "pruebas",
    ),
    (
        "reapply",
        "jig reapply @N",
        "trae un cambio revertido como borrador.",
        "revertidos",
    ),
    (
        "revert",
        "jig revert @N --reason \"motivo\" [--dry-run]",
        "deshace un cambio que ya entró; --reason es obligatorio (no hace falta con --dry-run).",
        "revertidos",
    ),
    (
        "repair",
        "jig repair @N [--once|--recheck] [--wait]",
        "pide que se repare un cambio revertido.",
        "revertidos",
    ),
    (
        "gc",
        "jig gc [--dry-run] [--repack] [--verify-blobs]",
        "recupera disco del almacén; --verify-blobs relee todo y dice qué contenido está dañado.",
        "operacion",
    ),
    (
        "leftovers",
        "jig leftovers",
        "cuenta los restos de subidas rechazadas.",
        "operacion",
    ),
    (
        "board",
        "jig board",
        "lo pendiente del proyecto de un vistazo.",
        "ciclo",
    ),
    (
        "approvals",
        "jig approvals",
        "los cambios que esperan aprobación.",
        "aprobaciones",
    ),
    (
        "approve",
        "jig approve A3",
        "aprueba un cambio (personas).",
        "aprobaciones",
    ),
    (
        "reject",
        "jig reject A3",
        "rechaza un cambio (personas).",
        "aprobaciones",
    ),
    (
        "reclaim",
        "jig reclaim A3",
        "trae de vuelta un cambio rechazado.",
        "aprobaciones",
    ),
    ("dash", "jig dash", "el tablero web.", "operacion"),
    (
        "copy",
        "jig copy <origen> --as <nuevo>",
        "copia un proyecto con su historia.",
        "operacion",
    ),
    (
        "derivatives",
        "jig derivatives [<proyecto>]",
        "quién se copió de quién.",
        "operacion",
    ),
    (
        "project",
        "jig project show|public|server-exec|group|unlink [<proyecto>]",
        "ajustes de un proyecto en el servidor.",
        "operacion",
    ),
    (
        "backup",
        "jig backup [<destino>] [--list]",
        "respaldo sin parar el servidor.",
        "operacion",
    ),
    (
        "restore",
        "jig restore <respaldo> <hogar-nuevo> | --check <respaldo>",
        "restaura un respaldo (no es `git restore`).",
        "operacion",
    ),
    (
        "health",
        "jig health [--json]",
        "estado del servidor.",
        "operacion",
    ),
    (
        "service",
        "jig service install|uninstall|status|print",
        "jigd como servicio del sistema.",
        "operacion",
    ),
    (
        "disco",
        "jig disco [estado | crear --gb N | ampliar --gb N | deshacer]",
        "en Linux sin reflink (ext4): hogar y carpetas en un volumen copy-on-write propio.",
        "operacion",
    ),
    (
        "stats",
        "jig stats [--since 30d] [--by agent,model|human|task]",
        "tasa de reversión por agente y modelo, y lo que ocupa el proyecto frente a su tope.",
        "operacion",
    ),
    (
        "cuts",
        "jig cuts [<id>] [--all]",
        "los tropiezos de los agentes con jig.",
        "operacion",
    ),
    (
        "import",
        "jig import <carpeta> --project <nombre> [--template]",
        "crea un proyecto desde una carpeta (jig init hace además tu carpeta).",
        "ciclo",
    ),
    (
        "agent-kit",
        "jig agent-kit install [--global | --cursor | --print-permissions] | uninstall | show",
        "las instrucciones y hooks para agentes.",
        "kit",
    ),
    (
        "split",
        "jig split --paths <ruta>... --motive \"por qué\" [--then …]",
        "un borrador mezclado entra como varios cambios.",
        "subagentes",
    ),
    (
        "adopt",
        "jig adopt <carpeta-hija>",
        "toma el borrador de la carpeta de un subagente.",
        "subagentes",
    ),
    (
        "trunk",
        "jig trunk create|list|show|close",
        "más de un tronco por proyecto.",
        "troncos",
    ),
    (
        "graft",
        "jig graft v1@12 \"motivo\" [--squash]",
        "lleva un cambio de un tronco a otro.",
        "troncos",
    ),
    (
        "watch",
        "jig watch",
        "muestra los cambios nuevos según entran.",
        "ciclo",
    ),
    (
        "trust",
        "jig trust [--hash <huella> | --always | --revoke]",
        "aprueba las órdenes de un proyecto clonado.",
        "pruebas",
    ),
    (
        "login",
        "jig login <https://servidor>",
        "entra en el servidor de otra máquina.",
        "operacion",
    ),
    (
        "clone",
        "jig clone <https://servidor/proyecto>",
        "copia un proyecto de un servidor para trabajar aquí.",
        "operacion",
    ),
    (
        "runner",
        "jig runner allow|deny|revoke <iss-url> <id>",
        "qué runners atienden este proyecto.",
        "operacion",
    ),
    (
        "hook",
        "jig hook <evento>",
        "lo llama Claude Code; no es para personas.",
        "kit",
    ),
    (
        "version",
        "jig --version",
        "la versión de jig y la del servidor, si responde.",
        "operacion",
    ),
    (
        "update",
        "jig update [--check] [--json]",
        "instala un jig más nuevo desde la dirección que configures (firmado; no hay ninguna por omisión).",
        "operacion",
    ),
    (
        "help",
        "jig help [tema o comando]  ·  jig <comando> --help",
        "esta ayuda.",
        "ciclo",
    ),
];

/// The help of one command.
pub fn command(name: &str) -> Option<String> {
    COMMANDS
        .iter()
        .find(|c| c.0 == name)
        .map(|(_, usage, what, topic)| {
            format!(
                "{usage}\n  {what}\nMás: jig help {topic}. Con --json, la respuesta como objeto.\n"
            )
        })
}

const OVERVIEW: &str = "jig es el control de versiones de este proyecto (no hay Git). El ciclo:
  1. jig start \"tarea\"     te da una carpeta propia (la primera línea es su ruta)
  2. edita ahí              con tus herramientas de siempre
  3. jig land \"por qué\"    entra tu cambio como @N; el servidor lo une con el tronco
Proyecto nuevo: jig init (desde su carpeta). jig open dice dónde está tu carpeta. De otra máquina: jig login y jig clone.
Subir el proyecto a otro servidor jig: jig push <url> <destino> (jig help push). No hace falta Git.
jig <comando> --help explica cada comando; jig --version, la versión. ¿Vienes de Git o quieres seguir usándolo? jig help git.
El servidor verifica lo que entra, después de entrar, según el modo del proyecto (jig verify lo dice), y solo si el proyecto tiene verificación ([verify] en jig.toml); con [verify] agents_test = false no corras pruebas: las corre el servidor.
En una copia de un servidor, jig avisa al terminar una orden si hay cambios nuevos; jig watch los muestra según entran, mientras corra.
jig diff muestra tu borrador contra su base; jig diff @N (o jig show @N --diff) el diff por archivo de un cambio; jig diff @A..@B (o @A..) la diferencia neta entre dos estados del tronco. --stat: solo la lista con +/-; --all: todo el texto (sin el tope de 120 KB).
Cuando algo falla, la salida dice el siguiente paso. Temas: jig help <tema>, con tema = ";

/// The text of `jig help [topic]`.
pub fn text(topic: Option<&str>) -> String {
    match topic {
        None => format!("{USAGE}\n\n{OVERVIEW}{}.\n", TOPICS.join(", ")),
        Some("ciclo") => "El ciclo: jig start \"tarea\" → editar en tu carpeta → jig land \"por qué\" → jig release al terminar (jig land no libera tu carpeta; jig release se niega si algo no entró, y --discard lo suelta: el borrador queda en una foto).
jig status dice qué llevas (borrador, choques, distancia al tronco); --no-photo no guarda foto de la carpeta (para programas que refrescan a menudo). jig sync trae lo nuevo del tronco.
jig projects lista los proyectos que puedes ver.
Deshacer en tu carpeta: jig discard <ruta>... (o --all) devuelve archivos a tu base (como git restore / git checkout -- .) y guarda antes una foto;
jig photos / jig undo <foto> vuelven a un estado anterior (como git reset --hard a una foto); jig cat --base <ruta> enseña cómo estaba. Lo ya
entrado se deshace con jig revert @N --reason \"motivo\". Nunca edites fuera de tu carpeta.
Para un cambio que merezca explicación: jig land \"motivo corto\" --notes - --follows @N <<'EOF' … EOF (la nota por la entrada estándar; jig help ficha).
Siguiente paso: jig start \"tarea\".\n"
            .to_string(),
        Some("trust") => "jig trust [--hash <huella> | --always | --revoke]
Aprueba las órdenes que el jig.toml de un proyecto clonado quiere correr en esta máquina. Se piden en una terminal.
  jig trust                 las muestra y pregunta
  jig trust --hash <huella> lo mismo, solo si el conjunto sigue siendo ese; única forma cuando las órdenes no caben en la pantalla
  jig trust --always        no volver a preguntar para ese servidor y proyecto
  jig trust --revoke        quitar las aprobaciones
Alcance: impide que un SERVIDOR haga que tu máquina ejecute órdenes. NO impide nada a un agente que corre con tu usuario:
puede aprobar por ti.\n"
            .to_string(),
        Some("claves") => "El filtro de claves viene apagado: sin [scan] en jig.toml, jig land, push, git upload, import y clone no frenan .env, archivos de clave ni claves escritas, y un proyecto público no avisa.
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
Encenderlo no saca lo que ya entró: una clave que entró queda en la historia y hay que cambiarla.\n"
            .to_string(),
        Some("choques" | "conflictos") => "Si jig land dice Conflict (código 3) otro cambió lo mismo:
  1. jig sync        trae el tronco y separa «llegó del tronco», «tuyo» y «en conflicto». En cada archivo de texto que choca
                     deja lo ya unido y marca solo los tramos que chocan: <<<<<<< mine (lo tuyo) · ||||||| base (como estaba antes) · ======= · >>>>>>> theirs (lo del tronco)
  2. edita cada tramo marcado: deja solo el texto final y borra TODAS las líneas de marca (<<<<<<<, |||||||, =======, >>>>>>>)
  3. jig resolve <ruta>   cierra el archivo con tu edición (se niega si quedan marcas)
  4. jig land \"por qué\" otra vez
Último recurso, para borrados, binarios o si no quieres nada de un lado: jig resolve <ruta> --theirs (el archivo entero del tronco; pierdes TODOS tus
cambios en él) o --mine (el tuyo; pierdes los del tronco). La salida dice cuántas líneas descartó.
Antes de decidir: jig why <ruta> y jig show @N explican por qué el código del tronco es como es; jig diff @N muestra lo que cambió.\n"
            .to_string(),
        Some("revertidos") => "Si el servidor revierte tu cambio (jig status lo avisa): rompía el tronco según las pruebas que corre él.
  jig show @N        el informe: qué pruebas fallaron y su salida
  jig reapply @N     trae tu cambio como borrador a una carpeta nueva
  arréglalo y jig land \"por qué\" --fixes @N
Si jig status dice «@N retenido», nadie lo revirtió todavía: jig revert @N --reason \"motivo\" (antes enseña qué deshace y qué cambios
posteriores tocan lo mismo; --dry-run solo enseña) o entra un arreglo.
Si el proyecto tiene reparador, puede que uno reintente tu cambio solo: jig verify dice cómo va («reparación de @N»); si entra o
está en marcha, no lo rehagas a la vez. jig repair @N [--once] [--wait] lo pide a mano; si el servidor rechazó el arreglo del modelo y el paquete se conservó, jig repair @N --recheck lo vuelve a comprobar sin llamar al modelo.
Si el tronco tiene un incidente que no es tuyo, sigue trabajando y entrando cambios: no tienes que arreglarlo.\n"
            .to_string(),
        Some("aprobaciones") => "Un land que toca una zona delicada sale con código 6: «pendiente de aprobación» (A3). Lo decide una persona.
  Tu carpeta queda libre: sigue con otra cosa.
  jig approvals          dice cuándo hubo decisión
  jig reclaim A3         si lo rechazaron, trae el cambio de vuelta a tu carpeta
Aprobar o rechazar (jig approve, jig reject) es de personas; no lo hagas tú.
Pedir revisión aunque ninguna zona la exija:
  jig land \"por qué\" --review [--review-reason \"qué mirar\"]   (también jig graft … --review)
  jig approvals          el id (A3); jig diff A3 [ruta] enseña lo pendiente
  jig reject A3 \"lo retiro\" retira tu propia petición\n"
            .to_string(),
        Some("notas") => "Notas después de entrar (revisión independiente):
  jig note @N \"texto\" --kind review-ok|review-concern|info [--notes-file f]
  jig note @N --resolve N3      cierra una review-concern
Una review-concern abierta aparece en jig status del autor y en jig board. No reescribe el cambio: solo se añade a su ficha.\n"
            .to_string(),
        Some("ficha") => "La ficha de un cambio (jig show @N): lo que dice el agente (motivo, notas, enlaces) aparte de lo que comprobó el servidor
(check, zonas, verificación, reversión, aprobación). Al entrar:
  jig land \"motivo\" --notes - <<'EOF' … EOF   (la forma preferida: la nota por la entrada estándar, sin archivo en la carpeta)
  (--notes-file nota.md también vale; si nota.md está dentro de la carpeta, jig lo deja fuera del cambio y lo borra)
                     --follows @N --fixes @N --relates @N   (enlaces; el servidor añade reverts, reapplies, batch-with...)
                     --author \"Ana <ana@x.com>\"   (el cambio lo escribió otra persona: exige permiso act_as; la ficha guarda el autor declarado y quién lo unió, comprobado)
Consultar: jig show @N (jig show @N --diff o jig diff @N [ruta]: el diff por archivo; jig diff @A..@B [ruta]: el neto de un rango; --stat resumen, --all todo el texto), jig log --path <ruta> --agent <a> --since 2h, jig why <ruta>[:línea] (en tu carpeta, o con --folder <carpeta>, habla de tu borrador: las líneas tuyas salen «sin entrar todavía»). Todo acepta --json; jig show @N --diff --json trae la ficha y el diff por tramos en una respuesta.\n"
            .to_string(),
        Some("pruebas") => "Quién prueba: el servidor, después de entrar («unir primero, probar después»), según el modo del proyecto (en manual, solo con jig verify --now). Solo si el proyecto tiene verificación; sin ella nada se prueba solo.
  Con [verify] agents_test = false los agentes pueden compilar y correr la comprobación o el lint del proyecto,
  pero no pruebas.
  jig trust           aprueba las órdenes de jig.toml de un proyecto clonado antes de que corran aquí (--always, --revoke)
  jig test            comando manual de personas: pone al día y corre el check o [commands] agent_test si el proyecto los declara
  jig test --full     corre la batería completa (solo si una persona lo pide)
  jig verify          estado de la verificación (@verde y @verde-completo); jig verify --now pide una corrida
  jig verify --now --full [--wait]   pide la batería completa aunque la punta ya esté en verde rápido
  jig verify --accept-rules @N --reason \"…\"   solo una persona, en su terminal: dejan de valer las reglas de verde anteriores a @N
    (--wait y export --verify vuelven si no hay runner; --queue-timeout <s> limita la espera a que uno la tome, 600)
  jig verify --cancel   mata la corrida en marcha (también la búsqueda de culpable) sin culpar ni revertir a nadie
  jig export --include-private <carpeta>    también lo que [export] private de jig.toml reserva (sin ello, falla)
  jig export --skip-export-scan <carpeta>   sin las reglas de contenido; no va con --push y queda en events
  jig export --green [--verify] <carpeta>   exporta el último verde que pide [verify] green (full por defecto; affected; check); con --verify lo consigue antes. --green=full y --green=fast lo fuerzan
Las zonas delicadas y los cambios revertidos exigen pruebas, pero las corre el servidor dentro del land.\n"
            .to_string(),
        Some("codigos") => "Códigos de salida: 0 bien · 1 otro error · 2 argumento inválido o no es una carpeta de jig · 3 Conflict (jig help choques)
· 4 rechazado por check o zona (arregla y jig land otra vez) · 5 reintentable (repite el comando) · 6 pendiente de aprobación (jig help aprobaciones)
· 7 nada que entrar · 8 no se puede (Unsupported; jig test con [verify] agents_test = false: no corras pruebas; las corre el servidor antes del release) · 9 Gone (el cursor ya no está) · 10 Forbidden (falta un permiso: la salida dice cuál) · 11 Closed (tronco cerrado) · 12 TrunkLimit (demasiados troncos abiertos) · 13 QuotaExceeded (el proyecto pasó su tope de disco) · 14 esperando aprobación humana (jig trust: no reintentes, pídelo a tu persona).\n"
            .to_string(),
        Some("buscar") => "Búsqueda por significado, en lenguaje natural y local (nada sale de la máquina):
  jig search \"¿dónde se calcula la IP del cliente?\"     archivos con líneas (ruta:inicio-fin) y cambios @N parecidos
  jig search \"...\" --code | --changes                   solo código o solo cambios (motivo, tarea, notas)
  jig search \"...\" -n 5 --json                          cuántos por lista; --json trae un objeto estable
  jig search --status                                    estado del índice (tras la primera pregunta, cada land entra en él en segundo plano)
  jig search --reindex                                   lo reconstruye desde cero (siempre se puede)
Sin modelo de vectores instalado responde con búsqueda léxica (palabras y trozos de palabra parecidos, no sinónimos) y lo dice en la
primera línea; con modelo, por significado. Después lee lo hallado con jig cat <ruta> o jig show @N.
Para el modelo (lo hace quien administra la máquina), desde el código fuente de jig:
  cd embed && cargo build --release --features metal      metal usa la GPU de macOS; sin él, CPU
  cp target/release/jig-embed ~/.jig/bin/                 (o la ruta en JIG_EMBED_BIN)
  y config.json, tokenizer.json y model.safetensors de huggingface.co/intfloat/multilingual-e5-small en
  ~/.jig/models/embed (o la carpeta de JIG_EMBED_MODEL_DIR).\n"
            .to_string(),
        Some("troncos") => "Varios troncos por proyecto (petición P1). Un proyecto tiene `principal` y los troncos con nombre y propósito que se creen
(pocos: [trunks] max, 8 por defecto). Cada uno es lineal, con su @1, @2…, su verde, su cola y su enjambre. Un cambio de otro tronco se escribe
tronco@N (v1@12, v1@verde, v1@10..20); un @N pelado es del tronco de tu carpeta, o de principal.
  jig trunk create v1 --from principal@50 --purpose \"mantenimiento 1.x\"    nace con el árbol de ese cambio; no copia contenido
  jig trunk list · jig trunk show v1      qué hay y qué falta por injertar
  jig start \"tarea\" --trunk v1           carpeta atada a v1 (cambiar de tronco = jig release y jig start)
  jig graft v1@12 \"motivo\" [--squash]    desde una carpeta del destino: lleva v1@12 (o v1@10..v1@20, cambio por cambio o en uno)
                                          como un land normal con enlace al origen; si choca, jig resolve <ruta> y jig land
  jig trunk close v1 [--grafted-to principal]    cierra: solo lecturas (Closed, salida 11); no se reabre
Un tronco external o propuesta/* sin cambios ni carpetas durante [trunks] idle_close (14d; por prefijo con idle_close_by) se cierra solo. Crear, cerrar e injertar piden el
permiso trunk (Forbidden, salida 10); superar el máximo es TrunkLimit (salida 12). Siguiente paso: jig trunk list.\n"
            .to_string(),
        Some("operacion") => "Operación del servidor (para quien lo administra, no para agentes):
  jig copy <origen> --as <nuevo> [--until @N] [--no-notes] [--share-store=clone|link|none]   copia un proyecto con su historia y sus notas
        (un derivado); los @N hasta el corte son los mismos cambios. clone (reflink) es lo normal; link enlaza los blobs; none copia los bytes.
        No copia carpetas, aprobaciones ni verde. Necesita leer el origen y poder crear proyectos.
  jig derivatives [<proyecto>] · jig project show [<proyecto>]   quién se copió de quién y con quién comparte contenidos
  jig project public [<proyecto>] [--off]   deja leer el proyecto sin token (solo lectura, con límites de uso); privado por defecto
  jig project server-exec <proyecto> on|off  permite (o no) que el servidor ejecute los comandos del proyecto; uno creado por red nace en off (con on, quien pueda hacer land ejecuta código en el servidor)
  jig project unlink <proyecto>             un proyecto que recibe subidas (jig push) deja de recibirlas y admite land; no se puede deshacer
  jig project group <proyecto> [<grupo>]   de qué grupo son los runners que trabajan en él (administración); sin él, ninguno salvo `jig runner allow`
  jig runner revoke <iss-url> <sub>   deja de atender a ese runner de ese emisor
  jig backup [<destino>] [--project P] [--keep N] [--quick]   respaldo consistente sin parar jigd: fija el registro en un punto, copia (clona
        si el disco puede) blobs y estado, y lo verifica (cada registro por su CRC, cada blob por su hash BLAKE3). Destino por omisión:
        $JIG_BACKUPS o ~/.jig-backups. --keep N conserva solo los N más nuevos. --list los muestra. Programable: docs/PUESTA-EN-SERVICIO.md.
  jig restore <respaldo> <hogar-nuevo> [--project P] [--no-folders] [--server-exec on] [--revoked-from H]   verifica todo el respaldo y solo entonces escribe; nunca sobre un hogar
        existente. jig restore --check <respaldo> solo verifica. <respaldo> puede ser la carpeta de respaldos (toma el más reciente).
        Un proyecto de un respaldo que no dice server_exec queda en off; --server-exec on lo deja en on (un off guardado se conserva).
  jig update [--check]                  instala (--check: solo dice si hay) un jig y un jigd más nuevos. Dirección: update_url en
        <hogar>/config o JIG_UPDATE_URL (sin ella no hace nada). Exige la firma ed25519 del manifiesto (update_key o JIG_UPDATE_KEY, o la
        compilada) y el sha256 de cada binario; lo anterior queda como .old y solo reinicia jigd si lo lleva jig service.
  jig login <https://servidor>          entra en el servidor de otra máquina; después --server <url> o JIG_REMOTE para log, show, diff, cat
  jig push <url> <destino> [--new]      sube el proyecto a otro servidor jig, sin Git: primero --dry-run y repite con --confirm <id>; luego, solo lo nuevo
  jig clone <https://servidor/proyecto> [<carpeta>] [--no-link]   copia del proyecto para trabajar aquí (start, sync, land, release); el land entra en el servidor; uno público se clona sin jig login, de solo lectura
        En una terminal y sin JIG_AGENT, además hace start y deja ./<proyecto> (o <carpeta>) como enlace a la carpeta: cd ahí, edita, jig land; jig release quita el enlace.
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
        jig cuts reopen <id> lo abre a mano.\n"
            .to_string(),
        Some("git") => "Si vienes de Git o quieres seguir usándolo. jig no depende de Git: nada de lo de abajo hace falta para trabajar ni para subir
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
(check, choque) vuelve como «remote rejected» con el mensaje de jig. Lo que Git no guarda (carpetas vacías, permisos finos) no se borra.\n"
            .to_string(),
        Some("subagentes") => "Varios agentes en una sesión (petición P14). Cada tarea tiene su carpeta y, con [subagents] enabled = true en jig.toml,
cada subagente de Claude Code recibe una carpeta propia, hermana de la de quien lo lanzó, que nace con su borrador sin entrar.
  Subagente: trabaja SOLO en su carpeta (cd <carpeta> && …, el cd no persiste) y entra con jig land \"por qué\": solo entra lo suyo.
  Quien lo lanzó: jig status lista las hijas con trabajo sin entrar; jig adopt <carpeta> toma su borrador; jig land \"por qué\" --folder <carpeta>.
  Un borrador que mezcla tareas: jig split --paths a/ b.rs --task B --motive \"por qué\" [--then --paths …] (--dry-run ensaya);
  jig land \"por qué\" --paths <rutas> entra solo esas y deja el resto. jig land --task T avisa si T no es la tarea de la carpeta.
  Carpeta compartida ([subagents] mode = \"shared\"): jig land \"por qué\" --mine [--as <ruta del agente>] [--with-shared] [--dry-run] entra solo lo que ese agente escribió él solo (lo tocado por varios queda hasta --with-shared; lo que escribió un comando Bash no se atribuye y se entra con --paths).
  jig hook probe --setup <carpeta> prepara la prueba que muestra qué entrega Claude Code a los hooks.
Siguiente paso: jig status.\n"
            .to_string(),
        Some("kit") => "El kit para agentes lo instala jig en cada carpeta: instrucciones (.claude/rules/jig-agent-kit.md y AGENTS.md o AGENTS.jig.md),
hooks de Claude Code (jig hook ...) y la skill jig. Nada de eso entra al tronco. Se configura en [agent_kit] de jig.toml.
  jig agent-kit install      lo reinstala en esta carpeta
  jig agent-kit install --cursor   además, la regla y el hook de Cursor (solos si la carpeta ya tiene .cursor/)
  jig agent-kit install --print-permissions   imprime las reglas de permiso propuestas; no escribe nada
  jig agent-kit uninstall    quita de esta carpeta lo que jig generó y nadie cambió
  jig agent-kit install --global   lo instala en ~/.claude (lo hace la persona, no un agente)
  jig agent-kit show         imprime el bloque de instrucciones\n"
            .to_string(),
        Some(other) => command(other).unwrap_or_else(|| {
            format!(
                "No hay ayuda para «{other}». Temas: {}. jig help sin argumentos da el resumen.\n",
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
