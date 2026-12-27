# Puesta en servicio de jig: respaldo, servicio y salud

Comandos `jig backup`, `jig restore`, `jig service` y `jig health` (ayuda: `jig help operacion`); funcionan en macOS y en Linux. `jig backup` es el respaldo.

## Respaldo consistente sin parar `jigd`

`jig backup [<destino>] [--project P] [--keep N] [--quick] [--full] [--list]`. Destino por omisión: `$JIG_BACKUPS` o `~/.jig-backups`. Crea
`<destino>/jig-backup-<UTC>` (por ejemplo `jig-backup-20261221T065418Z`).

**Por qué es consistente.** El registro del tronco es solo-añadir y los blobs son inmutables. El respaldo (1) copia primero el estado
pequeño (`receipts`, `verify`, `dossier`, `repair`, `folders`, `project.json`, `server.json`), que solo puede describir un tronco igual o
anterior al punto que se fija después; (2) **fija el registro** leyéndolo sin su candado hasta el final de su último marco completo y válido
(una cola a medio escribir se deja fuera) y copia exactamente esos bytes; (3) copia todos los blobs que existen en ese momento, clonándolos
(APFS `clonefile`, `FICLONE` en btrfs/XFS) o copiándolos si el disco no puede. Un blob se publica antes del registro que lo nombra, así que lo
que existe tras fijar el registro es un superconjunto de lo que ese registro necesita. (4) Comprueba esa clausura: cada registro fijado tiene su
manifiesto (verificado por hash) y cada contenido que el manifiesto lista, con su tamaño; si falta algo porque un `gc` lo movió mientras se
listaba, completa la copia (hasta 4 pasadas) y si sigue faltando se niega (el almacén vivo estaría dañado). (5) Lo verifica entero (abajo)
y solo entonces renombra `.jig-backup-…partial` a su nombre final: un respaldo que existe está completo, y `MANIFEST.json` es lo último que se escribe.

No se guardan el índice de `search`, los espejos Git, las cachés, el libro de peticiones, `activity.log` ni `dash.token`: el servidor los rehace.
Sí `resolvers/` si existe. Un solo respaldo a la vez por destino (candado `.jig-backup.lock`; otro responde `Busy`).

**Verificación.** Registro por registro (CRC-32 y cadena de ids), contra el largo, el CRC y la punta que anotó `MANIFEST.json`; clausura del
tronco; y cada blob por su hash BLAKE3 (4 hilos). `--quick` se salta el hash de cada blob (queda el resto). `jig restore --check <respaldo>`
repite la verificación completa cuando quieras (por ejemplo desde un cron semanal sobre el respaldo más viejo: bit rot).

**Lo ya comprobado.** Cada respaldo (salvo con `--quick`) deja `CHECKED.json`: qué archivos de `blobs/` verificó y cómo estaban en el
hogar. El siguiente al mismo destino no relee los que clona y siguen igual (tamaño, inodo, mtime y ctime), y comprueba el cierre del
tronco solo para los registros nuevos. Lo ya comprobado no se vuelve a leer, pase el tiempo que pase. Se lee ENTERO si el apunte
falta, no cuadra o es de otro hogar, si falta o cambió algo de lo apuntado, y con `jig backup --full`. Lo que un disco dañe sin que
el archivo parezca cambiado `backup` no lo ve: lo ven `--full`, `restore` y `restore --check`, que no usan el apunte. Donde no se
puede clonar, todo blob copiado se lee.

**Retención.** `--keep N` conserva los N respaldos completos más nuevos del destino y borra los demás después de crear el nuevo (nunca
borra el recién hecho; un `.partial` de más de 24 h se limpia solo). `jig backup <destino> --list` los muestra.

**Paquetes de deltas (`jig gc --repack`, `@66`).** El respaldo los entiende: copia `blobs/packs/` con cada `.pack` antes que su `.idx` (el índice es lo
que hace que un paquete exista, así que una copia que ve un índice siempre tiene su paquete) y, como el cierre del tronco se comprueba leyendo con los
mismos paquetes e índices que usa `jig-store` (`BlobView`, sin abrir un `BlobStore`, para poder leer un respaldo en un volumen de solo lectura), un
`gc --repack` que mueva blobs a un paquete mientras se copia se resuelve solo con otra pasada. La verificación profunda comprueba cada archivo de paquete contra
el hash de su índice y reconstruye cada objeto (aplicando sus deltas) comparándolo con su hash; `project.json` con formato 2 (paquetes) es válido.

### Programarlo

- **cron** (Linux o macOS): `17 3 * * * ~/.jig/bin/jig --home ~/.jig backup ~/.jig-backups --keep 14 >> ~/.jig-backups/backup.log 2>&1`
- **launchd** (macOS): `~/Library/LaunchAgents/dev.jig.backup.plist` (comprobado con `plutil -lint`; cargar con
  `launchctl bootstrap gui/$(id -u) <archivo>`, probar con `launchctl kickstart gui/$(id -u)/dev.jig.backup`):

```
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.jig.backup</string>
  <key>ProgramArguments</key><array>
    <string>HOGAR_ABSOLUTO/.jig/bin/jig</string><string>--home</string><string>HOGAR_ABSOLUTO/.jig</string>
    <string>backup</string><string>HOGAR_ABSOLUTO/.jig-backups</string><string>--keep</string><string>14</string></array>
  <key>StartCalendarInterval</key><dict><key>Hour</key><integer>3</integer><key>Minute</key><integer>17</integer></dict>
  <key>LowPriorityIO</key><true/><key>Nice</key><integer>10</integer>
  <key>StandardOutPath</key><string>HOGAR_ABSOLUTO/.jig-backups/backup.log</string>
  <key>StandardErrorPath</key><string>HOGAR_ABSOLUTO/.jig-backups/backup.log</string>
</dict></plist>
```

- **systemd** (Linux; con `systemctl --user enable --now jig-backup.timer`, y `loginctl enable-linger` para que corra sin sesión):
  `~/.config/systemd/user/jig-backup.service` con `[Service] Type=oneshot`, `ExecStart=%h/.jig/bin/jig --home %h/.jig backup %h/.jig-backups --keep 14`,
  `Nice=10`, `IOSchedulingClass=idle`; y `jig-backup.timer` con `[Timer] OnCalendar=*-*-* 03:17:00`, `RandomizedDelaySec=10m`, `Persistent=true` e
  `[Install] WantedBy=timers.target` (ambos pasan `systemd-analyze verify`).
- Para un hogar que no es `~/.jig`, ni cron ni las unidades usan `--home` (solo admite los hogares conocidos): se lo dan en
  `JIG_HOME`. cron: `17 3 * * * JIG_HOME=/var/lib/jigd/home jig backup /var/backups/jig --keep 14`; systemd:
  `Environment=JIG_HOME=/var/lib/jigd/home` en `[Service]` y `ExecStart=… jig backup …`; launchd: `EnvironmentVariables`.
- Que alguien se entere si no corre: `jig health --backups ~/.jig-backups --max-backup-age 36h` sale con 1 si el último respaldo es más viejo.
- Un respaldo en el mismo disco no protege del disco: copia `~/.jig-backups` fuera (otro volumen, `rsync`, nube). Cada respaldo es una carpeta
  autónoma; en un disco sin clonado ocupa lo mismo que el almacén (en APFS/btrfs/XFS casi nada hasta que el original cambia).

## Restaurar

`jig restore <respaldo> <hogar-nuevo> [--project P] [--no-folders] [--server-exec on]` (un respaldo que no dice `server_exec` deja el proyecto sin ejecutar comandos en el servidor, salvo con `--server-exec on`); `<respaldo>` puede ser la carpeta de respaldos (toma el más reciente).

1. Verifica **todo** el respaldo antes de escribir nada (igual que `restore --check`); si algo falla sale con los problemas y no crea nada.
2. Se niega (`Conflict`) si `<hogar-nuevo>` existe y no está vacío: nunca escribe sobre un hogar. La lista de runners revocados
   (`projects/.runners/denied`) no cuenta: un hogar que solo la tiene vale como vacío, y se conserva.
3. Construye en `.<hogar>.restoring-<pid>` junto al destino (clonando si es el mismo volumen), abre cada proyecto con la recuperación normal
   y exige la misma punta, el mismo manifiesto de la punta y el mismo CRC del registro que anotó el respaldo; solo entonces renombra.
4. `--no-folders` deja fuera las fichas de carpetas (`folders/*.json`: qué carpeta tiene cada agente, con sus fotos); por omisión se restauran.
   Si restauras en otra máquina o con otro `--work`, usa `--no-folders`: las fichas apuntan a rutas absolutas del hogar original.

Recuperar tras perder `~/.jig`: `jig restore ~/.jig-backups ~/.jig` (con `jigd` detenido y el `~/.jig` dañado movido aparte), luego arrancar
`jigd` o el servicio. Si el `jig` que usas está en `~/.jig/bin`, al apartar `~/.jig` úsalo desde donde lo moviste y, ya
restaurado, vuelve a copiar `bin/` (el servicio instalado apunta a `~/.jig/bin/jigd`). Para ensayar una restauración en otra carpeta: `jig restore <respaldo> <hogar-nuevo>` y
`JIG_HOME=<hogar-nuevo> jig health`. El hogar restaurado no trae `bin/`, `jigd.sock`, `dash.token` ni el índice de búsqueda; se rehacen.

Runners al restaurar:

- La lista de revocados une la del respaldo, la del destino, la de una restauración cortada (`.<hogar>.replaced-*`) y la del hogar de donde
  salió el respaldo. Si ese hogar está ahora en otra ruta, pásala con `--revoked-from <hogar>`; si no se puede leer, el restore se detiene y
  lo pide. La salida dice si encontró su lista y cuántas entradas quedaron.
- El respaldo lleva `org.log` y `allow.log`, pero no las excepciones (`allow.json`). Después de restaurar, quien administra debe revisar las
  grupos de los proyectos, volver a admitir a los runners que haga falta y repetir las revocaciones posteriores al respaldo que no
  estuvieran en ninguna lista.
- Las revocaciones van por la cadena `iss` del emisor: si cambias el emisor configurado, dejan de aplicarse y hay que repetirlas.
- Si `jigd` no arranca porque no puede leer `projects/.runners/denied`, corrige el archivo que nombra el error; borrarlo levanta las
  revocaciones.

## `jigd` como servicio

`jig service install|uninstall|status|print [--label L] [--work D] [--dash PUERTO] [--bin RUTA] [--takeover] [--no-start]`
(`--system`, `--run-as USUARIO`, `--linger`, `--unit-dir D` en Linux).

- **macOS:** un LaunchAgent `~/Library/LaunchAgents/dev.jig.jigd.plist` (`RunAtLoad`, `KeepAlive`, `ThrottleInterval 10`, `ExitTimeOut 30`),
  cargado con `launchctl bootstrap gui/<uid>`. Arranca al iniciar sesión y se reinicia si cae (probado con `kill -9`: vuelve en unos segundos).
  `--system` no existe: un LaunchDaemon necesita root y `jigd` debe correr como tu usuario.
- No ejecutes `jigd` como root: el aislamiento del resolutor lo supone (`jig health` lo avisa).
- **Linux:** unidad de usuario `~/.config/systemd/user/jigd.service` (con `--linger` arranca al iniciar la máquina sin sesión) o de sistema
  `/etc/systemd/system/jigd.service` con `--system` (con `sudo`; corre como `--run-as USUARIO`, por omisión quien llamó a `sudo`), `Restart=always`, `RestartSec=5`.
- Logs: `<hogar>/jigd.out` y `<hogar>/jigd.err` (los mismos del arranque a mano); en Linux además `journalctl [--user] -u jigd`. No rotan solos: son
  casi vacíos (una línea por arranque).
- El servicio lleva `PATH` fijado al instalar (el tuyo, sin carpetas que no existen, más `~/.cargo/bin`, Homebrew y las de sistema): los comandos de
  los proyectos corren con él.
- `install` es idempotente (recarga). Si ya hay un `jigd` sirviendo ese hogar que no es del servicio, **se niega** y dice cómo: `--takeover` le manda
  TERM, espera a que suelte el socket y arranca el servicio (`jigd` se recupera solo al arrancar); `--no-start` solo deja el archivo.
- `status` sale con 0 solo si el archivo existe, el gestor lo da por corriendo y `jigd` responde; dice si el `jigd` que responde no es el del servicio.
- `uninstall` descarga/detiene el servicio y borra el archivo; no toca datos. `print` escribe el archivo que se instalaría, sin tocar nada.
- `install` espera a que el servicio anterior haya terminado antes de cargar el nuevo y reintenta si launchd responde error 5. Mientras `jig service`
  trabaja, o si hay un servicio instalado para ese hogar, ninguna orden arranca un `jigd` suelto: espera al del servicio y, si no responde, dice el
  siguiente paso.
- Actualizar los binarios: copiar `jig` y `jigd` a `~/.jig/bin/` (como hasta ahora) y reiniciar el servicio:
  macOS `launchctl kickstart -k gui/$(id -u)/dev.jig.jigd`; Linux `systemctl [--user] restart jigd`. Ya no se hace `pkill` ni `nohup`.
  El reinicio es obligatorio: un `jigd` anterior pasa por alto `folder_root` y `from_folder`, que manda el cliente nuevo.
  **Reversiones con runners de una sola organización.** Con solo runners de la misma organización y `[server] trust_own_org_runners` apagado (lo está por defecto), ninguna reversión se confirma sola, salvo que sus tokens nombren a personas distintas (`human_id`, el id estable que el emisor debe mandar; `human` si no hay): el cambio queda retenido. Para que se confirmen entre sí, `trust_own_org_runners = true` en `jigd.toml` (ver `PROTOCOLO.md`).

  **Antes de añadir `agent_reads` a `jigd.toml`**, actualiza todos los binarios (`jig` y `jigd`, en cada sitio donde estén)
  y reinicia `jigd`: uno anterior no conoce la clave y no arranca con ella.

**Pasar un `jigd` arrancado a mano a servicio** (cuesta un reinicio de unos segundos):

```
~/.jig/bin/jig --home ~/.jig service install --takeover --work ~/jig-work
```

(añade `--dash 7878` si quiere `GET http://127.0.0.1:7878/healthz` para un monitor: responde solo `ok` o `crit`; los avisos se ven con `jig health`). Después: `jig service status` y `jig health`.
Volver al arranque a mano: `~/.jig/bin/jig --home ~/.jig service uninstall` y `nohup`.

## Topes de proyectos y de almacén

Los topes de `[net.limits]` (ver «Límites a la vez» en `PROTOCOLO.md`) se dimensionan juntos:

- Con `projects_total_quota_gb = 2000` y la cuota por defecto de 10 GiB por proyecto caben unos 200 proyectos, bastante antes de llegar a `projects_total = 500`.
- El tope por organización solo cuenta a quien llega con un `responsible` verificado: las creaciones sin él se lo saltan y solo las frenan el tope por identidad y el del servidor.
- Un simulacro (`land` con `dry_run`) guarda contenidos, que cuentan en el límite de almacén del proyecto hasta que `jig gc` los recoge.

## Salud y métricas

`jig health [--json] [--backups <carpeta>] [--max-backup-age 36h]` (nunca arranca `jigd`; con `$JIG_BACKUPS` definido, `--backups` es el valor por omisión).
Dice: servidor (pid, versión, build = BLAKE3 del binario, tiempo en marcha), disco del hogar (usado, libre), tamaño de `projects/`, y por proyecto la punta
`@N` y la edad de su último cambio, la cola de `land` (esperando, lote entrando, espera más larga), `@verde` y `@verde-completo` con su edad, cuántos
cambios hay sin verificar (rápido y completo), modo y estado del verificador e incidente abierto; proyectos que no abrieron; y los respaldos.

Códigos de salida (convención de monitores): **0** sano, **1** atención, **2** crítico o `jigd` caído (también si no responde: tarda ~3 s en rendirse).
Atención: disco ≥ 90 %, incidente abierto del verificador, un `land` esperando más de 5 min, verificador `idle`/`continuous` que no corre con cambios
sin verificar y la punta de más de 30 min, último respaldo más viejo que `--max-backup-age` (36 h) o sin respaldos. Crítico: un proyecto no abrió
(`Corrupt`…), disco ≥ 97 % o con menos de 256 MiB libres. `--json` trae todo más `exit_code`.

Con `jigd --dash <puerto>` (o `service install --dash`), `GET http://127.0.0.1:<puerto>/healthz` (sin token, solo en 127.0.0.1) responde
`{"status":"ok"}` con 200, o `{"status":"crit"}` con 503 si es crítico o `jigd` no puede dar su estado. No dice más: los avisos y los
detalles son `jig health`.
