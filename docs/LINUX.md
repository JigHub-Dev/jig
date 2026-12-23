# jig en Linux

jig compila y funciona en Linux (x86_64 y aarch64, glibc) además de macOS. Solo hay paquetes ya compilados para Linux
x86_64 con glibc 2.39 o posterior (Ubuntu 24.04) y para macOS arm64: en cualquier otro sistema el instalador se niega antes
de descargar nada y dice cómo compilar desde el código.
Esta guía dice qué hace falta, qué sistema de archivos conviene y en qué se diferencia de macOS.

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
los hogares conocidos). ext4 sirve para probar o para proyectos pequeños.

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
