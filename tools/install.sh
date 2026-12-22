#!/bin/sh
# Installer of the jig client: `jig` and the `jigd` it starts on demand, into ~/.jig/bin.
# No service, no sudo, no change to shell files.
#
#   curl -fsSL https://raw.githubusercontent.com/commonriskpro/jig/main/tools/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/commonriskpro/jig/main/tools/install.sh | sh -s -- --update
#
# JIG_VERSION        transaction number of the version (default: the one written below)
# JIG_DOWNLOAD_BASE  base URL of the packages (default: the one written below)
# JIG_UPDATE=1       same as --update: replace an existing jig and jigd
set -eu

# Written by whoever publishes this script, in the published copy.
JIG_DEFAULT_VERSION='300'
JIG_DEFAULT_BASE='https://github.com/commonriskpro/jig/releases/download'

say() { printf '%s\n' "$*"; }
die() {
    printf 'jig: %s\n' "$*" >&2
    exit 1
}

cleanup() {
    [ -z "${tmp:-}" ] || rm -rf "${tmp:?}"
    [ -z "${staged_jig:-}" ] || rm -f "${staged_jig:?}"
    [ -z "${staged_jigd:-}" ] || rm -f "${staged_jigd:?}"
}

fetch() { # url file
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$1" -o "$2" || die "no se pudo descargar $1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1" || die "no se pudo descargar $1"
    else
        die "hace falta curl o wget"
    fi
}

sha256_of() { # file
    if command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    elif command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        die "hace falta shasum o sha256sum para comprobar la descarga"
    fi
}

# Prints what is already installed here, if anything.
existing_install() {
    for f in "$bin/jig" "$bin/jigd" \
        "$HOME/Library/LaunchAgents/dev.jig.jigd.plist" \
        "$HOME/.config/systemd/user/jigd.service" \
        /etc/systemd/system/jigd.service; do
        if [ -e "$f" ] || [ -L "$f" ]; then say "  $f"; fi
    done
    command -v jigd 2>/dev/null | awk -v own="$bin/jigd" '$0 != own { print "  " $0 }'
}

main() {
    update=${JIG_UPDATE:-0}
    for arg in "$@"; do
        case $arg in
            --update) update=1 ;;
            *) die "opción desconocida: $arg (solo --update)" ;;
        esac
    done

    system=$(uname -s)
    case $system in
        Darwin) os=macos ;;
        Linux) os=linux ;;
        MINGW* | MSYS* | CYGWIN*) die "Windows no está soportado de forma nativa. Instala WSL2 (wsl --install) y ejecuta este instalador dentro de WSL2." ;;
        *) die "sistema no soportado: $system (macOS o Linux)" ;;
    esac
    machine=$(uname -m)
    case $machine in
        arm64 | aarch64) arch=arm64 ;;
        x86_64 | amd64) arch=x86_64 ;;
        *) die "arquitectura no soportada: $machine (arm64 o x86_64)" ;;
    esac

    [ -n "${HOME:-}" ] || die "HOME no está definido"
    bin=$HOME/.jig/bin
    version=${JIG_VERSION:-$JIG_DEFAULT_VERSION}
    [ -n "$version" ] || die "esta copia no trae versión: define JIG_VERSION=<número>"
    case $version in
        *[!0-9]*) die "JIG_VERSION debe ser un número (el de la @N, sin arroba): $version" ;;
    esac
    base=${JIG_DOWNLOAD_BASE:-$JIG_DEFAULT_BASE}
    [ -n "$base" ] || die "esta copia no trae servidor de descarga: define JIG_DOWNLOAD_BASE=<URL>"
    base=${base%/}

    found=$(existing_install)
    if [ -n "$found" ] && [ "$update" != 1 ]; then
        say "Ya hay una instalación de jig aquí; no se toca nada:" >&2
        say "$found" >&2
        say "Para reemplazar jig y jigd, repite el instalador con --update." >&2
        exit 3
    fi
    for f in "$bin/jig" "$bin/jigd"; do
        [ ! -d "$f" ] || die "$f es una carpeta"
    done

    tmp=
    staged_jig=
    staged_jigd=
    trap cleanup EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/jig-install.XXXXXX") || die "no se pudo crear una carpeta temporal"

    name=jig-$os-$arch.tar.gz
    say "Descargando $name (versión $version)..."
    fetch "$base/$version/$name" "$tmp/$name"
    fetch "$base/$version/$name.sha256" "$tmp/$name.sha256"
    want=$(awk 'NR == 1 { print $1 }' "$tmp/$name.sha256")
    got=$(sha256_of "$tmp/$name")
    [ -n "$want" ] && [ "$want" = "$got" ] || die "el sha256 de $name no coincide; no se instaló nada"

    mkdir "$tmp/x"
    tar -xzf "$tmp/$name" -C "$tmp/x" jig jigd || die "el paquete $name no trae jig y jigd"
    for f in jig jigd; do
        [ -f "$tmp/x/$f" ] && [ ! -L "$tmp/x/$f" ] || die "$f del paquete no es un archivo normal"
    done

    (umask 077 && mkdir -p "$HOME/.jig")
    mkdir -p "$bin"
    # Copied next to the destination first, so each mv is atomic.
    staged_jig=$bin/.jig.new.$$
    staged_jigd=$bin/.jigd.new.$$
    cp "$tmp/x/jig" "$staged_jig"
    cp "$tmp/x/jigd" "$staged_jigd"
    chmod 755 "$staged_jig" "$staged_jigd"
    mv -f "$staged_jigd" "$bin/jigd"
    mv -f "$staged_jig" "$bin/jig"

    say "Instalados jig y jigd (versión $version) en $bin. No se instaló ningún servicio."
    [ "$update" != 1 ] || say "Si había un jigd en marcha, reinícialo para que use el binario nuevo."
    case ":${PATH:-}:" in
        *":$bin:"*) ;;
        *)
            say "$bin no está en el PATH. Añade esta línea al archivo de tu shell (~/.zshrc, ~/.bashrc o ~/.profile):"
            say '  export PATH="$HOME/.jig/bin:$PATH"'
            ;;
    esac
}

main "$@"
