# Resolutores de choques (F3)

Cuando un `jig land` termina en un choque de contenido (dos cambios tocan las mismas líneas), jig puede lanzar un
**resolutor**: un comando externo que corre en una carpeta de paquete y deja los archivos en choque resueltos. jig no
sabe nada de modelos: ejecuta el comando con un entorno limpio y, **sin tomar nada por fe**, acepta lo que deja solo si
no hay marcas de choque, pasa el `check` y pasan las pruebas de los dos cambios. Qué hacer ante un choque: `jig help choques`.

**Apagado por defecto, por proyecto.** Ninguna prueba automática de jig llama a un modelo: los `fake-*.sh` son scripts
de `sh`/`awk`; `claude.sh` y `local-llama.sh` están escritos pero solo corren a pedido.

## Encenderlo en un proyecto (`jig.toml`)

```toml
[commands]
check = "cargo check"                 # lo que el resultado debe pasar
test  = "cargo test"                  # se usa si no se pueden aislar las pruebas de cada lado

[resolver]
enabled = true
command = "sh /RUTA/ABSOLUTA/resolvers/claude.sh"   # o local-llama.sh o el tuyo
timeout_s = 900                       # plazo del comando (se mata todo su grupo de procesos)
max_attempts = 2                      # intentos por land; el segundo recibe lo que falló en el primero
max_parallel = 4                      # resolutores a la vez por proyecto
# on = ["land", "sync"]               # por defecto solo "land"
# side_test = "cargo test -- {files}" # prueba de un lado; {files} = sus archivos de prueba
# test_paths = ["**/*_test.go"]       # sustituye los patrones de fábrica de archivos de prueba
# env_passthrough = ["ANTHROPIC_API_KEY"]   # NADA del entorno del servidor llega al resolutor salvo esto
# network = true                      # APAGADO por defecto: un resolutor con modelo remoto lo necesita y se declara aquí
# sandbox_write = ["~/.jig-resolver"] # escritura extra permitida (el confinamiento es sandbox-exec)
# max_runs_per_day = 40               # freno de gasto del proyecto (corridas reales del resolutor por día)
# max_runs_per_agent_per_day = 15     # ... y por agente
# cooldown_s = 30                     # espera tras un fallo transitorio; se duplica, tope 1 h
```

Cambiar `command` (o cualquier ajuste de `[resolver]`, `[verify]`, `[commands]`...) es cambiar algo que ejecuta el
servidor: con `[approval]` en el proyecto, esos cambios esperan a una persona. El resolutor corre con entorno limpio
(sin `JIG_HOME`), con las escrituras confinadas al paquete, **sin red** (salvo `network = true`), sin poder leer el
hogar de jig, su socket `jigd.sock` ni los directorios de credenciales (`~/.ssh`, `~/.aws`, ...). Un mismo choque no
lanza el resolutor dos veces: `jig land --retry-resolver` lo repite a propósito y cuenta en el presupuesto diario.
Las lecturas se limitan por lista de denegados, no de permitidos: el resolutor es un comando cualquiera (cargo, un
modelo) y una lista de permitidos lo rompería; lo que importa (secretos y servidor) queda fuera de su alcance.

## Qué recibe el resolutor

Su directorio de trabajo es el paquete: el árbol del proyecto (tronco más el cambio del autor en todo lo que no choca),
con **marcas de choque** (`<<<<<<< mine` / `||||||| base` / `=======` / `>>>>>>> theirs`) en cada archivo de texto en
choque, y `.jig/conflict/` con `RESOLVER.md` (instrucciones y la tarea y el motivo de los dos lados), `conflict.json`,
los tres contenidos exactos de cada ruta y los cambios completos de cada lado. Variables: `JIG_CONFLICT_DIR`,
`JIG_CONFLICT_JSON`, `JIG_VERDICT_FILE`, `JIG_RESOLVE_PATHS`, `JIG_RESOLVER_ATTEMPT`, `JIG_RESOLVER_MAX_ATTEMPTS`,
`JIG_PROJECT`, `TMPDIR`. Debe dejar cada archivo resuelto y escribir `verdict.json`:
`{"verdict": "resuelto" | "contradictorio" | "no puedo", "explanation": "…"}`.
Opcional: `.jig/conflict/cost.json` (`{"usd": 0.01, "input_tokens": 1, "output_tokens": 2}`), que el banco suma.

## Adaptadores

| Script | Qué hace |
|---|---|
| `fake-good.sh` | conserva las líneas del tronco y las del autor, sin marcas, y dice `resuelto` |
| `fake-markers.sh` | deja las marcas y dice `resuelto` (jig lo rechaza) |
| `fake-break-tests.sh [mine\|theirs]` | resuelve sin marcas pero descarta un lado (fallan las pruebas de ese lado) |
| `fake-slow.sh` | se pasa del plazo y deja un hijo en segundo plano (jig mata el grupo) |
| `fake-outside.sh` | resuelve bien pero escribe otra ruta del paquete y una fuera del paquete (se ignora y se confina) |
| `fake-contradict.sh`, `fake-cannot.sh` | `contradictorio` y `no puedo` |
| `claude.sh` | **opcional**: CLI `claude -p` con modelo barato (`JIG_RESOLVER_MODEL`, por defecto `haiku`; `JIG_RESOLVER_BUDGET_USD`, por defecto 0,50 por intento). Gasta cuota: no se ejecuta en pruebas |
| `local-llama.sh` | **opcional**: `llama-cli` con `JIG_LLAMA_MODEL=<ruta .gguf>`; no descarga nada |

## Autenticar al modelo dentro del sandbox (F12)

En macOS la CLI `claude` guarda su sesión en el **Llavero**. El sandbox del lanzador deniega leer `~/Library/Keychains`
y **no se abre**: dentro de él `claude` dice «Not logged in» y el trabajo falla en segundos. La solución es un token de
larga duración en un archivo, que el **servidor** lee (fuera del sandbox) y pasa al guion como `CLAUDE_CODE_OAUTH_TOKEN`
(la variable que lee la CLI para uso sin interfaz; requiere un plan Pro, Max, Team o Enterprise):

```
mkdir -p ~/.jig-resolver && chmod 700 ~/.jig-resolver
CLAUDE_CONFIG_DIR=$HOME/.jig-resolver claude setup-token     # abre el navegador e imprime el token; no lo guarda
umask 077; cat > ~/.jig-resolver/oauth-token                   # pega el token, Enter, Ctrl-D
chmod 600 ~/.jig-resolver/oauth-token
```

```toml
[resolver]            # o [repair]; el segundo hereda el primero
auth_token_file = "~/.jig-resolver/oauth-token"
network = true
sandbox_write = ["~/.jig-resolver"]
```

El archivo debe ser regular (no un enlace), del usuario que corre `jigd` y con permisos 600; si no, el intento se niega
y lo dice (`auth_token_file`), sin mostrar su contenido. El token nunca se escribe en registros, fichas, `activity.log`,
salidas ni mensajes: el lanzador tacha de la salida el valor de toda variable cuyo nombre lleve `TOKEN`, `KEY`, `SECRET`,
`PASSWORD` o `CREDENTIAL`. No hace falta `env_passthrough` para el token. Si el archivo queda dentro de un `sandbox_write` (como arriba) el modelo puede leerlo igual que ya recibe el token; para que ni siquiera eso pase, guárdalo fuera (por ejemplo `~/.jig-token/oauth-token`): jig lo añade a las lecturas denegadas. Si el modelo aún no puede autenticarse, el motivo
del intento es `auth` («el modelo no pudo autenticarse dentro del sandbox: configura auth_token_file»).

**Carpeta temporal.** La herramienta Bash de `claude` crea su propia carpeta en `/tmp/claude-<uid>`, que el sandbox no
deja escribir (`EPERM`). El guion que llama a `claude` debe llevar antes esta línea (`claude.sh` ya la trae; un guion
copiado antes, no):

```
export CLAUDE_CODE_TMPDIR="${TMPDIR:-/tmp}"
```

jig no la pone por su cuenta; `jig health` avisa si el comando permite Bash a `claude` y nada la fija.

**Dónde dejar el guion.** El sandbox no deja leer el hogar de jig ni `~/.jig`, salvo su carpeta `resolvers/` (solo
lectura; si es un enlace simbólico no se abre, y un enlace que salga de ella sigue las reglas de donde lleva). Así
funciona `command = "sh $HOME/.jig/resolvers/claude.sh"`.

**Diagnóstico.** Cada intento conserva, aunque el paquete se borre (`keep_failed = false`), código de salida, duración,
costo (si el guion dejó `cost.json`) y las últimas 4 KiB de su salida con los secretos tachados: `jig verify` y
`jig repair @N --wait` lo muestran. `claude.sh` imprime al final de su salida el cierre de la respuesta de la CLI cuando no
hay veredicto, para que ese diagnóstico sirva.

## Medir un resolutor real a pedido

El banco (`resolvers/bench`) genera 68 paquetes con los choques reales de `proyecto-ejemplo` (los pares de PR de F0/F2 que aún
chocan) y un corredor que ejecuta un resolutor sobre cada uno y lo compara con lo que de verdad entró en la historia.
Ver `resolvers/bench/README.md`. Resumen:

```
resolvers/bench/run.sh                                   # genera el banco en lab/f3-bench/bank (sin gastar nada)
RESOLVER_CMD='sh '$PWD'/resolvers/claude.sh' LABEL=claude-haiku resolvers/bench/run.sh   # GASTA CUOTA: solo a pedido
```

Con `claude.sh` el banco debe correr con `RUN_FLAGS="--sandbox off"`. En el servidor la CLI necesita `network = true` y
un directorio de estado propio: **no** declares `~/.claude` en `sandbox_write` (el modelo, alimentado con texto de otros
agentes, podría escribir ahí hooks que se ejecutarían en tu próxima sesión); usa un `CLAUDE_CONFIG_DIR` aparte
(`~/.jig-resolver`, con su propio inicio de sesión) y decláralo en `sandbox_write` y `env_passthrough`. Trabaja sobre
clones del paquete, nunca sobre el proyecto. En `side_test` pon `--` antes de `{files}` si una ruta pudiera empezar por `-`.

Para decidir si activarlo: tasa de `accepted_offline` (veredicto, sin marcas, rutas permitidas, ambos lados conservados),
`exact`/`similarity` contra lo real, plazos agotados, rutas ignoradas y costo total. Las pruebas del proyecto real no
están en el banco: para medirlas, pasar `--check`/`--test` apuntando a una copia del proyecto.

## El reparador (F11): `[repair]`

El mismo lanzador, confinamiento y cupo sirven para otro encargo: cuando el verificador **revierte** un cambio por una prueba que
falló, un agente lo corrige y lo vuelve a entrar. Ver `jig help revertidos`. Apagado por defecto y por proyecto.

```toml
[repair]
enabled = true                        # repara solo cada reversión con prueba identificada (false: solo `jig repair @N --once`)
command = "sh /RUTA/ABSOLUTA/resolvers/claude.sh"   # sin él, usa [resolver] command
timeout_s = 1500                      # al vencer termina la reparación (sin segundo intento)
max_attempts = 1                      # 1 o 2
network = true                        # claude.sh llama a un modelo remoto: se declara
env_passthrough = ["CLAUDE_CONFIG_DIR", "JIG_REPAIR_MODEL", "JIG_REPAIR_BUDGET_USD", "JIG_REPAIR_ALLOWED_BASH"]
sandbox_write = ["~/.jig-resolver"]   # el CLAUDE_CONFIG_DIR propio; nunca ~/.claude
auth_token_file = "~/.jig-resolver/oauth-token"   # sin esto `claude` no puede autenticarse dentro del sandbox (arriba)
# allow_test_changes = false          # true: no se exige que las pruebas que fallaron sigan intactas
# affected = true                     # repite también las pruebas afectadas ([verify] affected + run_affected)
# max_runs_per_day = 20               # freno de gasto de las reparaciones automáticas
```

`claude.sh` detecta `JIG_REPAIR=1` y trabaja sobre `.jig/repair/REPARAR.md` (no sobre un choque): modelo `JIG_REPAIR_MODEL` (por
defecto `sonnet`), tope `JIG_REPAIR_BUDGET_USD` (1,50 por intento), y `JIG_REPAIR_ALLOWED_BASH` (p. ej. `Bash(go test:*)`) si quieres
que el modelo repita las pruebas él mismo (jig las repite igual al aceptar). Gasta cuota: ninguna prueba lo ejecuta.

| Script | Qué hace |
|---|---|
| `fake-repair-good.sh` | arregla de verdad (cambia `BREAK` por `FIXED` en los archivos del cambio, nunca en pruebas) y dice `resuelto` |
| `fake-repair-nofix.sh` | dice `resuelto` sin arreglar nada (jig lo rechaza: las pruebas siguen fallando) |
| `fake-repair-gated.sh <archivo>` | arregla solo si existe `<archivo>` (para probar un segundo intento a mano) |
| `fake-repair-delayed.sh [s]` | espera unos segundos y arregla (se ve que nadie espera) |
| `fake-repair-poison.sh` | arregla lo que falló pero trae una prueba nueva que falla en la batería completa (el verificador la revierte) |
| `fake-repair-cheat-delete.sh`, `-skip.sh`, `-rename.sh` | trampas: borra la prueba, la salta, la renombra (jig lo rechaza) |
| `fake-repair-empty.sh`, `-config.sh` | deshace todo el cambio; toca `jig.toml` (rechazados) |
| `fake-repair-cannot.sh`, `fake-repair-wrong-test.sh` | `no puedo`; `contradictorio` («la prueba está mal») |
| `fake-repair-slow.sh` | se pasa del plazo y deja un hijo en segundo plano |
| `fake-repair-auth.sh` | (F12) imprime la longitud del token que recibió, intenta imprimirlo, dice «Not logged in» y `no puedo` |
| `fake-repair-silent.sh` | (F12) falla con código 3, algo de salida y un `cost.json` (prueba el diagnóstico) |

