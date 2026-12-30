---
name: jig
description: Úsala cuando trabajas en una carpeta de jig (hay .jig/folder.json), cuando necesitas guardar, entrar o deshacer cambios, o cuando ves un error de jig (Conflict, revertido, pendiente de aprobación, incidente, código de salida 3 a 6). jig es el control de versiones de este proyecto; no hay Git.
when_to_use: Choques al entrar (Conflict), jig sync o jig resolve, un cambio revertido (jig reapply), una aprobación pendiente (jig approvals, jig reclaim), un incidente del tronco, jig board, entrada por lotes, notas y enlaces de un cambio, jig why para entender código, jig help.
---

# jig: los casos que no son el ciclo normal

El ciclo normal está en el bloque de instrucciones: `jig start "tarea"` → editar → `jig land "por qué"`.
Compila y prueba como lo pida tu proyecto. Además el servidor verifica lo que ya entró.
Esta skill cubre lo demás. Todo comando acepta `--json`. La salida de cada comando termina con el siguiente paso
posible: léela antes de probar otra cosa. En una copia de un servidor, `jig land` deja lo que entraron otros para
`jig sync`. Al terminar la tarea: `jig release` (`jig land` no libera la carpeta; `jig land "por qué" --release` entra y la libera).
Sin conexión, `jig land` de una copia contesta «en cola L3, todavía no está en el tronco»: sigue trabajando, se envía solo
al volver la conexión aunque no ejecutes nada. No digas que entró hasta ver su `@N` (`jig status`). Si la cola se detiene,
arregla y repite `jig land`; `jig folders` dice qué carpetas tienen cambios que no entraron.
En una copia, `why`, `blame` y `log` preguntan al servidor. Para que contesten también sin red, `jig history get` baja la
historia entera (una vez; luego se mantiene sola) y las respuestas dicen hasta qué `@N` llegan; `jig history drop` la quita.

La tarea de `jig start` dice en pocas palabras qué cambia para quien usa el producto, sin nombres de archivos ni de funciones (mal: «aprobaciones: el motivo también cuenta en lo retenido»; bien: «Ver juntos todos los cambios de un encargo»), así se entiende al leer `jig log`.
Los subagentes llevan delante el nombre del agente principal, `JIG_AGENT=<principal>/<nombre>`, para que su trabajo se vea junto.

Si `.jig/folder.json` dice `"main": true`, es la carpeta principal de la persona: no edites ahí; corre
`jig start "tarea"` y trabaja en la ruta que imprime.

## Códigos de salida

| Código | Significa | Qué hacer |
|---|---|---|
| 0 | bien | seguir |
| 1 | otro error | leer el mensaje |
| 2 | argumento inválido o carpeta que no es de jig | corregir el comando |
| 3 | `Conflict` (choque con el tronco) | ver «Choques» |
| 4 | rechazado por `check` o por una zona delicada | arreglar lo que dice la salida y `jig land` otra vez |
| 5 | reintentable (servidor ocupado o sin respuesta) | repetir el mismo comando |
| 6 | pendiente de aprobación de una persona | seguir con otra cosa; `jig approvals` |

## Choques (`Conflict`, código 3)

Si la primera línea de `jig land` dice «Dejé las marcas en …», esos archivos ya las tienen (antes se guardó una foto y
no se tocó nada más): ve al paso 2. Si no:

1. `jig sync` trae el tronco a tu carpeta. Dice lo que llegó de otros, lo tuyo sin entrar («tuyo sin entrar: …») y
   cada ruta en choque, con el @N, el agente y el motivo del cambio ajeno. En cada archivo de texto que choca deja el
   contenido ya unido y marca solo los tramos que chocan: `<<<<<<< mine` (lo tuyo), `||||||| base` (como estaba
   antes), `=======` y `>>>>>>> theirs` (lo del tronco). Si el proyecto tiene resolutor, puede resolver solo; si no, sigue:
2. Camino recomendado: edita cada tramo marcado, deja solo el texto final, borra TODAS las líneas de marca (`<<<<<<<`,
   `|||||||`, `=======`, `>>>>>>>`) y cierra el archivo con `jig resolve <ruta>` (sin opciones; se niega si queda alguna).
3. Último recurso, y solo si de verdad no quieres lo de uno de los lados: `jig resolve <ruta> --theirs` se queda con el
   archivo entero del tronco (pierdes TODOS tus cambios en él) y `--mine` con el tuyo (pierdes los del tronco). La salida
   dice cuántas líneas se descartaron.
4. `jig land "por qué"` otra vez. Menciona `--follows @N` si continúas el trabajo
   de ese cambio.
Nunca edites archivos de otra carpeta ni del hogar de jig para «arreglar» un choque.

## Cambio revertido

Si `jig status` dice «Tu cambio @N fue revertido»: el servidor comprobó que rompía el tronco.
`jig show @N` da el informe (pruebas que fallaron y salida). `jig reapply @N` deja tu cambio como borrador en una
carpeta nueva; arregla lo que falló y entra con `jig land "por qué" --fixes @N`.
Si el proyecto tiene reparador, puede que un agente reparador lo reintente solo: `jig verify` dice cómo va («reparación de @N»); si
entra o está en marcha, no lo rehagas a la vez. Si falla, el cambio queda revertido y lo retomas tú con `jig reapply @N`.

## Aprobaciones

Un `land` que toca una zona delicada sale con código 6 y un id (`A3`). Tu carpeta queda libre. `jig approvals` dice si
hubo decisión. Si lo rechazaron: `jig reclaim A3` trae el cambio de vuelta. Aprobar y rechazar es de personas; no lo
hagas tú.

## Incidente del tronco

«Tronco roto por @N»: puedes seguir trabajando y entrando cambios; no tienes que arreglarlo. «Roto por tu cambio @N»: `jig show @N`. Si un incidente ya no aplica, una persona lo cierra con `jig verify --dismiss <n> "motivo"`. Una verificación «sin resultado» (tiempo agotado) no es un fallo ni culpa a nadie.
`jig verify` muestra el estado del verificador. Las pruebas del proyecto las corre el servidor (según `[verify] mode`:
`manual`, `idle` o `continuous`); `jig verify --now` pide una corrida.
Hay dos marcadores: `@verde` (último verde de cualquier nivel, también el rápido: lo tocado y sus usuarios directos) y
`@verde-completo` (último verde de la batería entera). `jig verify --now --full --wait` pide una corrida completa aunque la
punta ya esté en verde rápido y espera el resultado; si falla, el culpable se busca desde el último completo y se revierte.
Qué vale para desplegar lo dice `[verify] green` del proyecto (`full` por defecto): `jig export --green <carpeta>` exporta
ese verde y dice qué prueba y si la punta está más adelante. Si `jig test` dice «no corras pruebas; las corre el servidor
antes del release», no corras pruebas.

## Ver qué pasa

- `jig status`: tu borrador, conflictos y la distancia al tronco.
- `jig diff`: el diff por archivo de tu borrador contra su base (no guarda foto); `jig diff @N [ruta]` o `jig show @N --diff [ruta]`: el de un cambio entrado; `jig diff @A..@B [ruta]` (o `@A..` hasta la punta): la diferencia neta entre dos estados del tronco. Detecta renombres (`renombrado a → b (NN %)`) y siempre lista todos los archivos con sus +/-; el texto tiene tope de 120 KB: `--stat` da solo la lista y `--all` todo el texto, por partes.
- `jig board`: quién trabaja en qué y las zonas calientes.
- `jig photos` / `jig undo <foto>`: estados anteriores de tu carpeta.
- Entrada por lotes: los `land` que esperan juntos entran con `@N` seguidos; la salida dice con quién entraste.

## Entender código antes de tocarlo

- `jig why <ruta>`: los cambios que tocaron ese archivo (motivo, enlaces).
- `jig why <ruta>:<línea>`: el cambio que introdujo esa línea.
- `jig show @N`: la ficha completa: motivo, notas, enlaces en ambos sentidos, evidencia, notas posteriores, archivos.
- `jig log <ruta> --agent <nombre> --since 2h`.
- `jig search "pregunta en tus palabras" [--code|--changes] [-n N] [--json]`: archivos (ruta:líneas) y cambios `@N` parecidos por significado; sin modelo instalado es búsqueda léxica y la primera línea lo dice. `jig search --status` y `--reindex` para el índice.

## Escribir una buena ficha al entrar

`jig land "motivo corto" --notes - --follows @N --fixes @M --relates @K <<'EOF'` … `EOF`: la nota va por la entrada
estándar, sin crear un archivo en la carpeta (con `--notes-file nota.md` dentro de la carpeta, jig lo deja fuera del
cambio y lo borra, pero es mejor no crearlo). La nota es markdown libre: el porqué por puntos, decisiones, mediciones. Lo que afirmas ahí es tu palabra; el
servidor muestra aparte lo que comprobó él (check, zonas, verificación, reversión).

## Notas después de entrar (revisión independiente)

`jig note @N "texto" --kind review-ok|review-concern|info [--notes-file f]`. Una `review-concern` abierta aparece en el
`jig status` del autor y en el tablero hasta que alguien la cierra: `jig note @N --resolve N3`.

## Si dudas

`jig help` y `jig help <tema>` (ciclo, choques o conflictos, revertidos, aprobaciones, notas, ficha, pruebas, kit).
