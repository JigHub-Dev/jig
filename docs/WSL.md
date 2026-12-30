# jig en Windows, con WSL2

jig no tiene versión nativa de Windows. Se usa dentro de WSL2 (un Linux que corre en Windows): allí es el jig de Linux,
sin diferencias de formato ni de servidor con el de macOS. Lo propio de Linux está en [LINUX.md](LINUX.md).

Dos reglas antes de empezar:

1. **Las carpetas de jig van dentro de Linux (`~/…`), nunca en `/mnt/c`.** Es mucho más lento y además estropea los
   permisos de los archivos (abajo, con cifras).
2. **El agente y el editor trabajan dentro de WSL.**

Lo marcado **[sin probar en WSL]** no se ha comprobado. El resto se probó con jig 313 en Ubuntu 26.04 sobre WSL2
(kernel 6.6, x86_64, systemd activado), contra un servidor de prueba local.

## 1. Instalar WSL2 **[sin probar en WSL]**

En PowerShell como administrador, y reinicia si lo pide:

```
wsl --install -d Ubuntu-24.04
```

La primera vez pide un nombre de usuario y una contraseña de Linux. Para comprobar que es la versión 2:

```
wsl -l -v
```

Si dice `VERSION 1`: `wsl --set-version Ubuntu-24.04 2`.

El paquete ya compilado de jig es para **x86_64 con glibc 2.31 o posterior**: Ubuntu 20.04 o más nueva. Con una
distribución más vieja, o en un Windows con procesador ARM, hay que compilar desde el código ([LINUX.md](LINUX.md)).

## 2. Entrar

Abre «Ubuntu» desde el menú Inicio, o en una terminal de Windows:

```
wsl -d Ubuntu-24.04
```

Todo lo que sigue se escribe **dentro de Ubuntu**. Empieza en tu carpeta de Linux: `cd ~`.

## 3. Instalar jig

El instalador de Linux, sin `sudo`: ejecuta, dentro de Ubuntu, la línea `curl … | sh` de la sección
[Install del README](../README.md#install). Después:

```sh
echo 'export PATH="$HOME/.jig/bin:$PATH"' >> ~/.profile
export PATH="$HOME/.jig/bin:$PATH"
jig --version
```

Deja `jig` y `jigd` en `~/.jig/bin` y no instala ningún servicio. `jig --version` puede decir `jigd: does not answer` antes
del primer uso: es normal.

## 4. El ciclo: `login`, `clone`, `start`, `land`, `release`

`<servidor>` es la dirección del servidor de jig que aloja el proyecto. La del propio jig está en
[Contributing del README](../README.md#contributing).

```sh
export JIG_AGENT=<nombre>                          # quién eres; queda en cada cambio
jig login https://<servidor>                       # solo para escribir o para un proyecto privado
jig clone https://<servidor>/<cuenta>/<proyecto>   # dice la orden exacta de `start`
cd "$(jig --server https://<servidor> --project <proyecto-que-dijo-clone> start "tarea" | head -1)"
# edita aquí
jig land "por qué"
jig release
```

- `jig login` muestra un código que se aprueba en el navegador (vale el de Windows). **[sin probar en WSL]**
- Sin carpeta, y sin terminal interactiva o con `JIG_AGENT` puesto, `clone` solo dice la orden de `start`. Una persona
  en una terminal recibe además su carpeta principal, `./<proyecto>`: ahí trabaja, y se pone al día sola mientras no
  tenga nada a medias. **[sin probar en WSL]**
- La carpeta de `start` queda bajo `~/.jig/remotes/<servidor>/work/…`. Usa la ruta que imprime, no la escribas a mano.

En un disco de WSL corriente (ext4) `jig start` avisa de `Archivos: copia normal`: funciona, cada carpeta ocupa su
tamaño completo. `jig disco` puede dar copia instantánea ([LINUX.md](LINUX.md)). **[`jig disco` sin probar en WSL]**

## 5. Dónde poner las cosas: `~/`, no `/mnt/c`

Esto vale también para tu carpeta principal (la de `jig init` o `jig clone`): créala dentro de `~/`.

`C:\` se ve dentro de Linux como `/mnt/c`, pero no es un disco de Linux: cada operación sobre cada archivo cruza hasta
Windows (un sistema de archivos `9p`). Medido en el mismo equipo, con un proyecto de 2000 archivos de 4 KiB, tres veces:

| Hogar de jig / carpetas de trabajo | `jig start` | `jig status` |
| --- | --- | --- |
| Los dos en `~/` | 3,2 a 3,3 s | 0,01 a 0,02 s |
| Carpetas en `/mnt/c` | 76 a 84 s | 0,7 a 1,7 s |
| Los dos en `/mnt/c` | `jigd` no arranca: `Operation not supported (os error 95)` | |

**Y no es solo lentitud.** Con el montaje por defecto, en `/mnt/c` todos los archivos aparecen como ejecutables
(`-rwxrwxrwx`).

Las versiones de jig posteriores a la 313 **se niegan** a crear ahí un hogar o una carpeta de trabajo (`jig start` y
`jig clone` no crean nada y dicen dónde ponerla). A una carpeta que ya estaba ahí le dejan sacar su trabajo: avisan una
vez de que la muevas y toman el permiso de ejecución del tronco, no del disco. Con la 313 o una anterior no trabajes ahí:
una carpeta recién creada ya sale con archivos «modificados» (`M run.sh`) y un `land` **mete en el tronco cambios de
permisos que nadie hizo**.

Si ya tienes el proyecto en `C:\`, no lo muevas a mano: clónalo (o impórtalo con `jig import`) y trabaja en la carpeta
que dé `jig start`. Para importar, la ruta `C:\Users\<usuario>\proyecto` es `/mnt/c/Users/<usuario>/proyecto`; las rutas con espacios
van entre comillas. **[importar desde `/mnt/c` sin probar en WSL]**

### Mayúsculas

Linux distingue `A.txt` de `a.txt`; Windows (y macOS), normalmente no. jig no deja que un proyecto tenga los dos:
`jig import` responde `Error CaseCollision: "A.txt" y "a.txt" son el mismo nombre en algunos discos`. En `/mnt/c`, además,
escribir `Texto.txt` donde hay `texto.txt` pisa el mismo archivo. **[esto último sin probar en WSL]**

## 6. Abrir el editor desde Windows **[sin probar en WSL]**

- **VS Code:** instálalo en Windows con la extensión **WSL** (antes «Remote - WSL»). Dentro de Ubuntu:

  ```sh
  code "<la carpeta que imprimió jig start>"
  ```

  VS Code se abre en Windows y trabaja dentro de Linux: su terminal y sus extensiones son las de WSL.
- **Explorador de Windows y otros programas:** los archivos de Linux se ven en `\\wsl$\Ubuntu-24.04\home\<usuario>\`
  (o `\\wsl.localhost\…`). Desde la carpeta, `explorer.exe .` la abre. Sirve para mirar o copiar algo suelto; no para
  que un editor o un agente de Windows trabaje ahí.

Un programa de Windows que escribe en la carpeta puede cambiar los fines de línea (CRLF) o los permisos: revisa
`jig diff` antes de `land`.

## 7. `jigd`: el proceso de fondo

No hace falta arrancarlo: `jig` lo levanta con la primera orden que lo necesita. El de un proyecto clonado de un
servidor se cierra solo tras 15 minutos sin uso.

WSL puede apagar la distribución cuando no queda ninguna ventana abierta, y con ella `jigd`; la siguiente orden lo
vuelve a arrancar. **[el apagado por inactividad, sin probar en WSL]** Si necesitas que siga trabajando (servidor
propio, verificación, tablero), deja una ventana de WSL abierta.

Para un proyecto local (`jig import`) que quieras siempre en marcha, mira primero si hay systemd:

```sh
ps -p 1 -o comm=        # systemd = sí; init = no
```

**Con systemd.** Si no está, añade a `/etc/wsl.conf` (con `sudo`):

```
[boot]
systemd=true
```

y en PowerShell `wsl --shutdown`; vuelve a entrar. **[activarlo, sin probar en WSL]** Después:

```sh
jig service install --work ~/jig-work     # `jig service print` enseña la unidad sin escribir nada
jig service status
```

Se probó que `jigd` corre como unidad de usuario de systemd en WSL y el texto de `jig service print`; `jig service
install`, `--linger` y el arranque tras reiniciar quedan **[sin probar en WSL]**.

**Sin systemd**, a mano: **[sin probar en una distribución sin systemd]**

```sh
nohup ~/.jig/bin/jigd --home ~/.jig --work ~/jig-work > ~/.jig/jigd.out 2>&1 &
```

## 8. Claude Code y sus hooks

Instala y ejecuta Claude Code **dentro de WSL** y ábrelo en Ubuntu (o desde la terminal de VS Code conectado a WSL). Los
hooks que jig deja en cada carpeta llaman al `jig` de Linux: un Claude Code de Windows no puede ejecutarlos.

`jig start` los instala solo, en `.claude/settings.local.json` de la carpeta (`PreToolUse`, `SessionStart`, `Stop`); nada
de eso entra al tronco. Para tenerlos en todos tus proyectos, `jig agent-kit install --global` los pone en `~/.claude`
de Linux.

Se comprobó que los archivos se crean y que el hook responde (deniega `git status` dentro de la carpeta). Una sesión real
de Claude Code dentro de WSL y `--global` quedan **[sin probar en WSL]**.
