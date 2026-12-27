# jig en Linux

jig compila y funciona en Linux (x86_64 y aarch64, glibc) además de macOS. Solo hay paquetes ya compilados para Linux
x86_64 con glibc 2.31 o posterior (Ubuntu 20.04, Debian 11) y para macOS arm64: en cualquier otro sistema el instalador se niega antes
de descargar nada y dice cómo compilar desde el código.
Esta guía dice qué hace falta, qué sistema de archivos conviene y en qué se diferencia de macOS. Para Windows, con WSL2:
[WSL.md](WSL.md).

## Requisitos

| Qué | Para qué | Cómo |
| --- | --- | --- |
| Kernel 5.13 o posterior (recomendado 6.x) | `renameat2`, `copy_file_range` (y Landlock) | Ubuntu 22.04 o posterior, Debian 12 o posterior |
| Rust 1.100 (el de `rust-toolchain.toml`) | compilar | `curl https://sh.rustup.rs -sSf \| sh` |
| `build-essential`, `pkg-config` | compilar (`blake3` trae código C) | `sudo apt install build-essential pkg-config` |
| `bubblewrap` (`bwrap`), obligatorio para el resolutor | aislar al resolutor de choques y al reparador | `sudo apt install bubblewrap` |
| `procps` (`ps`, `pgrep`), `coreutils` | `jigd` y `jig` los usan | ya vienen en Ubuntu y Debian |
| `xdg-open` (opcional) | `jig dash` abre el tablero en el navegador | `sudo apt install xdg-utils` |
| `attr` (solo para las pruebas) | `setfattr` en una prueba de atributos extendidos | `sudo apt install attr` |

Instalar todo en Ubuntu o Debian:

```
sudo apt install build-essential pkg-config bubblewrap procps
```

Compilar y arrancar (igual que en macOS): `cargo build --release -j 4`, copiar `jig` y `jigd` a `~/.jig/bin/` y
`nohup ~/.jig/bin/jigd --home ~/.jig --work ~/jig-work > ~/.jig/jigd.out 2>&1 &`.

## Sistema de archivos: btrfs o XFS con reflink

macOS clona archivos con `clonefile` (APFS). En Linux el equivalente es el **reflink** (`ioctl FICLONE`): la copia
comparte los bloques con el original y solo ocupa espacio donde se edita. Funciona en:

- **btrfs**: siempre.
- **XFS** creado con `reflink=1` (el valor por defecto desde xfsprogs 5.1; `xfs_info /punto | grep reflink`).
- bcachefs, y OCFS2 con reflink. **No** en ext4, tmpfs, ZFS (antes de 2.2), NTFS ni sistemas de red.

Los dos lados de la copia (el almacén `~/.jig` y las carpetas de trabajo `~/jig-work`) tienen que estar **en el mismo
volumen**, igual que en macOS.

Si el disco no soporta reflink jig **sigue funcionando**: copia los bytes (con `copy_file_range`) conservando modo y
fecha de modificación. Es correcto, pero `jig start` es más lento y cada carpeta ocupa su tamaño completo.
`jig start` dice cuál de los dos casos es:

```
Archivos: reflink (comparten bloques con el almacén; copia instantánea).
Archivos: copia normal (este disco no soporta reflink; ...).
```

(`jig --json start` trae `clone_mode`: `clone`, `copy` o `mixed`.) En macOS la plantilla de un proyecto se clona de
una vez con `clonefile`; en Linux se recorre el árbol y se hace reflink por archivo, así que una plantilla enorme
(`node_modules`) tarda más aunque haya reflink: del orden de milisegundos por archivo, no de la plantilla entera.

Recomendación para servidores: un volumen XFS (`mkfs.xfs -m reflink=1`) o btrfs montado en `/srv/jig`, con `--home` y
`--work` dentro (son opciones de `jigd`; para que `jig` use ese hogar, `JIG_HOME=/srv/jig/…`: su `--home` solo admite
los hogares conocidos). En un equipo con ext4, `jig disco` (abajo) da reflink sin repartir de nuevo el disco.

## Volumen propio en ext4: `jig disco`

Crea un archivo de disco disperso, lo formatea XFS con `reflink=1` (o btrfs), lo monta y pone dentro el almacén y las
carpetas de trabajo. Las rutas no cambian: `~/.jig` y `~/jig-work` pasan a ser montajes de dos carpetas del volumen.
Nada se hace solo. La primera vez que un `jig start` sale con copia normal, jig lo sugiere en una línea y no vuelve.

```
sudo apt install xfsprogs          # o btrfs-progs
jig disco                          # estado; no cambia nada
jig disco crear --gb 40 --plan     # qué haría, sin hacerlo
jig disco crear --gb 40            # [--fs xfs|btrfs] [--reservar] [--work <carpeta>]
jig disco ampliar --gb 80          # sin desmontar
jig disco deshacer                 # vuelve al disco normal
```

- Ejecútalo como tu usuario, sin `sudo`: lo pide solo para montar, dar la raíz del volumen a tu usuario, crecer el
  sistema de archivos y escribir `/etc/fstab` (la anterior queda en `/etc/fstab.jig-antes`).
- Para `jigd` mientras trabaja (si es la unidad de usuario `jigd`, la vuelve a arrancar). Con otro `jigd` en marcha, o
  con una terminal o un proceso dentro de las carpetas que se van a mover, se niega y lo dice.
- Junto al hogar quedan `~/.jig.img` (el disco), `~/.jig.disco/` (donde se monta) y `~/.jig.volumen` (el registro).

**Qué se gana.** Medido en una VM con Ubuntu 24.04 arm64 (4 CPU) y ext4, antes y después de `jig disco crear`:

| Proyecto | `jig start` en ext4 | en el volumen | Cada carpeta en ext4 | en el volumen |
| --- | --- | --- | --- | --- |
| 6000 archivos, 529 MB | 3,1 s | 3,3 s | 530 MiB | 4,7 MiB |
| 40 archivos de 8 MiB | 1,0 s | 0,8 s | 320 MiB | 0,1 MiB |

Lo que se gana es sobre todo espacio. Con miles de archivos pequeños el tiempo lo pone el trabajo por archivo y no
cambia. `crear` tardó 10 s con 2,1 GiB en 24 000 archivos.

**Sin pérdidas.** Copia al volumen, compara todos los archivos (nombres, permisos, enlaces y huella del contenido) y solo
entonces cambia. Lo anterior queda en `~/.jig.antes-disco` y `~/jig-work.antes-disco` hasta que lo borres
(`rm -rf`); hasta entonces el disco guarda las dos copias. `deshacer` copia de vuelta **lo que hay ahora** en el volumen,
lo compara y quita los montajes; el archivo del disco se conserva hasta que lo borres.

**Arranque.** Son tres líneas de `/etc/fstab` (el disco y los dos montajes) con `nofail`: systemd crea de ellas sus
unidades de montaje con las dependencias, y WSL2 sin systemd monta `/etc/fstab` al arrancar (salvo `mountFsTab=false` en
`/etc/wsl.conf`).

**Si el volumen no está montado, `jigd` no arranca**: hay un registro junto al hogar y el volumen no muestra su marca.
Nunca abre un almacén vacío en su lugar. El error dice qué montar.

**Qué se ha probado y qué no.** En VMs con Ubuntu 24.04 arm64 y ext4, con `jigd` como servicio de usuario y linger:

- Reinicio normal: el volumen se monta solo y `jigd` arranca sin reintentos.
- Seis apagados forzados de la VM durante un `land` de 3000 archivos (y justo después de su respuesta): el volumen
  monta solo, lo que se confirmó está en el tronco, lo que no entró sigue en la carpeta y entra al repetir, y
  `jig gc --verify-blobs` no encuentra problemas.
- Arranque sin el archivo del disco: el sistema arranca, `jigd` se niega y reintenta sin crear un almacén vacío, y
  responde solo al montar.
- `--fs btrfs` y `--reservar` (con XFS y btrfs): crear, ampliar y deshacer.

**Sin probar:** WSL2 (ni con systemd ni sin él), x86_64, un corte de luz en una máquina física, y el reinicio o corte
con btrfs.

**Disco de debajo lleno.** El archivo es disperso: solo ocupa lo escrito (lo que se borra dentro vuelve al disco, por
`discard`). Si el disco de debajo se llena antes que el volumen, las escrituras dentro fallan con «Input/output error»
aunque el volumen diga que le queda sitio (probado: lo ya escrito sigue íntegro y vuelve a montar). `jig disco` lo avisa; con
`--reservar` se asigna el tamaño entero al crear y no puede pasar. `jig health` mide el volumen, no el disco de debajo.

**Contenedores.** Montar un archivo de disco pide `CAP_SYS_ADMIN` y `/dev/loop-control`. Sin ellos `crear` lo dice y no
cambia nada: crea el volumen en la máquina anfitriona o trabaja con copia normal.

**Límites.** Las carpetas ya creadas se copian enteras al volumen; comparten bloques las que se creen después. Solo se
mueven el hogar y una carpeta de trabajo (la de `--work`, `JIG_WORK` o `~/jig-work`), que tienen que ser carpetas de
verdad y no puntos de montaje. Entre el hogar y la carpeta de trabajo `mv` copia en vez de renombrar (son dos montajes).

## Qué reemplaza a qué

| macOS | Linux |
| --- | --- |
| `clonefile` | reflink `FICLONE`; si el disco no puede (`EOPNOTSUPP`, `EXDEV`), copia normal |
| `sandbox-exec` | `bwrap`; sin él, el resolutor **no se ejecuta** (salvo la opción `allow_landlock_only`) |
| `LOCAL_PEERPID`, `proc_pidinfo` | `SO_PEERCRED` y `/proc` |
| `F_FULLFSYNC` | `fsync` (en Linux ya vacía la caché del disco) |
| `F_BARRIERFSYNC` (datos antes del `rename`) | `fsync` |
| `renamex_np` (intercambio atómico) | `renameat2(RENAME_EXCHANGE)` |
| `open` | `xdg-open` |

### Aislamiento del resolutor

Un resolutor de choques corre un comando externo (un modelo) con texto de otros agentes. Con el aislamiento puesto
(el valor por defecto) **solo escribe en su paquete, no tiene red (salvo que el proyecto la pida) ni lee el hogar de
jig ni las credenciales del usuario**, con entorno limpio. El reparador usa el mismo aislamiento. En Linux:

1. **bubblewrap** (obligatorio): sistema de archivos de solo lectura, el paquete escribible, lo prohibido oculto bajo
   un tmpfs vacío, red desactivada con un espacio de nombres de red y el socket de `jigd` tapado. Equivale al perfil
   de macOS. Si `bwrap` está pero no arranca (en Ubuntu 24.04 el AppArmor restringe los espacios de nombres de usuario
   sin privilegios y `bwrap` falla con «setting up uid map: Permission denied» o «loopback: Failed RTM_NEWADDR»),
   jig lo detecta con una prueba real y lo trata como si no estuviera. Para activar bubblewrap, un perfil que le
   permita crear
   espacios de nombres de usuario (medido en la VM de Ubuntu 24.04 de esta fase):

   ```
   sudo tee /etc/apparmor.d/bwrap <<'EOF'
   abi <abi/4.0>,
   include <tunables/global>
   profile bwrap /usr/bin/bwrap flags=(unconfined) {
     userns,
     include if exists <local/bwrap>
   }
   EOF
   sudo apparmor_parser -r /etc/apparmor.d/bwrap
   ```

   (alternativa más burda: `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`).
2. **Sin `bwrap`** el resolutor y el reparador no se ejecutan, y el error dice que instales bubblewrap.
3. **Opción del dueño: solo Landlock + seccomp.** Para una máquina donde no se puede usar `bwrap`, quien la
   administra puede aceptar un aislamiento más débil en `<hogar>/jigd.toml` (se lee al arrancar `jigd`):

   ```toml
   [resolver]
   allow_landlock_only = true
   ```

   Necesita kernel 5.13 o posterior con `landlock` en `/sys/kernel/security/lsm`. Landlock limita la escritura al
   paquete y oculta lo prohibido; seccomp rechaza `socket(AF_INET/AF_INET6)` e `io_uring` cuando no hay red.
   **Lo que no cubre:** los sockets Unix. El resolutor puede conectar con el socket local de `jigd` (que rechaza las
   peticiones de sus procesos, pero esa es la única barrera) y con otros servicios de la máquina; por ejemplo,
   `systemd-run --user` le deja arrancar procesos fuera del aislamiento. `jigd` lo avisa al arrancar
   (`jigd.err`) y lo anota como evento `landlock_only` en cada ejecución. No la actives si el texto que lee el
   resolutor puede venir de alguien en quien no confías.

   Tampoco cubre, en este modo: `truncate` solo se limita desde Landlock ABI 3 (antes del kernel 6.2 puede vaciar
   archivos de tu usuario); `chmod`, `chown`, fechas y atributos extendidos no se limitan; las señales tampoco (puede
   matar a `jigd`); y en x86_64 con x32 activado las llamadas x32 pueden saltarse el filtro de red.

Con `bwrap` quedan ocultos los buses de sesión y de sistema y la cola de `cron`. Con `network = true` ninguno de
los dos filtra por puerto.

`JIG_SANDBOX_BACKEND=bwrap` o `landlock` fuerza uno (para pruebas); forzar `landlock` no sustituye la opción.

## Servidor accesible desde fuera

Si en `[net]` de `jigd.toml` hay un `listen` o `listen_http` que no es de loopback, `behind_proxy = true`, `trusted_proxies` o un
`public_url` de otro host, `jigd` arranca con `host_only` encendido: no ejecuta comandos de ningún proyecto. Para que los
ejecute hay que escribir `host_only = false` en `[server]`; corren sin aislamiento. Ver `docs/PROTOCOLO.md`, «`host_only`».

## Probar jig en una VM Linux desde el Mac

Usada para validar esta fase (Lima, Ubuntu 24.04 arm64, 4 CPU, 8 GB; un volumen btrfs de 30 GB en un archivo
cargado en bucle en `/mnt/btrfs` para probar reflink, y el disco raíz ext4 para probar la copia de respaldo):

```
brew install lima
limactl create --name=jig-linux --cpus=4 --memory=8 --disk=60 --vm-type=vz --mount-none template:ubuntu-24.04
limactl start jig-linux
limactl shell jig-linux -- sudo apt install -y bubblewrap btrfs-progs build-essential pkg-config python3 perl
```

El volumen btrfs (`/var/btrfs.img` montado en `/mnt/btrfs`, ya en `/etc/fstab`) y Rust se instalan dentro. El código
se copia con `jig export` o con `tar` (no con git). Las compilaciones desde el Mac van con `heavy`:
`~/.jig/bin/heavy limactl shell jig-linux -- bash -lc 'cd /mnt/btrfs/jig && cargo test --workspace -j 4 -- --test-threads=4'`.
Para apagarla: `limactl stop jig-linux`; para volver a usarla: `limactl start jig-linux`.

Las pruebas de `tempfile` van a `/tmp` (ext4: copia). Con `TMPDIR=/mnt/btrfs/tmp` van a btrfs (reflink).

## Comprobación cruzada desde el Mac

`cargo check` y `clippy` para Linux no necesitan un compilador C si se usa el `blake3` en Rust puro:

```
rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
CARGO_FEATURE_PURE=1 heavy cargo clippy --workspace --all-targets --target aarch64-unknown-linux-gnu -j 4 -- -D warnings
```

## Servicio, respaldo y salud en Linux

Probado en la VM (Ubuntu 24.04, systemd 255) con las dos modalidades; el detalle completo está en `docs/PUESTA-EN-SERVICIO.md` («`jigd` como servicio»).

- **Unidad de usuario** (la normal): `jig service install --work ~/jig-work [--dash 7878] [--linger]` escribe
  `~/.config/systemd/user/jigd.service`, hace `daemon-reload` y `enable`, y la arranca con `restart`. Sin `--linger` solo vive mientras haya una sesión
  abierta; con él (`loginctl enable-linger`) arranca con la máquina. `Restart=always`, `RestartSec=5`; probado con `kill -9`.
- **Unidad de sistema:** `sudo JIG_HOME=<hogar> jig service install --system [--run-as USUARIO]` (igual `service uninstall` y `service print`: `sudo JIG_HOME=<hogar> jig service …`) escribe `/etc/systemd/system/jigd.service` con `User=` (por omisión
  quien llamó a `sudo`; su carpeta personal, no la de root, es el directorio de trabajo y de ahí sale `~/.cargo/bin` del `PATH`). El hogar y la carpeta de trabajo
  deben poder escribirse por ese usuario. No ejecutes `jigd` como root: el aislamiento del resolutor lo supone.
- Logs en `<hogar>/jigd.out` y `jigd.err` y en `journalctl [--user] -u jigd`.
- `jig backup` clona con `FICLONE` en btrfs/XFS (las pruebas pasan con `TMPDIR=/mnt/btrfs/tmp`, reflink, y en ext4, copia). `jig health` usa `df -Pk`.
- Programar el respaldo: `jig-backup.service` + `jig-backup.timer` (texto en `docs/PUESTA-EN-SERVICIO.md`).

### Memoria

Lo que `jigd` guarda parseado tiene un tope común a todos los proyectos, en `jigd.toml`:

```toml
[memory]
manifest_cache_mb = 128   # árboles de los troncos
index_cache_mb = 384      # índices de búsqueda; un proyecto cuyo índice no cabe no se indexa (`search_too_large`)
```

Lo que no cabe se suelta empezando por lo que hace más que nadie pide, y se vuelve a leer del disco. Con glibc,
`jigd` se limita a dos arenas (manda `MALLOC_ARENA_MAX` si la pones) y devuelve al sistema lo liberado después de
las peticiones lentas. Construir un índice usa bastante más de lo que luego ocupa: en una unidad con poca memoria
baja `index_cache_mb` o apaga la búsqueda con `JIG_SEARCH=off` (por red responde entonces `search_off`).

## Límites conocidos

- Solo glibc probado; musl debería compilar pero no está probado.
- La carpeta de lotes y las carpetas de trabajo deben estar en el mismo volumen que `~/.jig` (como en macOS).
- `jigd` arranca solo con `jig service install` (ver «Servicio» abajo); el cliente `jig` también lo arranca si no responde, pero eso no lo reinicia si cae.
