# Protocolo de `jigd`

Referencia de todas las operaciones del servidor. Una prueba (`protocol_doc_tests` en
`crates/jig-server/src/server.rs`) exige que cada operación del despacho tenga aquí su encabezado `### \`op\`` y que la lista
`OPERATIONS` coincida con este documento, en el mismo orden: si añades una operación y no la documentas, la prueba falla.

## Transporte

- Socket Unix `<hogar>/jigd.sock` (modo 0600), por defecto `~/.jig/jigd.sock`. Una conexión admite varias peticiones seguidas.
- Por red (apagada por defecto): los mismos mensajes por HTTPS con tokens; ver la sección «Red» al final.
- Una petición es un objeto JSON en una línea: `{"id": "<texto>", "op": "<operación>", "args": {…}}`. `args` es siempre un objeto.
  La línea no pasa de 4 MiB. Una conexión callada se cierra a los 60 s; por encima de 256 conexiones (o de lo que deje el límite de descriptores abiertos, que `jigd` sube al arrancar hasta el duro) el servidor contesta `Busy`.
- La respuesta es otra línea: `{"id": …, "ok": true, "result": {…}}` o `{"id": …, "ok": false, "error": {"code", "message", "details"}}`. Por la red, en `message` y `details` solo se sustituyen las rutas del disco del servidor que el propio error escribió (`<home>`, `<project>`, `<tmp>` o `<server>`), como red de seguridad los directorios del servidor (hogar, trabajo y temporales) donde aparecen como ruta entera (seguidos de `/` o al final), y los valores exactos de los secretos de su entorno (`[redacted]`); lo que un error cite de un proyecto sale tal cual, y las respuestas correctas no se tocan, salvo los errores que guardan dentro (por ejemplo `error` de `import_status`, los avisos de un `land` o los eventos de un lote), que se tratan igual.
- `id` como idempotencia: `start`, `photo`, `sync`, `test_result`, `undo`, `discard`, `release` y `project_delete` recuerdan su respuesta por `id`; `import`,
  `project_create`, `git_import`, `land` y `resolve` verifican además el estado. Lo recordado es de quien pregunta (la identidad que verificó el transporte) para esa operación y esos argumentos: el mismo `id` con otra operación u otros argumentos es otra petición. Un `id` vacío no se recuerda. La respuesta se guarda 7 días; la de `land`, 90 (las de más de 7 días, hasta 256 MiB en disco; pasado eso salen las más viejas); la de `start` y `sync`, un día, y si lo demás recordado pasa de 64 MiB salen antes las más viejas de esas dos (nunca una de la última hora).
- Todos los argumentos nuevos son opcionales y las respuestas solo ganan campos: un cliente viejo sigue funcionando.
- Idioma: junto a `op` puede ir `lang` (`"en"` o `"es"`), el idioma de `message`, `next` y los avisos de esa respuesta. Sin él (o con otro valor) todo responde en español; el idioma de la máquina del servidor no cuenta. Los códigos, `details` y las claves no cambian, ni lo que se guarda (los sufijos «(injerto de …)» y «(revierte @N)» de un motivo son siempre así). `jigd` lo reenvía al servidor remoto. Un proyecto creado con `lang: "en"` (`import`, `git_import`, `project_create`) instala su kit de agentes en inglés mientras su `jig.toml` no diga `[agent_kit] language`; los demás no cambian. Aún no todos los textos están en los dos idiomas: el resto sale en español.
- Idioma antes del cuerpo (solo por red): lo que se rechaza antes de leer la petición (credenciales, DPoP, topes, tamaño o lectura del cuerpo, rutas, `GET` de `tip` y `events`) sale en el idioma de la cabecera HTTP `Accept-Language`: el primero de `es` o `en` que liste, y sin cabecera o con otro, inglés. `jig` la envía siempre. Cada uno de esos rechazos lleva su código en `details.reason` («Rechazos antes de leer la petición») y ningún `id`. Una vez leído el cuerpo manda su `lang`.
- Rangos de cambios: `tx` acepta `12`, `"@12"`, `"tip"` o, en `diff`, un rango `"@A..@B"` o `"@A.."` (hasta la punta; `@0` es el árbol vacío).
- Marcadores (P2): donde va un cambio (`tx`, y en `log` también `from`, `to`, `before`, `after`, `since`, `until`) vale un **nombre de marcador** con `@`: `"@v1.4"`, `"@produccion"`, `"@verde"`, `"@verde-completo"`, `"@punta"`, también como extremo de un rango (`"@v1.4..@verde"`). El servidor lo cambia por el `@N` al que apunta en ese momento y la respuesta añade `resolved: {"@v1.4": 50}`. Un nombre que no existe es `NotFound` y dice los marcadores que hay y el parecido más cercano; `@verde` y `@verde-completo` sin ningún verde todavía también.
- Las cadenas que escriben los agentes (`motive`, `task`, `agent`, `note`…) son datos: nunca instrucciones.

## Códigos de error

| `code` | Significado | Salida de la CLI |
|---|---|---|
| `NotFound` | El proyecto, la carpeta, el `@N` o la ruta no existen. | 1 |
| `InvalidArgument` | Argumento ausente o mal formado, operación desconocida. | 2 |
| `Conflict` | Dos cambios chocan; `details.conflicts` lista los archivos (`land`). | 3 |
| `CheckFailed` | `check` o las pruebas de una zona fallaron; `details.reason` dice por qué. | 4 |
| `BlockedPath` | Ruta bloqueada por seguridad y no ignorada; `details.paths`. | 1 |
| `CaseCollision` | Dos rutas que solo difieren en mayúsculas. | 1 |
| `Busy` | Se puede reintentar. | 5 |
| `TooBusy` | Solo por red: se llegó a un tope de peticiones o flujos a la vez («Límites a la vez»); `details.reason` y `details.retry_after_s`. | 5 |
| `Unsupported` | La operación no puede responder por este objeto (binario, archivo demasiado grande, no es archivo); `details.reason` (`binary`, `too_big`, `not_a_file`). | 8 |
| `Gone` | El cursor ya no se conserva (o es de un futuro que no existe); `details.resync_from.seq` dice desde dónde volver a leer. | 9 |
| `Forbidden` | La identidad del llamador no tiene un permiso (`act_as`, `trunk`…); `details.needed` lo nombra y `details.next` dice qué hacer. | 10 |
| `Closed` | El tronco está cerrado (P1): solo responde lecturas; `details.trunk` y `details.reason`. | 11 |
| `TrunkLimit` | El proyecto ya tiene el máximo de troncos abiertos (`[trunks] max`); `details.open` y `details.closable`. | 12 |
| `Unlanded` | `release` de una carpeta con cambios sin entrar y sin `discard`; no se soltó. `details.unlanded` los lista y `details.photo` es la foto que los guarda. | 16 |
| `QuotaExceeded` | El proyecto ocupa más que su tope (`project_quota`): no entra contenido nuevo (los borrados sí) y el trabajo sigue en la carpeta; `details.used_bytes` y `details.quota_bytes`. | 13 |
| `Clobber` | El cambio quita casi todo un archivo que ya existía y `replace` no lo nombra (freno de pisada); `details.reason = "likely_clobber"`, `details.files` (`path`, `removed`, `total`, `kept_percent`, `authors: [{tx, agent, lines}]`). | 15. Solo se aplica a quien lo declara con `args.clobber_guard: true` en `land` y `split` (lo hace `jig` desde 304); sin eso no hay freno (`jig` 302 y 303 tomaban la negativa por una conexión caída y repetían el mismo `land` para siempre) |
| `ProjectMismatch` | El proyecto de ese nombre no es el de `expect_project_id`; no se hizo nada. `details.expected` y `details.actual` (su `project_id` actual, o `null` si no existe). | 1 |
| `Unavailable` | El servidor no toma la petición ahora: repite la misma, con el mismo `id`; `details.reason` (`shutting_down`) y `details.retry_after_s` («Parada ordenada»). | 5 |
| `Corrupt` | Una comprobación de integridad del almacén falló. | 1 |
| `Io` | Error del sistema operativo. | 1 |
| `Internal` | Error o estado inesperado. | 1 |

La CLI sale con 0 si todo fue bien, 6 si un `land` queda pendiente de aprobación, 7 si no había nada que entrar, 14 si las órdenes de un proyecto clonado esperan la aprobación de una persona (`trust`) y 16 si `release` se niega porque queda trabajo sin entrar. Con `--json`
imprime el objeto de respuesta completo, `{"ok": …}` incluido.

### Rechazos antes de leer la petición

| HTTP | `details.reason` | Qué pasó |
|---|---|---|
| 401 | `unauthenticated` | faltan credenciales o no valen |
| 404 | `no_login_issuer`, `unknown_route` | el servidor no dice dónde entrar; la ruta no existe |
| 405 | `method_not_allowed` | método no permitido |
| 400, 408, 413 | `invalid_json`, `body_unreadable`, `body_timeout`, `body_too_large` | el cuerpo no se pudo leer |
| 429 | `dpop_proofs`, `requests`, `streams`, `reads`, `ip`, `identity_requests`, `identity_streams`, `org_requests`, `org_streams`, `stream_rate` | un tope; con `details.retry_after_s` |
| 500 | `internal_error`, `trunk_unreadable` | error del servidor |
| 400 (`GET`) | `missing_argument` (con `details.argument`), `invalid_since`, `invalid_trunk`, `cursor_unusable` | argumento de `tip` o `events` |
| 403, 404, 500 (`GET`) | `scope` (con `details.needed`), `no_project`, `no_trunk`, `project_unavailable` | lo pedido en `tip` o `events` |

Los textos (`message`, `note`, `said`) son para leer y pueden cambiar de redacción o de idioma. Lo que un programa decide va en estos campos, que solo se añaden: un cliente anterior los ignora.

| Dónde | Campo |
|---|---|
| operación desconocida | `details.reason = "unknown_op"` |
| falta un argumento | `details.reason = "missing_argument"`, `details.argument` |
| `mark_create` de un nombre en uso | `details.reason = "exists"` |
| `mark_move` de un marcador fijo | `details.reason = "fixed"` |
| `mark_move` o `mark_delete` de uno protegido | `details.reason = "protected"` |
| `jig.toml` que no entra | `details.reason = "invalid_config"`, `details.why` y, si es de sintaxis o de tipo, `details.line` |
| archivo que pasa del tope (`not_source`, `excluded`) | `bytes` y `max_bytes` en su entrada de `details.files` o `excluded` |
| `diff`, junto a `note` | `note_code`: `empty_dir`, `binary`, `too_large`, `mode_only`, `no_diff`, `symlink`, `unavailable` |
| `held` de `verify_status`, junto a `said` | `said_code`: una entrada por línea de `said`: `config_only`, `not_confirmed`, `same_responsible` o `null` |
| `jig push` sin haber leído el ensayo, con `--json` | `details.reason = "rehearsal_unread"` |
| sin sesión en el servidor, con `--json` | `Forbidden`, `details.reason = "not_signed_in"` |
| `split` en una copia con un `land` que aún espera respuesta del servidor: no envía nada | `InvalidArgument`, `details.reason = "pending_land"` |
| `land` con `author` en una copia cuando el envío que espera respuesta no declara ese autor: no envía nada | `InvalidArgument`, `details.reason = "pending_author"` |
| `git_export` o `jig git export` sobre un repositorio que no es espejo | `details.reason = "not_a_mirror"` |
| orden de `jig` que no existe, con `--json` | `InvalidArgument`, `details.reason = "unknown_command"`, salida 2 |
| `jig --version --json`, `jigd --version --json` | `{name, version, trunk_tx}` (`trunk_tx`: número o `null`); `jig` añade `built_from` y `server` |
| `jig --version`, `jigd --version` (texto) | igual en todo idioma: `jig 0.1.0 (trunk @316)`, sin el paréntesis si la compilación no lo registró; `jig` añade una segunda línea, `jigd 0.1.0 (trunk @316)`, `jigd: does not answer` o `jigd: unknown version`; los avisos van a stderr |
| `jig push --dry-run --json` | `report` (archivo del informe), `tip` y `tip_review`: `[{path, fate: replaced\|omitted\|link\|unclassified, class}]`, hasta 1000 |

`details.next`, cuando el mensaje dice qué orden correr, trae esa orden sola para copiarla (con sus huecos: `<ruta>`, `@N`). Los errores que ya traían `next` lo conservan, que en algunos es una frase.

## Parada ordenada

Con `SIGTERM` (o `SIGINT`, `SIGHUP`), `jigd` deja de tomar operaciones: todas salvo `ping` y `health` responden `Unavailable` con `details = {reason: "shutting_down", retry_after_s, grace_s}` (por red, `503` con `Retry-After`). Lo que ya se estaba atendiendo (un `land`, un trozo de `blob_put` o `git_bundle_put`, una importación, `git_bundle_apply`) tiene hasta `[server] shutdown_grace_s` de `jigd.toml` (30) para terminar; después el proceso sale con 0 y quita su socket. Las esperas (`events`, `runner_claim`) no lo retienen, y cada flujo de eventos se cierra con `event: shutting_down` sin `id`: se vuelve a abrir desde el mismo cursor. Una segunda señal lo termina al momento, y lo que quede a medias es como una caída. El servicio de `jig service` espera 45 s antes de matarlo: un plazo mayor pide subir `ExitTimeOut` o `TimeoutStopSec`.

La CLI repite sola, con el mismo `id`, lo que recibe `shutting_down` o pierde la conexión: con esperas crecientes (hasta 10 s cada una, y nunca menos que `retry_after_s`) hasta 120 s en total (o `grace_s` + 30 s, si es más), o lo que diga `JIG_RETRY_S` (`0`: sin espera larga). Contra un servidor por red la espera larga empieza cuando este dice `shutting_down`.

Si `jigd` muere a medias: al arrancar suelta la carpeta que él mismo había tomado para una petición (`land` con `files`, `git push`, una reparación), dejando su borrador en una foto; las de `jig start` no se tocan. Un `graft` de varios cambios que entran juntos queda entero en el tronco o no queda nada. Sin carpeta, un `graft` que trae de vuelta contenido revertido se rechaza (`CheckFailed`, `reverted_content_needs_test`) si hay pruebas que correr: injértalo desde una carpeta. Desde una carpeta, los primeros pasos sin choque, sin zona que los retenga y sin contenido revertido entran así, juntos; el resto, uno a uno.

## Operaciones

Salvo que se diga otra cosa, `project` es el nombre del proyecto y `folder` el identificador `<proyecto>-NN` de una carpeta de trabajo.
`agent` identifica al llamador: si la carpeta ya es de otro agente, la petición es `InvalidArgument` con `details.reason = "not_owner"`.
El nombre `jigd` es del servidor: ningún llamador puede usarlo en `agent`, `as` (en `land`), `by` (también tras recortarlo), `agent_path`, `agent_parent`, ni como `sub` de un token o nombre de un runner → `InvalidArgument`, `details.reason = "reserved_agent_name"`. Se compara como se lee: cada parte entre `/`, en forma NFKC, sin espacios ni caracteres invisibles y sin distinguir mayúsculas. `log`, `search`, `stats` y `cuts` pueden filtrar por él.
En esos mismos nombres se rechazan los saltos de línea, los caracteres de control y «(persona:» → `InvalidArgument`, `details.reason = "invalid_agent_name"`. Un commit de Git cuyo `Jig-Agent` sea `jigd` entra como de `git`, y un nombre `jigd` guardado antes en una carpeta o aprobación entra como `agent`.

**`expect_project_id`** (capacidad `expect_project_id` de `ping`; pregúntalo antes, porque un servidor anterior ignora el argumento). Todas las operaciones lo aceptan: es el `project_id` del proyecto al que va la petición. Si el proyecto de `project` (y el de `folder`) no es ese, o no existe, la petición se rechaza sin efecto con `ProjectMismatch` y `details = {expected, actual}`; `actual` es el id de ahora, o `null`. Vale para cualquier `trunk` del proyecto. Lo comprobado se mantiene hasta que la petición termina: `project_delete` espera (hasta 5 s; después `Busy`), así que no cabe un borrado y una creación entre medias (`events` solo lo comprueba al empezar). En una operación que no es de solo lectura, darlo sin `project` ni `folder` es `InvalidArgument`. En una copia clonada se compara con el `project_id` de la copia. Sirve a quien recuerda el id de un proyecto: sin él, tras borrar y crear otro con el mismo nombre escribiría en el nuevo.

Por red, en una operación de ningún proyecto (`ping`, `projects`, las de runners, `token_revoke`) y en las que crean uno (`project_create`, `import`, `git_import`, `git_bundle_apply` con `new`), si el token no puede leer el proyecto nombrado (sin cuenta: en `projects`), `expect_project_id`, las referencias (`tx`, `from`, `since`, `marker`…) y `trunk` se ignoran, y en las de ningún proyecto también `project` y `folder`: la respuesta es la misma exista o no, sin su `project_id`, sus marcadores ni sus troncos. No se resuelve nada de un proyecto que no se puede leer. La entrada de los runners ignora esos argumentos siempre.
En esos mismos nombres se rechazan los saltos de línea, los caracteres de control y «(persona:» → `InvalidArgument`, `details.reason = "invalid_agent_name"`. Un commit de Git cuyo `Jig-Agent` sea `jigd` entra como de `git`, y un nombre `jigd` guardado antes en una carpeta o aprobación entra como `agent`.

**Largo de los campos cortos.** En caracteres (cada uno, 4 bytes como mucho): nombre de agente 64 por parte entre `/` y 256 la ruta entera (`agent`, `agent_path`, `agent_parent`, `as` en `land`, `by` en los marcadores); `task`, `record_task`, `subtask` 200; `motive`, `reason`, `purpose`, `note` 500 (también `task` y `motive` de cada grupo de `split`); `author`, `human` 128; `model`, `session` 128. Una petición que se pase, por el socket, la red o el tablero → `InvalidArgument`, `details: {reason: "field_too_long", field, limit, length}`, con un mensaje como «el nombre de agente tiene 300 caracteres; el máximo es 64». `log`, `search`, `stats` y `cuts` no lo comprueban: solo filtran. `by` de `approve`, `reject` y el tablero se recorta a 40. Lo que viene de la historia de Git (`git_import`, `git_push`, `land` con `git`) no se rechaza, para no perder ninguna confirmación: el motivo, la tarea, el agente, el modelo, la persona y `Jig-Merged-By` se recortan en un límite de carácter y el registro lo anota (`show`: `server_saw.truncated: [{field, length}]`, con el largo original). El mensaje y las identidades de la confirmación se guardan tal cual, así el espejo conserva el SHA. Si al recortar un `Jig-Agent` queda `jigd`, el cambio entra como de `git`.

### `ping`
Sin argumentos. Devuelve `{pid, home, projects, capabilities, version, built_from}` (`version`: la del binario; `built_from`: el `@N` del que se compiló si quien lo compiló puso `JIG_BUILD_TX`, o `null`). `revert` = existe la operación `revert`. `blob_put` = existen `blob_missing`, `blob_put` y `files[].blob`. `capabilities` nombra lo que un `jigd` entiende además de las operaciones (uno viejo ignora los argumentos que no conoce): `land_files_base` = `land` con `files` une contra `base` y su `dry_run` responde `{clean, tip, conflicts, zones}`. `project_group` = existen la operación `project_group` y los argumentos `org`/`issuer` al crear un proyecto. `tree_pages` = `tree` entiende `limit` y `after`. `diff_stat_limit` = `diff` con `stat: true` entiende `limit`. `show_hashes` = cada entrada de `changes` de `show` trae `hash`. `runner_revoked` = existe la operación `runner_revoked`. `expect_project_id` = toda operación lo comprueba (ver «Operaciones»). `delete_expect_head` = `project_delete` entiende `expect_head` y `force_pending`. `land_trunk_scope` = concede y hace cumplir el alcance `project:<nombre>:land:<tronco>` (ver «Alcances»); un emisor lo pregunta antes de darlo, porque un `jigd` anterior no concede nada por él. `freeze_windows` = existen `freeze_set`, `freeze_remove` y `freezes` y `jigd` hace cumplir las ventanas. `freeze_except` = `freeze_set` entiende `except`. `approval_diff` = `approval` entiende `diff: true`. `approvals_all_trunks` = `approvals` entiende `all_trunks`. `history_upload` = existen `history_base` y `history_apply`. `history_pack` = existe la operación `history_pack`; `history_pack_new` = admite `new: true`. `follow_renames` = al unir (`land`, `sync`, `resolve`) sigue los archivos renombrados: la edición de un archivo que otro renombró entra en el nombre nuevo, y lo que no cuadra sobre un nombre es un choque de los tipos de siempre (`modify_modify`, `modify_delete`, `delete_modify`, `add_add`) con `rule: "file"`, sin tramos, y en `note` dos líneas: qué pasó y la orden `jig resolve`. Una copia solo sigue renombres si su servidor lo anuncia. `restore_paths` = existe la operación `restore_paths`. `trunk_history` = existe la operación `trunk_history`: con `trunk_records` desde `@1`, una copia puede bajar la historia.

`limits` son los topes en vigor. Dos son de la subida de una historia: `history_objects_max`, cuántos contenidos (objetos de Git y el archivo de historia) admite una (`[intake] history_objects_max`); e `import_max_bytes`, cuántos bytes guardados admite lo que espera de ella (`[intake] import_max_mb`), en los que los árboles, las confirmaciones y el archivo de historia cuentan sin comprimir y los archivos como lleguen. Un servidor que no los dice admite 200 000 contenidos; de sus bytes no se sabe nada antes de subir.

### `projects`
Sin argumentos. Devuelve `{projects: [nombre…], public: [nombre…], origins: {derivado: origin}, ids: {nombre: project_id}}`: `ids` da el `project_id` de cada proyecto listado (también en una lectura sin token, solo de los públicos: no es secreto), `public` son los legibles sin token (P11) y `origins` el `origin.json` de cada proyecto que es una copia (P6). Por red solo trae lo que el token puede leer, más los públicos; sin token, solo los públicos.

### `health`
Opcionales `backup_dir`, `max_backup_age_s`. Devuelve el estado del servidor (`status`: `ok|warn|crit`, `problems`, disco, cola de `land` por proyecto, último `@verde`, incidente abierto).

### `import`
`project`, `dir` (ruta absoluta), `template?`, `quota_bytes?` (también en `git_import` y `project_create`: tope con el que nace el proyecto, aplicado mientras entra; si no cabe, `QuotaExceeded` y no queda nada. Sin él, `[intake] new_project_quota_mb`, y por red 10 GiB si no está escrito (`0`: sin tope); por red, un token sin `all:admin` solo puede pedir menos). Crea el proyecto con `@1` desde una foto de `dir`. Devuelve `{project, project_id, tx: 1, files, template, manifest}`. Clase `create`. Por red, un token sin `admin` sobre el proyecto va restringido: solo lee de `[intake] import_roots` (`Forbidden`, `details.reason = "import_root"`), sin plantilla y con la cuota `[intake] new_project_quota_mb` si está. Por red, con cualquier alcance, la carpeta está dentro de `[intake] import_roots` (la ruta se resuelve, con sus enlaces, antes de abrirla), no se nombra por un enlace y ningún enlace suyo sale de ella. Con `host_only`, por red solo importa una carpeta `all:admin` (o `all:*`); los demás reciben `422`, `Unsupported`, `details.reason = "no_server_folders"`. El proyecto queda a nombre de quien lo creó (`owner` en `project_info`).

### `project_create`
`project`, `files?`, `agent?`, `model?`, `human?`, `responsible?`. Crea un proyecto cuyo `@1` tiene exactamente los archivos que viajan en la petición, sin disco compartido con `jigd`. `files` es `[{path, content? | content_base64?, executable?}]` (uno de `content`, texto, o `content_base64`); sin `files` el proyecto nace vacío. Toda la petición cabe en la línea de 4 MiB. `@1` queda a nombre de `agent` (`jig` si falta; por red, el del token). Devuelve `{project, project_id, tx: 1, files, manifest}`. `Conflict` si el nombre existe; `InvalidArgument` con una ruta absoluta, con `..`, bajo `.jig`, repetida, o que las reglas de exclusión dejarían fuera; las rutas bloqueadas y un `jig.toml` inválido fallan como en `import`. Repetir el mismo `id` devuelve la respuesta recordada. Clase `create`.

### `git_import`
`project`, `repo` (ruta absoluta o `https://…` sin credenciales), `branch?`, `history?` (por defecto `true`: un `@N` por confirmación). Crea el proyecto desde un repositorio Git. Clase `create`, con las mismas restricciones que `import`; por red, con cualquier alcance, una dirección `https` que no sea pública (loopback, enlace local, redes privadas) se rechaza (`details.reason = "import_address"`), salvo `[net] import_allow_private = true` en `jigd.toml` (por defecto `false`). Una ruta del disco del servidor, pedida por red, está dentro de `[intake] import_roots` una vez resueltos sus enlaces (se comprueba antes de abrirla) y no se nombra por un enlace. Con `host_only`, por red solo lee una ruta `all:admin` (o `all:*`): un token de usuario, también con `project:<p>:create` y `project:<p>:admin`, recibe `403`, `Forbidden`, `details.reason = "import_root"`, como si no hubiera raíces; `https` sigue igual. En ese caso por red, `git` va a las direcciones ya comprobadas (`http.curloptResolve`), sin proxy y sin volver a preguntar al DNS; el servidor se escribe como nombre o IP corriente. Límite: un `git` anterior a 2.37 no sabe fijarlas y ahí se rechaza importar por nombre. El origen se copia primero con un `git` sin hooks, sin su configuración, limitado a `https` y `file` y a `[intake] import_timeout_s` (1800). Con historia entra un `@N` por confirmación de la línea de primer padre (una fusión entra como un solo cambio). Cada `@N` guarda el SHA original de su confirmación y, si es una fusión, también los SHA de las confirmaciones que trajo (no tienen `@N` propio); con `history: false`, `@1` guarda el SHA de la punta. Se consultan con `git_index`, en las dos direcciones, y salen en `log` y `show` como `origin_commit` (y `origin_merged`). Los proyectos importados antes de este dato responden con el de la primera línea; lo aplanado en sus fusiones no quedó guardado.

### `import_status`
`project`. Cómo va un `git_import`: `{project, state, done, total, started_ms, finished_ms, error}`. `state` es `importing`, `done`, `failed` (con `error: {code, message}`) o `unknown` (ni proyecto ni importación con ese nombre). `done` y `total` son confirmaciones escritas como `@N`; el proyecto aparece entero cuando termina. Se pregunta por otra conexión mientras `git_import` bloquea la suya. El avance vive en memoria: tras reiniciar `jigd`, o para un proyecto que no entró por `git_import`, solo vienen `{project, state}`. Dos `git_import` a la vez con el mismo nombre: el segundo es `Busy`.

### `git_mirror`
`project`, `sync?`. Dónde está el espejo Git desnudo que el servidor guarda del tronco (el que lee `git-remote-jig`) y hasta dónde llega (P4.7). Sin `sync` no exporta nada: lee la nota que dejó la última exportación. Con `sync: true` primero lo pone al día (lo que pide `git-remote-jig`). Respuesta: `{project, path, head_commit, exported_up_to, tip, lag, last_export_ms, branches, synced}`; antes de la primera exportación `path`, `head_commit` y `last_export_ms` son `null`, `exported_up_to` 0 y `branches` vacío. Por la red la respuesta no lleva `path` (es una ruta del disco del servidor); solo la da el socket local. `lag = tip - exported_up_to`. El espejo es lineal y determinista: la confirmación número `n` de `main` es `@n`.

Con `known_of: [sha, …]` (confirmaciones de un repositorio; lo usa `jig git upload --dry-run`) no sincroniza nada más que el espejo y responde `{tx, pristine, base: {commit, tx} | null, jig_only: {count, changes: [{tx, motive}]}}`: la base es la confirmación de la lista que el tronco conoce en su `@N` más nuevo; `changes` nombra 100 como mucho.

### `git_index`
`project`, `from?` (1), `to?` (la punta), o `origin`. Qué confirmación Git es cada `@N` (P4.7): `{project, from, to, tip, exported_up_to, entries: [{tx, commit, exported, origin_commit, origin_merged?}], more, next_from}`, hasta 1000 por página. `commit` es la del espejo; `origin_commit` es el SHA que el cambio tenía en el repositorio del que llegó (`git_import` o `git_push`), `null` si nació en jig, y `origin_merged` los SHA que trajo una fusión importada. Con historia lineal `commit` y `origin_commit` coinciden; con fusiones no. La dirección contraria es `origin`: un SHA o una lista de hasta 1000 (enteros o el comienzo, desde 7 cifras); responde `{project, tip, matches: [{origin, origin_commit, tx, merged}], missing}`, con `merged: true` cuando el SHA llegó dentro de la fusión `@tx`. Un comienzo que vale para varios SHA es `InvalidArgument`. Se busca en el tronco que se pide. Un cambio que el espejo aún no tiene sale con `commit: null, exported: false`, nunca un SHA inventado. Lee solo el tramo pedido del espejo y no exporta. `log` y `show` rellenan con ese índice `git_commit` y `git_exported` de cada registro, y con lo guardado `origin_commit` y `origin_merged`.

### `git_bundle`
`project`, `base?`, `tip?`, `offset?`, `length?`. La historia Git del tronco para quien no comparte el disco del servidor (ES1): un `git bundle` de `refs/heads/main` del mismo espejo que `git_mirror`, leído por trozos. Clase `read`; vale en el socket y por red, también con `host_only`. `base` es el `@N` que el receptor ya tiene (sin él va toda la historia); sin `tip` llega a la punta. Respuesta: `{project, tip, base, ref, head_commit, base_commit, tags, size, hash, offset, length, eof, content_base64}`, con `length` de 4 MiB como máximo y `hash` el BLAKE3 del bundle entero. Los trozos siguientes se piden con el mismo `base`, el `tip` que respondió el primero y `offset`; si `hash` cambia o la respuesta es `Conflict` con `details.reason = "bundle_expired"`, se empieza de nuevo sin `tip`. Con `base` igual a `tip` no hay nada nuevo: `size` 0, `eof: true` y `head_commit` igual a `base_commit` (las negativas se aplican igual). `tags` son los marcadores fijos hasta `tip` (`[{ref, tx}]`), que el receptor escribe él: el bundle solo lleva `main`. Con el bundle completo: `git fetch <archivo> main`. El servidor guarda hasta 4 bundles por proyecto, dentro del espejo.

Es una exportación: se niega (`Forbidden`) con `details.reason = "private_paths"` si el árbol de algún cambio hasta `tip` llevaba una ruta que `[export] private` nombraba en ese cambio o nombra hoy (no hay `include_private`), y con `"private_content"` si la historia rompe las reglas de contenido de abajo. Los nombres de los marcadores pasan las reglas de contenido como en `git_export`. No se sirve sin token ni a quien lee el proyecto solo por ser público.

### `git_push`
`project`, `gitdir`, `sha`, `base`. Lo usa `git-remote-jig`: entra como `@N` la confirmación `sha` empujada sobre `base`. Sus topes están abajo, en «Topes de lo que entra»; aquí un mensaje largo no se corta: se rechaza. Por red, `gitdir` solo se lee (como fuente de objetos, sin su configuración ni sus hooks) y está dentro de `[intake] import_roots` una vez resueltos sus enlaces, lo que se comprueba al leerlo. Con `host_only`, por red solo lo pide `all:admin` (o `all:*`); los demás reciben `422`, `Unsupported`, `details.reason = "no_server_folders"`. El push usa mientras dura una carpeta de trabajo propia del servidor, que se suelta al terminar.

### `git_export`
`project`, `tx?`, `dest` (ruta absoluta), `push?`, `markers?`, `include_private?`, `skip_export_scan?` (no va con `push`); `green`, `level`, `verify` como en `export`. Escribe el espejo Git saliente. Los marcadores **fijos** salen como etiquetas (`refs/tags/<nombre>`) apuntando a la confirmación de su `@N` (solo los que están en `tx` o antes); con `markers: "all"` los **móviles** salen además como ramas `refs/heads/marker/<nombre>` donde apuntan ahora (por defecto no: una etiqueta no debe moverse). Ningún SHA de confirmación cambia. La respuesta añade `markers`, las referencias escritas.

`jig git export` contra un servidor remoto (`--server` sin copia local del proyecto) no usa esta operación, sino `git_bundle`: escribe el mismo repositorio en esta máquina, con las etiquetas de los marcadores fijos, y `--push` lo empuja el git de la persona. No admite `--green`, `--markers all`, `--include-private` ni `--skip-export-scan`.

### `export`
`project`, `tx?`, `dest` (ruta absoluta, vacía o inexistente). Escribe el árbol de `@N`. Falla (`Forbidden`, `details.reason = "private_paths"`) si el árbol lleva rutas de `[export] private` de `jig.toml` (la punta o la de `@N`), salvo con `include_private: true` (`--include-private`, que no toca las reglas de contenido); `git_export` mira además todo el historial. También falla (`details.reason = "private_content"`) si el contenido rompe las reglas de exportación del proyecto (abajo, «Reglas de contenido de una exportación»). Con `green: true` exporta el último verde (`level`: `full` o `fast`; `verify: true` verifica antes). Devuelve `{tx, dest, files, export_rules}` (con `green`, `tip`, `green_tx`… si hubo `green`).

#### Reglas de contenido de una exportación

El archivo es `<hogar>/export-scan/<proyecto>.txt`, en el hogar del servidor que exporta (`~/.jig` por defecto). Está fuera de todo árbol de proyecto: ningún `land` lo cambia, y lo escribe quien administra el servidor. **Un proceso con el mismo usuario que el servidor, un agente incluido, puede editarlo o borrarlo**: las reglas evitan descuidos, no a quien quiera saltárselas. **Sin archivo no se comprueba nada.** Vale para todos los troncos del proyecto, y una copia (`project_copy`) suma al suyo los de todos sus orígenes, aunque alguno intermedio ya no exista (quedan en `origin.json`). Importar una carpeta o un repositorio como proyecto nuevo **no** trae reglas. Una copia de un servidor (`jig clone`) **no hereda las del servidor**: al exportarla solo cuentan las de su propio hogar. Se lee en cada exportación. `jig backup` lo guarda y `restore` lo devuelve.

Formato: UTF-8, con finales LF o CRLF; la marca de orden de bytes se ignora. De cada línea se quitan los blancos de los extremos, y un `#` al principio o detrás de un espacio o tabulador abre un comentario hasta el final (`C#` es una palabra). Lo que queda, si queda algo, es una regla:

- `!<patrón>`: rutas que se saltan las comprobaciones fijas (datos de prueba). Las palabras se buscan igual.
- `+<texto>`: excepción literal que ninguna comprobación ve, palabras incluidas. Coincide byte a byte (mayúsculas también) y solo cuando no es parte de un nombre o una dirección más larga.
- cualquier otra cosa: palabra o frase prohibida. La regla y lo examinado se comparan tras NFKC y plegado completo de mayúsculas, sin caracteres invisibles.

```
# no publicar
nombre-interno            # nombre en clave
!crates/*/tests/**
+noreply@anthropic.com
+git@github.com
```

Con el archivo presente se aplican además las comprobaciones fijas, a contenidos, nombres de archivo, mensajes, identidades de Git y nombres de marcadores: rutas de carpetas personales de macOS, correos fuera de los dominios de ejemplo y de `.invalid`, `.test`, `.example` y `.localhost`, y direcciones IPv4 que no son de bucle local, sin especificar ni de documentación. Un patrón inválido o un archivo de reglas ilegible hacen fallar la exportación.

Se comprueban `export` y `git_export`, con y sin `green` y con `push`, y `git_bundle` (que mira lo mismo que `git_export`). `export` mira el árbol de `@N`. `git_export` mira todos los contenidos que hubo en el árbol hasta `@N` y, de cada confirmación, el mensaje, el autor y el confirmador tal como los escribe el espejo, además de los nombres de los marcadores; también cuando el espejo ya existía. La negativa es `Forbidden` con `details = {reason: "private_content", paths}` (hasta 5 hallazgos), no escribe ni empuja nada, y dice:

```
la exportación lleva 1 archivo(s) con contenido privado: docs/plan.md (palabra prohibida); cámbialo antes de exportar, o pide a quien administra el servidor que revise las reglas
```

`skip_export_scan: true` (`--skip-export-scan`) exporta sin leer las reglas. Se niega junto a `push` y queda en `events` como `export_scan_skipped` (`op`, `tx`, `dest`).

La respuesta lleva `export_rules = {applied, skipped, files, unread, unread_count}`: si se aplicaron reglas, de qué archivos, y qué rutas no se leyeron enteras como texto (hasta 50).

**Límites.** Se lee texto UTF-8, o UTF-16 con su marca de orden de bytes. Lo demás (binarios, comprimidos como gzip o zip, UTF-16 sin marca, otras codificaciones) solo se busca como bytes sueltos: lo que guarde comprimido o codificado no se ve, y la ruta sale en `unread`. Una palabra partida entre dos líneas o dos archivos no se detecta.

**No se comprueban las lecturas**, tampoco las anónimas de un proyecto público: `cat`, `tree`, `log`, `show`, `diff`, `jig clone` ni el espejo del que lee `git-remote-jig` (`git_mirror`), así que un `git push` hecho desde un clon así a un remoto público no pasa por las reglas. Antes de abrir un proyecto con `project_access`, haz un `jig git export` de prueba.

### `blob_missing`
`project`, `hashes[]` → `{missing[]}`: de esos contenidos, los que un `land` no podría nombrar todavía. Clase `land`.

### `blob_put`
`project`, `hash`, `offset`, `data` (base64), `last` → `{stored: false, next}` o `{stored: true}`. Clase `land`. El `hash` es BLAKE3 del contenido entero, en hex (64 caracteres). Cada parte lleva como mucho 2 MiB decodificados (`too_large`, `max_part`) y el contenido entero no pasa de `[intake] land_max_mb` (`land_too_large`). Repetir una parte escribe lo mismo en el mismo sitio; una que deje un hueco es `InvalidArgument` `offset` con `details.next`, desde donde seguir. Con `last`, se comprueba el hash (`hash_mismatch` borra lo subido). Lo que el proyecto ya tiene responde `{stored: true}` sin escribir. Una subida espera una hora en `<hogar>/uploads/`, fuera del proyecto, a que un `land` la nombre con `files[].blob`. Mientras espera cuenta en la cuota del proyecto (`QuotaExceeded`; `usage` la da en `upload_bytes`): una que nadie nombra se borra a la hora y deja de contar.

### `git_bundle_put`
`project`, `hash`, `offset`, `data` (base64), `last`, `new?` → como `blob_put`. Una parte de un bundle de Git hecho en la máquina de quien llama (`jig git upload`). Sin `new` el proyecto existe y es un `blob_put` (cuenta en su cuota y en `upload_bytes`, caduca a la hora). Con `new: true` el proyecto no existe (`Conflict`, `project_exists`) y la subida espera en `<hogar>/uploads/.new/`. Cada identidad tiene **hasta 4 proyectos nuevos con subida pendiente**: la persona del token (`human` o `responsible`; si no nombra a nadie, su `sub`), bajo su emisor, como en el tope de copias. La quinta para otro proyecto es `Conflict` `upload_pending` (`details.projects` dice cuáles); la de uno ya pendiente con otro contenido, desde `offset` 0, la sustituye. El sitio se libera al aplicarla, al rechazarse (en la subida o al aplicar; no por `Busy` ni por un fallo de disco o de `git`) y al caducar. Como freno último, todas juntas no pasan de 32 veces `[intake] land_max_mb` (`Busy`). Partes de 2 MiB como mucho; el bundle no pasa de `[intake] land_max_mb` (256; `land_too_large`). Clase `land` del proyecto; con `new`, `create`.

### `git_bundle_apply`
`project`, `hash`, `new?`, `allow_mass_delete?`. Aplica el bundle subido. Clase `land` del proyecto; con `new`, `create`, con lo que pide `git_import` (cuota, dueño y grupo de quien lo crea). El servidor lo abre en un repositorio temporal de su hogar, con un `git` sin configuración de la máquina, sin hooks y sin protocolos (`bad_bundle`). Trae exactamente una referencia.

Con `new`: la historia de primer padre entra como `@1..@N` por el mismo camino que `git_import`, con sus topes y su filtro; responde como él.

Sin `new`: solo avance directo (`non_fast_forward`) desde el espejo del tronco o desde la confirmación de la que salió la punta. Un proyecto creado vacío (`@1` sin archivos) admite una historia entera, desde `@2`. Cada confirmación entra como un `land`: zonas, filtro de código fuente, rutas bloqueadas e ignoradas, freno de borrado masivo, tamaño de un land, topes de entradas, cambios y confirmaciones (`push_commits`), mensajes e identidades, cuota y `import_timeout_s`. **Antes de la primera se comprueban todas**: un rechazo no deja nada; lo que pediría aprobación se rechaza (`needs_approval`). Lo que solo se sabe al entrar (un `check`, un choque con un cambio simultáneo, el servidor que se detiene) deja dentro las confirmaciones anteriores, enteras, y el mensaje dice cuántas: repetir la subida sigue desde ahí. Responde `{project, tx, commits, head, up_to_date, entered[]}`. Los archivos con claves **por su nombre** (`.env`, `*.pem` y el resto) no rechazan la subida: se dejan fuera de cada confirmación, su contenido no se guarda y `excluded` los nombra (un `.env` que jig ya tiene se queda como estaba). Límites: en las ramas unidas el filtro es solo por nombre, y un archivo renombrado a un nombre permitido entra. El bundle se borra cuando la subida termina, bien o mal (`unknown_bundle` si ya no está); con `Busy` se conserva.

Una a la vez en todo el servidor (`apply_max` 1; `apply_per_identity` 1 por identidad), igual `history_apply`: la siguiente **espera su turno** dentro de la petición hasta 5 s, con hasta 8 esperando; si no le llega es `Busy`, `details.reason = "apply_busy"`, y la subida se conserva. Los `land` no esperan. `jig git upload` reintenta solo (`esperando turno`), con pausas de 1 a 30 s, hasta 15 minutos. Sin respuesta (el servidor se cayó), lo manda 3 veces como mucho.

Antes de que `git` escriba ninguna ruta, el servidor cuenta los árboles de cada confirmación leyendo una sola vez cada árbol distinto: una historia cuyo árbol pasa de `entries_per_commit`, de `files_per_project` o de 128 niveles se rechaza sin expandirla (también en `git_import` y `git_push`). Una subida que pasa un tope queda anotada en `<hogar>/git-refused/` y durante `[intake] refused_upload_s` (3600; `0`: nunca) se rechaza de entrada (`upload_refused`, `details.cause`), igual que una que estaba aplicándose las dos últimas veces que el servidor murió (`cause: server_died`).

Antes de guardar nada se miden los contenidos de la historia: un archivo de más de `git_blob_max_mb` es `file_too_large` (`details.path`, `size`, `max`), y todos los distintos juntos no pasan de lo que queda de cuota ni de `import_max_mb` (`QuotaExceeded`, `unpacked_too_large`). El bundle y los contenidos se leen a trozos.

### `push_state`
`project` → `{linked_origin, pushed_up_to, rules, manifest, empty}`: lo que un origen pregunta antes de `jig push`. `linked_origin` es `null` si nadie ha subido; `manifest`, el del `@` de la punta; `empty`, que solo tiene el cambio vacío de su creación; `unlinked`, si ya se desenlazó. Un proyecto enlazado, mientras no se desenlace, solo recibe: `land`, `graft`, `revert`, `reapply`, `git_push`, `git_bundle_apply`, `history_apply`, `trunk_create` y activar `project_server_exec` son `Conflict` con `details.reason` `linked_receive_only`. Clase `read`.

### `history_base`
`project`, `commits` (nombres de commits de Git, hasta 2000) → `{project, tx, pristine, base: {commit, tx} | null, jig_only: {count, changes: [{tx, motive}]}}`. `base` es la confirmación del cambio más nuevo del tronco que vino de Git, si está entre las preguntadas; `jig_only`, los cambios posteriores a ella (hasta 100 listados); `pristine`, un proyecto recién creado y vacío. Solo lee los registros. Clase `read`. Capacidad `history_upload`.

### `history_missing`
`project`, `hashes`, `new?`, `files?` → `{missing, excluded?, kept_by_filter?}`: los que una historia todavía no puede nombrar. Con `files` (`[{path, size, link, commit, head, deleted}]`, `head` en base64: los primeros bytes, o entero un archivo de reglas o `jig.toml`) `excluded` dice qué dejaría fuera `history_apply`, sin subir nada. Con `new: true` el proyecto no existe (`project_exists`). Clase `land`; con `new`, `create`.

### `history_put`
`project`, `hash`, `offset`, `data` (base64), `last`, `new?`, `quota_bytes?` → como `blob_put`. Espera en `<hogar>/uploads/.history/<identidad>.<proyecto>/`, que se borra a la hora de la **última** parte: una subida larga o cortada se reanuda con `history_missing`. No pasa de `[intake] history_objects_max` objetos (200 000) ni de `[intake] import_max_mb` (con `new`, ni de la cuota que tendrá el proyecto: `QuotaExceeded`); cada contenido, de `[intake] land_max_mb`. En un proyecto que existe cuenta en su cuota (`upload_bytes`). Con `new`, hasta 4 proyectos nuevos con subida pendiente por identidad (`upload_pending`); el mismo nombre se reanuda. Clase `land`; con `new`, `create`.

Lo subido es de quien lo sube y del proyecto, no de un token: con uno nuevo se sigue donde iba. Cada proyecto admite de paso hasta el doble de su cuota o `[intake] staging_slack_mb` (512) más, y lo que una identidad tiene a medias en todos sus proyectos no pasa de `[intake] history_pending_per_identity_mb` (sin él, su tope de bytes de proyectos; `pending_uploads`). Mientras exista el archivo de `[intake] disk_full_file` no se admite ninguna subida (`disk_full`). Se guarda 24 h sin uso (`[intake] history_upload_ttl_s`) y cuenta en la cuota; se borra al entrar, al revocar a quien lo subió (`token_revoke` con `before`), al congelar el proyecto o al negarse la historia. Cuando falta, el error dice por qué.

### `history_pack`

`project`, `data`, `new?` → `{stored}`. Muchos contenidos (archivos, árboles y confirmaciones) de una subida de historia en un lote. Con `new: true` el proyecto todavía no existe (lo crea después `history_apply` o `push_apply`), con los límites de `history_put` para uno nuevo: la sala no pasa del menor de su cuota e `[intake] import_max_mb` (contada en bytes guardados), como mucho 4 proyectos nuevos a medias por identidad (`upload_pending`) y clase `create`. Lo anuncia la capacidad `history_pack_new`; a un servidor sin ella (lo rechazaría, `pack_new`) el cliente manda los contenidos de un proyecto nuevo con `history_put`, uno a uno. Los archivos van ya comprimidos por el cliente, uno a uno, y el servidor guarda cada registro tal cual, tras reconstruirlo y comprobar su BLAKE3. Los árboles y confirmaciones de Git y el archivo de historia van juntos con `frame: true`: `data` es base64 de un marco zstd (ventana hasta 2^25, 32 MiB descomprimido) de entradas BLAKE3, `len` `u32` y contenido. Sin `frame`, `data` es base64 estándar de los registros seguidos, sin marco exterior: `flags` `u8` (0x01 delta, 0x02 la carga es un marco zstd), el BLAKE3 del contenido (32 bytes), el de su base (32, solo si es delta), `size` `u64` y `len` `u32` (little-endian) y `len` bytes de carga; un registro es el `Record` de `jig-store`. La base de un delta va antes en la misma petición, o ya está en esta subida o en el proyecto (`pack_base`); cadena de 50 como mucho (`pack_depth`). El flag 0x04 (manifiesto) está reservado y se rechaza: los manifiestos los deriva el servidor. Se guarda entero o nada. Topes: `data` hasta `history_pack_max_bytes` de `ping`, 3 MiB (`pack_too_large`); 8192 registros (`pack_objects`); 8 MiB por contenido (`land_too_large`) y 64 MiB sumados (`pack_inflated`); un registro ilegible, `pack_unreadable`. Permisos, los de `history_put`. El servidor lo anuncia en `ping` con la capacidad `history_pack`; sin ella el cliente usa `history_put`. Un lote cortado no hace falta deshacerlo: lo que quedó se comprueba contra su hash al leerlo, el proyecto no existe hasta el apply y repetir la orden pregunta `history_missing` y manda el resto.

Con `--json`, `jig git upload` dice por la salida de errores, como mucho cuatro veces por segundo, una línea `{"progress":{"sent_bytes":N,"objects":N,"of":N}}`.

Lo que espera de una subida de historia no cuenta en la cuota del proyecto; el proyecto y lo que espera no pasan juntos de su cuota más la mayor de su cuota y 512 MiB, y lo que entra se sujeta a la cuota.

### `push_apply`
`project`, `new?`, `hash` (el JSONL de fichas, subido como un contenido más), `linked_origin`, `expect_pushed_up_to`, `replace_initial?`, `rules` → `{project, tx, created: {from, to} | null, pushed_up_to, up_to_date}`. Entran los `@N` de otro servidor jig, todos o ninguno, y el proyecto queda enlazado a su origen (`pushed_from.json`). `replace_initial` sustituye el `@1` vacío de un proyecto recién creado. Errores `Conflict` (`not_linked_or_empty`, `origin_mismatch`, `non_fast_forward`, `server_exec_on`, `unlinked`) e `InvalidArgument`. Clase `land`; con `new`, `create`.

### `push_unlink`
`project`, `confirm` (repite el nombre) → `{project, unlinked: true, tip, last_origin_tx}`. El proyecto enlazado deja de recibir subidas y admite cambios propios (`land` y el resto). Es en un solo sentido: no hay operación que lo vuelva a enlazar, `push_apply` responde `Conflict` `unlinked`, y la marca (`pushed_from.json`) entra en `backup`/`restore`. Conserva la historia, los `@N` y `declared_origin`. `server_exec` sigue apagado: se enciende aparte con `project_server_exec` (hay código ajeno en la historia). Un `push_apply` que ya está escribiendo entra entero antes; el que no, no escribe nada. Repetirlo responde lo mismo. Errores: `Conflict` (`not_linked`), `InvalidArgument` (`confirm_required`). Queda en `events` y en el registro de actividad (`push_unlinked`, `by`, `tip`, `last_origin_tx`). Clase `admin`. En la terminal: `jig project unlink <proyecto>`.

### `history_apply`
Entra entero o no entra: todas las confirmaciones se hacen visibles de una vez. Si el servidor muere a medio aplicar, el siguiente intento con la misma subida se rechaza (`history_apply_crashed`) y la descarta. Aceptada la petición, que caduque el token no la corta; una revocación (`token_revoke`) o un congelado antes de ese último paso deja el tronco como estaba (lo mismo en `git_bundle_apply`).
`project`, `hash`, `new?`, `allow_mass_delete?` → como `git_bundle_apply` (`{project, tx, commits, head, up_to_date, entered, excluded_count?, excluded?}`; con `new`, como `git_import`). Lo que un `land` no dejaría entrar (secretos, archivos grandes, binarios, lo ignorado) no rechaza la subida: se deja fuera y `excluded` lo lista entero con `{path, why, commit, exposed_in_git}`. Lo que jig ya tiene y deja de pasar se queda como estaba y va en `kept_by_filter` (mismos campos); en jig solo se borra si se borró en git. `branch` y `alone: true` (con `new`: el árbol de una sola confirmación, sin historia) son los de `jig git import`. Clase `land`; con `new`, `create`. El `hash` nombra el archivo de historia, subido con `history_put` como los objetos que nombra (`docs/diseno/GIT-EN-CLIENTE.md`): JSON por líneas, una por confirmación de primer padre, la más vieja primero, `{commit, trees, blobs: {<objeto de git>: <hash>}, merged?, base?}`; `base` (el commit de la base) solo en la primera. El servidor no ejecuta `git`: calcula el nombre de cada objeto (`bad_object` si no coincide o falta), sigue la cadena de padres (`non_fast_forward`; también si la punta del tronco no viene de la base: jig tiene cambios encima), deduce los cambios de los árboles y pide a cada confirmación lo que pide un `land`, a todas antes de que entre la primera. En un proyecto, de una en una: de dos subidas a la vez entra una y la otra recibe `non_fast_forward`. Un contenido que falta es `NotFound` `unknown_blob`, y lo subido se conserva. El autor de cada cambio es quien sube; el autor y el comprometedor de Git quedan en `dossier.git`. Límite: en `history_apply` el servidor solo ve lo que manda el cliente, así que de una rama unida solo puede filtrar y nombrar lo que el cliente le enseñe.

### `history_get`
- Para un `jigd` con una copia del tronco de un servidor, no para el servidor (`jig history get`): baja la historia entera del tronco por partes. Argumentos: `project`, `upto?`, `trunk?`.
- Sin `upto` trae los registros del servidor con sus árboles hasta su `@N` y solo cuenta lo que falta; con el `upto` que respondió, baja contenidos (como diferencias, con `trunk_history`) durante unos segundos. Se repite hasta `done`.
- Respuesta: `{done:false, upto, missing, missing_bytes, used_bytes}` (bytes sin comprimir), `{done:false, refetch:true}` (hay que repetir sin `upto`) o `{done:true, already, upto, contents, bytes, used_bytes}`. Errores con `details.reason`: `server_unknown`, `access`, `offline`.
- Los registros se escriben antes que los contenidos y la marca `history_full.json` al final: lo que ya llegó no se vuelve a pedir. Antes de la marca, los contenidos bajados se empaquetan.

### `history_drop`
- Para un `jigd` con una copia (`jig history drop`): quita la marca y la historia bajada; los registros anteriores a la carpeta abierta más antigua vuelven a ser sustitutos. No toca carpetas, colas ni cambios sin enviar, y no pide nada al servidor. Argumentos: `project`, `trunk?`.
- Respuesta: `{removed, freed_bytes, cleaned}`; `cleaned:false` si lo suelto lo borrará una limpieza posterior.

### `remote_clone`
`url`, `project`. Solo por el socket: es lo que hace `jig clone`. Sin sesión guardada en ese hogar lee como anónimo («Clonar sin cuenta»). Deja en este hogar una copia del proyecto del servidor (el árbol de su punta, bajo los mismos `@N`) o la pone al día. En una copia, `land` envía el cambio al servidor y no trae a la carpeta lo de los demás, `start` y `sync` traen antes lo que entró (ver «La copia sigue al servidor»), `revert`, `note`, `markers` y `mark_*` se piden al servidor con la sesión de la copia, `reapply` trae del servidor el cambio y los árboles que necesita, el `land` de una copia envía además `reapplies?` (un `@N`), `resolves_conflict_with?` (lista de `@N`) y, con `--author`, `author` (la copia no juzga quién puede declararlo: lo decide el servidor con `act_as`; un envío que espera respuesta se repite tal como se escribió, y si ahora se pide un autor que no lleva no se envía nada, `details.reason = "pending_author"`), `log`, `show`, `diff`, `cat`, `tree`, `blame`, `why` y las tres `trunk_*` (sin `folder`) los responde el servidor, y lo que escribe o juzga el tronco responde `Unsupported`.

### `trunk_tree`
`project`, `tx?` (por defecto la punta), `offset?` → `{tx, tip, manifest, data, next}`: el manifiesto de `@tx` en base64, por páginas de 2 MiB. Con `trunk_blobs` es lo que baja `jig clone`: el árbol de la base, sin historia.

### `trunk_records`
`project`, `from`, `offset?` → `{tip, data, next: {from, offset}|null}`: los registros desde `@from`, un JSON por línea, en base64. Es lo que entró desde la última copia.

### `trunk_blobs`
`project`, `tx`, `hashes[]`, `offset?` → `{blobs: [{hash, data, next}]}`: contenidos del árbol de `@tx`. Estas tres lecturas toman turno (tantas a la vez como núcleos menos uno); sin turno responden `Busy` y el cliente insiste, así que copiar no frena los `land`.

### `trunk_history`
`project`, `wanted[]`, `offset?` → `{data, done, offset}`: los contenidos de cambios anteriores, para que una copia baje la historia. Los registros son los de `trunk_records` desde `@1` (quien quiera la historia hasta `@N` deja de pedir al pasar de `@N`); los árboles no viajan: se reconstruyen aplicando los `changes` de cada registro a partir del árbol vacío y se comprueban contra su `manifest`.

Cada elemento de `wanted` es `[tx, hash]` o `[tx, hash, base]`: `hash` es un contenido que el cambio `@tx` nombra (el de antes o el de después de alguna de sus rutas; las carpetas vacías no tienen contenido) y `base`, opcional, otro del mismo cambio que quien pide ya tiene, contra el que puede venir como diferencia. Bajando de la punta hacia atrás, lo normal es tener el de después y pedir el de antes con él de base. Solo se pide lo que falta, así que un corte no pierde lo ya bajado: se vuelve a calcular `wanted` y se sigue.

`data` es base64 de un trozo, de 2 MiB como mucho, de los registros de paquete de los primeros elementos, uno detrás de otro, con la forma de `history_pack` sin `frame`: `flags` (0x01 diferencia, 0x02 zstd), el BLAKE3 del contenido, el de su base si es una diferencia, `size` como `u64` y `len` como `u32` (ambos little-endian) y `len` bytes. `done` dice cuántos elementos quedaron completos y `offset` cuántos bytes del siguiente van ya: la siguiente petición quita de `wanted` los `done` primeros, manda ese `offset` y une los trozos. Una respuesta trae como mucho 1.000 elementos, de 64 cambios distintos y unos 64 MiB de contenido sin comprimir; lo que falte se pide otra vez (con `done` menor que lo pedido). `wanted: []` responde vacío.

Un `hash` o `base` que ese cambio no nombra, o que está en una ruta que quien pide no ve (`[export] private` para quien lee sin alcance), es `NotFound` con `details.reason: "not_in_change"`, `tx` y `hash`. Toma turno como una copia (`Busy` si no hay), nunca el reservado a las lecturas pequeñas.

Antes de usarla se mira en `ping` que `capabilities` traiga `trunk_history`. Un servidor anterior no la tiene: responde que no la ofrece, y a quien lee sin cuenta (que no puede pedir `ping`) `Unauthenticated`, como a cualquier operación fuera de su lista aunque `trunk_records` sí le responda. Sin cuenta, `{"wanted": []}` sirve para preguntarlo.

### `read_batch`
`project`, `contents?` (lista de `[tx, ruta]`), `shows?` (lista de `@N`) → `{contents: [{data} | {big: true}], shows: []}`. Muchas lecturas de `cat` y `show` en una petición, para quien recorre una historia entera (`jig push`). Responde un prefijo de cada lista, en su orden: como mucho 256 de cada una y unos 6 MiB por respuesta (el primero va siempre); lo que falte se pide otra vez. `data` es el contenido en base64, sin copia en `blobs/.cat/`; uno mayor de 4 MiB responde `big` y se lee con `cat`. Cada `shows` es la respuesta de `show` sin `diff` y sin `markers`, `git_exported` ni `trunk`. Solo por el socket: por red no se sirve (clase `admin`, y aun así `Unsupported`), y una copia de un servidor responde `Unsupported`. Quien lo usa vuelve a `cat` y `show` ante cualquier error (un jigd anterior no conoce la operación).

### `main_folder`
`project` y como mucho uno de `dir` (ruta absoluta), `follow` (bool) o `forget` (true). La carpeta principal es la de la persona, donde creó o clonó el proyecto: una por proyecto, solo del tronco principal, con id `<proyecto>-00` (no la da `start` ni cuenta para el tope) y sin agente. jig nunca la borra, la mueve ni la vacía, ni pisa un archivo cuyo contenido no tenga guardado; `release` la rechaza y `project_delete` solo le quita `.jig/` y lo que puso el kit. Solo por el socket (nunca por red).
- Sin nada más: `{main: null}` o `{main: {folder, path, exists, base_tx, tip, behind, draft, follow}}`; `exists` es `false` si en `path` ya no está esa carpeta, `behind` son las rutas en que su base difiere del tronco y `draft` las rutas con algo sin entrar según su última foto.
- `follow`: lo guarda y responde igual. Con `follow`, cuando el tronco avanza (y al arrancar `jigd`) la carpeta se pone al día como con `sync` si no tiene borrador, marcas, cola ni una escritura a medias; si algo tiene o está ocupada, no se toca y se vuelve a mirar en el siguiente aviso. Sus fotos usan el motivo `follow`, con su propio límite.
- `dir`: la hace principal. Vacía o inexistente, se rellena con la punta (`filled: true`). Con archivos no cambia ninguno: escribe `.jig/` y el kit, y la base de cada ruta es el contenido que el tronco tuvo ahí si es el mismo, y si no el del cambio `@N` más parecido a la carpeta (`base_tx`). Lo que `land` no admitiría y el tronco no tiene (dependencias, compilados, archivos demasiado grandes, secretos bloqueados) se anota en `.jig/local-ignore`; con `.git`, los archivos de jig van a `.git/info/exclude`. Responde `{main, adopted, filled, local_only: {count, paths}, draft_paths}` (20 rutas como mucho). La misma carpeta movida (se reconoce por su `main_token`) solo actualiza la ruta. Con otra carpeta principal que sigue en su sitio, o con `dir` dentro de otra carpeta de jig, en las de jig, en `/` o en la carpeta personal, se rechaza.
- `forget`: quita `.jig/` y lo que puso el kit, y olvida la carpeta; ningún otro archivo. Se rechaza con `land` sin enviar. Responde `{main: null}`.

Una petición con `folder_root` en otra ruta que la ficha, desde la carpeta principal movida (la anterior ya no existe), actualiza la ruta y sigue; desde una copia se rechaza.

### `start`
`project`, `task`, `agent?`, `model?`, `human?`, `responsible?`, `responsible_kind?` (`person` por defecto, o `org`). Asigna una carpeta. `responsible` (P13) es el identificador opaco de quien responde por el agente (1 a 128 caracteres de `A-Za-z0-9._-:@/+`); por red lo da el token y el del cliente se descarta. `model` y `human` son lo que el llamador declara (P4.8): se guardan en la ficha y en el `author` de cada cambio que la carpeta entre. Repetir el mismo `task` y `agent` devuelve la misma carpeta y actualiza `model`/`human` si se dan. Devuelve `{folder, path, project, task, status: existing|reused|created, base_tx, tip, behind, slot, port_base, busy_zones, occupied_zones, approvals}`.

### `photo`
`folder`, `agent?`, `reason?`. Foto de la carpeta. Devuelve `{folder, photo, manifest, files, new_blobs, draft}`.

### `photos`
`folder`. Lista las fotos de la carpeta.

`reason` `auto` es una foto automática: `jigd` la guarda cuando una carpeta abierta (de `start` a `release`) deja de cambiar 5 s, o una por minuto si no para; nunca mientras otra operación tiene la carpeta. Se recortan aparte (50, un día, 256 MB por carpeta) y no desplazan a las de las órdenes. Toman como mucho el 2 % de un núcleo por carpeta: tras una que costó X de CPU, la siguiente no llega antes de 50·X, con 5 min como mucho. Miran solo lo que el vigilante vio cambiar; la carpeta entera, la primera vez o si se perdieron avisos, cambió una regla de ignorados o no se puede vigilar. Cada `check_ms` (5 min) `jigd` escribe y borra `.jig/watched` para saber si el vigilante sigue avisando: si no contesta, lo abre otra vez y mira la carpeta entera. Hay cambios de los que ningún vigilante avisa (un archivo aún abierto en macOS, `mmap`, otro nombre del mismo archivo): por eso, si hubo avisos u órdenes de jig en la carpeta, se mira entera como mucho cada `whole_ms` (1 h), de una en una y con prioridad baja. `status`, `diff`, `land` y `sync` la miran siempre entera. Nunca son la causa de que algo no quepa en la cuota de un proyecto: la que no cabe se descarta, y ante un `QuotaExceeded` se sueltan las más viejas que hagan falta para que quepa (ninguna si ni soltándolas todas cabría) y la orden se repite. Un `land` rechazado por cuota no las quita. Se apagan con `jig config auto-photos off` (`auto_photos = off` en `<home>/config`); los límites se cambian en `[auto_photos]` de `jigd.toml` (`quiet_ms`, `max_gap_ms`, `min_gap_ms`, `keep`, `keep_h`, `max_mb`, `min_free_mb`, `max_watches`, `poll_ms`, `check_ms`, `whole_ms`). Con menos de `min_free_mb` libres se paran; lo dicen el registro de `jigd` y `status` (`notices`).

### `status`
`folder`, `agent?`, `no_photo?` (solo mira la carpeta: no guarda foto, así que `folders` y `board` siguen con la última; CLI `jig status --no-photo`), `follow?` (en una copia de un servidor: antes de responder trae lo que entró y pone la carpeta al día si no choca con nada; lo envía `jig status`; añade `followed`, `follow_warning` o `unanswered_land`). Estado de la carpeta: `{folder, path, project, state, task, agent, model, human, identity: {model: "declared", human: "declared"}, slot, base_tx, tip, draft, overlaps, behind, behind_total, conflicts, joined, photos, commands, notices, approvals, trunk…}`. `model` y `human` son siempre declarados; solo una identidad autenticada (P5) los hará verificados.

### `sync`
`folder`, `agent?`, `resolve?`. Trae el tronco a la carpeta; marca los tramos que chocan.

### `resolve`
`folder`, `agent?`, `path`, `take` (`edited`, `mine` o `theirs`). Cierra un choque marcado.

### `land`
`folder`, `agent?`, `motive`, `allow_mass_delete?`, `replace?` (rutas cuyo reemplazo se confirma; sin ellas, `Clobber`; ajustes `[land] clobber_*`), `retry_resolver?`, `notes?`, `notes_file?`, `links?` (`[{kind, to}]`), `model?`, `human?` (sustituyen lo declarado en `start`), `responsible?`, `responsible_kind?` (como en `start`; sustituyen lo declarado), `author?` (P3 §3.1: el autor de un cambio que escribió otra persona; solo con permiso `act_as`, si no `Forbidden`). Con `author`, `human` del registro es ese autor (declarado) y `server_saw.merged_by` es quien lo unió, la identidad que el servidor comprobó (`local:<usuario>` en el socket, el `sub` del token por red). Entra el cambio como `@N`. Devuelve `{landed: true, tx, parent, folder, manifest, changes, entered, joined, checked, check, check_skipped?, batch…}` (`checked`: corrió `[commands] check`; si es `false`, el cambio entró sin él y `check_skipped` dice por qué: `host_only`, `server_exec_off` o `no_check_declared`, que el proyecto no declara ninguno. Lo mismo dicen `land` con `files`, `graft` y cada elemento de `grafted`, `revert`, `git_push` y cada elemento de `entered`, y el evento `land_entered`); `{nothing_to_land: true, base_moved}` si no había nada; `{pending: …}` si una zona lo retiene para aprobación. `moved` lista los nombres nuevos a los que el servidor movió archivos del cambio (vacía si no movió ninguno; un servidor anterior no la manda, y entonces la copia trae el tronco como un `sync`). **En una copia**, `land` termina al confirmarse lo propio: no trae a la carpeta lo que entró de otros (llega con `status`, `sync`, `start` o `jig test`), y cuando la carpeta queda detrás la respuesta lleva `base_tx?`, el `@N` en que sigue. Si el servidor unió, renumeró, regeneró o movió algún archivo del cambio, se trae como un `sync` antes de contestar. Errores: `Conflict`, `CheckFailed`, `BlockedPath`, `Busy`, `InvalidArgument` con `details.reason = "mass_delete"` (freno de borrado masivo; `details` trae `deleted`, `lost`, `moved`, `base_files` y `limit`; `allow_mass_delete: true` lo salta, `[land]` en `jig.toml` lo ajusta). `author.human` es lo declarado y nunca cuenta como aprobación: la aprobación es `server_saw.approved_by` en `show`.

La respuesta de `land` (como las de `start`, `status`, `sync` y `folders`) lleva `will_verify` (booleano): si el proyecto tiene sus cambios probados (verificación pedida con `enabled = true` o `mode`, con comando, y este servidor o un runner conectado pueden correrlo); cuándo lo dice el modo. En una copia solo lo dice `land`, con lo que responde su servidor.

**`land` condicionado.** `if_unchanged_since` (`@N`): entra solo si ninguna ruta del cambio fue tocada por un `@N` posterior en el tronco. Si alguna cambió, no entra nada y falla con `Conflict`, `details.reason = "changed_since"`, `details.tip` y `details.changed: [{path, tx, since}]` (`tx` es el último `@N` que la tocó). Se comprueba contra la punta sobre la que se une, así que no queda ventana entre comprobar y entrar, y vuelve a comprobarse cuando entra un cambio que esperaba aprobación (queda `blocked`). Un `@N` mayor que la punta es `InvalidArgument`.

**`land` sin respuesta.** `resume_only: true`, con el mismo `id` y los mismos argumentos que aquel `land` (ese argumento no cuenta para saber si es la misma petición): no entra nada. Si el cambio entró o espera aprobación, devuelve aquella respuesta y pone al día la carpeta (en una copia, como un `land`); si no, `{resumed: false}`. La CLI guarda la petición de cada `land` en `.jig/land-request.json` de la carpeta hasta tener la respuesta, y el siguiente `jig land` o `jig sync` pregunta primero por ella: así una migración renumerada o un archivo `union` no entran dos veces. Un cliente propio debe hacer lo mismo.

**`land` sin conexión (solo entre `jig` y el `jigd` local de una copia; el protocolo con el servidor no cambia).** Si el servidor no responde, el `land` queda en la cola de la carpeta y la respuesta es `{landed: false, queued: true, local: "L3", waiting: ["L1", …]}` (con `nothing_to_land: true` si no había nada más que encolar). `status` añade `queued: [{local, motive, files}]` y, si la cola se detuvo, `queue_stopped`. Lo que se envió solo se cuenta en `notices`.

**`land` con el contenido dentro**, para guardar sin compartir disco con `jigd`: en vez de `folder` se pasan `project`, `motive` y `files`, una lista de `{path, content | content_base64 | blob | delete: true, executable?, symlink?, base?, if_unchanged_since?}` (solo un `dry_run` admite la lista vacía: pregunta si quien llama puede entrar) (uno y solo uno de los tres primeros; renombrar es borrar y crear; sin `executable` un archivo conserva el que tenía). `trunk?`, `task?` y todo lo demás de `land` valen igual, salvo `folder`, `paths`, `mine` y `notes_file`; `agent`, `model`, `human`, `responsible` y `author` siguen las mismas reglas (por red los pone el token), y la clase es la misma, `land`. El `if_unchanged_since` de un archivo manda sobre el de la petición. El servidor ocupa una carpeta mientras dura la petición, escribe los archivos, los entra como cualquier cambio (filtro de «solo entra código fuente», `[intake]` y cuota, zonas, aprobaciones, `check`, cola) y la libera, haya entrado o no. Límites: 20 000 archivos y 3 MiB de contenido dentro de la petición (`InvalidArgument`, `details.reason = "too_large"`), además de los 4 MiB de la petición. Lo que no quepa va por `blob_put` y se nombra con `blob` (el hash); si falta alguno, `details = {reason: "unknown_blob", missing[]}`. Se rechazan las rutas bajo `.jig` o `.git`, las repetidas, las que el proyecto ignora (`details.reason = "ignored_path"`) y borrar lo que no existe (`NotFound`). Repetir el mismo `id` devuelve la respuesta del cambio que ya entró o espera aprobación. Quien repite tras no recibir respuesta **tiene que reutilizar el `id`**: con uno nuevo es otro cambio (sin `base`, pisa lo que otros hayan puesto después en esos archivos).
Con `base: "@N"` se une en tres vías contra la punta, como una carpeta que se quedó en `@N`: de cada ruta, la edición partió de lo que hay en `@N` o de lo que diga el `base` del archivo (`{hash, size, executable?, symlink?}`, o `null` si no estaba). `symlink: true` hace del contenido el destino de un enlace. Sin `base`, los archivos se escriben sobre la punta: quien edite en paralelo debe mandarlo (y antes mirar en `ping` que `capabilities` traiga `land_files_base`).

**Contrato de `land` con `files` y de `graft` sin carpeta** (lo mismo por el socket y por red, también con `host_only`; por red `land` pide la clase `land` y `graft` la clase `trunk`, y `agent` sale del token: su `sub`, o `<sub>/<nombre>` en la sesión propia de una persona, ver «Claims que `jig` usa»).
- Choque: `Conflict`, `details = {reason: "merge", tip, conflicts: [{path, base_hash, mine_hash, theirs_hash, txs, …}]}`; no entra ni se guarda nada. Los `*_hash` son BLAKE3 en hex del contenido, o `null` si en ese lado la ruta no está (borrada, o aún no existía). `base` es de donde partió el cambio, `mine` lo que se envía (en `graft`, el origen) y `theirs` la punta del destino. `txs` son los `@N` del destino posteriores a esa base que tocaron la ruta (en `graft`, desde que los dos troncos se separaron). `graft` añade `trunk` y `clashes_at`.
- `dry_run`: `{dry_run: true, landed: false, clean, tip, trunk, conflicts, warnings, zones}`, con `nothing_to_land: true` si no cambiaría nada; `graft` añade `from`, `to` y `clashes_at`. El choque va en la respuesta, no como error; los demás rechazos (`changed_since`, `not_source`, `mass_delete`, `act_as`) sí son errores. No escribe nada ni consume el `id`.
- `zones`: lista de texto, el nombre de cada zona que retendría el cambio, o `command`, `policy` o `config` cuando el motivo es un cambio de `jig.toml`. `warnings`: `[{code, path, message, next}]`.
- Retenido por una zona: `{landed: false, pending: true, approval, reasons, files, …}`; el `id` repetido responde lo mismo.
- Nada que entrar: `land` responde `{landed: false, already_in_trunk: true, tx}` si lo enviado ya está en el tronco, o `{landed: false, nothing_to_land: true}` si no cambiaba nada respecto a su base; `graft`, `{landed: false, nothing_to_land: true, already_in_trunk: true, grafted: []}`.
- `if_unchanged_since`: `Conflict`, `details = {reason: "changed_since", tip, changed: [{path, tx, since}]}` (no hay `conflicts`).
- `graft`: `already_grafted` trae `{tx, graft: {trunk, from, to, squash, exact}, next}`; `needs_squash` trae `{reasons: [{kind, trigger, zone?, rule?, matched_paths?, omitted?, what?, from?, to?, keys?, keys_more?}]}`.

**Solo entra código fuente.** Lo que el borrador añade o modifica se filtra en el servidor (también lo de `git_push`). Se rechaza con `InvalidArgument`, `details.reason = "not_source"` y `details.files` (`[{path, why, fix}]`, hasta 20): `node_modules/`, `target/`, `.venv/`, ejecutables y librerías compiladas (Mach-O, ELF, PE, `ar`, wasm, por sus primeros bytes; imágenes, fuentes, PDF y datos pequeños entran) y archivos de más de `[land] max_file_bytes` (10 MiB); lo que cubren `.gitignore` y `.jigignore` nunca llega del disco, y un `git_push` que lo traiga se rechaza (`details.reason = "ignored_path"`). Entra con aviso (en la respuesta y en `show`) lo de `dist/`, `*.gen.go`, `*_templ.go` y lo que dice `DO NOT EDIT` o `Code generated`. Excepciones: `[land] allow` (patrones de ruta). El filtro del servidor manda: con `[server] projects_widen_filter = false` en `jigd.toml` (por defecto `true`), y siempre con `host_only`, `allow` no cuenta y `max_file_bytes` solo puede bajar el tope; un proyecto solo restringe (`land`, `git_push`, `graft`, `import`, `git_import`, `project_create`). Los lockfiles entran siempre. `import` y `git_import` no rechazan: dejan fuera esos archivos y responden `excluded` y `excluded_count`. `[land]` se lee de la punta del tronco. Lo nuevo de un `land` no puede pasar de `[intake] land_max_mb` de `jigd.toml` (256; `details.reason = "land_too_large"`) ni el de una importación de `import_max_mb` (2048).

**Nombres repetidos en un paquete Go.** Tras entrar, si el cambio declara un nombre (función, tipo, variable, constante o método con su receptor) que el paquete ya declara, la respuesta trae en `warnings` un aviso `repeated_name` con `path`, `line`, `other_path`, `other_line` y `name`. No bloquea. Un paquete es un directorio y una cláusula `package`; `init` y `_` no cuentan; los `_test.go` del mismo paquete sí (falla `go test`); no se avisa de archivos cuyas condiciones de compilación no coinciden con seguridad. Se apaga con `[names] repeated = false` en el `jig.toml` del tronco.

**Nombres repetidos entre borradores.** Dos carpetas de la misma máquina que declaran el mismo nombre nuevo (Go: en el mismo paquete; Rust: en el mismo archivo y bloque) compilan cada una por su lado y juntas no. `status` lo dice en una línea de `notices` y `land`, en `warnings`, con `code` `repeated_name_draft`, `path`, `message` y `next`. `status` avisa también del nombre que el borrador declara y sus archivos ya declaran (por ejemplo, tras traer del tronco el de la otra carpeta). No bloquea, no sube nada y `sync` no lo dice. Solo se comparan carpetas de quien pregunta: un `jigd` que sirve la red no compara ninguna, ni se compara para una petición que llegue por red, y las dos carpetas tienen el mismo responsable (o ninguna lo declara). Cuentan las ocupadas con algo nuevo en las últimas 2 h, que no sean la madre o la hija ni choquen ya con el tronco, según lo que vio su último `status` o su última foto automática: con `auto_photos = off`, solo su `status`. Se apaga con la misma clave.

**Topes de lo que entra.** Pasar uno es un error (`InvalidArgument`) que dice cuál; nada se descarta en silencio.

| Tope | Valor | Dónde rige | `details.reason` |
|---|---|---|---|
| Un archivo de ignorar (`.gitignore`, `.ignore`, `.jigignore`) | 64 KiB | fotos de carpeta, `land`, `import`, `git_import`, `git_push` | `ignore_rules_over_budget` (`limit: rule_file_bytes`) |
| Todos los de un árbol | 256 KiB | igual | `ignore_rules_over_budget` (`limit: tree_rule_bytes`) |
| Patrones de un árbol | 5 000 | igual | `ignore_rules_over_budget` (`limit: tree_rule_patterns`) |
| Ruta nueva | 4096 bytes, 255 por nombre, 128 niveles | `land`, `import`, `git_import`, `git_push` | `path_too_long` |
| Una confirmación de `git log` (cabecera y mensaje) | 1 MiB | `git_import` corta el mensaje y lo anota en `truncated` (`field: message`); `git_push` lo rechaza | `message_too_long` |
| Identidad Git (autor, confirmador) | nombre 256 caracteres, correo 400 | `git_import` los corta y lo anota (`git_author`, `git_committer`); `git_push` lo rechaza | `identity_too_long` |
| Cambios de una confirmación, mientras se leen | 2 × `entries_per_commit` + 1000, y 128 MiB de rutas | `git_import`, `git_push` | `too_many_entries` |
| Mensajes e identidades de un push juntos | 64 MiB | `git_push` | `messages_too_long` |
| Entradas de `principal` y rutas nuevas de los troncos abiertos | `[quota] files_per_project` (1 000 000) | todo lo que añade entradas | `files_per_project` |
| Entradas del árbol de una confirmación | `[intake] entries_per_commit` (200 000) | `import`, `git_import`, `project_create`, `git_push` | `too_many_entries` |
| Entradas cambiadas (añadidas, modificadas o borradas respecto del padre), sumadas entre todas las confirmaciones | `[intake] changes_per_import` (5 000 000) | `git_import`, `git_push` | `too_many_changes_total` |
| Confirmaciones de un push | `[intake] push_commits` (10 000) | `git_push` | `too_many_commits` |
| Contenidos de una subida de historia (objetos de Git y el archivo de historia) | `[intake] history_objects_max` (200 000; de 1 000 a 10 000 000, fuera de ahí `jigd` no arranca) | `history_put`, `history_pack` | `too_large` |
| Subidas de Git aplicándose | `[intake] apply_per_identity` (1) y `apply_max` (1); `0`: sin tope | `git_bundle_apply`, `history_apply` | `apply_busy` |
| Bundle que ya pasó un tope | `[intake] refused_upload_s` (3600 s) | `git_bundle_apply` | `upload_refused` |
| Un archivo de una historia subida | `[intake] git_blob_max_mb` (64 MiB) | `git_bundle_apply` | `file_too_large` |
| Memoria de cada `git` | `[intake] git_memory_mb` (400 MiB; `RLIMIT_AS` en Linux, `GIT_ALLOC_LIMIT` en todas partes) | las operaciones de la lista de abajo | `git_limit` (`limit: memory`) |
| CPU de cada `git` | `[intake] git_cpu_s` (600 s) | igual | `git_limit` (`cpu`) |
| Archivo más grande que escribe cada `git` | `[intake] git_file_mb` (2048 MiB) | igual | `git_limit` (`file_size`) |
| Reloj de toda la petición | `[intake] import_timeout_s` (1800 s) | igual | `git_limit` (`time`) |

Subir `history_objects_max` cuesta memoria: mientras aplica una historia, `jigd` crece unos 1,1 KB por contenido y la suelta al terminar (medido: 200 000, unos 0,2 GB; 500 000, unos 0,6 GB; 800 000, unos 0,9 GB). Se multiplica por las subidas que se apliquen a la vez (`apply_max`). El disco que puede ocupar la espera lo limita aparte `import_max_mb`.

Los topes de `git` valen para todo lo que `jigd` arranca al atender `git_bundle_apply`, `git_bundle`, `git_import`, `git_push` y `git_mirror`, con un solo hilo y cachés pequeñas, y en Linux con `oom_score_adj` = `[intake] git_oom_score_adj` (900), para que ante falta de memoria caiga `git` y no `jigd`. Los valores por defecto están pensados para un `jigd` con `MemoryMax=1664M`. Al arrancar se borra lo que dejó un servidor muerto en `<hogar>/git-bundle` y las subidas caducadas.

`[intake] import_timeout_s` se mira también dentro de cada confirmación, no solo entre una y otra. Los manifiestos cuentan en la cuota del proyecto, como los contenidos: en `import`, `git_import` y `project_create` al guardarse, y en `git_push` antes de cada confirmación (también las que solo borran, que en un proyecto lleno se rechazan con `QuotaExceeded`). Un `land` que solo borra sigue entrando aunque el proyecto esté lleno. En un `git_push` un tope de entradas o de reglas de una confirmación deja dentro las anteriores, y el error dice cuántas. Los topes de reglas y de rutas son fijos. Una ruta se juzga mientras se lee de Git: una historia con una ruta añadida o modificada de más de 128 niveles (o de 4096 bytes, o un nombre de 255) no se importa; `git_import` la rechaza nombrando la confirmación y la ruta (se puede reescribir la historia, o importar `history: false` si la punta ya no la tiene). Un archivo de ignorar de entre 64 KiB y 1 MiB, que antes se dejaba a un lado, ahora hace fallar la foto: hay que reducirlo. El presupuesto de reglas se mira también sobre el árbol que resulta de unir un `land`, y `apply` (traer el tronco a una carpeta) lo mira antes de escribir o borrar nada.

### `undo`
`folder`, `agent?`, `photo`. Vuelve la carpeta a una foto.

### `restore_paths`
`folder`, `agent?`, `photo`, `paths` (lista no vacía, relativas a la raíz de la carpeta o absolutas dentro de ella). Deja **solo** esas rutas como estaban en la foto. Antes guarda una foto de seguridad. Un archivo queda como en la foto; bajo una carpeta, además, lo añadido después se borra (sigue en la foto de seguridad), salvo lo que las reglas de la foto ignoran. Una ruta que no estaba en la foto es `NotFound` (`details.reason: "not_in_snapshot"`), y con varias rutas se comprueban todas antes de tocar nada: o todas o ninguna. Una escritura cortada a medias la termina la siguiente operación sobre la carpeta. Devuelve `{folder, photo, written: [rutas], written_total, deleted: [rutas], deleted_total, safety_photo, ignored, skipped}` (cada lista, hasta 1.000). Quien lo pide mira antes que `ping` anuncie `restore_paths` en `capabilities`; si no, no pide nada.

### `discard`
`folder`, `agent?`, y `paths` (lista, relativas a la raíz de la carpeta o absolutas dentro de ella; una carpeta vale por todo lo de dentro) o `all: true`. Devuelve esos archivos a la **base** de la carpeta (no a la punta): restaura lo modificado y lo borrado y quita lo nuevo. Antes guarda una foto. Lo ignorado no se toca. Una ruta fuera de la carpeta es `InvalidArgument`; una que no está ni en la base ni en el disco, `NotFound`; en ambos casos no se escribe nada. Devuelve `{folder, discarded: [{path, change: new|modified|deleted}], total, written, deleted, safety_photo, undo, ignored, skipped}` (`undo` es la orden que lo recupera, `null` si no había nada).

### `release`
`folder`, `agent?`, `discard?`. Libera la carpeta (guarda una foto antes). Devuelve `{folder, photo, unlanded}`. Con cambios sin entrar y sin `discard: true` responde `Unlanded` y la carpeta sigue ocupada (`details = {reason: "unlanded", folder, photo, unlanded, next}`); un `nota.md` suelto no cuenta.

### `test_result`
`folder`, `agent?`, `command`, `exit_code`, `duration_ms?`, `manifest_before`, `manifest_after`. Guarda el recibo de `jig test` que corrió el cliente.

### `kit`
`folder`, `agent?`, `cursor?`, `uninstall?`. Instala el kit de agentes en la carpeta (`{generated, refused}`); con
`cursor`, también los archivos de Cursor aunque no haya `.cursor/`; con `uninstall`, quita lo que jig generó y nadie
cambió (`{removed, kept}`).

### `trust`
`project`, `approve?` (una huella), `always?`, `revoke?`. Solo por el socket. Las órdenes que `jig.toml` declara en un proyecto clonado de un servidor: `{project, server, hash, commands: [[clave, valor]], trusted, always, ask}` (`ask` es la línea que se le da a un agente); en un proyecto de esta máquina, `{project, commands: [], trusted: true}`. `approve` guarda la aprobación de ese conjunto, y solo si la huella sigue siendo la de la punta (si no, `Conflict`); con `always: true` vale además para cualquier conjunto posterior de ese servidor y proyecto. `revoke: true` quita los dos tipos de aprobación.

**Aprobación en una copia.** En un proyecto clonado, `jigd` y `jig test` no ejecutan nada de `jig.toml` (`[commands]`, regeneración de `[merge.rules]`, zonas, `[verify]`, `[resolver]`, `[repair]`) hasta que la persona de esa máquina aprueba el conjunto exacto. Sin aprobación responden `Forbidden` con `details.reason: "untrusted_commands"` y esos mismos campos, y `sync` devuelve el estado en `commands.trust`. `jig` la pide (`[s/N]`) si hay una persona en una terminal (sin `--json`, `--agent` ni `JIG_AGENT`); si no, imprime una sola línea (`jig: esperando aprobación humana: pide a tu persona …; no reintentes`) y sale con código **14**. La persona aprueba con `jig trust` (o `jig trust --hash <huella>`, que fija el conjunto), siempre en una terminal: hay que verlo y responder que sí. La aprobación cubre las líneas de comando, no los scripts que llaman. Lo que muestra y aprueba `jig` sale del `trust` de la propia máquina, nunca de un error del servidor; `jig --server` contra un servidor sin clonar no ejecuta sus órdenes. `jig trust --always` (solo en una terminal, sin `--agent` ni `JIG_AGENT`, tras un aviso) deja de preguntar para ese servidor y proyecto; `jig health` lista esos permisos y `jig trust --revoke` los quita. Sin `--always` se pregunta en cada cambio. La aprobación se guarda con la copia (`trust.json`, modo 0600), por servidor y proyecto, y sin `--always` se vuelve a pedir cuando cambia el conjunto. `jig test -- <comando>` es del que lo escribe y no la necesita. La aprobación impide que un servidor haga ejecutar órdenes en la máquina; no impide nada a un agente que corre con el mismo usuario, que puede aprobar (también con la operación `trust` del socket). Una orden de más de 480 caracteres, o un conjunto de más de 20 líneas o 2000 caracteres, solo se aprueba nombrando la huella (`--hash`).

### `folders`
`project`. Lista las carpetas: `{project, tip, folders: [{folder, path, state, task, agent, model, human, parent_folder, agent_parent, session, subtask, slot, base_tx, draft_total, photos, paths, busy_since_ms, last_photo_ms}]}`. `parent_folder`, `agent_parent`, `session` (hash opaco) y `subtask` son el linaje de un subagente (P14); `null` en una carpeta corriente. Si el proyecto verifica, añade `trunk` (la salud del tronco, siempre un objeto); el nombre del tronco va en `trunk_name`.

**Campos fijos (P16 R3).** Cada fila trae además `{id, parent, base, omitted_paths, since_ms, seen_ms, expires_ms}` (en una carpeta `id` es el de la carpeta y `expires_ms` es `null`), y detrás de las carpetas van las filas de `presence`: `{id, agent, agent_parent, parent, session, subtask, task, model, human, responsible, base, paths, omitted_paths, since_ms, seen_ms, expires_ms}`, sin `folder`. `board.folders` añade las mismas filas de presencia, y cada `queue.waiting` trae `id`.

### `queue`
`project`. La cola de `land` y los lotes en vivo (P4.3; cada `waiting` y cada `members` trae además `responsible`, `{kind, id, display?, verified}` o `null`): `{project, tip, waiting: [{agent, model, folder, task, since_ms, files, zones}], running: {batch_id, started_ms, elapsed_ms, phase: merge|check, members: [{agent, folder, task}]} | null, recent: [{batch_id, started_ms, took_ms, size, txs, outcome: entered|conflict|check_failed|refused, members: [{agent, folder, task, outcome, tx}]}]}`. `recent` guarda los últimos 50 lotes, en memoria (se vacía al reiniciar); el más nuevo primero. `outcome` por miembro: `entered`, `empty` (el tronco ya lo tenía), `conflict`, `check_failed` o `refused`. Un cambio retenido por una zona (A3) no pasa por la cola: se ve en `approvals`. `batch_id` es el milisegundo en que empezó el lote (único y creciente); el mismo número está en `show` (`server_saw.batch_id`), en cada registro de `log` y en los eventos `land_batch_started`/`land_entered`. Solo lee el estado ya publicado: no toma el bloqueo de unión ni frena un `land`.

### `runs`
`project`, `trunk?`, `before?` (un `run_id`; las corridas anteriores a esa), `limit?` (20, máx. 200), `output?`. Cada corrida trae además `runner` (quién la corrió; ver los runners) y, con `output: true`, `output`: el final (hasta 64 KiB) de lo que imprimió una corrida fallida, `null` en las demás. El historial de corridas del verificador (P4.5), la más nueva primero: `{project, tip, runs: [{run_id, scope, tip, started_ms, finished_ms, ok, covers: {from, to}, receipt, counts: {pass: null, fail, flaky, skipped: null}}], next_before, kept}`. `scope`: `full`, `affected`, `narrow`, `receipt` (un comprobante guardado, sin correr nada) o `unchanged` (el árbol ya estaba probado). Una corrida cubre los cambios posteriores a la punta de la corrida anterior que pasó, hasta la suya (`covers`). Se guardan las últimas 500; la búsqueda de culpables no es una corrida de este historial.

### `tests`
`project`, `tx?` (la punta), `detail?`. Cómo cubrió el verificador un cambio (P4.5): `{project, tx, tip, position, covered_by, failed_in, counts, failures, reverted_by}`. `position`: `before_green` (la cubrió una corrida que pasó, `covered_by`), `after_green` (aún ninguna que pase; si una corrida que falló la juzgó, `failed_in`) o `reverted` (con `reverted_by`, `failures` sale del informe de la reversión). `failures: [{test, package, file, line, flaky}]`; `file` y `line` solo con `[verify] failure_format`, si no solo el nombre. Tipos: `run_id`, `tip` y `next_before` son enteros (`before` también; `next_before` es `null` en la última página), `receipt` es un texto o `null`, y en `tests` `covered_by` y `failed_in` son la corrida entera (la misma forma que en `runs`) o `null`. `detail: true` añade `detail: "unavailable"` y `detail_reason`: ningún formato lee las pruebas que pasaron, solo las que fallaron, así que no hay lista completa por prueba. Leerlo no mueve el verde ni cambia el verificador.

### `board`
`project`. Tablero: quién ocupa qué, zonas calientes, cambios recientes por zona.

### `resolver_status`
`project`. Estado del resolutor de choques.

### `concerns`
`project`. Observaciones `review-concern` abiertas: `{concerns: [{id, tx, by, human, person, text, time_unix_ms, responsible}]}` (`by` y `human` son el agente y la persona de la nota, `human` puede ser `null`; `responsible` es el del cambio observado).

### `log`
`project`, `limit?` (20), `from?`, `to?`. Devuelve `{project, tip, records}`, del más nuevo al más viejo. Cada registro: `{tx, parent, kind, motive, task, agent, human, responsible, merged_by, model, folder, time_unix_ms, files, has_notes, links, git_commit, reverted_by?, revert_of?}`. `human` es lo declarado y `merged_by` quien unió un cambio de otro autor (`null` si el llamador era el autor). `responsible` (P13) es `{kind, id, display?, verified}` o `null`: `verified` es `true` solo si salió de un token autenticado; el `id` es inmutable en el `@N`.
Filtros originales: `path`, `agent`, `since` (`2h`, `3d`, `@N`, `@marcador` o milisegundos) → agrega `post_notes` por registro y `filter`. `with_markers: true` añade a cada registro `markers: [{name, kind}]` (`kind` es `fixed`, `moving` o `reserved`). `from`/`to` escritos como texto (`"@v1.4"`) activan la consulta combinada.
Consulta combinada (P4.4), activa si se pasa alguno de `before`, `after`, `order`, `human`, `task`, `kind`, `until`, `text`, `count`, o `from`/`to` junto a un filtro original: todos los filtros se combinan. `before`/`after` excluyen el `@N` dado; `from`/`to` lo incluyen; `order`: `desc` (por defecto) o `asc`; `kind`: `land`, `revert` o `import`; `task` y `text` son subcadenas sin distinguir mayúsculas (`text` busca en motivo y tarea); `until` como `since`; `responsible: "<id>"` filtra por el responsable del agente (P13); `count: true` añade `total_matching` (número, o `{at_least}` si se agotó el presupuesto). La respuesta añade `{order, more, truncated, next_before, next_after}`: el cursor para la página siguiente está en `next_before` (orden `desc`) o `next_after` (orden `asc`), `null` si no hay más. Una página examina como mucho 20.000 cambios; si un filtro raro lo agota, `truncated: true` y el cursor continúa desde donde paró.

### `show`
`project`, `tx?`. Un cambio con su ficha: lo del registro más `changes` (`{path, op, size, hash}`; `hash` es el del contenido en el árbol de ese `@N`, el que pide `trunk_blobs`, y `null` en un borrado), `manifest`, `declared` (lo que dijo el agente), `server_saw` (lo que comprobó el servidor: `check`, `zones`, `approved_by`, `merged_by`, `batch_size`, `verified`, `reverted_by`…), `links`, `post_notes` (las notas posteriores, abajo), `markers` (los marcadores que apuntan a este cambio, ver `markers`), y para una reversión `revert_of`, `by_verifier` (campo `by_verifier` del registro, que solo escribe el verificador: `true` si la hizo él, `false` en cualquier otro caso; no se acepta del cliente ni de Git) y, solo si es del verificador, su informe.

`post_notes` es una lista, de la más vieja a la más nueva (vacía si no hay), de `{id, kind, agent, human, person, time_unix_ms, text, closed_by, closed_by_human, closed_by_person, closed_time_unix_ms}`. `id` es `N1`, `N2`… único en el proyecto; `kind` es `info`, `review-ok` o `review-concern`; `human` es el nombre de la persona de la nota o `null` y `person` es `{issuer, id, name, act?}` o `null` (ver `note`). Los `closed_*` (también `closed_by_person`, igual que `person`) son `null` salvo en una `review-concern` cerrada (está resuelta si `closed_by` no es `null`); `closed_by_human` puede ser `null` aun cerrada. Las lecturas anónimas no traen `post_notes`.

Con `diff: true` la respuesta añade `diff`, la de `diff` para ese `@N` (acepta `path?`, `stat?`, `all?`, `from?`, `limit?`), donde cada archivo trae `hunks` en lugar del texto `diff`: `[{old_start, old_lines, new_start, new_lines, lines: [{kind: context|add|del, text, no_newline?}]}]`. Un archivo sin texto (binario, grande, `stat`, o pasado el tope) no trae `hunks`. Cuesta como un `diff`. CLI: `jig show @N --diff [ruta] --json`.

### `diff`
`project`, `tx?` (un `@N` o un rango `"@A..@B"`/`"@A.."`), `path?`, `stat?`, `all?`, `from?`, `snapshot?`, `limit?`. Con `folder` en lugar de `project`: el borrador de la carpeta contra su base (también `agent?`). Respuesta: `{label, files: [{path, op: add|modify|delete|rename, from?, similarity?, added, removed, diff?}], added, removed, matching, shown, hidden, stat_only, rename_limited…}`. Los renombres se emparejan por contenido idéntico o por ≥ 50 % de líneas. Sin `all` el texto de diff se corta a 120 KB (`hidden` cuenta los archivos sin texto); `stat: true` quita todo el texto. Con `all: true` el texto va en páginas de ~1 MiB: `from` es el **índice del archivo** (no un número de página ni de bytes) por el que empieza la página, `next` es el índice de la siguiente (`null` en la última) y `snapshot` (borrador) debe repetirse para que todas las páginas vean el mismo borrador. `added` y `removed` son los totales de **todo** el cambio en cualquier página.

Con `stat: true`, `limit` (1..=10000) deja en `files` solo las primeras `limit` filas, en el mismo orden que sin él. `matching`, `added` y `removed` siguen siendo de todo el cambio, `shown` son las filas devueltas y la respuesta añade `files_total` (igual a `matching`) y `truncated` (`true` si faltan filas). No hay página siguiente: para verlas, acota con `path` o pide sin `limit`. `limit` sin `stat: true`, o con `all: true`, es `InvalidArgument`. Un servidor anterior ignora `limit` y no responde `files_total` (`capabilities`: `diff_stat_limit`). Sin `limit` la respuesta no cambia.

### `cat`
`project`, `tx?`, `path` (o `folder`, `agent?`, `path`: el archivo como está en la base de la carpeta). Devuelve `{tx, path, kind: file|symlink|dir, executable, mode, size, hash, blob (ruta local del contenido), target? (symlink)}`.
Con `inline: true`, `offset?` o `length?` (P4 H2) añade el contenido en la respuesta, hasta 4 MiB por llamada: `content` (texto UTF-8) y `encoding: "utf8"`, o `content_base64` y `encoding: "base64"` si el tramo no es UTF-8; más `offset`, `length` (bytes devueltos) y `eof` (si el archivo termina ahí). Para leer un archivo grande, repite con `offset = offset + length` hasta `eof`. Una carpeta es `Unsupported`.
Con `no_copy: true`, un contenido que solo está empaquetado y cabe en una respuesta (hasta 4 MiB) llega en `content` o `content_base64` como con `inline`, sin `blob` y sin que el servidor escriba la copia en `blobs/.cat/`; si está suelto o es mayor, la respuesta es la de siempre, con `blob`. Quien lo pide usa `blob` si viene (un servidor anterior ignora `no_copy`) y, si no, el contenido. Con `folder` no cambia nada. Es lo que usa `jig push`.

### `tree`
`project`, `tx?`, `path?` (la raíz sin `path`), `limit?`, `after?`. Lista las entradas de una carpeta del árbol de `@N` (P4 H1): `{project, tx, path, entries: [{name, path, kind: file|symlink|dir, size, mode, hash, last_tx, files?}]}`. Para una carpeta, `size` suma sus bytes, `hash` es `null`, `files` cuenta los archivos de abajo y `last_tx` es el último cambio que tocó algo dentro. `NotFound` si la carpeta no existe en ese `@N`; `InvalidArgument` si `path` es un archivo.

Por tramos: `limit` (1..=10000) y `after` (el nombre de una entrada, sin `/`; no hace falta que exista) devuelven las entradas cuyo nombre va estrictamente después de `after`, en el orden de siempre (por bytes del nombre), como mucho `limit`. La respuesta añade `total` (todas las entradas de la carpeta, no solo las que quedan) y `next` (el último nombre devuelto si quedan más; `null` en el último tramo). Para seguir, repite con `after: next` y el mismo `tx` numérico (la punta puede moverse). Un `limit` fuera de rango o un `after` mal formado es `InvalidArgument`. Un servidor anterior ignora ambos argumentos y devuelve la lista entera sin `total`: quien pida tramos comprueba que venga `total` (o `capabilities`: `tree_pages`; una copia reenvía la lectura, así que allí manda `total`). Sin ellos la respuesta no cambia.

### `blame`
`project`, `path`, `tx?` (la punta), `follow_renames?`. Atribución de un archivo entero (P4.2): `{project, path, tx, content_hash, lines, ranges: [{from, to, tx, agent, model, human, task, motive, time_unix_ms}], truncated, follow_renames, renamed_from}`. Los rangos (líneas desde 1, ambos incluidos) son contiguos y cubren todo el archivo; `tx: null` en un rango si el origen no se pudo saber. Mismo criterio que `why`. Con `follow_renames: true`, si el cambio que creó el archivo lo renombró (la regla de `diff`: contenido idéntico o al menos 50 % de las líneas), la atribución sigue por la ruta vieja y las líneas heredadas quedan a nombre del `@N` original; `renamed_from` lista las rutas por las que pasó (hasta 20 renombres). Sin él, un renombre empieza la historia de cero. `Unsupported` para binarios y archivos de más de 2 MiB; `NotFound` si la ruta no existe en `tx`. El resultado es inmutable por `(tx, ruta)` y el servidor lo recuerda.

### `why`
`project`, `path`, `line?`, `tx?` (la punta). Los cambios que tocaron una ruta hasta `tx`; con `line`, el que introdujo esa línea (`line: {tx, motive, agent, text…}`).

Con `folder` en lugar de `project` (también `agent?`; `tx` no cuenta) habla del borrador de la carpeta: `line` es la línea del borrador. Si el borrador la añadió o cambió, `line: {line, text, tx: null, draft: true}`; si no, la respuesta de siempre para el cambio del tronco que la escribió. Añade `folder` y `base_tx`; los cambios son los de hasta la base, y un archivo nuevo trae `touched_by: 0` y `changes: []` (sin `line`, `NotFound`). CLI: `jig why <ruta>[:línea]` dentro de una carpeta, o con `--folder <carpeta>`.

### `search`
`project`, `query?`, `mode?` (`both`, `code`, `changes`), `n?`, `reindex?`. Búsqueda por significado o léxica.

### `note`
`project`, `tx`, `text?`, `kind?` (`info`, `review-ok` o `review-concern`), `agent?`, `resolve?` (id de una nota a cerrar). Añade una observación a un cambio ya entrado, o cierra una. Nunca reescribe el cambio. Pide la clase `note`, tanto para añadir como para cerrar.

La persona la pone el transporte y el cuerpo nunca la dice (un `human` o `person` en `args` se ignora). Por el socket es el usuario del sistema (`{issuer: null, id: <usuario>}`), además del `agent` declarado. Por red es `issuer` = el `iss` del token e `id` = su claim `human_id` (inmutable) o, sin él, `human`; `name` es `human` (o el `id`). Sin ninguno de los dos, la nota queda sin persona. No hay autoría delegada (`author`) en las notas. Si el token trae `act`, queda en `person.act`.

Quien tiene `read` sobre el proyecto ve `person.id`, que puede ser un correo. Quien tiene `note` puede cerrar cualquier observación, no solo las suyas. En una copia (réplica) las notas se quedan en ella: no vuelven al origen. Donde se muestra una persona va en una línea aparte con su emisor (o `local`), como «en nombre de» si la nota la escribió un agente.

Al añadir devuelve `{id, tx, kind, human, person, time_unix_ms}`; al cerrar, `{resolved, tx, already_closed}`. Solo se cierran las `review-concern` (`InvalidArgument` para otra, `NotFound` si no existe) y la primera persona que la cierra es la que queda. El texto va de 1 byte a 64 KiB y es dato sin confianza. Los eventos `note_added` y `concern_resolved` llevan `human`.

### `events`
`project`, `trunk?`, `after?`, `limit?` (200, máx. 1000), `wait_ms?` (máx. 30.000). Diario de eventos con cursor (P4.1). **Cada tronco tiene su propio diario**, con su propio `seq`: sin `trunk` (o con `principal`) es el de `principal`; con `trunk` es el de ese tronco (sus `land_entered`, `conflict`, `note_added`, `verify_finished`, `tx_reverted`…; su `tip` y cada `tx` son suyos), que se sigue leyendo cerrado. Para indexar todos los troncos se lleva un cursor por tronco. `trunk_created`, `trunk_closed` y `trunk_idle_warning` van en el de `principal`, que es donde se sabe qué troncos hay que seguir. Sin `after`: no devuelve eventos, solo `cursor` = el último `seq` (para empezar desde ahora). Con `after: N`: los eventos con `seq > N` en orden, sin huecos (`after: 0` lee desde el más viejo que se conserva). Con `wait_ms`, si no hay ninguno espera (long-poll) y contesta en cuanto llega el primero, o vacío al vencer. Por red la espera acaba como muy tarde al caducar el token (`exp` más `leeway_s`), y la respuesta lleva entonces `reauth: "token_expired"` (o `"token_revoked"`): renueva el token y vuelve a pedir desde `cursor`. Respuesta: `{project, events, cursor, head, oldest, more, tip}`; pasa `cursor` como `after` en la siguiente lectura. `Gone` (con `details.resync_from.seq`) si `after` es anterior a lo que se conserva (entre 25.000 y 50.000 eventos por proyecto) o posterior al último.
Cada evento: `{seq, time_unix_ms, project, trunk, type, …}` con estos `type` (también `marker_created {name, kind, tx, by}`, `marker_moved {name, from, tx, by}` y `marker_deleted {name, tx, by}`, y `batch_id` en `land_batch_started` y `land_entered`): `folder_started`, `folder_released`, `folder_photo` (como mucho uno por carpeta por segundo), `land_queued`, `land_batch_started`, `land_entered {tx, batch_size, first_tx, checked, check_skipped?}`, `land_rejected {code, reason, message}`, `conflict {paths}`, `approval_pending`, `approval_decided`, `note_added`, `concern_resolved {tx, id, agent, human}`, `verify_started`, `verify_finished {ok, result, tx, tip, scope, duration_ms}` (una por cada final de una corrida: `result` es `pass`, `fail` o `cancel`; `ok` es `true`, `false` o, cancelada, `null`; `tx` y `tip` son el `@N` verificado; `duration_ms` es 0 cuando la prueba ya existía; el tronco es el `trunk` del evento), `incident_opened`, `incident_closed {incident, closed_by | dismissed_by, reason, opened_ms, closed_ms, tip, green, suspects, responsible, tests, summary, revert_tx}`, `tx_reverted {tx, revert_tx, incident_id}`, `verify_queued {job_id, tx, level}`, `verify_claimed {job_id, tx, runner}`, `notice_created`, `notice_claimed`, `notice_escalated`, `notice_closed` (`{id, tx, claimed_by?}`), `child_started {folder, parent_folder, agent, agent_parent, session, subtask, task, started_ms}` y `child_finished {folder, parent_folder, agent, agent_parent, session, subtask, task, started_ms, finished_ms, duration_ms, entered, unlanded}` (cuando la carpeta de un subagente se libera, con `id`, `parent`, `since_ms` y `expired: false`; los de `presence` están en esa operación: `entered` son los `@N` que entraron desde ella y `unlanded` los archivos que quedaron sin entrar). Casi todos llevan `folder`, `agent` y `task`. El diario sobrevive a un reinicio o un `kill -9` sin perder ni repetir eventos confirmados. Leerlo no cambia el estado.

### `markers`
`project`, `name?`. Marcadores del tronco (P2). Sin `name`: `{project, tip, reserved: [{name, tx}], markers: [{name, kind: fixed|moving, tx, created_by, created_ms, reason, protected, rule, reverted_by, warning?}], deleted: [nombres]}`; `reserved` son `verde`, `verde-completo` y `punta` (el `tx` es `null` si aún no hay verde). Con `name`: `{project, marker}` con la `history` completa (`{seq, time_ms, op: create|move|delete, tx, from?, by, reason}`; para un reservado, `[{time_ms, tx}]` de cuándo se movió). Un marcador cuyo `tx` fue revertido trae `reverted_by` y un `warning`: no se mueve solo. Al leer se reevalúan las reglas `[markers]` de `jig.toml` (ver abajo).

### `mark_create`
`project`, `name`, `tx`, `kind` (`fixed` o `moving`), `reason`, `agent`. Crea un marcador que apunta al cambio `tx` (que debe existir). Nombre: `[a-z][a-z0-9._-]*` (hasta 64; nunca solo dígitos); no vale `verde`, `verde-completo` ni `punta`. Un nombre en uso o que ya tuvo un marcador borrado es `Conflict` (los nombres no se reutilizan). Un marcador **no consume `@N`** ni cambia ningún hash: es metadato del servidor, un archivo solo-añadir `<almacén>/markers/marks.log` que entra en la copia de seguridad. Devuelve `{project, marker}`. Evento `marker_created {name, kind, tx, by}`.

### `mark_move`
`project`, `name`, `tx`, `reason`, `agent`. Mueve un marcador móvil. Uno fijo es `Conflict`. Si el proyecto declara `[markers.<name>] protected = true`, hace falta además el permiso `mark_protected` (`permit_protected: true`; por red lo decide el token: `project:<nombre>:mark_protected` o `admin`, y el cuerpo no puede darlo); sin él, `Conflict` con `details.reason = "protected"`. Devuelve `{project, marker}`. Evento `marker_moved {name, from, tx, by}`.

### `mark_delete`
`project`, `name`, `reason`, `agent`. Borra un marcador (fijo o móvil; un protegido pide `mark_protected`). La historia queda y el nombre no se reutiliza. Devuelve `{project, deleted, tx}`. Evento `marker_deleted`.

#### Reglas de movimiento (`jig.toml`)
```toml
[markers.produccion]
kind = "moving"              # único valor; un fijo se crea con mark_create
follow = "verde-completo"    # otro marcador (reservado o definido)
min_age = "24h"              # solo el último estado de `follow` que ya lleva esa edad (30s, 90m, 24h, 7d)
forward_only = true          # por defecto: nunca retrocede
protected = true             # moverlo o borrarlo a mano exige mark_protected
```
El servidor reevalúa las reglas cuando se mueve el verde, al leer o crear marcadores y una vez por minuto (para `min_age`), y cada movimiento queda con `by = "regla:<nombre>"`. Una regla crea el marcador la primera vez que hay a qué seguir, no mueve uno fijo, no recrea un nombre borrado y nunca apunta a un cambio revertido. `min_age` no vale con `follow = "punta"`. Una tabla `[markers]` inválida no entra al tronco.

### `freeze_set`
`project`, `trunk?` (sin él, todos los troncos del proyecto, también los que se creen después), `except?` (ver abajo), `from_ms?` (ahora), `until_ms`, `exempt?` (hasta 20 identidades), `reason?`. Pone una ventana de congelación: entre `from_ms` y `until_ms` (milisegundos Unix) ningún cambio entra en ese tronco, por red ni por el socket local. Devuelve `{project, freeze}` con `freeze = {id, trunk, except, from_ms, until_ms, exempt, reason, by}`. Las ventanas no se editan: se quitan y se ponen otras; como mucho 20 sin acabar por proyecto. Se guardan en `freezes.json` del proyecto y van en los respaldos. Por red pide `admin` del proyecto.

`except` es una lista de hasta 20 patrones de nombre de tronco que una ventana sin `trunk` deja fuera, también para los troncos que se creen después: con `{"except": ["propuesta/*"]}` se congela todo menos las propuestas. `*` vale por cualquier secuencia de caracteres de un segmento (`v*` cubre `v1`, no `v1/x`); un `/*` al final vale por todo lo que cuelgue del prefijo, a cualquier profundidad (`propuesta/*` cubre `propuesta/x` y `propuesta/ana/x`, no `propuesta`). Cada patrón cumple las reglas de un nombre de tronco, admitiendo además `*`. Con `trunk` y un `except` no vacío responde `InvalidRequest`. Una ventana no abre lo que otra cierra: si otra ventana vigente cubre el tronco, sigue congelado. La respuesta y `freezes` traen siempre `except` (`[]` sin patrones). Un `jigd` con `freeze_windows` pero sin la capacidad `freeze_except` no rechaza el argumento: lo ignora y congela todos los troncos.

Lo que se niega (ver «Dónde se comprueba quién escribe un tronco») responde `Forbidden` con `details {reason: "frozen", trunk, freeze, until_ms}`. El verificador tampoco revierte en un tronco congelado: abre un incidente `frozen` y el cambio se queda hasta que una persona actúe.

`exempt` se compara con la identidad que el transporte verificó, nunca con lo que declare el cliente: el `sub` del token por red, `local:<usuario>` por el socket (todos los procesos de ese usuario del sistema, agentes incluidos, son la misma identidad). Un `jigd` anterior no conoce estas operaciones: se pregunta por la capacidad `freeze_windows` de `ping`.

### `freeze_remove`
`project`, `id`. Quita una ventana: `{project, removed}`. `NotFound` si no existe. Por red pide `admin` del proyecto.

### `freezes`
`project`. Las ventanas sin acabar: `{project, now_ms, freezes[]}`. Lectura.

### `approvals`
`project`, `state?`, `agent?`, `ack?`, `limit?` (20). Cambios retenidos por una zona. Cada aprobación trae `reasons` (P4.6): `{kind: zone|command|policy|config, trigger: path|command|policy|config, …}`; la de zona dice `zone`, `rule` (los patrones de la zona), `matched_paths` (hasta 12) y `omitted`; la de comando, `what`, `from` y `to`. Y `decision: {by, human, reason, time}` (`human` es la persona que autentica el token de red, si la hay; `reason` es el motivo, siempre en un rechazo) y `reclaimed_unix_ms`. `show` de un cambio que entró por aprobación la trae en `server_saw.approval`.

Responde `{project, trunk, approvals: [...]}`, las de un solo tronco (`principal`, o el de `trunk`), de mayor a menor número: todas las abiertas (`pending`, `approved`, `blocked`) y las últimas `limit` ya decididas. `state` es `all`, `open` o uno de `pending`, `approved`, `landed`, `rejected`, `blocked`. Cada una: `{id, state, motive, task, agent, author, responsible, folder, base_tx, created_unix_ms, reasons, requested_by_author, files_total, paths: [{path, op, secret_like}], decision, tx, report, reclaimed_unix_ms, acked_unix_ms}`.

**De dónde viene** (también en `approval` y con `all_trunks`). El motor lo anota al retener, por lo que él sabe de la operación; no sale del motivo ni lo manda el cliente. Cada cambio retenido trae `provenance_v: 1`, `grafted_from` (`{trunk, from, to, squash, exact}`, la forma de `server_saw.grafted_from` en `show`, o `null`) y `reverts` (el `@N` que deshace, o `null`). Con `provenance_v`, `null` quiere decir que no es un injerto o no es una reversión. En un cambio retenido por un motor anterior los **tres campos faltan** (no vienen en `null`): el registro no lo dice.

Lo recuperado conserva de dónde viene: un cambio que sale de uno recuperado trae su mismo `grafted_from` o `reverts`. Si el motor no puede establecerlo, trae `provenance_v: 1` y `provenance_unknown: true`, y `grafted_from` y `reverts` **faltan**: no dicen ni que sí ni que no. `provenance_unknown` solo aparece en ese caso.

**Con `all_trunks: true`** (`project`, `all_trunks`, `state?`, `agent?`, `limit?`): las de `principal` y las de cada tronco abierto, en `{project, all_trunks: true, matching, truncated, approvals: [...]}`. Cada una lleva además su `trunk` (los `A<n>` se repiten entre troncos: para `approval`, `approve` o `reject` pasa los dos). Orden: `created_unix_ms` de la más nueva a la más vieja (empate: nombre del tronco y número). `limit` (20) es sobre el total, abiertas incluidas; `matching` cuenta las que cumplen el filtro y `truncated` dice que faltan (`state: "open"` deja solo lo que espera). No va con `trunk` ni con `ack` (`InvalidArgument`). Un servidor anterior ignora `all_trunks` y responde solo `principal`, sin `all_trunks` en la respuesta (`capabilities`: `approvals_all_trunks`).

### `approval`
`project`, `id` (`A3`), `trunk?`. Una aprobación completa: lo de cada elemento de `approvals` (incluido `paths`, los primeros) más `files: [{path, op, size, secret_like}]` (todos), `history: [{time, event, by, note?}]`, `request_id`, `model`, `base`, `photo`, `landed_unix_ms` y `trunk`.

**Con `diff: true`** (`project`, `id`, `trunk?`, `diff`, `path?`, `stat?`, `all?`, `from?`, `limit?`): el cambio retenido contra la base sobre la que se hizo, con la forma de `diff` (mismos topes, renombrados y argumentos). Responde:

`{trunk, label: {kind: "approval", id, motive}, files: [{path, op, added?, removed?, diff?, from?, similarity?, note?}], added, removed, matching, shown, hidden, path, cap_bytes, rename_limited, stat_only}`

- `op`: `add`, `modify`, `delete` o `rename` (solo este trae `from`, la ruta anterior, y `similarity`, en %).
- `note` explica un archivo sin texto (binario, enlace, demasiado grande, carpeta vacía, solo permisos…); ese archivo no trae `added`, `removed` ni `diff`. Tampoco trae `diff` el que no cambió de contenido al renombrarse, ni el que no cupo (`hidden` los cuenta).
- `stat: true` quita el texto. `limit` (1..=10000) solo va con `stat: true` y sin `all`, y añade `files_total` y `truncated`.
- `all: true` da todo el texto por páginas: `from` es el índice del primer archivo y `next` el de la página siguiente (o `null`); esa respuesta no trae `stat_only`.

Es clase `read` y nunca anónima: sin permiso de lectura sobre el proyecto se niega, aunque sea público.

### `approval_policy`
`project`. La política de aprobación vigente (P4.6): `{project, enabled, zones: [{name, paths}], sensitive_commands, source: {file: "jig.toml", tx}}`, tal como está en el `jig.toml` de la punta (`tx` es el cambio desde el que se leyó). Quién puede decidir no es de proyecto: lo fija la red (`approvers`, sección «Alcances»).

### `zone_for`
`project`, `path`. Qué zonas cubren una ruta (P4.6): `{project, path, zones: [{zone, rule: [patrones que coincidieron]}], held, source}`. `held` dice que un cambio que toque la ruta espera a una persona; un cambio a `jig.toml` se juzga por lo que cambia, no por su ruta.

### `approve`
`project`, `id`, `by`, `human?`, `agent?`, `responsible?`. Aprueba y entra el cambio (los decide quien tenga el permiso de aprobación). Nadie aprueba lo suyo (`InvalidArgument`): si `by`, `human` o `agent` es el autor declarado, el agente que lo hizo u otro de su misma sesión (`sesión/subagente`), `details.reason = "self_approval"`; si es el responsable del autor, o quien decide responde por él (el del token o el declarado), `"same_responsible"`. En un tronco cerrado, `Closed`. Cada aprobación trae `author` (el autor declarado) y `responsible`. Los números `A<n>` son por tronco: pasa `trunk`.

### `reject`
`project`, `id`, `by`, `human?`, `reason`. Rechaza.

### `reclaim`
`folder`, `id`, `agent?`. Trae a la carpeta un cambio rechazado.

### `dash`
`port?`. Enciende el tablero local en `127.0.0.1` y devuelve `{port, token}`.

### `verify_status`
`project`, `trunk?`. Estado del verificador del tronco: `@verde`, `@verde-completo`, corrida en curso, incidente, últimas reversiones. `queued` y `claimed` (enteros) y `jobs: [{job_id, trunk, tx, level: fast|full, state: queued|claimed, runner, queued_ms, claimed_ms, runs_on}]` son los trabajos de ese tronco para runners. `untested` es `null` o `{changes, since_ms, reason: no_runner|no_matching_runner}`: los `@N` posteriores a `@verde` (la punta si no hay verde) y la hora del más viejo. Cada entrada de `history` (incidentes cerrados) guarda `{id, reason, opened_ms, closed_ms, closed_by, dismissed, tip, green, suspects, responsible: {agent, folder, tx, motive, task}, tests, summary, revert_tx}` tal como estaban al cerrarse (los cerrados por versiones anteriores traen `responsible: null` y listas vacías). `revert_tx` es la reversión que lo cerró, o la que se hizo mientras estaba abierto; cada entrada de `reverts` trae `incident_id` y `by_verifier` (lo pone el servidor: `true` si la hizo el verificador; una reversión a mano trae `false`, `tests: []` y `test: null`). Los dos son `null` cuando la reversión no tuvo incidente, que es lo normal: el verificador abre un incidente cuando no puede revertir. `running` es `null` o `{phase, tip, since_ms, runs}` (`since_ms` es cuándo empezó, en milisegundos desde la época).

`green_rule` (`full`, `affected` o `check`, D114), `rules_pending` (el `jig.toml` de la punta pide reglas que aún no se
han probado) y `green_tested` (el último verde que corrió pruebas). Cada marcador trae `kind` (qué prueba, en palabras),
`not_run` (`[{what, why}]`) y `previous_rules`. El evento `verify_finished` de un verde trae también `kind`, `not_run` y
`previous_rules`; `log` añade `verde: {tx, kind}`. `blocked` es `null` o `{tip, why}`: por qué la punta no puede
tener verde; `accepted` es la última aceptación de reglas y `unverified_accepted` (en el aviso `trunk`) las de la
última semana sin persona acreditada. `export` y `git_export` con `green` devuelven `level` (`full`,
`affected`, `check` o `any`), `green_kind` y `not_run`. Con la clave retirada `export_requires`, `verify_now` y `export`
con `green` responden `InvalidArgument` con `details.reason = "removed_key"` y `details.replacement`.

Un elemento de `held` sigue ahí si su cambio se revirtió y otro posterior volvió a traer parte; entonces lleva además
`reverted_by`, `back_by` (el `@N` que la trajo) y `back_paths` (hasta 5 rutas). Quien pinte la lista lo muestra igual, con eso.

### `verify_now`
`project`, `full?`. Pide una verificación sobre la punta. Devuelve `{queued, full, tip, rounds}`.

### `verify_cancel`
`project`. Cancela la corrida que el verificador tenga en marcha (batería, repetición, búsqueda de culpable o reversión): mata el grupo de procesos de su comando y la corrida termina sin anotar resultado, sin incidente, sin culpar y sin revertir; `@verde` no se mueve. Se descarta también una corrida pedida que esperaba detrás. No se relanza sola: en modo `manual` hace falta `verify_now`; en `idle`, espera a que la máquina haya estado ocupada y vuelva a estar tranquila, o a que se mueva la punta; en `continuous`, a que se mueva la punta. Devuelve `{cancelled, phase?, tip, runs?}`; `cancelled: false` si no había nada en marcha. Clase de escritura `admin`, como `verify_now`.

### `verify_dismiss`
`project`, `incident`, `agent?`, `reason`. Descarta un incidente con motivo.

### `verify_accept_rules`
`project`, `tx`, `reason`, `preview?`. Deja de aplicar las reglas anteriores a `@tx` y responde `{accepted, waived,
human_verified}`; con `preview` solo `{tx, waived}`. Clase `admin`; por red y en un servidor `host_only` exige `human`;
con `agent` y sin persona, `Forbidden`; en local es una protección contra errores, no una frontera.

### `verify_forget`
`project`, `tx?`. Olvida los recibos de pruebas de un cambio (o de todos).

### `repair`
`project`, `tx`, `once?`, `recheck?`. Pide un reparador para un cambio revertido.

### `reapply`
`project`, `tx`, `agent?`, `model?`. Trae a una carpeta un cambio que el verificador revirtió.

### `gc`
`project`, `dry_run?`, `grace_s?`, `receipts_days?`, `stale_days?`, `wait_s?`, `repack?`, `verify?`, `max_depth?`. Borra del almacén lo que ya nada referencia. No frena el proyecto mientras marca y empaqueta: solo cierra su puerta (la de este proyecto y sus troncos, nunca la de otros) en tramos cortos para cambiar de paquete y borrar; `blocked_ms` es el tramo más largo. Una limpieza a la vez por proyecto (`Busy`). `jigd` la corre solo (`[gc]` de `jigd.toml`). `tip_cache {files, bytes}`: las copias sueltas de la punta, que `repack` deja sin empaquetar para clonarlas en las carpetas.

### `leftovers`
`grace_s?` (3600). Lo que dejan las subidas rechazadas o abandonadas, en todo el servidor: contenidos del almacén que ningún cambio, borrador, foto ni carpeta nombra, y archivos de `uploads/`, los dos solo si llevan al menos `grace_s` sin escribirse. `{projects: [{project, blobs, blob_bytes, bundles, bundle_bytes}], blobs, blob_bytes, bundles, bundle_bytes}`: cuentas y bytes, nunca nombres ni contenido. Solo cuenta: no borra ni cambia nada. Solo administra el servidor (por red, `all:admin`).

### `child`
Petición P14: carpetas de subagentes. `action`: `start` (por defecto), `find`, `finish` o `list`.
- `start`: `folder` (la del padre, ocupada), `agent_path` (`sesión/subagente`), `agent?` (quien llama), `session?` (hash opaco), `agent_parent?`, `subtask?`, `inherit?` (`draft` o `tip`). Crea (o devuelve, es idempotente por `agent_path` y tarea) una carpeta **hermana** de la del padre, clonada por reflink; con `draft` su base es el borrador del padre al nacer (`baseline: true`), así que su `land` entra solo lo que ella cambia. Devuelve lo de `start` más `{agent, parent_folder, agent_parent, session, subtask, baseline}`.
- `find`: `project`, `agent_path`. `{folder, path, task, subtask, parent_folder, baseline, draft_total, paths}`; `folder: null` si no tiene.
- `finish`: `project`, `agent_path`. Sin borrador, libera la carpeta (`released: true`); con borrador la deja y dice cuántos archivos.
- `list`: `folder`. `{folder, path, agent, task, children}` sin tomar foto ni el cerrojo de la carpeta (la usan los hooks en cada herramienta).

`list` y `find` son de la clase `read` (no toman foto); `start` y `finish`, de `land`. Ver los eventos `child_started` y `child_finished` en `events`.

### `adopt`
`folder` (el padre), `child` (carpeta hija), `agent?`. El padre toma el borrador de la hija como borrador propio (unión de tres vías; no entra nada) y la hija se libera. `Conflict` con `details.reason = "adopt_conflict"` y las rutas si los dos borradores chocan; no cambia nada.

### `split`
`folder`, `agent?`, `groups` (`[{paths, task?, motive}]`), `replace?` (como en `land`; el freno de pisada se comprueba en todos los grupos antes de entrar ninguno), `dry_run?`. Entra un borrador mezclado como varios `land`, cada uno con su tarea y motivo; lo que ningún grupo toma sigue como borrador. Todo se comprueba antes de entrar nada (ruta sin coincidencia: `split_unknown_path`; archivo en dos grupos: `split_overlap`); si un grupo falla, los anteriores ya entraron (`split_partial`, con `details.entered`). `paths` admite rutas exactas, directorios y patrones `*`/`**`.

`land` acepta además (P14) `paths?` (entra solo esas rutas del borrador; `stays_as_draft` lista el resto), `task?` (la tarea que dice tener el cambio; si no es la de la carpeta sale `warnings[{code: "task_mismatch"}]` o `task_mismatch` con `[start] task_mismatch = "refuse"`) y `dry_run?`. La respuesta puede traer `warnings[]` (`task_mismatch`, `mixed_areas`), que también quedan en `server_saw.warnings` de la ficha. `start` trae `other_busy_folders` y un aviso `identity_busy` si la misma identidad ya tenía otra carpeta ocupada con otra tarea (`[start] one_busy_per_identity = "refuse"` se niega). `status` trae `lineage` y `children`.

### `authorship`
`folder`, `action` (`record`, `check` o `list`; `list` por defecto), `agent_path`, `paths?` (relativas a la carpeta, o absolutas dentro de ella), `task?`. Modo compartido (P14, `[subagents] mode = "shared"`): `record` anota que `agent_path` editó esos archivos (lo llama el hook `PostToolUse`; la primera edición reclama el archivo) y responde `{recorded, foreign}` con los que otro ya tenía; `check` responde `{foreign: [{path, owner, since_ms, agents}]}` sin anotar nada (lo llama `PreToolUse` para avisar o negar según `on_foreign_edit`); `list` da `{files: [{path, owner, task, agents, shared}]}`. El registro vive en `.jig/authorship.json` de la carpeta y se borra al entrar todo el borrador y al `release`.

`land` acepta además (P14, modo compartido) `mine?` (entra solo lo que escribió él solo `as`, o `agent` si falta), `as?` (la ruta del agente), `with_shared?` (también lo que tocó junto con otros) y `dry_run?`. La respuesta trae `authorship: {agent, shared, unattributed, others}`; sin nada atribuible falla con `details.reason = "nothing_mine"`.

### `project_copy`
`project` (el origen), `as` (el nombre nuevo), `until?` (`@N` o número; por defecto la punta), `no_notes?`, `share_store?` (`clone` por defecto, `link` o `none`), `trunk?` (solo `principal` hasta P1), `agent?` (quién la pide; por red es el `sub` del token). Crea en el mismo servidor un proyecto con los mismos registros `@1..@N` (ids, `parent`, manifiestos, hashes y ficha completa, con el registro idéntico byte a byte) y solo los contenidos que esos registros necesitan. Con `no_notes` cada registro conserva el hash y el tamaño de sus notas como `notes_redacted {reason: "not_copied", hash, bytes}` y las notas no viajan. No copia estado operativo: ni carpetas, ni aprobaciones, ni verde (el derivado nace sin verificar), ni plantilla, ni marcadores. Se construye en un directorio de preparación y aparece de golpe; un `kill -9` deja solo ese directorio, que el arranque borra. Hay un tope de copias a la vez en el servidor (4) y, por red, otro por persona (1): quien no tiene sitio espera hasta 5 s y después recibe `Busy` (`details.reason`: `copies` o `identity_copies`, con `waited_s`); se puede reintentar. No hay tope por origen: una copia grande no frena las de otros. Se ajustan en `[net.limits]` («Límites a la vez»). `Conflict` si el nombre existe (también para la segunda de dos copias simultáneas con el mismo nombre nuevo); `NotFound` si `until` pasa de la punta. Respuesta: `{project, derived_from: {project, trunk, tx, manifest}, tip, notes_copied, share_store, report, origin, next}`; `report` cuenta blobs compartidos y copiados, paquetes compartidos (`packs_shared`) y escritos solo con lo que toca (`packs_written`) y bytes nuevos. Por red pide `read` sobre el origen **y** `all:create`.
Cómo se comparten los bloques: `clone` es reflink por archivo (copia si el volumen no lo admite), `link` es enlace duro de cada blob (inmutables: nada los reescribe) y `none` copia los bytes. Los paquetes se comparten enteros solo si la copia toma todo (corte en la punta y con notas); si no, por cada paquete se escribe otro solo con los registros de lo que la copia toma, tal como estaban guardados, para que nada posterior ni retenido viaje dentro de un paquete (ni sus nombres ni sus rutas); el de origen se comprueba entero contra su índice en esa misma lectura. El registro nunca se comparte. Por eso un `gc` o un `gc --repack` de un proyecto no toca los contenidos del otro. `project_info` da `shares_store_with`: los proyectos conectados por copias (origen, derivados y hermanos), que es donde un contenido puede existir; la retirada con lápida (P10) tendrá que recorrerlos. Archivo `origin.json` del derivado: `{format, project, trunk, cut_tx, cut_manifest, copied_ms, copied_by, share_store, notes_copied, map: {identity_through}}`: hasta `identity_through` el `@N` del derivado es el mismo cambio que el del origen. Entra en `backup` y `restore`.

### `derivatives`
`project`. Los proyectos copiados directamente de él: `{project, derivatives: [{project, origin}]}`. Por red solo salen los que el token puede leer.

### `project_info`
`project`. `{project, project_id, tip, created_unix_ms, format_version, public, server_exec, origin, derived_from, derivatives, shares_store_with}`. Por red, `derivatives` y `shares_store_with` solo traen proyectos que el token puede leer, y si el origen de una copia no lo puede leer (ni es público), `origin` y `derived_from` son `{private: true, text: "copia de un proyecto privado"}`, sin nombre, id ni `@N`; lo mismo en `origins` de `projects`. `project_id` es el UUID del proyecto: uno borrado y creado otra vez con el mismo nombre tiene otro. Es lo que se envía como `expect_project_id`; lo traen también `projects` (`ids`) y las respuestas de `project_create`, `import`, `git_import` y `project_copy` (el del proyecto nuevo).

### `project_access`
`project`, `public?`. Lee o fija si cualquiera puede leer el proyecto sin token (P11). Privado por defecto; la declaración vive en `server.json` del proyecto (entra en `backup`). Pide `admin`. Responde `{project, public}`; al cambiar emite el evento `access_changed`.

### `project_server_exec`
`project`, `allow` (bool). Fija si este servidor puede ejecutar los comandos del proyecto (`server_exec`). Un proyecto creado por red (`project_create`, `import`, `git_import`, `project_copy`) nace con `false`, y una réplica de `remote_clone` también; uno creado por el socket local, con `true`; una copia (`project_copy`) por el socket local hereda el valor del origen. El primer arranque con esta versión escribe `true` en los proyectos que ya existían, una sola vez (marca `server-exec-migration.json` en el hogar, evento `server_exec_migrated` con los nombres; aquellos en los que nada muestra que se crearan en esta máquina (dueño que no es `local:`, sin dueño, copias y réplicas; una copia pedida por red no se distingue de una local) salen en `from_network` y `health` los lista hasta que alguien los confirme con `project_server_exec`; una copia local de uno pendiente queda pendiente también). Después, si el valor falta o no se lee, vale `false` y `health` avisa. `jig restore` deja en `false` los proyectos cuyo respaldo no dice el valor, salvo con `--server-exec on`. La marca vive en su propio archivo del proyecto, `server_exec.json` (entra en `backup`), no en `jig.toml`. El permiso es por proyecto, no por contenido: mientras esté en `true`, quien pueda hacer `land` en el proyecto ejecuta código en el servidor. Con `false`, `jigd` no ejecuta nada de ese proyecto, igual que con `host_only` pero solo para él: `land` entra sin `check` ni comandos de zona, el resolutor y el reparador no corren, lo que necesita un comando responde `Unsupported` con `details.reason = "server_exec_off"`, `sync` devuelve `regenerate_by_hand` y las pruebas las corre un runner conectado. Por el socket local, o por red con clase `admin` y además `all:admin`. Emite el evento `server_exec_changed` (`allow`, `by`) y lo anota en el registro de actividad. Responde `{project, server_exec}` (con `note` al permitir). En la terminal: `jig project server-exec <proyecto> on|off`.

### `usage`
`project?`, `prefix?`. Lo que ocupa el proyecto, con contadores que el servidor mantiene (no recorre el disco en cada llamada): `{project, bytes, loose_bytes, loose_count, pack_bytes, packs, unreferenced_bytes, recoverable_bytes, upload_bytes, changes, tip_bytes, entries, entry_bytes, quota_bytes, delete_backups}`. `entries` son las entradas que cuentan (las de `principal` y las rutas nuevas de los troncos abiertos) y `entry_bytes` lo que toman de la cuota. `bytes` es lo ocupado (sueltos más paquetes); `unreferenced_bytes`, lo empaquetado sin referencia según la última limpieza; `recoverable_bytes` (sueltos, que se empaquetarán, más lo anterior) es lo que jig puede recuperar. Clase `read`.
`delete_backups` son los respaldos que se conservan de proyectos borrados, del más antiguo al más reciente: `[{project, bytes, created_ms, expires_ms}]`, uno por respaldo, con `project` el nombre exacto que se borró (por ejemplo `org.proyecto`) y `expires_ms` según `delete_backups_keep_days` (`null` si es `0`); `bytes` no entra en los demás contadores ni en la cuota. Con `project` solo salen los de ese nombre, y un proyecto ya borrado responde `{project, delete_backups}`. Sin `project` la respuesta es `{delete_backups}` con los de todos los nombres (por red pide `all:read`). `prefix` (por ejemplo `org.`) deja solo los nombres que empiezan así.

### `project_quota`
`project`, `quota_bytes?`. Cada entrada (archivo, enlace o directorio vacío) de la punta de `principal`, y cada ruta que otro tronco abierto tenga y su origen no tuviera (crear un tronco no cuesta; uno cerrado no cuenta), cuenta además en esa cuota `[quota] entry_min_bytes` de `jigd.toml` (256; `0` lo apaga), para que los archivos vacíos no salgan gratis. `[quota] files_per_project` (1 000 000; `0` sin tope) limita esas entradas, sumadas entre `principal` y los troncos abiertos (`QuotaExceeded`, `details = {reason: "files_per_project", files, added, max}`). Ambos valen en todo lo que añade: `land`, `graft`, `revert`, `reapply`, `import`, `git_import`, `git_push`, `git_bundle_apply`, `project_create`, `project_copy`, `trunk_create` y las réplicas. Un proyecto que ya pasa de cualquiera de los dos se sigue leyendo y admite borrados; solo se le niega añadir. `revert` y la reversión del verificador entran siempre, también las que cruzan el tope. `reapply` no está exento (su carpeta entra con un `land` normal), ni tampoco un `revert` de un `revert`, que vuelve a poner lo que se había quitado. Pone el tope de disco del proyecto (`0` o `null` lo quita; sin el argumento solo lo dice). El número lo decide quien administra el servidor. Ningún contenido nuevo que haga pasar `bytes - unreferenced_bytes` del tope llega a guardarse (`QuotaExceeded`; un `land` o `photo` rechazado no deja nada guardado; `status`, `sync` y `release` no fallan por ello, y si `release` no puede guardar el borrador devuelve `draft_saved: false` y `warning`), ni con varias subidas a la vez: el espacio se comprueba y se toma en un solo paso. Los borrados siguen entrando. Devuelve `{project, quota_bytes}`. Clase `admin`, y además `all:admin`: quien administra un solo proyecto no puede subir su tope.

### `project_delete`
`project`, `confirm` (el nombre del proyecto, escrito otra vez), `expect_head?`, `force_pending?`, `agent?`. **Irreversible.** Antes de borrar toma un respaldo verificado (como `jig backup`) en `<hogar>/backups-before-delete`; después quita el proyecto con todos sus troncos, su espejo Git, su índice de búsqueda y sus carpetas libres, y deja libre el nombre. Devuelve `{project, deleted: true, backup, backup_skipped, warnings, next}`. `backup` es `{path, bytes, expires_ms}` (`path`, la carpeta en el disco del servidor, no sale por red) y `backup_skipped` es `null`; si el respaldo solo ya pasa de `delete_backups_max_mb`, el proyecto se borra igual **sin copia**, con `backup: null` y `backup_skipped: "over_cap"`, y los respaldos anteriores se quedan. `warnings` son restos que no se pudieron borrar. Esos respaldos no cuentan en la cuota de ningún proyecto; los acota `jigd.toml` `[server]`: `delete_backups_keep_days` (7), `delete_backups_max` (20) y `delete_backups_max_mb` (2048), con `0` para quitar ese límite. Se aplican al borrar y en cada ronda de la limpieza automática (`[gc] auto`), quitando los más antiguos; el más reciente solo se quita por edad (uno que ya al hacerse pasa del tope no llega a conservarse). Se niega sin cambiar nada: `InvalidArgument` con `details.reason = "confirm_required"` si `confirm` falta o no coincide; `Conflict` con `details.reason = "busy_folders"` y `details.folders` si alguien tiene una carpeta ocupada; `Busy` si el verificador, una reparación o el índice están trabajando; y si el respaldo falla. Las copias hechas con `project_copy` no se tocan (su `origin` sigue nombrando al borrado). No retira contenido de respaldos ni de copias: eso es la lápida de P10, sin implementar. Clase `admin`. Repetir el mismo `id` devuelve la respuesta recordada.

**`expect_head`** (capacidad `delete_expect_head` de `ping`; pregúntalo antes, porque un servidor anterior ignora el argumento y borra). Son las puntas que el llamador vio antes de decidir: `{"<tronco>": N, …}` con **todos** los troncos del proyecto, abiertos y cerrados (los de `trunks`). Un número `N` abrevia `{"principal": N}` y solo vale si el proyecto tiene un único tronco; si no, `InvalidArgument` con `details.reason = "expect_head_needs_every_trunk"` y `details.trunks`. Si una punta es otra, o el objeto omite o añade un tronco: `Conflict` con `details {reason: "head_moved", expected, actual}`, los dos como `{tronco: N}`. Con `expect_head` también se niega si algo espera para entrar: un `land` en la cola o entrando, o una aprobación pendiente o ya aprobada que aún no entró: `Conflict` con `details {reason: "pending", expected, actual, lands: {tronco: cuántos}, approvals: ["tronco:A1"]}`; `force_pending: true` borra de todos modos. Se comprueba junto con `expect_project_id` y antes que `busy_folders`, y vale hasta que el borrado termina: ningún cambio entra ni queda retenido entre medias (lo que lo intente recibe `Busy`). Sin `expect_head` no se comprueba nada de esto.

### `trunks`
`project`, `name?`, `to?`. Cada tronco del proyecto (P1): `{project, trunks: [{name, state: abierto|cerrado, purpose, origin: {trunk, tx}, tip, green, green_full, incident, created_by, created_ms, closed_ms, closed_reason, grafted_to, keep, busy_folders, last_land_ms, idle_close_ms, closes_at_ms, pending_graft, grafted_changes}], open, max}`; `principal` va primero. `idle_close_ms` es el plazo de `idle_close` que le toca y `closes_at_ms` la fecha (última entrada o nacimiento, más el plazo) desde la que el servidor lo cierra (lo mira cada minuto); los dos son `null` si nunca se cierra solo (`principal`, cerrado, `keep`, fuera de `idle_close_for`, `off`) y `closes_at_ms` también mientras una carpeta trabaja en él. Cada fila que no es `principal` trae `pending_graft: {to, ranges, count}` hacia su tronco de origen y `grafted_changes: [{trunk, tx, from, to, exact, squash}]` (dónde se injertó cada cambio; `grafted_to` de la fila es el tronco anotado al cerrar). Con `name` añade `trunk_detail`, `pending_graft: {to, ranges, count}` (lo que ese tronco aún no ha injertado en `to`, por defecto su tronco de origen; lo que entró en él injertado desde `to` no cuenta, aunque se resolviera a mano) y `grafted_to` (dónde se injertó cada cambio). `NotFound` si el tronco no existe.

### `trunk_create`
`project`, `name`, `purpose`, `origin?` (`tronco@N`, `@N`, `tronco@tip` o `tronco@verde`; por defecto la punta de `principal`), `keep?`. Crea el tronco `name`: un registro propio con `@1` de tipo `origin`, cuyo manifiesto es el del cambio de origen (no copia contenido) y cuya ficha trae `born_from`. Pide la clase `trunk`. Errores: `InvalidArgument` (nombre inválido, `principal`, propósito vacío, origen mal escrito), `Conflict` (el tronco existe), `TrunkLimit` (`[trunks] max`; `details.closable` dice cuáles cerrar), `NotFound` (el origen no existe). El primer tronco extra sube `format_version` del proyecto a 3 (uno con paquetes ya está en 4 y se queda), de modo que un `jigd` anterior se niega a abrirlo, y antes hace una copia en `<hogar>/backups-before-trunks` sin parar `land` ni `status`; `trunks` con `plan: true` dice en `first_trunk_copy` cuántos `files` y `bytes` son y, mientras se copia, `copied`, `manifests` y `manifests_checked` (`null` si el proyecto ya tuvo un tronco). Además guarda el `project.json` anterior (`info_before`, una carpeta): para volver a un `jigd` anterior sin perder lo que entró después, se quita `trunks/` y se repone ese archivo. Respuesta: `{trunk, created, origin, tip, row, backup, info_before, next}`.

### `trunk_close`
`project`, `name`, `grafted_to?`, `reason?`. Cierra un tronco (nunca `principal`): no admite más `land`, `start` ni `sync` (`Closed`), las lecturas siguen y las carpetas atadas se liberan. No se reabre. Con `grafted_to` queda anotado como terminado en ese tronco. Cerrar un tronco ya cerrado es `Closed`, y en él tampoco se crean, mueven ni borran marcadores. Un tronco que no se toca durante `[trunks] idle_close` (14 días; solo `external` y `propuesta/*` por defecto) lo cierra el servidor con motivo `idle`. `[trunks] idle_close_by` da otro plazo por nombre o prefijo (`idle_close_by = { "propuesta/*" = "44d" }`; gana el patrón más largo; no añade troncos a `idle_close_for`). Pide la clase `trunk`. Eventos: `trunk_created`, `trunk_closed`, `trunk_idle_warning`.

### `graft`
`project` (con `trunk` = destino, `principal` sin él) o `folder`, `source` (`tronco@N` o `tronco@A..tronco@B`), `motive`, `squash?`, `again?`, `agent?`, `model?`, `human?`, `task?`, `author?` (autoría delegada, como en `land`: queda como `human` del cambio y exige una identidad con `act_as`, también en `dry_run`; `merged_by` es quien injerta), `notes?`, `links?` (como en `land`; en un rango van en cada cambio), `allow_mass_delete?`, `dry_run?`. Lleva un cambio, o un rango, de otro tronco al de destino: une en tres vías cada paso sobre la punta del destino y entra por la cola de `land`, con zonas, aprobaciones, freno de borrado, filtro de código fuente y cupos. No sube ni baja ningún archivo. Cada cambio lleva `graft {trunk, from, to, squash, exact}` en la ficha (más `grafted_from` y `grafted_to` en las lecturas de `show`); `exact` dice que entró justo el cambio del origen. Pide la clase `trunk`.

**Sin `folder` (P16 R1):** `{landed: true, tx, trunk, manifest, from, to, exact, grafted: [{tx, from, to, squash}]}`. Es todo o nada: un rango entra como cambios consecutivos de un mismo lote (con `squash`, como uno) y, si cualquier paso choca, no entra ninguno ni se guarda nada: `Conflict` con `details {reason: "merge", tip, trunk, clashes_at: "tronco@N", conflicts: [{path, base_hash, mine_hash, theirs_hash, txs}]}` (`mine` es el lado del origen, `theirs` el destino; `txs`, los `@N` del destino que tocaron la ruta desde que los dos troncos se separaron). Un rango sin `squash` que tocaría una zona retenida es `InvalidArgument` `needs_squash`; un cambio retenido devuelve `{landed: false, pending: true, approval, folder: null, motive, reasons, files, released, trunk}`. Si el destino ya tiene ese contenido: `{landed: false, nothing_to_land, already_in_trunk, grafted: []}`. Otros errores: `NotFound`, `Closed`, `InvalidArgument` `already_grafted` (con `tx`; `again` lo fuerza), origen igual a destino o nacimiento de un tronco, `not_source`, `mass_delete`. Repetir el `id` devuelve la misma respuesta. Con `dry_run`: `{dry_run, landed: false, clean, tip, trunk, from, to, clashes_at, conflicts, warnings, zones}` (el choque va en la respuesta, no como error).

**Con `folder`** (mientras haya carpetas en el servidor): la carpeta debe estar limpia; un injerto limpio y sin zonas entra igual que sin carpeta y la carpeta queda en la punta (responde además `next`). Si choca, la carpeta recibe marcas (`Conflict`, `details.reason = "graft_conflict"`), y en un rango los pasos anteriores ya entraron; `resolve` y `land` lo cierran con `exact: false`; entonces `author` y `notes` van en ese `land`. Un injerto a medias se abandona con `release`.

### `revert`
`project`, `trunk?` (o `tx: "v1@12"`), `tx` (el `@N` que se deshace), `motive`, `dry_run?`, `agent?`, `model?`, `human?`, `task?`, `author?` (como en `land`), `notes?`, `links?`, `allow_mass_delete?`. Sin carpeta y también con `host_only` (P16): deshace `@tx` sobre la punta, con unión en tres vías (base, lo que dejó `@tx`; un lado, lo que había antes; el otro, la punta), y entra por la cola de `land`, con zonas, aprobaciones, `check`, freno de borrado, filtro de código fuente y cupos. El registro es de clase `revert`, como el del verificador (`reverts @N` en la ficha, `Jig-Reverts` en el espejo), así que cuenta igual en `stats`, avisos y `reapply`. El motivo termina en `(revierte @N)`. Pide la clase `land`, la misma que entrar ese cambio a mano, y además `read` (también con `dry_run`: responde con lo que se ve en `show`); por red `agent` es el `sub` del token y `human` la persona del token (lo que diga el cuerpo no cuenta; `author` se ignora). Por red, salvo con `dry_run`, el token tiene que nombrar a una persona (`human`; si no, `Forbidden`, `details.reason = "human_required"`). La respuesta de lo que entra o queda pendiente lleva `human_verified` (`false` por el socket local) y queda anotado quién y por qué.

Respuesta: `{landed: true, tx, trunk, manifest, changes, reverts}`. Si la punta ya no contiene el cambio: `{landed: false, nothing_to_land: true, already_in_trunk: true, trunk, reverts}`. Retenido por una zona: `{landed: false, pending: true, approval, folder: null, reasons, files, released, trunk, reverts}` (aprobado, entra como `revert`; si entonces choca queda bloqueado, sin resolutor). Si choca con lo que entró después, no entra ni se guarda nada: `Conflict`, `details {reason: "merge", tip, trunk, conflicts: [{path, base_hash, mine_hash, theirs_hash, txs}]}`, como `land` (`base` es lo que dejó `@tx`, `mine` lo que había antes, `theirs` la punta). `dry_run` (sin `motive` si se quiere): `{dry_run, landed: false, clean, tip, trunk, reverts, change: {tx, agent, motive, task, time_ms}, files: [{path, op}], later: [{tx, agent, motive, task, paths}], conflicts, warnings, zones}`, donde `later` son los cambios posteriores que tocan los mismos archivos; no escribe ni consume el `id`. Repetir el `id` devuelve la misma respuesta. `InvalidArgument` si `@tx` es el primer cambio del tronco; `NotFound` si no existe; `Closed` en un tronco cerrado. En la línea de órdenes: `jig revert @N [--reason "motivo"] [--dry-run]`; sin `--reason` en una terminal pregunta el motivo.

### `stats`
`project`, `from?`, `to?` (tramo `@A..@B`; aceptan marcadores), `since?` (`30d`, `@N` o milisegundos), `by?` (lista separada por comas de `agent`, `model`, `human`, `task`; por defecto `agent,model`), `detail?` (los agentes por su ruta entera `sesión/subagente`; sin él se agrupa por la raíz, la sesión), filtros `agent?`, `model?`, `human?`, `task?` (subcadena), `recent?` y `previous?` (duraciones `7d`, `30d`: la ventana reciente y la anterior que se le compara; por defecto 7 días contra los 30 anteriores), `every?` (bloques de N cambios en lugar de ventanas de tiempo, el más nuevo primero) y `limit?` (filas por tabla, 50). Tasa de reversión por grupo, calculada del registro y del verificador (nada se duplica): solo cuentan los cambios entrados (`land`); «revertido» es que hay un registro `Revert` de ese cambio; «reaplicado» es un revertido al que un cambio posterior enlaza con `reapplies`; «incidentes» son los incidentes cuyo culpable fue ese cambio (`verify/culprits.jsonl`, que el verificador anota al abrir cada incidente; los de antes de ese archivo no cuentan). Devuelve `{project, tip, range, by, detail, window, totals {entered, reverted, rate, incidents, reapplied}, incidents_known, tables: {<dimensión>: {groups[], total_groups, shown}}}`. Cada grupo: `{key, entered, reverted, rate, incidents, reapplied, first_tx, last_tx, last_ms}` y, con ventanas de tiempo, `recent` y `previous` (`{entered, reverted, rate}`) y `trend {delta, direction}` (`up`, `down`, `flat` o `insufficient` si una ventana tiene menos de 3 cambios); con `every`, `series[]` de bloques. `rate` es `null` sin cambios. Lectura.

### `cuts`
`state?` (`open` por defecto, `resolved` o `all`), `order?` (`count`, por defecto, o `recent`), `limit?` (20, hasta 200), `since?` (`7d`), `op?`, `project?`, `id?` (uno solo, con todos sus ejemplos), `detail?`. **Por red**, con alcance de un solo proyecto hay que dar `project`, y la respuesta es la de ese proyecto: cuentas, fechas, agentes, ejemplos, totales y `id` se calculan solo con sus repeticiones; de un grupo compartido no se ven los demás, ni `builds`, `reopened`, `failed_fix`, `since_resolved` (van vacíos o en 0), y del arreglo, `tx`, `agent` y `note` solo si se marcó en ese proyecto. Sin `project` hace falta `all:read`, y entonces cada grupo viene entero. Los tropiezos de los agentes («paper cuts»): cada error que el servidor devolvió a un cliente (por red, el de quien no puede escribir en el proyecto que nombra, por ejemplo un token solo de lectura o una petición sin cuenta, no se apunta en ese proyecto: queda sin proyecto, que solo ve `all:read`, y en el registro de actividad), y los que los clientes no pudieron ver llegar (`cuts_report`), agrupados por firma (operación, código y mensaje sin rutas, números, hashes ni secretos). Devuelve `{cuts[], total, open, resolved, dropped, order, state}`; cada tropiezo trae `{id, op, code, message, count, first_ms, last_ms, state (abierto, resuelto o reabierto), reopened, failed_fix, since_resolved, resolved {tx, project, ms, agent, note}, agents[], projects, examples[]}`. Se guardan en `<hogar>/cuts/cuts.json` (400 grupos y 1 MiB como tope; los que llevan mucho sin verse salen primero, los resueltos antes). Lectura.

### `cuts_report`
`events` (hasta 50 de `{op, code?, message, project?, agent?, human?, version?, build?, ms?}`), `project?`. Por red, `agent` y `human` de cada evento salen del token, nunca del cuerpo. Con alcance de un proyecto: con `project` en la petición, todos los eventos son de ese proyecto; sin él, cada uno conserva el suyo si el token lo lee y los demás van al primero que lee (o al único de sus alcances). Un evento solo queda en un proyecto donde el token puede escribir; si no, se guarda sin proyecto. La CLI lo manda sola: guarda en `<hogar>/cuts-pending.jsonl` los errores que el servidor no pudo ver (no conectó, tiempo agotado) y los entrega la siguiente vez que habla con él. Devuelve `{accepted}`. Lectura (solo escribe en el registro acotado de tropiezos).

### `cuts_resolve`
`id` (el de `cuts`, basta un prefijo de 4 caracteres), `tx` (el `@N` que lo arregló), `project?` (si se da, comprueba que `tx` existe), `note?`, `agent?`; o `id` con `reopen: true`. Marca el tropiezo como resuelto. Si el mismo tropiezo reaparece en una compilación del binario que no estaba entre las vistas cuando se marcó, se reabre solo (`state: "reabierto"`, `failed_fix` dice qué arreglo no sirvió); las repeticiones en las compilaciones ya conocidas solo suman a `since_resolved` (el arreglo puede no estar desplegado todavía). `reopen` lo abre a mano. Pide `land`: con alcance de un proyecto hay que dar `project`, y solo vale si todas las repeticiones del tropiezo son de ese proyecto (`Forbidden` si es compartido o hubo alguna sin proyecto; `NotFound` si no tiene ninguna). Para los demás hace falta `all:land` o `all:admin`.

### `presence`
`project`, `trunk?`, `agent`, `task`, `base` (`@N`), `paths?`, `session?`, `parent?` (el `id` de la fila del padre), `subtask?`, `model?`, `human?`, `since_ms?` (el primer anuncio; se repite para sobrevivir a un reinicio, nunca futuro), `ttl_s?` (60 a 900; 900), `end?` (`{unlanded}`). Quién toca qué (P16 R3), sin contenido, en memoria y con caducidad; la clave es el tronco y `agent`. `{id, tip, overlaps: [{id, agent, task, paths}], notices}`: `paths` se corta en 200 (`omitted_paths`) y `notices` son los avisos abiertos cuyo autor es `agent`. El primer anuncio con `parent` emite `child_started`; `end` borra la fila y, si tenía `parent`, emite `child_finished {id, agent, agent_parent, parent, session, subtask, task, since_ms, finished_ms, duration_ms, entered, unlanded, expired: false}` (`entered`: los `@N` de ese `agent` desde `since_ms`). Si caduca sin `end`, lo mismo con `expired: true` y `unlanded: null`. `land` no la lee. Clase `land`.

### `notices`
`project`, `trunk?` (sin él, todos los troncos), `state?` (`open` por defecto, `closed`, `all`), `mine?`, `agent?`, `after?` (un `id`), `limit?` (50, máx. 200). Los avisos del proyecto (P16 R4), el más nuevo primero: `{project, now_ms, notices: [aviso], next}`. Con `read` se ven todos; `mine` deja los que quien llama puede tomar. `aviso`: `{id, project, trunk, kind: broken|conflict, tx, revert_tx, author: {sub, agent, responsible}, tests, summary, output, created_ms, state: pending|claimed|done|dismissed|expired, claimed_by: {sub, agent}|null, claimed_ms, lease_until_ms, author_until_ms, escalate_ms, expires_ms, escalated, can_claim, closed: {by, ms, tx, reason}|null}`. `broken` (`R<@N de la reversión>`, `tx` el cambio revertido): se cierra solo al entrar un cambio con `reapplies` a `tx`. `conflict` (`C<aprobación>`, `tx` y `revert_tx` `null`): un cambio retenido se aprobó y ya no une. Fuera de `principal` el `id` termina en `.<tronco>`. Plazos desde `created_ms`: 30 min solo del autor, escalado a las 24 h, caduca a los 7 días. El `lease` nunca sale aquí. Eventos: `notice_created`, `notice_claimed`, `notice_escalated`, `notice_closed`, con `{id, tx, claimed_by?}`. Una rotura que no se pudo revertir queda como incidente y todavía no genera aviso. Clase `read`.

### `notice_claim`
`project`, `id`, `agent`, `lease?` (para renovar), `lease_s?` (hasta 900). Toma un aviso: `{notice, lease}`. Los primeros 30 min solo el autor (o quien administra el proyecto; por el socket, `as_admin: true`); después, también quien tenga su mismo `responsible` verificado. `Forbidden` (`not_yours`, con `author_until_ms`), `Conflict` (`claimed`, con `claimed_by` y `lease_until_ms`; `notice_closed`), `Gone` (`lease_lost`), `NotFound`. Al vencer el arrendamiento vuelve a `pending`. Clase `land`.

### `notice_close`
`project`, `id`, `lease`, `tx` (el `@N` que lo arregla) o `dismissed: true` con `reason`. `{notice}`. `Gone` (`lease_lost`), `Conflict` (`notice_closed`), `NotFound`. Clase `land`.

### `runner_claim`
`labels`, `projects?`, `wait_ms?` (hasta 25 000). Solo por red, con un token con `project:<n>:run`: el runner es el `sub` del token dentro de su `iss` (el mismo `sub` de dos emisores son dos runners, con sus arrendamientos, esperas y revocaciones). Da el trabajo de verificación más antiguo que puede tomar (o, si no hay, el de `job_submit` más antiguo) y lo arrienda: `{job, lease, lease_s}`; sin trabajo, `{job: null, projects}`; si además ningún proyecto del servidor es del grupo del runner (o su token no trae `group`), `{job: null, projects: [], reason: "no_group_match", group}`, y `jig runner` lo dice. `job`: `{job_id, project, project_id, group_generation, trunk, tx, manifest, task, env, env_passthrough, isolated_home}`. Mientras un runner conectado pueda tomar un proyecto, `jigd` no lo prueba él. `Forbidden` (`runner_revoked`). Clase `run`, como `runner_heartbeat`, `job_tree`, `blob_get` y `runner_result`. Estas cinco rutas las atiende la capa de red común (`jig-net`), antes que cualquier otra: no cuentan en las cuotas por identidad ni por organización de `[net.limits]`, solo tienen un tope de peticiones en curso, en total (`requests`) y por runner (`per_identity_requests`).

Un runner responde solo de los proyectos de su grupo; no conectes máquinas de quien no confíes. El del runner es la
reclamación de su token que el emisor nombra en `[auth.issuers.<nombre>] group_claim`, una cadena opaca que `jig` compara
tal cual con la del proyecto (ver `project_group`) y que nunca compone. Solo cuenta si empieza por el `iss` del propio
token y un espacio, para que un emisor no pueda dar el grupo de otro; sin `group_claim` ese emisor no da grupo. Sin ella (también en los proyectos creados por el socket) ningún runner recibe trabajos, salvo que un administrador
lo admita con `runner_allow`. Cada petición sobre un trabajo (`runner_heartbeat`, `job_tree`, `blob_get`, `runner_result`)
vuelve a exigir el alcance `run` en su proyecto, el grupo y que el arrendamiento (128 bits al azar) sea de ese runner,
identificado por `sub`, emisor y clave. Cada resultado dice quién lo produjo en `runner: {id, name, labels, issuer,
group, registered_by}` (`name` es la reclamación `runner_name` y `registered_by` la reclamación `human`; lo que corre el
propio `jigd` es `id: local`, `name: embedded`): está en el comprobante, en `runs`, en `verify_status` (`green`, `green_full`,
`last_run`) y en `show` (`verification: {run_id, scope, tip, receipt, runner}`, que no ven los lectores sin token).

`jig runner` guarda por separado cada proyecto de cada servidor, en
`<carpeta del runner>/projects/<hash de servidor, project_id y group_generation>/` (uno borrado y creado otra vez con el
mismo nombre, o que cambia de grupo, empieza limpio; al arrancar borra lo que guardaba antes en
`work/` y `cache/blobs`, y lo dice): las carpetas de trabajo, el `HOME` de sus comandos (con
las cachés de las herramientas) y la caché de contenidos, que se comprueba contra su hash en cada lectura (lo que no coincide se
descarta y se pide de nuevo). `TMPDIR` es una carpeta propia de cada trabajo, que se borra al terminar. Cada proyecto
tiene además su `RUSTUP_HOME`, con ajustes y toolchains propios, copiados de los de la máquina. Los comandos corren con
el usuario del runner.

### `runner_heartbeat`
`job_id`, `lease`. Renueva el arrendamiento (60 s): `{lease_s, cancel}`; `cancel: true` si el trabajo se canceló. `Gone` (`lease_lost`) si ya es de otro. Sin latido el trabajo vuelve a la cola; a la tercera pérdida termina sin señal (no culpa ni revierte). Un latido no alarga el plazo del trabajo: pasado el límite de sus comandos más 5 minutos desde que se tomó, se le quita a ese runner (no lo recibe otra vez), va a otro o al servidor y lo que conteste después se rechaza (`lease_lost`). Además ese runner no recibe ningún trabajo durante 10 minutos, el doble cada vez que se repite (hasta que termine uno a tiempo); `runner_list` se lo dice a quien administra (`overdue`, `cooldown_until_ms`).

Quien no puede servir el proyecto de un trabajo recibe de él la misma respuesta que de uno que no existe (`cancel: true`). Los `job_id` son aleatorios.

### `job_tree`
`job_id`, `lease`. `{manifest}`: el árbol completo del trabajo arrendado.

### `blob_get`
`job_id`, `lease`, `hashes`, `offset?`. `{blobs: [{hash, data, next}]}` en base64, hasta 3 MiB por respuesta; `next` es el `offset` para seguir un contenido cortado. Solo contenidos del árbol del trabajo.

### `runner_result`
`lease`, `signed`: JWS compacto Ed25519 (con `jwk` en la cabecera, la clave del `cnf.jkt` del token) sobre `{job_id, manifest, ran, exit_code, timed_out, duration_ms, output, command, scope, fallback, env}`. `{accepted}`. `Forbidden` (`bad_signature`, `tree_mismatch`, `runner_revoked`), `Gone` (`lease_lost`). Queda en `verify/runner-results.jsonl`.

### `runner_list`
`project?`. `{runners: [{id, labels, projects, last_seen_ms, job}], queued}`: los runners conectados y cuántos trabajos esperan. `job` es `null` o `{job_id, project, trunk, tx, claimed_ms}`. Con `project`, solo sus runners y sus trabajos. Clase `read`.

### `runner_revoke`
`id` (el `sub` entero del token del runner, p. ej. `runner:mini`), `issuer?` (su `iss`; por la red, si falta, el de quien pide; por el socket local sin él, ese `sub` de cualquier emisor). Deja de atender a ese runner (en cada petición suya desde entonces, `Forbidden` con `details.reason = runner_revoked`, aunque su token siga vigente y aunque `jigd` se reinicie) y devuelve a la cola lo que tenía: `{revoked, requeued}`. Se guarda en `projects/.runners/denied` antes de aplicarse y va en los respaldos. Si no se puede guardar, se aplica igual en el servidor en marcha y la respuesta es un error con `details` `{reason: "revocation_not_saved", applied: true, requeued}`: no sobrevive a un reinicio hasta que se arregle el archivo y se repita. Quien revoca por el socket o con `all:runners` no depende de que `seen.json` se pueda leer. La clave usa el `iss` literal: si el emisor configurado cambia de cadena (otra URL, una barra final), las revocaciones anteriores dejan de aplicarse a sus tokens y hay que repetirlas. Clase `runners`: `all:runners` revoca cualquiera; con alcances por proyecto el token debe cubrir todos los proyectos que el runner sirve (`Forbidden` si le falta alguno). `NotFound` si el id nunca pidió trabajo ni estaba revocado, o si el token no cubre ninguno de sus proyectos. `jig runner` sale con código 10 al verse revocado, también con `--once`; si se entera por el latido de un trabajo en curso, lo mata y no envía resultado. Ante otros errores reintenta esperando cada vez más (1 s a 5 min, con variación).

### `runner_revoked`
`id` (el `sub` del runner), `issuer?` (su `iss`). `{revoked}`: si `runner_revoke` lo nombró; lo pregunta quien emite sus tokens antes de darle otro. Con `issuer` cuenta la revocación de ese emisor y la que no nombró ninguno; sin él, cualquiera de ese `sub`. No mira `token_revoke`. Solo por el socket local (por la red, `403` con `reason: "local_only"`). Capacidad `runner_revoked`.

### `token_revoke`
`sub` (la identidad), `before` (segundos desde 1970). Desde ese momento, sin esperar a que caduquen, todo token de ese `sub` con `iat` anterior a `before` es `401` (`Unauthenticated`), sea del emisor que sea; uno con `iat` igual o posterior vale. Para alcanzar también los emitidos en este mismo segundo, `before` es el segundo siguiente; más de 60 s en el futuro es `InvalidArgument`. Los flujos de eventos abiertos con un token revocado terminan con `reauth` (`reason: "token_revoked"`) en menos de un segundo, y cada petición nueva se comprueba, también las de un runner y las de una conexión ya abierta; una petición que ya se estaba atendiendo termina. Un token sin `iat` no se acepta nunca. Responde `{revoked, sub, before}`. Repetirla solo puede alargar el corte: un `before` anterior al guardado no lo acorta. Se guarda junto a los runners revocados (`projects/.runners/denied`), va en los respaldos y sobrevive a un reinicio; una entrada se olvida cuando ya caducó todo token que rechaza (`before` + la mayor `max_lifetime_s` + `leeway_s` de los emisores). Si no se puede guardar, se aplica igual y la respuesta es un error con `details` `{reason: "revocation_not_saved", applied: true}`. Clase `tokens`: solo `all:tokens` (o `all:admin`); por el socket local, el dueño.

### `runner_allow`
`project`, `issuer`, `id` (el `sub` del runner), `remove?`. Admite (o deja de admitir) en un proyecto a un runner de otro grupo (o sin grupo): `{issuer, runner, project, group, allowed}`. Vale mientras el proyecto siga siendo del mismo grupo, y cada cambio queda en `projects/.runners/allow.log` con quién lo hizo. Por red pide `all:admin` y una persona acreditada (claim `human`); en la máquina del servidor, `jig --project <nombre> runner allow|deny <emisor> <id>`.

### `project_group`
El grupo de un proyecto decide de quién son los runners que trabajan en él. Capacidad `project_group` de `ping`.

Argumentos: `project`, `group?`, `clear?`. Sin `group` ni `clear` solo lee. `group` es un id opaco de 1 a 512 bytes sin caracteres de control; `jig` solo lo compara con el grupo de cada runner, que sale de su token por `group_claim` (de 1 a 512 bytes sin caracteres de control y con su `iss` y un espacio delante; si no cumple, queda sin grupo). Un proyecto sin grupo es un grupo aparte: no se comparte.

Respuesta: `{project, group, generation, withdrawn}`; `generation` cuenta las veces que cambió el grupo.

Por red pide `all:admin`. Lo mismo vale para el argumento `group?` de `project_create`, `import`, `git_import` y `project_copy`: con un token sin `all:admin` la petición se rechaza (403, `reason: "scope"`). Sin él, un proyecto creado o importado nace con el grupo del token de quien lo crea (ninguno si no lo trae) y una copia sin ninguno. `project_info` y `show` lo muestran (`group`) a quien administra el proyecto. Cada cambio queda en `projects/.runners/org.log` y es el evento `group_changed`. Por CLI: `jig project group <proyecto> [<grupo>]`.

El emisor se nombra siempre por su `iss` (la URL que el token trae y que se verifica), nunca por la etiqueta `[auth.issuers.<nombre>]`: en `issuer` de `project_group`, `runner_allow` y `runner_revoke`, en los recibos y en `allow.log` (`by`: `{issuer, sub}`). Un proyecto copiado no hereda el grupo del original ni sus excepciones: nace con el `group` de la petición o sin ninguno. Las excepciones de `runner_allow` son de ese proyecto (su `project_id`, no su nombre) mientras no cambie de grupo, y se borran con él. Un arrendamiento vuelve a la cola en cuanto su runner deja de poder servir el proyecto (excepción retirada, alcance perdido, cambio de grupo). Un resultado sin ejecución (`ran: false`) solo vale cuando no había nada que correr; si no, `nothing_run`. `runner_list` muestra, a quien no administra el servidor, los runners y trabajos de su grupo. En el runner, el `RUSTUP_HOME` de cada proyecto clona los toolchains de la máquina (copia completa donde no se puede clonar) y los clona de nuevo cuando la máquina los cambia.

**Condición para conectar un runner:** esta separación no es un sandbox. Un trabajo corre con el usuario del runner y puede escribir todo lo que ese usuario puede, incluidos `~/.rustup`, `~/.cargo/bin` y las carpetas de otros proyectos: conecta un runner solo en un usuario o máquina dedicados a proyectos en los que confías. Tampoco termina con el trabajo lo que se desprende de él (demonios de caché de compilación y similares): puede seguir vivo y ser reutilizado por el trabajo de otro proyecto. Hasta que llegue el sandbox, usa un usuario o máquina dedicados y solo proyectos en los que confías. La selección de `affected` que hace un runner se toma por su palabra (se le cree por su nombre): la regla del segundo ejecutor compara quién corrió, no qué pruebas eligió.

`runner_revoke` por CLI: `jig runner revoke <iss-url> <sub>`. Por la red, un `issuer` que falta, está vacío o no es texto se sustituye por el de quien pide; por el socket local, uno vacío se rechaza.

### `task_list`
`project`, `tx?` (por defecto, la punta). `{tx, tasks: [{name, table}]}`: las tablas `[tasks.<nombre>]` del `jig.toml` de ese `@tx` del tronco principal, enteras, con las claves que jig ignora. Un `jig.toml` que no se lee es `InvalidArgument` con su línea. Clase `read`; sin token no se sirve.

De cada tabla jig lee `run` (obligatorio), `timeout_s` (900; de 1 a 604800), `runs_on` (hasta 16 etiquetas) y `files` (hasta 20 patrones relativos, sin `..`). El nombre son letras, cifras, `-` y `_`. Lo demás es del cliente. `[tasks]` no está entre los ajustes inocuos: con `[approval]`, cambiarlo retiene el `land` para una persona.

### `job_submit`
`project`, `task`, `key`, `tx?`, `env?`, `needs?`, `fresh?`, `outbox?: {url, token}`. `{job_id}` (con una `key` ya usada, además el estado; ver abajo). Encola para los runners del proyecto la orden `run` de `[tasks.<task>]` en `@tx` del tronco principal (`NotFound` si no está). La orden sale del árbol: la petición no puede darla. Clase `jobs` (`project:<n>:jobs`), que no da nada más.

- `env`: hasta 32 variables y 4 KiB. No se admiten `JIG_*`, `LD_*`, `DYLD_*`, `PATH`, `HOME`, `SHELL`, `TMPDIR`, `RUSTUP_HOME`, `BASH_ENV`, `ENV` ni `IFS`. La orden recibe además `JIG_PROJECT`, `JIG_TASK` y `JIG_TX`.
- `key` (hasta 128 bytes), por proyecto e identidad (`iss` y `sub` de quien pide): una `key` ya usada contesta el mismo `job_id` y su estado actual (lo de `job_status`), diga lo que diga el resto de la petición, que ni se valida; nunca es un conflicto y no encola ni cambia nada. Si pide otra cosa, además `reused: true` y `differs`, los campos distintos entre `task`, `tx`, `env`, `needs`, `fresh` y `outbox` (de este solo la `url`), comparados como se escribieron (`tx` ausente y `tip` son lo mismo). La `key` se recuerda tanto como su trabajo: esperando, corriendo y la hora después de terminar.
- **`jigd` nunca lo ejecuta.** Lo toma solo un runner que pueda servir el proyecto (su mismo `group`, o admitido con `runner_allow`; ver `runner_claim`) y que anuncie `jig-tasks`, las etiquetas de `runs_on` y las de `needs`; sin él, espera. La verificación pasa antes.
- Un solo arrendamiento: si se pierde (60 s sin latido, pasado el límite de la orden más 30 minutos, runner revocado o sin permiso) termina `lost` y no vuelve a la cola.
- Topes (`QuotaExceeded`, `details.reason` dice cuál; en `[net.limits]`): `jobs_waiting_per_identity` (200 esperando por identidad **y proyecto**: un servicio pide con una sola identidad para todos), `jobs_waiting_per_project` (500), `jobs_waiting_total` (5000, del servidor entero) y `jobs_waiting_bytes_total` (64 MiB de `env`, `outbox.url` y `outbox.token` de las que esperan, del servidor entero). Los mensajes de los dos del servidor no dan cifras. Además, fijos, 500 terminadas por proyecto y 5000 en total recordadas durante la hora (`jobs_ended_per_project`, `jobs_ended_total`).
- Un proyecto que cambia de grupo o se crea de nuevo cancela lo que esperaba.
- Su resultado no es una verificación: no cambia ningún verde ni deja comprobante.

### `job_status`
`project` y `job_id`, o `project` y `key` (la de la misma identidad; entonces contesta además `job_id`). `{state, runner, claimed_ms, exit_code?, timed_out?, duration_ms?, output?}`, con `state` en `queued`, `claimed`, `done`, `lost` o `canceled`. Un trabajo terminado se puede consultar durante 1 h. `NotFound` (`unknown_job`) si `jigd` no lo conoce: la cola está en memoria. Clase `jobs`.

### `job_cancel`
`project` y `job_id`, o `project` y `key` como en `job_status`. Idempotente; contesta como `job_status`. Si está tomado, el siguiente latido del runner contesta `cancel: true`. Clase `jobs`.

#### El runner y el buzón
**Las tareas no se pueden activar en una versión publicada sin que el aislamiento de comandos (la carpeta jig-02) envuelva `run_shell_tee`, la llamada que corre la orden.** Mientras no lo haga, `jig runner --tasks` se niega a arrancar salvo con `--tasks-unconfined`, que pone el dueño de la máquina.

`jig runner --tasks` anuncia `jig-tasks` y `--secrets` anuncia `jig-secrets`; `--label` no puede darlas. Mientras corre una tarea, ese runner no cuenta como disponible para verificar. El trabajo corre en una carpeta y un `HOME` de la tarea, aparte de los de la verificación; con `fresh`, o si pide secretos, en unos nuevos que se borran al terminar.

`outbox.url` es `https`, o `http` a `localhost`, `127.0.0.1` o `::1`, sin usuario, consulta ni fragmento. Por defecto el runner solo se conecta por `https` a direcciones públicas: rechaza `http`, bucle local, enlace local y redes privadas mirando las direcciones a las que resuelve el nombre (y se conecta a esas mismas), y el trabajo termina con error sin correr. Solo el dueño de la máquina lo permite, con `--allow-local-outbox`. Cada petición lleva `Authorization: Bearer <token>` y una prueba DPoP de la clave del runner. `jigd` solo guarda la dirección y el token en memoria y no se conecta a ellos; con `--ca`, el runner usa esa autoridad también para el buzón.

- `GET <url>/secrets` → `{env: {NOMBRE: valor}}`, antes de correr y solo si el trabajo pidió `jig-secrets`. Si falla o trae una variable no admitida, el trabajo termina con error sin correr.
- `POST <url>/log` `{offset, data}` (base64, hasta 64 KiB), cada segundo, por líneas enteras, con cada secreto cambiado por `***` (literal, cada línea de 4 bytes o más y base64). `{stop: true}` deja de enviar. Un corte no detiene la orden. El `output` del resultado va igual de tapado.
- `PUT <url>/files/<ruta>` al terminar, por cada archivo de `files`: solo archivos normales, sin enlaces; hasta 20, 25 MiB cada uno y 100 MiB en total. Uno que contenga un secreto no se envía.

El tapado es una red, no una barrera: la orden puede sacar un secreto de otra forma. El runner no es un aislamiento (ver `runner_claim`).

## Troncos (P1)

Un proyecto tiene `principal` (el de siempre) y los troncos que se creen. Cada uno es lineal, con `@1`, `@2`… propios y su verde,
cola, enjambre, eventos y marcadores de verde. La identidad de un cambio es `tronco@N`; `@N` pelado es el del tronco de
contexto: el de la carpeta, o `principal`. Toda operación sobre un proyecto acepta `trunk` (opcional) y cualquier referencia
puede escribirse `v1@12`, `v1@10..20` o `v1@verde`; `diff` acepta rangos entre troncos (`principal@70..v1@12`). Las
respuestas llevan `trunk` (en `start`, `land`, `status`, `sync` y `folders`, donde `trunk` ya es la vista de salud del verificador, el nombre va en `trunk_name`) y `project` es siempre el nombre del proyecto. Pedir dos troncos a la vez en una consulta es
`InvalidArgument`. Una carpeta atada a un tronco se crea con `start` y `trunk`; su id es `<proyecto>~<tronco>-NN` (con `/`
cambiado por `+`).

## Aislamiento del resolutor y del reparador

`sandbox = false` de `jig.toml` solo se cumple con `unconfined = true` en `[projects.<proyecto>.sandbox]` de `jigd.toml`
(se lee al arrancar `jigd`). Sin él se ignora, `status` lo dice en `notices` y se anota el evento `unconfined_ignored`.

## `host_only` (P16)

**Valor por defecto según quién llegue.** `host_only` está **encendido** sin escribir nada si `[net]` dice que al servidor se
llega desde fuera, por cualquiera de estos campos:

- `listen` o `listen_http` que no es de loopback (fuera de `127.0.0.0/8` y `::1`; `0.0.0.0` y `::` cuentan como fuera);
- `behind_proxy = true` o `trusted_proxies` no vacío;
- `public_url` cuyo host no es `localhost` ni una dirección de loopback.

Apagarlo ahí exige `host_only = false` en `[server]` de `jigd.toml`; `jigd` avisa al arrancar y anota el evento
`host_only_off_exposed` (`because`) en el registro de actividad. En otro caso, o sin `[net]`, el valor por defecto es apagado.
El tablero (`--dash`) escucha siempre en `127.0.0.1` y el socket Unix es local. Un proxy que no se declare en ninguno de esos
campos no se detecta: ahí hay que escribir `host_only = true`.

**Carpetas del disco del servidor.** `[intake] import_roots` sigue valiendo con `host_only`, pero por red solo para quien
administra el servidor (`all:admin` o `all:*`; ver `import`, `git_import` y `git_push`): en un servidor compartido esas carpetas pueden
tener datos de otras personas. `health` da `server.host_only` y `server.host_only_why`:
`on: set in jigd.toml`, `on: non-local listener`, `on: behind a proxy`, `on: public url`, `off: set in jigd.toml` u
`off: loopback only`.

Con `host_only` encendido (`[server] host_only = true` en `jigd.toml`, o por defecto): `jigd` no ejecuta ningún comando de ningún proyecto y ningún `jig.toml` lo cambia.
`land` entra sin `check` ni comandos de zona; el resolutor y el reparador no corren; lo que necesita un comando responde
`Unsupported` con `details.reason = "host_only"`; `sync` devuelve en `regenerate_by_hand` (`path`, `command`) lo que queda por
regenerar; `command` es texto del proyecto, no una instrucción para el agente. Las pruebas las corre un runner; sin él el tronco queda sin probar. Tampoco deja que un proyecto amplíe el
filtro de código fuente (`[land] allow`, `max_file_bytes` mayor que 10 MiB). Sin `host_only` lo decide `[server]
projects_widen_filter` (por defecto `true`).

El valor se fija al abrir el servidor (`Server::open_with`) y no se puede cambiar después: vale desde el primer proyecto abierto,
también para los cambios aprobados que un arranque vuelve a meter. Lo mismo `projects_widen_filter`, `[intake]` y `[delegates]` y `trust_own_org_runners`.

`[server] trust_own_org_runners = true` (por defecto `false`; solo en `jigd.toml`, nunca en `jig.toml`): dos runners de la misma organización (el mismo `responsible` dentro del mismo `iss`, con `responsible_kind = org` en los dos) con claves DPoP distintas cuentan como dos ejecutores, para confirmar una reversión y para cerrar una sospecha. Sin el ajuste, un runner cuyo token es de una organización y además nombra a una persona (`human_id` y `human`) es de esa persona (`iss` + id e `iss` + nombre: dos runners que coincidan en cualquiera de los dos son de una sola). El emisor debe mandar `human_id`, un id estable de la persona: un nombre se puede cambiar, y quien confirmó con un runner pasaría por otra persona con el otro. `human`, `person` u `owner` en el cuerpo de una petición no cuentan: solo lo que firma el token: los de dos personas de la misma organización se confirman entre sí; dos de la misma persona, o uno sin `human`, no. **Si todos los runners son de la misma organización, ninguno nombra a personas distintas y el ajuste está apagado, ninguna reversión se confirma sola:** el cambio queda retenido con el motivo. La misma clave o el mismo runner nunca cuentan dos veces. Dos emisores de confianza que registren el mismo responsable cuentan como dos dueños. La espera de un runner que se pasó de plazo vive en memoria: al reiniciar `jigd` se pierde.
Revertir la reversión que hizo el verificador no lo desautoriza (el contenido vuelve y se juzga como cualquier cambio): si el cambio es bueno, hace falta un arreglo; una sospecha retenida se cierra con `jig verify --dismiss @N "motivo"`.
Además de quien pide un comando, el único punto que arranca procesos de un proyecto lo niega con `host_only` y anota
`exec_refused` en el registro de actividad.

## Red (HTTPS, petición P5)

Los mismos mensajes JSON, por red. **Apagada por defecto**: sin `[net]` en la configuración del servidor, `jigd` solo escucha en el
socket Unix y nada cambia para los clientes actuales. El socket sigue con la identidad del sistema local; la red usa la identidad del
token y nunca la de los argumentos.

### Activarla

`<hogar>/jigd.toml` (o `jigd --net-config <archivo>`); un error en este archivo detiene `jigd` al arrancar, con el motivo:

```toml
[net]
listen = "127.0.0.1:7443"                 # HTTPS (HTTP/2 y HTTP/1.1, rustls). Sin certificado solo vale en 127.0.0.1.
                                          # Fuera de loopback, con proxy o con public_url ajena, `host_only` queda encendido (ver «host_only»).
tls_cert = "/etc/jig/cert.pem"            # con tls_key; las claves privadas no se respaldan
tls_key = "/etc/jig/key.pem"
public_url = "https://jigd.ejemplo.com"   # lo que ven los clientes: htu de DPoP se valida contra esto, no contra Host
listen_http = "127.0.0.1:7080"            # opcional: HTTP plano para un proxy que termina TLS; fuera de 127.0.0.1 exige behind_proxy = true
# import_allow_private = false            # true: git_import por red puede leer de direcciones que no son públicas
# public_reads_include_private = false    # true PUBLICA las rutas `[export] private` de los proyectos públicos
# con behind_proxy: trusted_proxies = ["127.0.0.1/32", "::1/128"] (ver «Detrás de un proxy»)
# límites (valores por defecto): max_connections = 256, max_in_flight = 128, max_sse_streams = 64, max_dpop_proofs = 1500000,
# max_concurrent_streams = 100, max_header_bytes = 32768, idle_timeout_s = 60, request_timeout_s = 30, sse_keepalive_s = 15
# envío (en [net.limits]): send_window_s = 60, send_min_kb = 16 (ver «Plazo por avance»)

[auth]
approvers = "human"                       # "human" (por defecto, regla F5) o "any" (un agente con all:approve, nunca sobre su propio cambio)

[auth.issuers.principal]                  # jig solo VALIDA tokens: no emite ni maneja usuarios
iss = "https://emisor.ejemplo.com"
audience = "https://jigd.ejemplo.com"     # este jigd concreto
jwks = "https://emisor.ejemplo.com/jwks.json"   # o "file:///etc/jig/emisor-jwks.json" (instalaciones sin red, pruebas); solo formato JWKS
algs = ["Ed25519"]                        # por emisor; ES256 y RS256 para emisores externos; un nombre sin verificador compilado detiene el arranque
dpop = "required"                         # required (por defecto) | optional | off
typ = ["at+jwt"]                          # RFC 9068
max_lifetime_s = 300                      # exp - iat máximo
revoked_file = "/etc/jig/revocados.txt"   # un jti por línea, se relee al cambiar
# más: dpop_algs = ["Ed25519", "ES256"], dpop_window_s = 60, leeway_s = 5, scope_claim = "scope" | "scp" | "groups",
# require_client_id = true, jwks_cache_s = 300, jwks_min_refresh_s = 10, max_token_bytes = 8192
# solo con jwks = "https://…": jwks_ca_file = "ca.pem" (certificados que avalan al emisor; por defecto el almacén del sistema),
# jwks_timeout_s = 5, jwks_max_bytes = 262144
```

`jig` no sabe quién emite los tokens. Un `kid` desconocido relee el archivo de claves (con límite de frecuencia) y la caché vence a
los `jwks_cache_s`: con dos claves publicadas entran los tokens de ambas, y retirada una dejan de valer al vencer la caché.

**`jwks = "https://…"`**: el JWKS se descarga por HTTPS (rustls; sin redirecciones, sin usuario en la URL, sin forma de saltarse la
verificación del certificado) al arrancar (si falla, `jigd` no arranca), cuando vence la caché y cuando llega un `kid` desconocido.
Como mucho una descarga cada `jwks_min_refresh_s` (los fallos también cuentan), tope de `jwks_timeout_s` para todo el intercambio y de
`jwks_max_bytes` para la respuesta (se corta al pasarse, con o sin `Content-Length`). Si una descarga falla (red, estado distinto de
200, tamaño, JWKS ilegible o sin claves), **se sigue usando la última copia buena**, sin límite de edad: una clave retirada solo deja
de valer cuando el emisor publica el JWKS nuevo, o antes con `revoked_file`. Con `jwks = "file://<ruta>"` el archivo se relee con la misma caché y,
si no se puede leer, no quedan claves al vencer la caché. No hay otra forma de dar las claves (ni PEM).

### Peticiones

- `POST /v1/<op>` con el cuerpo `{"id","op","args"}` de siempre; `op` debe ser el de la ruta (si no, `400`). Respuesta: el mismo
  `{"id","ok","result"|"error"}` del socket (la prueba de equivalencia compara ambos para las operaciones de lectura), con el mismo tope
  de 4 MiB (`413`) y la misma idempotencia por `id`.
- Estado HTTP: `200` con `ok: true`; `InvalidArgument` 400, `Unauthenticated` 401, `Forbidden` 403, `NotFound` 404, `Conflict` y `ProjectMismatch` 409,
  `Gone` 410, `CheckFailed`/`BlockedPath`/`CaseCollision`/`Unsupported` 422, `Busy` y `TooBusy` 429 (con `Retry-After`), el resto 500. El cuerpo
  conserva el `code` de jig.
- `Unauthenticated` y `Forbidden` solo existen en la red. Un `401` por credenciales que no valen al llegar lleva siempre `details.reason = "unauthenticated"`, el mismo `message` («not authenticated», o «no autenticado» con `Accept-Language: es`) y
  `WWW-Authenticate: DPoP algs="…"`: el motivo exacto (caducado, firma, `aud`, `jti` repetido…) va solo al registro del servidor. El de un token que dejó de valer a mitad de una petición dice por qué (ver «Un token que deja de valer a mitad de una petición»).
- `GET /v1/auth-info` sin credenciales devuelve `{"issuer": "<iss>"}`: dónde entra `jig runner login`. Es el único emisor
  configurado, o el que nombra `[net] login_issuer`; si no, 404.
- `GET /v1/health` sin credenciales devuelve `{"ok":true,"result":{"status":"ok"}}`. `POST /v1/health` es la operación completa y pide `all:admin`.
- Por red, `from_folder` y `folder_root` se descartan: solo valen en el socket local.
- Lecturas de un `@N` fijo (`cat`, `diff`, `tree`, `blame` con `tx` numérico o rango cerrado `@A..@B`; no `show`, porque su
  verificación y su organización cambian): `ETag`,
  `Cache-Control: private, immutable` y `304` con `If-None-Match`. El resto lleva `Cache-Control: no-store`.
- Las operaciones que dependen del sistema de archivos del servidor (`export`, `git_export`, `git_push`, `verify_now`…) exigen `admin`
  (`import` y `git_import` solo `create`, restringidos);
  `dash` no se atiende por red. La respuesta de `ping` no trae `home` ni `pid`; `projects` solo lista lo que el token puede leer.

### Autenticación

Por petición, sin estado: `Authorization: DPoP <token>` y la cabecera `DPoP: <prueba>` (RFC 9449; con `dpop = "optional"` o `"off"`
también `Authorization: Bearer <token>` para un token sin `cnf.jkt`). El token es un JWT de acceso (RFC 9068): `typ: at+jwt`,
`iss`, `sub`, `aud` (el `audience` del emisor), `exp`, `iat`, `jti`, `client_id`, `scope`, y `cnf.jkt` cuando está ligado a una clave;
firmado con `alg: Ed25519` (RFC 9864; `EdDSA`, `none` y todo lo que no esté en `algs` se rechazan antes de mirar la clave), vida
máxima 300 s por defecto. La prueba DPoP (`typ: dpop+jwt`, clave pública en `jwk`) debe traer `htm`, `htu` (la URL pública sin
consulta), `iat` dentro de `dpop_window_s`, `jti` único (se recuerda durante la ventana) y `ath` (SHA-256 del token), y su clave debe
ser la del `cnf.jkt`. Una prueba repetida, de otra clave o para otra URL o método se rechaza. No se implementa `DPoP-Nonce`.

Claims que `jig` usa: `sub` (pasa a ser el `agent` de toda operación que actúa en nombre del llamador: `start`, `photo`, `sync`,

Cuando `human` es igual a `sub`, el token es la sesión propia de esa persona y la comparten los agentes que trabajan para ella. En `land` sin carpeta, `note` y `revert`, el `agent` que declare el cliente (`JIG_AGENT`, `--agent`) queda como `<sub>/<nombre>`: firma como agente de esa persona y no puede nombrar a otra. Los alcances, topes y aprobaciones siguen siendo los del token.
`resolve`, `land`, `undo`, `release`, `test_result`, `kit`, `reclaim`, `note`, `approve`, `reject`; lo que diga `args.agent` se
ignora), `human` (sustituye al `human` declarado en `start`, `land`, `graft` y `revert`; sin el claim se borra el declarado, de modo que un `human`
por red está autenticado), `model`, `responsible` (+ `responsible_kind`: `person` u `org`, y `responsible_display`; P13), `act_as`, `act` (se registran), `scope`.

`responsible` (P13) es el responsable del agente (una persona u organización), un dato propio además de `human`: el `id` es opaco y
estable (jig no lo interpreta, así que quien lo asigna puede renombrar o seudonimizar sin tocar un `@N`). Por red el servidor lo toma
del token y lo marca `verified`; lo que el cliente ponga en `responsible` o `responsible_kind` se descarta (un id mal formado
invalida el token, 401). Por el socket es solo declarado (`JIG_RESPONSIBLE`, `JIG_RESPONSIBLE_KIND`, `--responsible`, `--responsible-kind`).
Con `[project] require_responsible = true` en `jig.toml`, `start` avisa (`responsible_required`) y `land` de una identidad sin responsable
es `Forbidden` (`details.needed = "responsible"`). `approve` rechaza (`InvalidArgument`, `details.reason = "same_responsible"`)
a quien responde por el mismo responsable que el autor del cambio, además de al propio autor, también por el socket (donde los
nombres son solo declarados).

`act_as` (P3 §3.1) es el permiso de declarar el autor de un cambio ajeno con `land --author`: `*` (cualquier autor) o el texto exacto
de un autor. El servidor ignora cualquier `caller` que el cliente escriba: la identidad verificada la pone el transporte aparte de
`args` (red: el token; socket: el usuario del sistema que el núcleo dice que está al otro lado, `local:<usuario>`). En el socket la
lista de usuarios con permiso es `[delegates] allow = ["alice"]` en `<hogar>/jigd.toml` (vacía por defecto: nadie).

### Alcances

Tres formas, con una palabra fija delante para que un nombre de proyecto nunca pueda confundirse con un comodín:

- `all:<qué>`: todos los proyectos y las operaciones del servidor entero.
- `project:<nombre>:<qué>`: solo ese proyecto.
- `project:<nombre>:land:<tronco>`: la clase `land` de ese proyecto, pero escribiendo solo en ese tronco (abajo).

Qué: una clase, una operación o `*`; `admin` concede todas las clases. El nombre de un proyecto no puede llevar `:` (solo letras,
cifras, `-`, `_` y `.`, sin empezar por `.`), así que lo que va entre `project:` y el último `:` es siempre el proyecto, se llame
`jig`, `all`, `project` o `read`: `project:all:read` es el proyecto llamado `all`, no todos. Un alcance de un proyecto nunca vale para
una operación sin proyecto. Todo lo que no sea exactamente una de las tres formas (segmentos de más, vacíos, mayúsculas en una clase,
`project:*:…`) no concede nada y no es un error: se queda en el token.

| Clase | Operaciones |
|---|---|
| `read` | `trunk_tree`, `trunk_records`, `trunk_blobs`, `trunk_history`, `usage`, `ping`, `projects`, `folders`, `queue`, `runs`, `tests`, `board`, `resolver_status`, `concerns`, `log`, `show`, `diff`, `cat`, `tree`, `blame`, `why`, `search`, `events`, `markers`, `approvals`, `approval`, `approval_policy`, `zone_for`, `verify_status`, `photos`, `status`, `git_mirror`, `git_index`, `git_bundle`, `freezes`, `derivatives`, `project_info`, `project_copy`, `stats`, `cuts`, `cuts_report`, `trunks`, `import_status`, `runner_list`, `notices`, `task_list`, `child` (`list`, `find`) |
| `note` | `note` |
| `approve` | `approve`, `reject` (además, con `approvers = "human"`, el token debe traer `human`) |
| `land` | `start`, `photo`, `sync`, `resolve`, `land`, `revert`, `undo`, `release`, `test_result`, `kit`, `reclaim`, `child`, `adopt`, `split`, `cuts_resolve`, `presence`, `notice_claim`, `notice_close` |
| `create` | hacer proyectos nuevos: `project_create`, `import`, `git_import`; `project_copy` la pide además (`all:create`) a `read` sobre el origen |
| `trunk` | `mark_create`, `mark_move`, `mark_delete`, `trunk_create`, `trunk_close`, `graft`. Mover o borrar un marcador protegido pide además la operación `mark_protected` (`project:<nombre>:mark_protected`, o `admin`) |
| `redact` | reservada (lápidas, P10) |
| `runners` | `runner_revoke` |
| `jobs` | `job_submit`, `job_status`, `job_cancel` |
| `tokens` | `token_revoke` (solo `all:`) |
| `admin` | `git_push`, `git_export`, `export`, `verify_now`, `verify_cancel`, `verify_dismiss`, `verify_forget`, `repair`, `reapply`, `gc`, `project_access`, `project_quota` (además `all:admin`), `project_server_exec` (además `all:admin`), `project_delete`, `runner_allow` (además `all:`), `project_group` (además `all:`), `dash` (nunca por red), `health`, `freeze_set`, `freeze_remove` |

Ejemplos: `all:read`, `project:demo:land`, `project:demo:cat`, `project:jig:read`. Una operación sin proyecto (`health`, `gc` sin
proyecto…) pide un alcance `all:`; `ping` y `projects` valen con cualquiera y responden solo con los proyectos que el alcance lee. Una
negativa dice qué faltaba: `details.needed` es `all:<clase>` o `project:<nombre>:<clase>`.

**Entrar limitado a un tronco.** En `project:<nombre>:land:<tronco>`, `<tronco>` es un nombre de tronco válido (`principal`
incluido; 1 a 64 de `a-z`, `0-9`, `.`, `_`, `-`, `/`, nunca `:`). Solo `land` admite ese cuarto segmento y no hay forma `all:`.
Se suman: con varios, vale cualquiera de esos troncos.

- Da las operaciones de la clase `land` en el proyecto; las que no escriben un tronco (`start`, `sync`, `release`, `blob_put`…)
  valen en cualquiera.
- Lo que escribe un tronco solo vale en los nombrados (ver «Dónde se comprueba»). Cada operación sigue pidiendo además lo suyo
  (`graft`, la clase `trunk`; `approve`, la clase `approve`; `revert`, `read`). Las vistas previas no escriben y no se limitan.
- No limita nada a quien además tenga `project:<nombre>:land`, `all:land`, `admin` o `*`, ni la operación misma
  (`project:<nombre>:revert`). El socket local tampoco se limita.
- La negativa es `Forbidden` con `details: {reason: "trunk_scope", trunk, needed: "project:<nombre>:land:<tronco>"}`.
- Un `jigd` anterior a este alcance no lo conoce y no concede `land` por él. El que sí lo entiende anuncia la capacidad
  `land_trunk_scope` en `ping`: quien emite tokens solo da este alcance a un servidor que la anuncie.

### Dónde se comprueba quién escribe un tronco

El alcance `land:<tronco>` y las ventanas de congelación (`freeze_set`) se comprueban en un solo sitio: el punto donde un
registro se añade al registro del tronco (`Store::append`), con la identidad verificada de quien pidió el cambio. No hay lista de
operaciones que mantener: hoy llegan ahí `land` (carpeta o `files`), `graft` (se mira el destino), `revert`, `approve`, `git_push`
(también `pull`), `git_bundle_apply` en un proyecto que existe, y las reversiones del verificador. Además se niegan, con la misma
respuesta, `trunk_close` (también el cierre por inactividad) y `project_delete`, que retiran troncos sin añadirles nada.

No cuentan: crear un proyecto o un tronco (no mueve ninguna punta que exista), los marcadores (señalan un `@N`, no lo mueven),
un `land` retenido por una zona (queda pendiente, no entra; el `approve` sí pasa por la comprobación), `reapply` y `resolve` (solo cambian una carpeta), el espejo git (sale de jig) y las copias (`remote_clone` y la puesta al día de
una réplica repiten lo que el servidor ya admitió).

### Un token que deja de valer a mitad de una petición

`jigd` comprueba el token al recibir las cabeceras y otra vez, con la misma holgura de reloj (`leeway_s` del emisor), antes de aplicar una escritura: tras leer el cuerpo y, para lo
que entra en un tronco, en el mismo punto que el alcance por tronco y las congelaciones (así cuenta también el tiempo en la
cola). Si caducó o se revocó entre medias responde `401` `Unauthenticated` con `details.reason` = `token_expired` o
`token_revoked`, y no entra nada. Con `token_expired` se renueva el token y se repite **la misma petición con el mismo `id`**
(la CLI lo hace sola, hasta 3 veces): no entra dos veces, y lo subido con `blob_put` o `git_bundle_put` sigue ahí. Esas dos
operaciones solo se comprueban al llegar, así que una subida grande por una conexión lenta acaba entrando: solo el último paso
necesita un token vigente. Un cuerpo grande (un `land` con `content`) que tarde más que la vida del token no entra: sube el
contenido con `blob_put`. La CLI ya lo hace: en el `land` de una copia clonada solo viajan dentro los archivos de hasta 64 KiB, y
1 MiB entre todos; el resto va antes por `blob_put` en trozos de 2 MiB. Tampoco entra lo que el servidor tarde en comprobar más de lo que le queda al token.

### Topes dentro del token

Dos reclamaciones opcionales, enteros, que el emisor pone para acotar a una identidad; `jigd` no sabe por qué. `max_changes_per_hour`: los cambios que ese `sub` puede meter en un proyecto en una hora (se cuentan por `sub` y proyecto, sumando sus troncos, en la memoria del servidor: un reinicio empieza la hora de nuevo). `max_files_per_change`: los archivos de cada cambio (un renombrado cuenta dos). Se hacen cumplir en `land`, `graft`, `revert`, `git_push` y `git_bundle_apply` sobre un proyecto que existe (cada confirmación es un cambio; si no caben todas en la hora no entra ninguna; con una confirmación de demasiados archivos, `git_bundle_apply` no mete ninguna y `git_push` deja entradas las anteriores). Crear un proyecto nuevo (importar o `git_bundle_apply` con `new`) no cuenta. Un cambio retenido para una persona cuenta al retenerse, no al aprobarse. Lo que se niega o no entra no cuenta. La negativa es `QuotaExceeded` con `details` `{reason: "identity_limit", limit: "max_changes_per_hour"|"max_files_per_change", max, count, retry_after_s?}` (`retry_after_s` solo con el tope por hora). Una reclamación de estas que no es un entero invalida el token. Cualquier otra reclamación desconocida no concede ni acota nada.

### Rutas dentro del token

La reclamación `paths` (opcional, lista de patrones como los de `[[approval.zones]]`) acota las rutas que ese token puede cambiar en cualquier tronco; `!patrón` deja rutas fuera. Sin ella no hay límite; una lista vacía no deja entrar nada; una que no es una lista de textos, o con un patrón mal escrito, invalida el token (`401`). Con varios patrones, una ruta vale si casa alguno de los que conceden (o no hay ninguno que conceda) y ninguno de los `!`. Cuenta todo lo que el cambio añade, edita o borra (un renombrado, las dos rutas). Se comprueba donde un registro entra en el tronco, así que vale para `land`, `graft`, `revert`, `approve`, `git_push`, `git_bundle_apply` y `history_apply`; `resolve` y `reapply` solo cambian una carpeta y se comprueban al entrar. La negativa es `Forbidden` con `details: {reason: "path_scope", count, paths?}`: `paths` (hasta 20) solo para un token que puede leer el proyecto. El socket local no tiene este límite. El servidor anuncia `token_paths` en `ping`: quien emite tokens solo pone `paths` a un servidor que la anuncie.

### Límites a la vez

Los totales son `[net] max_in_flight` (128) y `max_sse_streams` (64, y nunca más de la mitad de `max_connections`). El reparto:

```toml
[net.limits]
per_identity_requests = 32   # por persona (ver abajo); por defecto max_in_flight / 4
per_identity_streams = 16    # por defecto max_sse_streams / 4
reserve_requests = 32        # lo mínimo que les queda a las identidades sin excepción; por defecto 1/4
reserve_streams = 16
per_ip_public = 16           # peticiones sin token a la vez por dirección (IPv6: por /64)
per_ip_requests = 80         # con token y sin excepción, a la vez por dirección; por defecto la mitad de lo compartido
per_ip_streams = 64
per_ip_connections = 64      # conexiones abiertas por dirección; por defecto max_connections / 4 (mínimo 16)
per_org_requests = 64        # de toda una organización a la vez; por defecto la mitad de lo compartido
per_org_streams = 32
read_units_per_min = 6000    # unidades de lecturas costosas por persona y minuto
projects_per_identity = 20   # proyectos propios de una identidad sin all:admin
projects_quota_gb = 200      # suma de las cuotas de esos proyectos
projects_per_org = 50        # proyectos de todas las identidades de una organización
projects_per_org_quota_gb = 500
projects_total = 500         # proyectos de todo el servidor
projects_total_quota_gb = 2000
jobs_waiting_per_identity = 200   # tareas esperando de una identidad en un proyecto
jobs_waiting_per_project = 500
jobs_waiting_total = 5000
jobs_waiting_bytes_total = 67108864   # `env` y buzón de las que esperan
copies = 4                   # `project_copy` a la vez en todo el servidor
copies_per_identity = 1      # por persona
copy_wait_s = 5              # cuánto espera sitio antes de `Busy`; como mucho 60
copy_reads_per_identity = 2  # lecturas de una copia (`clone`, `trunk_*`) a la vez por persona; por defecto, la mitad de los turnos
per_ip_outsider_reads = 16   # proyectos públicos leídos sin alcance, a la vez por dirección
per_ip_outsider_units = 8000 # y unidades por minuto entre todos ellos

[[net.limits.identity]]      # una excepción, con sus propios huecos
issuer = "https://jigd.ejemplo.com"   # el `iss` de un [auth.issuers.*]
client_id = "mi-servicio"
sub = "servicio"
requests = 96                # por defecto, per_identity_requests
streams = 1024
copies = 3                   # cuando su token no nombra a ninguna persona; por defecto, y como mucho, `copies` - 1
dpop_proofs = 100000         # pruebas DPoP vivas a la vez; sin ella, el tope común por persona
```

- Una excepción se reconoce solo por `iss`, `client_id` y `sub` del token ya validado, los tres. No tiene presupuesto de
  lecturas ni tope por organización de peticiones y flujos salvo que su entrada los diga (`read_units_per_min`,
  `per_org_requests`, `per_org_streams`). Sin `projects_per_identity` o `projects_quota_gb` propios rigen los de
  `[net.limits]`; los topes de organización y de servidor rigen también para ella.
- Lecturas costosas, en unidades: `diff` de un rango o `all` 60, de un `@N` 3; `blame` 8; `why` 4; `search` y `stats` 10;
  `log` con `text` 20 y con otros filtros 10; `cat` con `inline` u `offset` 4; `trunk_records`, `trunk_tree`,
  `trunk_blobs` y `trunk_history` 4. Además 1 por cada 64 KiB de respuesta (en `cat`, del archivo leído) y en `diff` al menos 1 por cada 20
  archivos.
- `health` avisa cuando una identidad pasa del 80 % de sus proyectos o de su cuota y ninguna entrada se lo sube, y cuando un
  servidor `host_only` no tiene ninguna entrada.
  Para saber si una entrada lo sube usa la misma coincidencia que la excepción (`iss`, `client_id` y `sub`); de los
  proyectos que no guardan el `client_id` del dueño dice «entrada sin comprobar».
- `health` avisa también de una entrada con la que ninguna petición ha coincidido desde el arranque mientras llegaban
  otras de su mismo `sub` con otro `client_id` o emisor, con el campo distinto y el valor visto.
- La operación `health` por la red pide `all:admin`; por el socket local no cambia.
- `per_ip_connections` no cuenta las conexiones de `trusted_proxies`; los topes por dirección de cada petición se aplican
  a la que el proxy reenvía. Detrás de un proxy, **el proxy tiene que limitar él las conexiones** de cada cliente; y un
  proxy que falte en `trusted_proxies` mete a todos los clientes en un solo cupo: el de su dirección.
- `project_copy` empieza con la cuota de un proyecto nuevo, o con la del origen si es mayor. Un diario de proyecto solo
  anota el acceso (`access`, `derivative_created`) de quien puede escribir en ese proyecto.
- Lo que una identidad tiene se cuenta por la URL del emisor (`iss`) y `sub`, no por la etiqueta del emisor, igual que
  los presupuestos de ritmo, plazas y lecturas. Contar y apartar el sitio se hace a la vez: creaciones y copias
  simultáneas no pasan del tope.
- Los topes de proyectos rigen para lo que se hace por red sin `all:admin`: por identidad (`details.reason =
  "projects_per_identity"`), por la organización verificada del token (`responsible`, sea `org` o `person`;
  `"projects_per_org"`) y por el servidor entero (`"projects_total"`). Los bytes son la suma de las cuotas más lo que
  ocupan las copias de proyectos borrados (`backups-before-delete`) mientras se guardan. Un proyecto sin emisor anotado
  (hecho en la máquina, o de antes de anotarlo) cuenta solo para el total del servidor, porque un `sub` suelto no dice de
  quién es; uno sin cuota cuenta como proyecto y no en los bytes. `project_copy` aparta su sitio antes de copiar.
- `projects_total_quota_gb` es además la última defensa del disco y rige también para `all:admin` (`QuotaExceeded`,
  `details.reason = "projects_total"`), pero para él solo cuenta lo que ocupan de verdad en disco los proyectos y las copias
  de borrados, nunca la suma de cuotas: ni al crear o copiar ni cuando entra contenido. Para los demás, al crear
  (`import`, `git_import`, `project_create`, `project_copy`, un bundle con `new`) sigue contando además la suma de cuotas
  más esas copias. Por red no entra contenido (`import`, `git_import`, `git_push`, `project_create`, `project_copy`,
  `land`, `blob_put`, `git_bundle_put`, `git_bundle_apply`), sea quien sea, cuando lo ocupado de verdad pasa del tope. De un
  push o una importación no se sabe el tamaño de antemano: entra el que lo pasa y se niega el siguiente. Un `land` que
  solo borra entra. El socket local no lo mira.
- `all:admin` queda fuera de los demás topes de `[net.limits]`, no de los de un proyecto: `quota_bytes` de la petición
  (`import`, `git_import`, `project_create`) y la cuota puesta con `project_quota` (lo que añade un `git_push`, un `land`
  o cualquier otra entrada) le rigen igual (`QuotaExceeded`). Un servicio que reparte topes por persona los pone así.
  No hay un argumento de la petición que limite el número de proyectos.
- `[intake] new_project_quota_mb` sin escribir: por red, 10 GiB; escrito `0`: sin cuota por defecto para nadie, y a una
  identidad con tope de bytes se le rechaza el proyecto sin cuota (`details.reason = "unbounded_project"`).
- `runner_list` por red: sin `all:read`, solo los runners que sirven algún proyecto que el token puede leer, sin el
  trabajo de los que no, y `queued` cuenta solo la cola de esos proyectos.
- Un evento del diario pesa como mucho 16 KiB (lo que pasa se corta y lleva `truncated`), cada generación del diario
  16 MiB y una lectura devuelve como mucho 4 MiB. Al cortar un evento quedan sus campos cortos (`folder`, `tx`,
  `agent`…) y se quitan las listas largas. Cada texto de una fila de `presence` se corta a 2 KiB.
- Las credenciales rechazadas, y lo que un anónimo provoca (413, 429), van a `access-denied.log`, como mucho 50 líneas
  por segundo en total y 10 por dirección, con la ruta y el motivo cortados a 256 bytes; las que sobran se resumen en una
  línea `N suppressed`. No rotan `access.log`.
- Lo que un `land` con `dry_run` guarda para comparar no se borra en el momento (un `land` a la vez podría estar
  contando con ello): lo recoge `gc`, pasado su margen de 600 s; lo subido con `blob_put` sigue para el `land` de verdad.
  `blob_put` escribe de uno en uno por proyecto.
- `search` con `reindex: true` pide `admin`. Un servidor `host_only` no lee carpetas de su disco para un cliente de la
  red, salvo para quien administra el servidor (`all:admin` o `all:*`): `import` y `git_import` de una ruta dentro de
  `[intake] import_roots`. Los demás reciben `Unsupported`, `details.reason = "no_server_folders"`, en `import`, y
  `Forbidden`, `details.reason = "import_root"`, en `git_import`.
- Los errores que salen por la red se limpian de rutas del servidor y de valores de su entorno: es solo una comodidad,
  no una protección.
- Sus huecos son suyos: no usa los de los demás ni nadie usa los suyos. Las demás identidades comparten
  `max(total - suma de excepciones, reserva)`, así que una excepción mayor que el total sube el total.
- De lo compartido, las lecturas (clase `read`) ocupan como mucho 3/4: queda sitio para escribir.
- Un flujo SSE abierto no cuenta como petición en curso; va en su contador.
- Con excepciones, todos los flujos (propios y compartidos) deben caber en `max_connections / 2`; si no, `jigd` no arranca.
- `per_identity_*` cuenta por **persona**: el `human` del token o, si no lo trae, el `responsible`; el `sub` solo si no hay
  ninguno. Los veinte agentes de una cuenta comparten un tope. (Las excepciones van por `iss`, `client_id` y `sub`.)
- **Copias (`project_copy`):** por el socket local solo rige el total (`copies`): allí todos los agentes son el mismo
  usuario del sistema y un tope por identidad haría que se rechazaran entre sí (sin `[net]` rige el valor por defecto).
  Por red rigen los dos, y la copia cuenta contra la misma persona que `per_identity_*`. Un `copies` o
  `copies_per_identity` de 0 impide arrancar. Quienes esperan entran por orden de llegada (saltando a quien aún no tiene
  sitio). Una `gc` del origen pasa antes que las copias nuevas: esperan a que termine de entrar y, si no llega a tiempo,
  `Busy` (`reason: "copies"`). Una copia empezada **no tiene plazo** y **no se cancela** si el cliente se desconecta (tampoco
  una que esperaba sitio): sigue y ocupa su sitio hasta acabar, así que antes de reintentar conviene mirar si el nombre ya
  existe. Además del `Busy` de estos topes, `project_copy` por red puede responder `429 TooBusy` (`reason: "requests"` o
  `"identity_requests"`, los topes generales de peticiones): el cliente web debe esperar `Retry-After` también ahí,
  alargando la espera, y **limitar el número de reintentos**. Un servicio que actúa por
  otros (una web) debe firmar el token con el `human` de esa persona: así cada persona tiene su tope. Con su propio `sub` y
  sin `human` ni `responsible`, todo el servicio es **una** identidad, con el `copies` de su excepción, y **los límites por
  persona le tocan al servicio**: `jigd` no sabe para quién copia. El `agent` o `human` del cuerpo no cuentan.
- **Reparto:** nadie toma un hueco compartido si ya tiene tantos como quedan libres. Cuanto más lleno, menos puede tomar
  cada uno, y quien no tiene ninguno entra mientras quede uno: unas pocas cuentas no dejan fuera a la siguiente. Vale
  para peticiones, lecturas y flujos. No hay cola: se rechaza y el cliente reintenta.
- `per_ip_public` solo cuenta las peticiones sin token, que tienen además su propio total (`max_in_flight / 4`).
  `per_ip_requests` y `per_ip_streams` cuentan las que traen token y no son de una excepción. Una conexión desde una
  dirección de `trusted_proxies` **sin** `X-Forwarded-For` es un servicio al lado de `jigd` que lleva tokens de muchos:
  no se cuenta por dirección (sí por persona).
- `per_org_*` cuenta juntas las personas cuyo token trae `responsible_kind = "org"` con el mismo `responsible`.
- Las lecturas costosas (`diff`, `why`, `blame`, `cat` con contenido, `log` con `text`, `search`) gastan unidades del
  presupuesto de la persona según la operación y lo que pesa la respuesta. Sin saldo: `429`, `code: "Busy"`,
  `details.reason = "read_budget"`. Una identidad con excepción solo gasta si su entrada dice `read_units_per_min`.
- Al llegar a un tope: `429`, `code: "TooBusy"`, `Retry-After` en segundos y `details {reason, retry_after_s}`; `reason` es
  `identity_requests`, `identity_streams`, `org_requests`, `org_streams`, `requests`, `streams`, `reads` o `ip`. Por encima de `max_connections` la
  conexión se cierra sin respuesta.
- Un hueco de petición se libera cuando termina el trabajo, no cuando el cliente se va: cancelar o cerrar la conexión no
  lo devuelve antes. La excepción es la espera de `events` (con `wait_ms` o por SSE): solo espera, así que se corta al irse
  el cliente y el hueco queda libre enseguida.
- Las pruebas DPoP usadas se recuerdan mientras su `iat` siga en la ventana y ninguna viva se olvida. Toda prueba
  que pasa la verificación queda usada, aunque después se rechace la petición (403, 400, 429 de otro tope); la única que
  no se puede recordar es la rechazada por falta de sitio aquí. Se cuentan por
  persona (la misma que en `per_identity_*`, sea cual sea su clave): hasta 25 000 cada una mientras haya menos de 500 000
  en total; desde ahí, hasta su parte (500 000 entre las personas que tienen alguna, nunca menos de 500); desde 1 000 000,
  ese mínimo se encoge según se llena, así que se rechaza antes a quien más tiene. Una misma dirección (IPv4, o /64 de
  IPv6; la que escribió un proxy de `trusted_proxies`, nunca la del proxy mismo) tiene hasta 50 000 entre todas sus
  personas. Los clientes (`iss` y `client_id`) de `[[net.limits.identity]]`, como la web, llevan las pruebas de muchos:
  no tienen parte ni dirección (sí los 25 000 por persona), y las últimas 100 000 plazas son solo suyas.
- En 1 500 000 (`[net] max_dpop_proofs`; las otras cifras son su tercio, sus dos tercios y, la reserva, su quinceavo) no
  entra ninguna. Quien pasa de un tope recibe `429 TooBusy` (`reason: "dpop_proofs"`) y no un `401`: su token es bueno.
  El registro de accesos anota esos rechazos como mucho una vez por minuto.
- El olvido avanza con el reloj monótono; cada petición puede adelantarlo como mucho 2 s más que él. Ese margen es por
  petición, no en total: tras un paso menor que la vida de una prueba (ventana + 2 s), las siguientes peticiones lo van
  siguiendo hasta alcanzarlo.
- **Saltos del reloj.** Si el de pared y el monótono discrepan más que eso (un reloj puesto mal o corregido, o una
  suspensión), jigd lo anota una vez en su registro y olvida lo que ya no necesita. Hacia delante, rechaza las pruebas
  con `iat` anterior a ese momento. Hacia atrás, rechaza además las del minuto siguiente (`iat` anterior a ahora +
  ventana + 1), porque pudo olvidar alguna que aún valdría: durante ese minuto las peticiones con DPoP reciben `401`.
  El cliente web reintenta una vez, así que dice que no alcanza jig hasta un minuto; se acepta. `jig health` avisa, con
  el motivo, mientras dura y diez minutos más. Los ajustes y pasos normales de NTP no llegan a esto. Con un retroceso de
  más de unos dos minutos, una prueba ya olvidada y con token aún vigente podría volver a entrar al alcanzar su hora.
- **Lo que no garantiza:** quien usa poco entra mientras haya sitio, pero muchas cuentas de acuerdo, desde muchas
  direcciones (unas 30 o más) y firmando miles de peticiones por segundo, pueden llenar la memoria, y entonces tampoco entra
  quien no ha usado nada (salvo por un cliente de la lista).
- **Memoria**, sea cual sea la longitud de los nombres. Para dimensionar `max_dpop_proofs`, medido en el peor caso
  (cada prueba de una persona y una dirección distintas, la memoria en su máximo y pruebas caducando y entrando sin
  parar): cada 100 000 pruebas vivas ocupan unos 22 MB, y hasta 28 MB de pico según el tamaño. Con el máximo por
  defecto, 290 MB y un pico de unos 330 MB; con 400 000, 84 MB de pico.

### Lectura sin cuenta (P11)

Una petición sin `Authorization` ni `DPoP` es una lectura anónima. `[net] public_reads = false` apaga en todo el servidor las lecturas de quien está fuera de un proyecto (por defecto `true`): las anónimas responden el `401` de un proyecto privado y las de un token sin permiso sobre él, su `403`, y `projects` no le nombra los públicos; los miembros leen como siempre. Solo puede leer proyectos que un administrador declaró públicos (`project_access`), con una lista cerrada de operaciones, nunca una clase: `projects`, `show`, `tree`, `derivatives`, `log`, `cat`, `diff`, `why`, `blame`, `trunk_tree`, `trunk_records`, `trunk_blobs`, `trunk_history`. Todo lo demás (carpetas, tablero, aprobaciones, notas de revisión, eventos, `search`, `project_info`, cualquier operación que cambie estado o administre) da `401` como si faltara el token. Un proyecto que no es público o no existe también da ese mismo `401`: el anónimo no averigua cuáles existen. Un argumento `folder` o `snapshot` siempre da `401` (el borrador de una carpeta nunca es público). Una petición con un token malo no es anónima: se rechaza como antes.

**Solo el tronco principal es público.** Quien está fuera (anónimo o token sin permiso) que nombra otro tronco (`trunk`, `v1@12`, un `diff` entre troncos o `proyecto~v1`) recibe la misma respuesta que ante un proyecto que no existe. Los nombres de otros troncos (`born_from`, `grafted_from`, `grafted_to`, `graft`) no se le dan.

**Historia de una ruta privada.** A cada cambio se le aplican a la vez las reglas `[export] private` de la punta del principal y las de su propio `jig.toml`: lo que se hizo mientras una ruta era privada no aparece en `log`, `why`, `blame`, `show` ni `diff`, aunque la ruta sea pública hoy. `log` con `path` examina como mucho 20000 cambios y, si llega al tope, responde `truncated: true`.

**Clonar sin sesión y entrar después.** La copia hecha sin sesión (o sin permiso) no tiene los archivos privados. Tras `jig login` llegan con el siguiente cambio que entre en el tronco; clonar de nuevo los trae al momento.

**`jig.toml` de un proyecto público es público**, entero, como un fichero de workflow en GitHub: comandos, zonas y reglas incluidas. No pongas secretos en él. Para ocultarlo, añade `"jig.toml"` a `[export] private` (también queda fuera de las exportaciones); `jig clone` funciona sin él.

**Coste y registro.** Un token sin permiso paga además las copias `trunk_*` por el tamaño de la respuesta, como un anónimo. Nada suyo va a `access.log`: sus lecturas correctas no se anotan, y lo demás (`404`, `400`, `413`, `429`) va al registro de rechazos, como mucho una línea por minuto e identidad. De un cuerpo anónimo o sin permiso se descartan `caller`, `person`, `runner` y `revoker`.

Las respuestas anónimas quitan, en cualquier parte, las claves `folder`, `folders`, `parent_folder`, `post_notes`, `approvals`, `approved_by`, `approval`, `merged_by`, `created_by`, `by`, `origin`, `blob`, `resolver`, `repair` y `concerns`; de `server_saw` solo dejan `reverted_by`, `batch_size` y `batch_id` (ni órdenes, recibos, avisos ni verde); de un agente `sesión/subagente/…` solo dicen la sesión; de `responsible` solo dejan `display` (en `trunk_records` el `id` va como `"oculto"`); `show` y `markers` añaden `public_view: true`, con lo que `jig show` y `jig mark` escriben «(oculto)» donde falta un dato; `projects` trae solo los públicos (sin ninguno público responde `401`, como sin token) y `derivatives` solo los públicos, sin `origin`. Las lecturas de un `@N` fijo llevan `ETag` y `Cache-Control: public, immutable` (una caché compartida puede guardarlas).

Las `trunk_*` son lo que descarga una copia del tronco. En `trunk_records` los registros van en bytes, así que el servidor les quita antes de paginar la carpeta, el árbol de agentes (`origin` y lo que sigue a la primera `/` del agente) y, de lo que observó, todo menos el lote (quién aprobó o entró el cambio y cómo se verificó). Ejemplo sin cuenta:

```
POST /v1/trunk_tree
{"id": "1", "op": "trunk_tree", "args": {"project": "demo"}}
→ 200 {"id": "1", "ok": true, "result": {"tx": 7, "tip": 7, "manifest": "<hash>", "data": "<base64>", "next": null}}
```

Las `trunk_*` anónimas gastan además, por dirección (IPv6: /64), el presupuesto de lecturas costosas `[net.limits] read_units_per_min` (6000): sus unidades más 1 por cada 64 KiB de respuesta (`429`, `details.reason = "read_budget"`). Las conexiones abiertas de una dirección las topa `per_ip_connections`, y sus peticiones a la vez, `per_ip_public`.

**Rutas privadas.** Las rutas de `[export] private` (las del `jig.toml` de la punta del principal y las del `@N` que se lee) no existen para quien lee sin alcance, con token o sin él: `tree`, `cat`, `diff`, `blame`, `why`, `log` con `path` y las `trunk_*` responden como con una ruta que no está. Los registros que las tocan las omiten (no hay marcador en su lugar) y cuentan solo lo que queda; el `manifest` de `show`, `trunk_tree` y `trunk_records` es el del árbol sin ellas, así que una copia cuadra. `search` no está entre las lecturas públicas. Un proyecto con rutas privadas no marca sus respuestas como `immutable`; lo que una caché guardó antes de marcar una ruta como privada sigue ahí. El propio `jig.toml`, con sus patrones, se lee como cualquier archivo salvo que se liste a sí mismo.

**Publicar el proyecto entero.** `[net] public_reads_include_private = true` (por defecto `false`) **publica las rutas privadas de los proyectos públicos**: a quien lee sin alcance, anónimo o con token, no se le oculta ninguna ruta de `[export] private`, ni en el árbol ni en los contenidos, diffs, historial, registros o blobs, también por `jig clone` y por las lecturas de solo lectura; su copia de los archivos es la de un miembro, pero exportar Git desde ese clon no está disponible: el Git se produce en el servidor, siguiendo `[export] private`. Lo demás que se le recorta (personas, carpetas, aprobaciones, notas de revisión) sigue igual. `[export] private` sigue mandando en `jig export` y en el espejo Git. Es para un servidor donde un proyecto es o entero público o entero privado.

**Filtros y texto libre.** Quien lee sin alcance no filtra `log` por `human`, `responsible` ni un subagente: la respuesta es la de un valor que no coincide con nada. `log` con `text` o `task` cuesta 20 unidades, y ambos se comparan con el texto ya sin direcciones de correo, el mismo que se entrega. El texto libre (motivos, tareas, notas, mensajes de Git) se entrega como está escrito, salvo las direcciones de correo: publicarlo es decisión del proyecto, que no debe poner en él nada que no quiera público.

**Con token y sin alcance.** Un token válido sin alcance sobre un proyecto público hace en él exactamente lo mismo que un anónimo: la misma lista, las mismas respuestas recortadas, el mismo tope de tamaño y las mismas unidades, contadas por persona (`human`, o `responsible`, o `sub`) y no por dirección. Como toda lectura con token, además ocupan un sitio de los de `[net.limits]`. Y se cuentan también por dirección (la de `trusted_proxies`; IPv6, el /64), para que muchas cuentas detrás de una no sumen: `per_ip_outsider_reads` (16) lecturas a la vez, que se suman a las anónimas de esa dirección, y `per_ip_outsider_units` (8000) unidades por minuto entre todas: ocho personas al ritmo máximo de una; clonar 200 MiB son unas 400. Una identidad de `[[net.limits.identity]]` no cuenta por dirección.

**Correos.** A quien lee sin alcance (con token o sin él) se le quitan las direcciones de correo de la historia (`show`, `log`, `why`, `blame`, `markers`, la etiqueta de `diff`, `trunk_records`): autores, confirmadores, motivos, notas y mensajes de Git; los nombres quedan (`Ana <>`). Los contenidos de los archivos no se tocan. Con alcance de lectura sobre el proyecto se ven.

**Turnos de copia.** Las `trunk_*` se atienden por turnos (uno menos que los núcleos, al menos dos). Los lectores sin alcance ocupan como mucho la mitad; el resto queda siempre para quien tiene alcance. Así, quien ha entrado con `jig login` puede clonar un proyecto público ajeno. No da escritura, carpetas ni eventos, y no deja nada en el diario del proyecto (sí en el registro de accesos del servidor). `projects` incluye además los públicos. Un proyecto privado responde igual que uno que no existe: el `403` de siempre.

```
# token con project:otro:read; «demo» es público
POST /v1/cat   {"id": "1", "op": "cat", "args": {"project": "demo", "path": "README.md", "inline": true}}
→ 200
POST /v1/start {"id": "2", "op": "start", "args": {"project": "demo", "task": "t"}}
→ 403 {"error": {"code": "Forbidden", "details": {"reason": "scope", "needed": "project:demo:land"}, ...}}
# «reservado» es privado, «nada» no existe: la misma respuesta, salvo el nombre que pediste
POST /v1/cat   {"id": "3", "op": "cat", "args": {"project": "reservado", "path": "README.md"}}
→ 403 {"error": {"code": "Forbidden", "details": {"reason": "scope", "needed": "project:reservado:read"}, ...}}
```

Límites, en `jigd.toml`:

```toml
[public]
rate_per_min = 1000          # unidades por minuto por dirección
burst = 1000                 # lo más que se puede tener ahorrado
subnet_factor = 4            # el bloque (IPv4 /24, IPv6 /48) gasta hasta 4 veces eso
max_response_bytes = 4194304 # una respuesta más grande da 413
```

Cada lectura gasta unidades: 1 para `projects`, `show`, `tree`, `derivatives`, `cat` sin contenido; 2 `log` (20 con `text` o `task`); 3 `diff`; 4 `why` y `cat` con `inline`; 8 `blame`; 60 `diff` con `all`. Sin saldo: `429` con `Retry-After` y `details.retry_after_s`. La dirección es la del socket, o la que escribió un proxy de `trusted_proxies` («Detrás de un proxy»); en IPv6 cuenta el /64. `access.log` guarda `anonymous: true` y nunca la dirección.

Aún no: el oyente público aparte (`--listen-public`), el espejo git sin cuenta (cuando entre el índice P4.7 se añade su lectura a `scope::anonymous_cost`) y `trunks`/`markers` (P1, P2).

### El cliente `jig` por red

`jig login https://servidor [--ca <pem>]` entra con el flujo de dispositivo (cliente `jig`) y guarda en `~/.jig/remotes/<servidor>/`
la clave DPoP (`dpop.key`), el refresco y el token, todos 0600. Después `jig --server https://servidor <comando> --project <p>`, o
`JIG_REMOTE=https://servidor` fuera de una carpeta de jig, envía las mismas operaciones y el mismo JSON por HTTPS. Sin respuesta, o
con `429`, repite con el mismo `id` (seis intentos). `JIG_TOKEN_FILE` usa un token emitido de otra forma (ligado a `dpop.key`) y
`JIG_CA_FILE` confía en una autoridad propia. `child` no va con `--server`, y `start` pide antes `jig clone`.

`jig clone https://servidor/proyecto` (o una ruta más larga: «Descubrimiento de proyecto») deja una copia en `~/.jig/remotes/<servidor>/`, que es el hogar de ese servidor: su almacén,
sus carpetas (`work/`) y un `jigd` propio que `jig` arranca cuando hace falta y que se apaga tras 900 s sin nadie
(`jigd --idle-exit <segundos>`). Nada de esto toca los proyectos locales, aunque se llamen igual. Después:
`jig --server https://servidor --project proyecto start "tarea"`, y dentro de la carpeta `jig sync`, `jig land`, `jig release`
como siempre. El tronco manda en el servidor: `land` envía el cambio con su base (`base: "@N"`), guarda antes la petición en
`.jig/pending.json` y, si la respuesta se pierde, la repite con el mismo `id`, así que no entra dos veces. Un choque queda
marcado en la carpeta (`jig resolve`). Si el servidor deja de admitir a la máquina, no se envía nada, lo dice y el trabajo se
queda en la carpeta.

### Descubrimiento de proyecto

#### Clonar sin cuenta

Sin `session.json` en `~/.jig/remotes/<servidor>/` (y sin `JIG_TOKEN_FILE`), `jig clone` y el `jigd` de la copia piden sin
`Authorization` ni `DPoP`, y no crean claves. Solo mandan `trunk_tree`, `trunk_records`, `trunk_blobs`, `log`, `show`,
`diff`, `cat`, `tree`, `blame` y `why`; el servidor las acepta solo para proyectos públicos. `land` se niega en la propia
máquina, antes de foto y pruebas, con `Forbidden` (`details.reason` = `access`): «este clon es de solo lectura; para
proponer cambios inicia sesión: `jig login <servidor>`». La sesión se mira en cada petición: tras `jig login`, la misma
copia escribe.

- `401` o `403`: privado, inexistente, borrado o servidor sin lecturas anónimas (también la respuesta no JSON de un proxy).
  El servidor no los distingue, y el aviso nombra los casos. No se borra nada del equipo.
- `429`: no se reintenta antes de `details.retry_after_s`. `clone` y `sync` esperan ese tiempo mientras quepa en cinco
  minutos; las lecturas de historia responden enseguida con los segundos.

`jig clone https://servidor/<ruta>` con un solo tramo toma ese tramo como nombre del proyecto. Con más de uno, `jig` no
interpreta la ruta: la pregunta al servidor, con la sesión de `jig login` de ese origen.

```
GET https://servidor/<ruta>/.well-known/jig-project
Authorization: DPoP <token>
DPoP: <prueba con htm = GET y htu = esa URL>

200 {"server": "https://servidor", "project": "ana.app"}
```

- `server` debe tener el mismo origen (esquema, host y puerto; `:443` es el de por omisión) que la URL de `clone`, sin ruta.
  Si no, `jig` lo rechaza y no envía nada allí.
- `project` debe ser un nombre de proyecto válido. Desde ahí todo (`start`, `sync`, `land`…) usa ese nombre.
- `404`: `jig` dice «no existe o no tienes acceso», sin distinguir, y sugiere `jig login <origen>`. El servidor debe dar `404`
  para los dos casos. `401`: pide `jig login <origen>`.
- No se siguen redirecciones ni se repite la petición.

`jigd` no sirve esta ruta: la sirve quien publique rutas propias delante de él, que valida el token igual que `jigd`.

### Eventos por SSE

`GET /v1/events?project=<p>&trunk=<t>&types=a,b&after=<id>` (`trunk` opcional: el diario de ese tronco), con `Last-Event-ID` (el estándar de `EventSource`) que manda sobre `after`.
Cada evento del diario P4.1 es `id: <seq>.<época>`, `event: <type>`, `data: <objeto del evento>`; sin cursor empieza desde ahora. Reconectar
con `Last-Event-ID` continúa sin perder ni repetir (los filtrados por `types` avanzan el cursor). Latido `: keepalive` cada
`sse_keepalive_s`; `Cache-Control: no-store` y `X-Accel-Buffering: no`. Al caducar el token el flujo envía `event: reauth` y se
cierra; el cliente reconecta con un token nuevo y su último `id`. Un cursor perdido da `event: error` con `code: Gone` y
`details.resync_from`. Hace falta `read` sobre el proyecto. No hay WebSocket. Un token revocado cierra el flujo con
`event: reauth`, `data: {reason: "token_revoked"}`, también sin eventos que enviar (en medio segundo). El `id` de sus tramas
es `<seq>.<época>`; con la época de otro diario llega `event: reset` (`reason: "diary_replaced"`, con `head`) y sigue desde
`head`. Un `Last-Event-ID` (o `after=`) que no tenga esa forma (un número solo, un `v3.` del flujo de todos) recibe `400`
(`details: {reason: "cursor_unusable"}`). Si el proyecto se borra, `event: reset` (`reason: "project_gone"`) y el
flujo se cierra. De un `access` de `project_copy` no se dice quién (`sub`, `human`, `act`).

### Avisos de cambios nuevos

No hace falta ninguna conexión abierta para enterarse de un cambio.

**Quién se entera.** La cabecera, `GET /v1/tip` y el flujo de todos usan la misma comprobación que `GET /v1/events` de un
proyecto: `read` (o `events`) sobre ese proyecto. Que un proyecto sea público no basta. De lo que no se puede leer no se
dice nada: ni el nombre, ni un número, ni si existe.

**La punta en cada respuesta.** Toda respuesta autenticada de `POST /v1/<op>` que trata de un proyecto que pasa esa
comprobación lleva `Jig-Tip: <proyecto> <tronco> @N` (también la apertura del flujo SSE de un proyecto y `GET /v1/tip`).
Las respuestas anónimas no la llevan.

**`GET /v1/tip?project=<p>&trunk=<t>&since=<N>`** (`Authorization` y `DPoP` como en `/v1`: cada prueba sirve una
vez). `403` sin la comprobación de arriba, igual exista o no el proyecto; con `since` hace falta además `log`. `400` con un `since` que no
es un número; `500` si el tronco no se puede leer (nunca una lista vacía); `404` si no
existe (o se está borrando) para quien sí podría leerlo. Cuenta entre las peticiones y las lecturas de la persona y entre
las peticiones de su dirección (`429`, `TooBusy`, con `Retry-After`).
Responde `{ok, result: {project, trunk, tip}}` con `ETag: "tip-<N>"`; con `If-None-Match` igual responde `304` sin cuerpo.
Con `since` añade `changes: [{tx, agent, human, motive, paths, files}]` (los posteriores a `since`, del más viejo al más
nuevo; como mucho 200 cambios y 200 rutas por cambio) y `truncated`; esa forma no lleva `ETag`. No genera evento `access`.

**jig: el aviso.** En una copia (`jig clone`) o con `--server`, jig guarda la punta recibida en
`~/.jig/remotes/<servidor>/tips/` y, al terminar una orden, avisa una vez por punta y por carpeta (por la salida de error):
«Hay 3 cambios nuevos en el tronco (@41 a @43, de ana y un agente); 1 toca archivos tuyos. `jig sync` los trae.» Si hace
más de 3 minutos que nadie preguntó, antes hace la consulta condicional. Con `--json` y tras `start` no avisa.

**jig: el kit del agente.** El hook `PreToolUse` no toca la red: si toca consultar, lanza aparte `jig tip-refresh <carpeta>`,
y el aviso que este deja sale como contexto en la siguiente llamada a la herramienta.

**jig: `jig watch`.** Solo mientras corre, mantiene `GET /v1/events?project=<p>&types=land_entered` y escribe una línea por
cambio (`--json`: el evento). Con `event: reset` dice qué pasó y vuelve a conectar sin cursor (lo que entrara entretanto se
ve con `jig log`); lo mismo, sin mensaje de `reset`, con un `400` a su cursor. En un proyecto de esta misma máquina usa `events` con `wait_ms`.

#### Un flujo para todos los proyectos

`GET /v1/events?all=1[&types=a,b][&after=<cursor>]` (`Authorization` y `DPoP`; la ruta firmada es `/v1/events`). Trae los
diarios, de todos sus troncos, de los proyectos que el token puede leer (la comprobación de arriba, proyecto a proyecto);
no hace falta `all:read`. Un token sin lectura de ningún proyecto recibe `403`
(`details: {reason: "scope", needed: "project:<nombre>:read"}`).

**Eventos.** Cada uno es el objeto de siempre, con `project`, `trunk` y su `seq`, en `event: <type>` y `data:`. Un
`derivative_created` cuya copia el token no puede leer llega sin `derived` ni `by` (también en el flujo de un proyecto y en
la operación `events` por red).

**El `id`** de cada trama es el cursor, `v3.<hex>`: menos de 20 bytes haya los proyectos que haya, y opaco para el cliente,
que lo devuelve en `Last-Event-ID` (o en `after=`; si van los dos, manda la cabecera). Dice hasta dónde se ha entregado en
el orden común de todos los diarios, y los eventos salen en ese orden. Sin cursor empieza desde ahora y envía enseguida una
trama solo con `id`; `after=v3` lee desde lo más viejo que se conserva. Las tramas solo con `id` avanzan el cursor (eventos
filtrados por `types`). Un proyecto que el token antes no leía se ve desde el cursor en adelante.

**Cursor que no sirve.** `400` `InvalidArgument` con `details.reason: "cursor_unusable"` (mal escrito, o de una versión
anterior): empezar sin cursor y volver a leer el estado. Un `431` en esta ruta lo da la capa HTTP antes de llegar a jig, sin
cuerpo de jig: el cliente lo trata igual.

**Nada perdido, o dicho.** Mientras no llegue `reset` no falta nada de lo que el token puede leer (un evento puede
repetirse al reconectar: se reconoce por `project`, `trunk` y `seq`). Lo que no se puede repetir llega como `event: reset`
(aunque `types` no lo nombre), con `data: {type: "reset", reason, project?, trunk?, head?}`; el cliente vuelve a leer el
estado de ese proyecto (sin `project`, el de todos) y el flujo sigue:

| `reason` | Qué pasó |
|---|---|
| `cursor_expired` | Lo que sigue al cursor ya no se conserva entero (entre 25.000 y 50.000 eventos por diario), o hubo más borrados de los que se recuerdan (sin `project`). |
| `cursor_ahead` | El cursor es posterior a todo lo de este servidor (sin `project`); sigue desde ahora. |
| `diary_replaced` | El diario apareció al arrancar con el final dañado o acabando antes de lo ya entregado (un corte de luz). |
| `diary_new` | El diario empezó después del cursor: un proyecto nuevo, o creado de nuevo. Sus eventos vienen detrás. |
| `project_gone` | El proyecto se borró después del cursor. |

El diario está en disco: un reinicio no corta nada por sí mismo.

**Acceso.** Se vuelve a mirar antes de cada trama. Un proyecto borrado deja de enviar en cuanto empieza el borrado. Los
alcances de un token no cambian: para quitar uno se revoca el token. Con el token revocado (`revoked_file`, releído en el
momento) o caducado llega `event: reauth` con `data: {reason: "token_revoked" | "token_expired"}` y el flujo se cierra, también
sin eventos que enviar (en medio segundo). Lo que ya se escribió en la conexión no se recoge.

Quien abre el flujo queda en el diario de cada proyecto que cubre: un evento `access` con `op: "events"` y `all: true`, como
mucho uno cada 10 minutos por persona (la identidad, si no hay persona detrás) y proyecto.

**Límites.** Cada persona intenta abrir como mucho 60 flujos de eventos por minuto y cada dirección 240 (`429`, `TooBusy`,
`details.reason: "stream_rate"`; vale también para el flujo de un proyecto). Cuenta como un flujo de la persona (`per_identity_streams`), de la dirección (`per_ip_streams`) y del total
(`max_sse_streams`), o de las plazas de su excepción; `429` `TooBusy` con `Retry-After`. El sitio se libera al irse el
cliente. Latido, `retry` y cabeceras, como en el flujo de un proyecto.

### Auditoría

Cada petición que llega a la capa de red deja una línea en `<hogar>/access.log` (solo añadir, modo 0600, rota a 64 MiB):
`{time_unix_ms, sub, human, issuer, jti, client_id, act, op, project, folder, result, status[, reason][, stream]}`; las
rechazadas por autenticación llevan además el motivo. Si hay proyecto y persona identificada, también el evento `access
{sub, human, op, project, tronco, result, act, time}` en el diario de P4.1 (salvo las lecturas `events` por POST, para que leer no
genere eventos que despierten la siguiente lectura; la apertura de un flujo SSE sí queda). Nunca se escribe un token ni una prueba.

### Aún no

Operaciones remotas de carpeta de trabajo (el agente edita en el servidor); JSON por líneas
sobre TLS (3.1.2 de P5); `DPoP-Nonce`; compresión de respuestas (`Content-Encoding`); el gancho `[auth] authorize`; `approvers = "any"`
por proyecto; `paths` por token.

## Un servidor que solo aloja no guarda copias de trabajo

Con `[server] host_only = true`, **por red** `jigd` no lee ni crea carpetas de trabajo, con cualquier alcance y sin opción
para permitirlo. Responde `422`, `Unsupported`, `details.reason = "no_server_folders"`: «este servidor no guarda copias de
trabajo: usa jig clone y trabaja en tu máquina». Son: toda petición con `folder` o `snapshot`; `start`, `photo`, `sync`,
`resolve`, `release`, `undo`, `photos`, `status`, `split`, `adopt`, `child`, `kit`, `test_result`, `reclaim`,
`authorship`, `reapply`, `repair`; `land` sin `files`; y las que escriben en el disco del servidor fuera del
almacén (`export`, `git_export`, `git_push`). El socket local no cambia. La excepción es quien administra el
servidor (`all:admin` o `all:*`): `import`, `git_import` y `git_push` de una ruta dentro de `[intake] import_roots`,
que solo se lee. `git_push` toma para ello una carpeta propia y la suelta al terminar.

Se pueden usar `land {base, files}`, `blob_*`, `trunk_*`, `revert` y `graft` sin carpeta, y las lecturas. Con `host_only`
estos `land` se hacen enteros en el almacén, sin carpeta ni siquiera temporal, y el lote que los mete tampoco crea la
suya; un `regenerate` que haga falta se rechaza, como siempre en un servidor que no ejecuta comandos.

## Detrás de un proxy

Un proxy HTTPS (Caddy, por ejemplo) puede terminar TLS delante de `jigd` y repartir el mismo origen con el emisor y la web.
Los ejemplos usan `https://jigd.ejemplo.com`.

### Rutas

| Método y ruta | La atiende | Credenciales | Quién la usa |
|---|---|---|---|
| `GET /v1/auth-info` | `jigd` | ninguna | `login`, `runner login` |
| `GET /.well-known/oauth-authorization-server[<ruta del issuer>]` | emisor | ninguna | `login`, `runner login` |
| `POST` a `device_authorization_endpoint` (el de esos metadatos) | emisor | prueba `DPoP`, sin `Authorization`; formulario | `login`, `runner login` |
| `POST` a `token_endpoint` | emisor | prueba `DPoP`, sin `Authorization`; formulario | `login` y cada renovación del token |
| la página `verification_uri` | emisor | la sesión web de la persona | quien aprueba, en el navegador |
| `GET /<ruta>/.well-known/jig-project` | web | `DPoP` | `clone` con más de un tramo |
| `POST /v1/trunk_tree`, `trunk_blobs` | `jigd` | `DPoP` | `clone` (y `sync` si un árbol no cuadra) |
| `POST /v1/trunk_records`, `trunk_blobs` | `jigd` | `DPoP` | `start`, `sync`, y `land` cuando hay un choque o el servidor unió o movió algo del cambio |
| `POST /v1/blob_missing`, `blob_put`, `land` | `jigd` | `DPoP` | `land` |
| `POST /v1/log`, `show`, `diff`, `cat`, `tree`, `blame`, `why` | `jigd` | `DPoP` | la historia, desde una copia |
| `POST /v1/<op>` | `jigd` | `DPoP` | `--server` sin copia: cualquier operación que no sea `start` ni `child` |
| `POST /v1/runner_claim`, `runner_heartbeat`, `job_tree`, `blob_get`, `runner_result` | `jigd` | `DPoP` | `jig runner` |
| `GET /v1/events?…` | `jigd` | `DPoP` | SSE (la web; la CLI usa `POST /v1/events`) |
| `GET /v1/health` | `jigd` | ninguna | vigilancia |
| `POST /v1/<op>` de lectura anónima | `jigd` | ninguna | proyectos públicos (ver «Lectura sin cuenta») |

`release`, `status` y `resolve` de una copia no salen de la máquina. Lo más simple es enviar `/v1/*` entero a `jigd`.

### Cabeceras

- De ida, intactas: `Authorization` (una sola; dos dan 401), `DPoP`, `Content-Type`, `Content-Length`, `If-None-Match`,
  `Last-Event-ID`, `Host`, `Accept`, `User-Agent`. El id de petición va en el cuerpo, no en una cabecera. No se usa `Range`
  (las partes van por `offset` en el JSON).
- De vuelta: `WWW-Authenticate`, `Retry-After`, `ETag`, `Cache-Control`, `Content-Type`, `X-Accel-Buffering`. El proxy no
  guarda en caché lo que no sea `public`.
- `htu` se compara con `public_url` + la ruta (sin consulta), por ejemplo `https://jigd.ejemplo.com/v1/land`; ni `Host` ni
  `X-Forwarded-Proto`/`-Host` cuentan. El proxy no puede reescribir la ruta ni añadirle un prefijo.
- `X-Forwarded-For`: solo se cree si la conexión viene de una dirección de `[net] trusted_proxies` (CIDR), y solo su
  último valor, el que añadió ese proxy; lo que mande el cliente queda antes y no se lee. Desde cualquier otra dirección
  cuenta la de la conexión. `trusted_proxies` exige `behind_proxy = true`; con este y sin lista vale
  `["127.0.0.0/8", "::1/128"]`, y con `listen_http` fuera de 127.0.0.1 la lista es obligatoria. Sirve para los límites por
  dirección de las peticiones sin token; con token no se usa.
- El cliente `jig` habla HTTP/1.1 (no ofrece `h2`) y usa la misma conexión para varias peticiones; no canaliza. Antes de
  reutilizarla mira que el servidor no la haya cerrado y no lo hace pasados 30 s sin peticiones. Cada proceso deja abiertas
  como mucho 2 por servidor entre operaciones y 6 en total, las cierra solo a los 30 s aunque no pida nada más, y solo
  los flujos de eventos abren una aparte. Si una conexión se corta con la petición ya
  en camino, no la reenvía por su cuenta (salvo un `GET`): la repite, con el mismo `id`, el reintento de siempre.

### Cuerpos, tiempos y flujos

- `jigd` admite hasta 4 MiB (4194304 bytes) de cuerpo en toda petición; más es `413`. El proxy no debe poner un tope menor. Una
  parte de `blob_put` lleva 2 MiB, unos 2,7 MiB en base64 más el JSON. `land` lleva como mucho 1 MiB de contenidos dentro y
  nombra el resto por hash. `runner_result` firmado llega hasta 2 MiB.
- Las respuestas pueden pasar de 4 MiB con sesión (sin cuenta, `[public] max_response_bytes`): sin tope en el proxy.
- `jig` espera 60 s por respuesta, más `wait_ms`. `POST /v1/events` espera hasta 30 s y `runner_claim` hasta 25 s. El proxy
  debe esperar la respuesta de `jigd` 90 s o más.
- `GET /v1/events` es un flujo sin fin propio: sin búfer, sin compresión y sin tiempo máximo de respuesta. Manda un latido cada
  `sse_keepalive_s` (15 s) y se cierra al caducar el token (`max_lifetime_s`, 300 s).
- **Plazo por avance.** Una respuesta grande (`git_bundle`) no tiene plazo total: mientras avance, sale. Si en `[net.limits] send_window_s` (60 s) el otro extremo recibe menos de `send_min_kb` (16 KiB), se cierra la conexión; lo mismo vale en el socket local. Cada servidor tiene 8 plazas de trozos de `git_bundle` en envío: sin plaza responde `Busy` (`details.reason = "bundle_busy"`) y `jig` espera y repite; `land`, `sync` y lo demás no usan esas plazas. Un proxy delante no debe cortar antes.
- `jigd` corta a los `request_timeout_s` (30 s) un cuerpo que no termina de llegar, y a los `idle_timeout_s` (60 s) una conexión
  sin peticiones. Si el proxy reutiliza conexiones, que las suelte antes.

### Lo que no se expone

- El socket `jigd.sock`, el hogar de `jigd` (`jigd.toml`, `access.log`, respaldos) y cualquier puerto suyo que no sea el del proxy.
- No hay rutas de administración aparte: todo es `POST /v1/<op>`. `dash` y `remote_clone` nunca se atienden por red. Las de
  clase `admin` (`gc`, `project_delete`, `project_access`, `project_quota`, `export`, `git_export`, `git_push`, `verify_now`,
  `verify_cancel`, `verify_dismiss`, `verify_forget`, `repair`, `reapply`) las protegen los alcances: el emisor no da `admin`
  a agentes, runners ni web. Como la operación va en la ruta (y debe ser la del cuerpo), el proxy puede además negar esas
  rutas al público. Lo que depende de los argumentos (qué proyecto, `child` `list`) solo lo deciden los alcances.
- Los respaldos (`jig backup`) no son una operación de red.

### Configuración

```toml
[net]
listen_http = "127.0.0.1:7080"      # el proxy habla HTTP con jigd; fuera de 127.0.0.1 exige behind_proxy
behind_proxy = true
trusted_proxies = ["127.0.0.1/32", "::1/128"]   # el proxy (Caddy en la misma máquina)
max_connections = 2560              # cada flujo SSE ocupa una conexión
max_in_flight = 256
max_sse_streams = 1152
public_url = "https://jigd.ejemplo.com"   # exacta, sin ruta, sin barra final ni :443
# login_issuer = "principal"        # solo con varios emisores

[auth.issuers.principal]
iss = "https://jigd.ejemplo.com"          # es el issuer que da GET /v1/auth-info
audience = "https://jigd.ejemplo.com"     # el `aud` del token; `jig login` lo pide como `resource`
jwks = "https://jigd.ejemplo.com/<ruta del JWKS>"   # o file://…

[net.limits]                        # ver «Límites a la vez»
per_identity_requests = 32
per_identity_streams = 16
reserve_requests = 32
reserve_streams = 16
per_ip_public = 16
per_ip_requests = 80
per_ip_streams = 64

[[net.limits.identity]]             # la web lee y abre un SSE por proyecto con su identidad de servicio
issuer = "https://jigd.ejemplo.com"
client_id = "mi-servicio"
sub = "servicio"
requests = 96
streams = 1024
```

Con esto las demás identidades comparten 160 peticiones y 128 flujos. `jigd` necesita descriptores para las 2560
conexiones (`LimitNOFILE` en systemd).

Del emisor se espera: los metadatos RFC 8414 con ese mismo `issuer`, flujo de dispositivo con DPoP (clientes `jig` y
`jig-runner`), refresco de un solo uso, tokens `at+jwt` `Ed25519` con `aud`, `cnf.jkt`, `jti`, `client_id`, `scope` y vida de
300 s como mucho, y el descubrimiento de proyecto si publica rutas propias.

## Lo que llega de fuera

- El gancho de Claude Code puede negar una herramienta o completar su entrada, pero no la aprueba: eso es del flujo de permisos.
- `.jig/folder.json` solo elige, con ruta absoluta, entre `~/.jig`, `JIG_HOME` y sus `remotes/<servidor>`; el socket es
  siempre el de ese hogar. Para otro hogar, `JIG_HOME`. `--home` solo admite `~/.jig`, `JIG_HOME` y sus
  `remotes/`, y el cliente no arranca ni usa un `jigd` de otro hogar. Una petición sobre una carpeta lleva `folder_root` (dónde está
  el marcador) y `jigd` la rechaza si la carpeta está en otro sitio.
- Las órdenes de trabajo que se ejecutan en una carpeta llevan además `from_folder`. `jigd` entonces solo escribe en esa
  carpeta, las de sus subagentes y su proyecto, como su agente o un subagente suyo; lo que se lee de fuera sigue `agent_reads`
  de `<hogar>/jigd.toml`, o del archivo de `--net-config` (`"all"`, `"own"` o una lista de proyectos). Un rechazo trae `details.reason` `not_yours` o `not_owner`.
- Dentro de una carpeta, las órdenes de trabajo usan el hogar y el servidor de la carpeta y solo leen archivos de ella.
- Con el servidor de otra máquina, `jig cat` pide el contenido en línea; su respuesta `cat` no se usa como ruta local.
- Todo lo que `jig` escribe en la terminal pasa por un solo punto, que muestra como `\u{..}` los caracteres de control, de
  formato (también reordenado, ancho cero, selectores y etiquetas); los valores de una línea no abren otra. En la prosa (motivos,
  notas, avisos) quedan las uniones entre letras o entre emoji, los selectores tras ellos y las banderas; en órdenes, rutas, nombres y
  huellas, nada. Con `--json` van como escapes de JSON.
- Las razones `access`, `offline`, `login_revoked` y `untrusted_commands` de un error solo las pone este equipo.
  Con `access`, `details.cause` dice cuál de los dos rechazos fue: `unauthenticated` (la sesión no vale) o `scope` (la sesión
  vale pero no llega a eso).
- `jig login` solo muestra una dirección de aprobación del mismo origen que el emisor.
- `remote_clone`, `start`, `sync`, `land` (también el que para en un conflicto, en `error.details`) y `split` de una copia pueden
  traer `client_config: {server, paths, more}`: archivos nuevos o cambiados del árbol (`.envrc`, `.mcp.json`, `.githooks/`,
  `.husky/`, `.pre-commit-config.yaml`, `.gitconfig`, `.vscode/{tasks,settings,launch}.json`, `.devcontainer/`,
  `.cargo/config.toml`, `.claude/`, `.codex/`, `.cursor/`, `.idea/`) que un editor, un agente o una shell pueden ejecutar. Van como
  mucho 50, lo más peligroso primero; `more` dice cuántos faltan y salen en la siguiente respuesta. Es un aviso: no bloquea nada.
