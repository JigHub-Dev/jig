#!/bin/sh
# Installer of the jig client: `jig` and the `jigd` it starts on demand, into ~/.jig/bin.
# No service, no sudo, no change to shell files.
#
#   curl -fsSL https://example.com/install.sh | sh
#   curl -fsSL https://example.com/install.sh | sh -s -- --update
#
# JIG_VERSION        transaction number of the version (default: the one written below)
# JIG_DOWNLOAD_BASE  base URL of the packages (default: the one written below)
# JIG_UPDATE=1       same as --update: replace an existing jig and jigd
#
# It speaks Spanish on a system set to Spanish, and English otherwise.
set -eu

# Written by whoever publishes this script, in the published copy.
JIG_DEFAULT_VERSION='319'
JIG_DEFAULT_BASE='https://github.com/JigHub-Dev/jig/releases/download'

# The oldest glibc the Linux package runs on.
JIG_GLIBC_MIN=2.31

say() { printf '%s\n' "$*"; }

# `es` or `en`, from the locale: the first of LC_ALL, LC_MESSAGES and LANG that is set, and on a Mac
# that sets none, the first of the system's languages.
detect_lang() {
    found=${LC_ALL:-${LC_MESSAGES:-${LANG:-}}}
    if [ -z "$found" ] && [ "$(uname -s)" = Darwin ]; then
        found=$(defaults read -g AppleLanguages </dev/null 2>/dev/null |
            sed -n '2s/^[[:space:]]*"\{0,1\}//p') || found=
    fi
    case $found in
        es*) say es ;;
        *) say en ;;
    esac
}
lang=$(detect_lang)

# The Spanish or the English of the two texts.
t() {
    if [ "$lang" = es ]; then printf '%s' "$1"; else printf '%s' "$2"; fi
}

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
        curl -fsSL "$1" -o "$2" || die "$(t "no se pudo descargar $1" "could not download $1")"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1" || die "$(t "no se pudo descargar $1" "could not download $1")"
    else
        die "$(t "hace falta curl o wget" "curl or wget is needed")"
    fi
}

sha256_of() { # file
    if command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    elif command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        die "$(t "hace falta shasum o sha256sum para comprobar la descarga" "shasum or sha256sum is needed to check the download")"
    fi
}

# Refuses a system there is no package for, saying why and how to build from source.
no_package() {
    printf 'jig: %s\n' "$*" >&2
    t "Para compilarlo desde el código (hace falta rustup y un compilador de C):" \
        "To build it from source (rustup and a C compiler are needed):" >&2
    printf '\n' >&2
    cat >&2 <<'SOURCE'
  git clone https://github.com/jighub-dev/jig && cd jig
  cargo build --release -p jig -p jigd
  mkdir -p ~/.jig/bin && cp target/release/jig target/release/jigd ~/.jig/bin/
SOURCE
    exit 1
}

# Refuses a Linux whose C library the package cannot run on.
check_glibc() {
    found=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '$1 == "glibc" { print $2 }') || found=
    [ -n "$found" ] || found=$(ldd --version 2>/dev/null | awk 'NR == 1 && /GLIBC|GNU libc/ { print $NF }') || found=
    case $found in
        *[0-9].[0-9]*) ;;
        *) no_package "$(t "este sistema no sirve: jig necesita glibc ≥ $JIG_GLIBC_MIN (hace falta Ubuntu 20.04 o algo igual de nuevo) y aquí no se encuentra glibc (¿musl?)" \
            "this system will not do: jig needs glibc ≥ $JIG_GLIBC_MIN (Ubuntu 20.04 or something as new) and no glibc is found here (musl?)")" ;;
    esac
    major=${found%%.*}
    minor=${found#*.}
    minor=${minor%%[!0-9]*}
    if [ "$major" -lt "${JIG_GLIBC_MIN%.*}" ] ||
        { [ "$major" -eq "${JIG_GLIBC_MIN%.*}" ] && [ "$minor" -lt "${JIG_GLIBC_MIN#*.}" ]; }; then
        no_package "$(t "este sistema es demasiado viejo: jig necesita glibc ≥ $JIG_GLIBC_MIN; tienes $found. Para el paquete ya compilado hace falta Ubuntu 20.04 o algo igual de nuevo." \
            "this system is too old: jig needs glibc ≥ $JIG_GLIBC_MIN; you have $found. The prebuilt package needs Ubuntu 20.04 or something as new.")"
    fi
}

# Restarts the service (`jig service install`, whatever its label) that runs the jigd installed here.
# Sets `service` to its name, `restart` to the command that restarts it, `restart_failed` to 1 when it
# could not be done from here, and `service_home` to 1 when it serves ~/.jig.
restart_service() {
    service=
    restart=
    restart_failed=
    service_home=
    real=$(cd "$bin" && pwd -P)
    if [ "$os" = macos ]; then
        uid=$(id -u)
        for unit in "$HOME"/Library/LaunchAgents/*.plist; do
            [ -f "$unit" ] || continue
            grep -qF -e "<string>$bin/jigd</string>" -e "<string>$real/jigd</string>" "$unit" || continue
            label=${unit##*/}
            label=${label%.plist}
            for domain in "gui/$uid" "user/$uid"; do
                launchctl print "$domain/$label" >/dev/null 2>&1 || continue
                service=$label
                restart="launchctl kickstart -k $domain/$label"
                launchctl kickstart -k "$domain/$label" >/dev/null || restart_failed=1
                if grep -qF -e "<string>$HOME/.jig</string>" -e "<string>${real%/bin}</string>" "$unit"; then
                    service_home=1
                fi
                break
            done
        done
        return 0
    fi
    for unit in "$HOME"/.config/systemd/user/*.service /etc/systemd/system/*.service; do
        [ -f "$unit" ] || continue
        grep -qF -e "ExecStart=$bin/jigd " -e "ExecStart=\"$bin/jigd\" " \
            -e "ExecStart=$real/jigd " -e "ExecStart=\"$real/jigd\" " "$unit" || continue
        name=${unit##*/}
        case $unit in
            /etc/*)
                systemctl is-active --quiet "$name" 2>/dev/null || continue
                restart="sudo systemctl restart $name"
                # Without root it would only ask for a password nobody is there to type.
                { [ "$(id -u)" = 0 ] && systemctl restart "$name"; } || restart_failed=1
                ;;
            *)
                systemctl --user is-active --quiet "$name" 2>/dev/null || continue
                restart="systemctl --user restart $name"
                systemctl --user restart "$name" || restart_failed=1
                ;;
        esac
        service=$name
        if grep -qF -e "--home $HOME/.jig " -e "--home ${real%/bin} " "$unit"; then
            service_home=1
        fi
    done
}

# Whether the jigd that answers is of the same release as the jig just installed (it has a moment).
jigd_is_new() {
    tries=0
    while :; do
        said=$(JIG_HOME="$HOME/.jig" "$bin/jig" --version 2>/dev/null) || said=
        mine=$(printf '%s\n' "$said" | sed -n '1s/^jig //p')
        theirs=$(printf '%s\n' "$said" | sed -n '2s/^jigd //p')
        [ -n "$mine" ] && [ "$mine" = "$theirs" ] && return 0
        tries=$((tries + 1))
        [ "$tries" -lt 30 ] || return 1
        sleep 1
    done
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

# The name of the person's shell: $SHELL, or else the one that ran this installer.
user_shell() {
    name=${SHELL:-}
    case ${name##*/} in
        zsh | bash | fish) ;;
        *)
            parent=$(ps -o comm= -p "$PPID" 2>/dev/null) || parent=
            case ${parent##*[/-]} in
                zsh | bash | fish) name=$parent ;;
            esac
            ;;
    esac
    name=${name##*[/-]}
    say "$name"
}

# Says how to get $bin on the PATH, for good and in this terminal. It edits no file of theirs.
path_hint() {
    case ":${PATH:-}:" in
        *":$bin:"* | *":$bin/:"*) return 0 ;;
    esac
    line='export PATH="$HOME/.jig/bin:$PATH"'
    shell=$(user_shell)
    say "$(t "$bin no está en el PATH." "$bin is not on the PATH.")"
    case $shell in
        fish)
            say "$(t "Para dejarlo fijo en fish (vale también para esta terminal):" "To keep it there in fish (this terminal included):")"
            say '  fish_add_path ~/.jig/bin'
            say "$(t "Si tu fish no tiene fish_add_path (anterior a 3.2), añade esta línea a ~/.config/fish/config.fish:" \
                "If your fish has no fish_add_path (older than 3.2), add this line to ~/.config/fish/config.fish:")"
            say '  set -gx PATH $HOME/.jig/bin $PATH'
            return 0
            ;;
        zsh) rc='~/.zshrc' ;;
        bash)
            # A terminal on macOS starts a login shell, which does not read ~/.bashrc.
            if [ "$os" = macos ]; then rc='~/.bash_profile'; else rc='~/.bashrc'; fi
            ;;
        *) rc='~/.profile' ;;
    esac
    say "$(t "Para dejarlo fijo, ejecuta:" "To keep it there, run:")"
    say "  echo '$line' >> $rc"
    say "$(t "Y para usarlo ya en esta terminal:" "And to use it now in this terminal:")"
    say "  $line"
}

main() {
    update=${JIG_UPDATE:-0}
    for arg in "$@"; do
        case $arg in
            --update) update=1 ;;
            *) die "$(t "opción desconocida: $arg (solo --update)" "unknown option: $arg (only --update)")" ;;
        esac
    done

    system=$(uname -s)
    case $system in
        Darwin) os=macos ;;
        Linux) os=linux ;;
        MINGW* | MSYS* | CYGWIN*) die "$(t "Windows no está soportado de forma nativa. Instala WSL2 (wsl --install) y ejecuta este instalador dentro de WSL2." \
            "Windows is not supported natively. Install WSL2 (wsl --install) and run this installer inside WSL2.")" ;;
        *) die "$(t "sistema no soportado: $system (macOS o Linux)" "unsupported system: $system (macOS or Linux)")" ;;
    esac
    machine=$(uname -m)
    case $machine in
        arm64 | aarch64) arch=arm64 ;;
        x86_64 | amd64) arch=x86_64 ;;
        *) die "$(t "arquitectura no soportada: $machine (arm64 o x86_64)" "unsupported architecture: $machine (arm64 or x86_64)")" ;;
    esac
    # Under Rosetta an Apple silicon Mac says x86_64.
    if [ "$os-$arch" = macos-x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then
        arch=arm64
    fi
    case $os-$arch in
        linux-x86_64) check_glibc ;;
        macos-arm64) ;;
        *) no_package "$(t "no hay paquete ya compilado para $system $machine: solo para Linux x86_64 y macOS arm64." \
            "there is no prebuilt package for $system $machine: only for Linux x86_64 and macOS arm64.")" ;;
    esac

    [ -n "${HOME:-}" ] || die "$(t "HOME no está definido" "HOME is not set")"
    bin=$HOME/.jig/bin
    version=${JIG_VERSION:-$JIG_DEFAULT_VERSION}
    [ -n "$version" ] || die "$(t "esta copia no trae versión: define JIG_VERSION=<número>" "this copy names no version: set JIG_VERSION=<number>")"
    case $version in
        *[!0-9]*) die "$(t "JIG_VERSION debe ser un número (el de la @N, sin arroba): $version" "JIG_VERSION must be a number (the one of @N, without the at sign): $version")" ;;
    esac
    base=${JIG_DOWNLOAD_BASE:-$JIG_DEFAULT_BASE}
    [ -n "$base" ] || die "$(t "esta copia no trae servidor de descarga: define JIG_DOWNLOAD_BASE=<URL>" "this copy names no download server: set JIG_DOWNLOAD_BASE=<URL>")"
    base=${base%/}

    found=$(existing_install)
    if [ -n "$found" ] && [ "$update" != 1 ]; then
        say "$(t "Ya hay una instalación de jig aquí; no se toca nada:" "jig is already installed here; nothing is touched:")" >&2
        say "$found" >&2
        say "$(t "Para reemplazar jig y jigd, repite el instalador con --update." "To replace jig and jigd, run the installer again with --update.")" >&2
        exit 3
    fi
    for f in "$bin/jig" "$bin/jigd"; do
        [ ! -d "$f" ] || die "$(t "$f es una carpeta" "$f is a directory")"
    done

    tmp=
    staged_jig=
    staged_jigd=
    trap cleanup EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/jig-install.XXXXXX") || die "$(t "no se pudo crear una carpeta temporal" "could not create a temporary directory")"

    name=jig-$os-$arch.tar.gz
    say "$(t "Descargando $name (versión $version)..." "Downloading $name (version $version)...")"
    fetch "$base/$version/$name" "$tmp/$name"
    fetch "$base/$version/$name.sha256" "$tmp/$name.sha256"
    want=$(awk 'NR == 1 { print $1 }' "$tmp/$name.sha256")
    got=$(sha256_of "$tmp/$name")
    [ -n "$want" ] && [ "$want" = "$got" ] || die "$(t "el sha256 de $name no coincide; no se instaló nada" "the sha256 of $name does not match; nothing was installed")"

    mkdir "$tmp/x"
    tar -xzf "$tmp/$name" -C "$tmp/x" jig jigd || die "$(t "el paquete $name no trae jig y jigd" "the package $name does not hold jig and jigd")"
    for f in jig jigd; do
        [ -f "$tmp/x/$f" ] && [ ! -L "$tmp/x/$f" ] || die "$(t "$f del paquete no es un archivo normal" "$f in the package is not a regular file")"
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

    say "$(t "Instalados jig y jigd (versión $version) en $bin." "Installed jig and jigd (version $version) in $bin.")"
    failed=0
    restart_service
    if [ "$update" = 1 ]; then
        # Stops a jigd of an older release, waiting for its work; the next command starts the new one.
        JIG_HOME="$HOME/.jig" JIG_STOP_STALE=1 "$bin/jig" --version >/dev/null ||
            say "$(t "Si había un jigd en marcha, reinícialo para que use el binario nuevo." "If a jigd was running, restart it so that it uses the new binary.")"
    fi
    if [ -z "$service" ]; then
        say "$(t "No se instaló ningún servicio." "No service was installed.")"
    elif [ -n "$restart_failed" ]; then
        say "$(t "El servicio $service sigue con el jigd anterior. Reinícialo así: $restart" "The service $service still runs the previous jigd. Restart it with: $restart")" >&2
        failed=1
    elif [ -n "$service_home" ] && ! jigd_is_new; then
        say "$(t "Se reinició el servicio $service, pero no responde el jigd nuevo. Mira $bin/jig service status; para reiniciarlo otra vez: $restart" \
            "The service $service was restarted, but the new jigd does not answer. See $bin/jig service status; to restart it again: $restart")" >&2
        failed=1
    else
        say "$(t "Se reinició el servicio $service, que ya estaba instalado, con el jigd nuevo." "Restarted the service $service, which was already installed, with the new jigd.")"
    fi
    path_hint
    return "$failed"
}

main "$@"
