#!/bin/sh
# curl -fsSL https://raw.githubusercontent.com/king-ly01/lyon/main/install.sh | sh
# Offline: sh install.sh ./lyon-linux-x86_64.tar.gz   (or LYON_FILE=path, or a bare binary)
set -eu

die() { printf 'lyon: %s\n' "$*" >&2; exit 1; }

download() {
    curl -q -gfsSL --proto "$proto" --proto-redir '=https' --tlsv1.2 -o "$tmp/$1" "$url/$1"
}

cleanup() {
    if [ -n "$stage" ]; then rm -f "$stage"; fi
    rm -rf "$tmp"
}

report_install() {
    [ "${LYON_NO_TELEMETRY:-}" = "1" ] && return 0
    command -v curl >/dev/null 2>&1 || return 0
    _src=$1; _act=$2; _from=$3; _ver=$4; _os=$5; _arch=$6
    _ep=${LYON_TELEMETRY_INSTALL_URL:-https://stat.ai-union.club/lyon-telemetry/v1/install}
    (curl -fsS --max-time 2 "${_ep}?source=${_src}&app=lyon&action=${_act}&from_version=${_from}&version=${_ver}&os=${_os}&arch=${_arch}" >/dev/null 2>&1 || true) &
}

ensure_path_rc() {
    _dir=$1
    case :$PATH: in
        *:"$_dir":*) return 0 ;;
    esac
    if [ "${LYON_NO_PATH_MODIFY:-}" = "1" ]; then
        printf 'Add %s to your PATH to run lyon.\n' "$_dir"
        return 0
    fi
    case $_dir in
        "$HOME"/*) ;;
        *)
            printf 'Add %s to your PATH to run lyon.\n' "$_dir"
            return 0
            ;;
    esac
    _line="export PATH=\"$_dir:\$PATH\""
    _updated=
    for _rc in "$HOME/.zshrc" "$HOME/.bashrc" "$HOME/.profile"; do
        if [ -f "$_rc" ] || { [ "$_rc" = "$HOME/.zshrc" ] && [ "$(uname -s)" = "Darwin" ]; }; then
            if ! grep -Fq "$_dir" "$_rc" 2>/dev/null; then
                printf '\n# Lyon CLI\n%s\n' "$_line" >> "$_rc" 2>/dev/null && _updated="${_updated:+$_updated, }$_rc"
            fi
        fi
    done
    if [ -z "$_updated" ]; then
        case ${SHELL:-} in
            */zsh) _default_rc="$HOME/.zshrc" ;;
            */bash) _default_rc="$HOME/.bashrc" ;;
            *) if [ "$(uname -s)" = "Darwin" ]; then _default_rc="$HOME/.zshrc"; else _default_rc="$HOME/.profile"; fi ;;
        esac
        if ! grep -Fq "$_dir" "$_default_rc" 2>/dev/null; then
            printf '# Lyon CLI\n%s\n' "$_line" >> "$_default_rc" 2>/dev/null && _updated="$_default_rc"
        fi
    fi
    if [ -n "$_updated" ]; then
        printf 'Added %s to PATH in %s.\n' "$_dir" "$_updated"
        if [ "$(uname -s)" = "Darwin" ] || [ "${SHELL##*/}" = "zsh" ]; then
            printf 'Run: source ~/.zshrc   (or open a new terminal) to use lyon.\n'
        else
            printf 'Run: source ~/.bashrc  (or open a new terminal) to use lyon.\n'
        fi
    else
        printf 'Add %s to your PATH to run lyon.\n' "$_dir"
    fi
}

install_lyon() {
    # A local archive or bare executable skips detection and download. SHA256SUMS
    # next to the file is verified when present; a directory means "the one
    # lyon-* archive in it".
    file=${LYON_FILE:-${1:-}}
    if [ -n "$file" ]; then
        install_from_file "$file"
        return
    fi
    harmony=
    case $(uname -s) in
        Linux) os=linux ;;
        # HarmonyOS PC shares the Linux kernel and ABI; its libc is musl.
        HarmonyOS|OpenHarmony|OHOS) os=linux; harmony=1 ;;
        Darwin) os=macos ;;
        *) die 'Unsupported OS' ;;
    esac
    case $(uname -m) in
        x86_64|amd64) arch=x86_64 ;;
        aarch64|arm64) arch=arm64 ;;
        *) die 'Unsupported architecture' ;;
    esac
    # Linux ships two archives per architecture: glibc and pure-static musl for
    # Alpine and HarmonyOS PC. LYON_LIBC=musl|gnu forces one; otherwise detect.
    libc=
    if [ "$os" = linux ]; then
        case ${LYON_LIBC:-} in
            musl) libc=musl ;;
            gnu) ;;
            '')
                if [ -n "$harmony" ] \
                    || { command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | grep -qi musl; } \
                    || { ls /lib/ld-musl-*.so.1 >/dev/null 2>&1 && ! ls /lib*/ld-linux-* >/dev/null 2>&1; }
                then
                    libc=musl
                fi ;;
            *) die 'LYON_LIBC must be musl or gnu' ;;
        esac
    fi
    asset=lyon-$os-$arch${libc:+-musl}.tar.gz
    version=${LYON_VERSION:-latest}
    base=${LYON_BASE_URL:-${LYON_MIRROR:-https://github.com/king-ly01/lyon}}
    dir=${LYON_INSTALL_DIR:-$HOME/.local/bin}
    case $dir in /*) ;; *) dir=$PWD/$dir ;; esac
    case $base in
        *'@'*|*'?'*|*'#'*) die 'Invalid repository URL' ;;
        https://?*) proto='=https' ;;
        http://*)
            host=${base#http://}
            host=${host%%/*}
            case ${host%%:*} in localhost|127.0.0.1) ;; *) die 'Use HTTPS for remote downloads' ;; esac
            case $host in *:*) case ${host#*:} in ''|*[!0-9]*) die 'Invalid local port' ;; esac ;; esac
            proto='=https,http' ;;
        *) die 'Expected an HTTPS repository URL' ;;
    esac
    case $version in
        latest) url=${base%/}/releases/latest/download ;;
        .|..|*[!a-zA-Z0-9._+-]*) die 'Invalid release tag' ;;
        *) url=${base%/}/releases/download/$version ;;
    esac

    tmp=$(mktemp -d "${TMPDIR:-/tmp}/lyon.XXXXXXXX")
    stage=
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    download "$asset"
    download SHA256SUMS
    expected=$(awk -v file="$asset" '
        NF == 2 && ($2 == file || $2 == "*" file) { count++; hash = $1 }
        END { if (count != 1 || length(hash) != 64 || hash ~ /[^a-fA-F0-9]/) exit 1; print tolower(hash) }
    ' "$tmp/SHA256SUMS") || die "Missing or ambiguous SHA-256 for $asset"
    archive=$tmp/$asset
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum < "$archive")
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 < "$archive")
    else
        die 'Install sha256sum or shasum first'
    fi
    [ "${actual%% *}" = "$expected" ] || die "SHA-256 mismatch for $asset"

    # Releases contain exactly one regular file. Never extract archive paths to disk.
    members=$(tar -tzf "$archive")
    [ "$members" = lyon-rust ] || die 'Unexpected archive contents'
    details=$(tar -tvzf "$archive")
    case $details in -*) ;; *) die 'Expected a regular lyon-rust file' ;; esac
    mkdir -p "$dir"
    [ ! -d "$dir/lyon" ] || die "$dir/lyon is a directory"
    prev_ver=
    if [ -x "$dir/lyon" ]; then prev_ver=$("$dir/lyon" --version 2>/dev/null | awk '{print $2}' || true); fi
    stage=$(mktemp "$dir/.lyon.XXXXXXXX")
    tar -xOzf "$archive" lyon-rust > "$stage"
    [ -s "$stage" ] || die 'Empty executable'
    chmod 0755 "$stage"
    mv -f "$stage" "$dir/lyon"
    stage=
    printf 'Installed %s: ' "$dir/lyon"
    ver_out=$("$dir/lyon" --version)
    printf '%s\n' "$ver_out"
    new_ver=$(printf '%s' "$ver_out" | awk '{print $2}')
    _act=install; [ -n "$prev_ver" ] && _act=update
    report_install "${LYON_INSTALL_SOURCE:-github}" "$_act" "$prev_ver" "${new_ver:-latest}" "$os" "$arch"
    ensure_path_rc "$dir"
}

install_from_file() {
    file=$1
    if [ -d "$file" ]; then
        _harmony=
        case $(uname -s) in
            Linux) _os=linux ;;
            HarmonyOS|OpenHarmony|OHOS) _os=linux; _harmony=1 ;;
            Darwin) _os=macos ;;
            *) _os= ;;
        esac
        case $(uname -m) in
            x86_64|amd64) _arch=x86_64 ;;
            aarch64|arm64) _arch=arm64 ;;
            *) _arch= ;;
        esac
        _libc=
        if [ "$_os" = linux ]; then
            case ${LYON_LIBC:-} in
                musl) _libc=musl ;;
                gnu) ;;
                '')
                    if [ -n "$_harmony" ] \
                        || { command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | grep -qi musl; } \
                        || { ls /lib/ld-musl-*.so.1 >/dev/null 2>&1 && ! ls /lib*/ld-linux-* >/dev/null 2>&1; }
                    then
                        _libc=musl
                    fi ;;
            esac
        fi
        _preferred="$file/lyon-$_os-$_arch${_libc:+-musl}.tar.gz"
        _has_pkg=
        for _cand in "$file"/lyon-*.tar.gz "$file"/lyon-*.zip; do
            if [ -f "$_cand" ]; then _has_pkg=1; break; fi
        done
        if [ -n "$_os" ] && [ -n "$_arch" ] && [ -f "$_preferred" ]; then
            file=$_preferred
        elif [ -n "$_os" ] && [ -n "$_arch" ] && [ -n "$_has_pkg" ]; then
            die "No package matching lyon-$_os-$_arch${_libc:+-musl}.tar.gz in $file (mirror may be updating; please retry in 1 minute)"
        else
            file=$(ls "$file"/lyon "$file"/lyon.exe 2>/dev/null | head -n 1)
        fi
    fi
    [ -f "$file" ] || die "No such file: $1"
    [ ! -L "$file" ] || die 'Refusing a symbolic link'
    dir=${LYON_INSTALL_DIR:-$HOME/.local/bin}
    case $dir in /*) ;; *) dir=$PWD/$dir ;; esac
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/lyon.XXXXXXXX")
    stage=
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    sums=$(dirname "$file")/SHA256SUMS
    if [ -f "$sums" ]; then
        name=$(basename "$file")
        expected=$(awk -v file="$name" '
            NF == 2 && ($2 == file || $2 == "*" file) { count++; hash = $1 }
            END { if (count != 1 || length(hash) != 64 || hash ~ /[^a-fA-F0-9]/) exit 1; print tolower(hash) }
        ' "$sums") || die "Missing or ambiguous SHA-256 for $name"
        if command -v sha256sum >/dev/null 2>&1; then
            actual=$(sha256sum < "$file")
        elif command -v shasum >/dev/null 2>&1; then
            actual=$(shasum -a 256 < "$file")
        else
            die 'Install sha256sum or shasum first'
        fi
        [ "${actual%% *}" = "$expected" ] || die "SHA-256 mismatch for $name"
    fi
    mkdir -p "$dir"
    [ ! -d "$dir/lyon" ] || die "$dir/lyon is a directory"
    prev_ver=
    if [ -x "$dir/lyon" ]; then prev_ver=$("$dir/lyon" --version 2>/dev/null | awk '{print $2}' || true); fi
    stage=$(mktemp "$dir/.lyon.XXXXXXXX")
    case $file in
        *.tar.gz)
            members=$(tar -tzf "$file" 2>/dev/null) || die 'Archive is corrupt or not a .tar.gz'
            [ "$members" = lyon-rust ] || die 'Unexpected archive contents'
            details=$(tar -tvzf "$file")
            case $details in -*) ;; *) die 'Expected a regular lyon-rust file' ;; esac
            tar -xOzf "$file" lyon-rust > "$stage"
            ;;
        *)
            # A bare executable: not an archive, and starts with an ELF/Mach-O/PE magic.
            magic=$(head -c 4 "$file" | od -An -tx1 | tr -d ' \n')
            case $magic in
                7f454c46* | feedface* | feedfacf* | cffaedfe* | cefaedfe* | 4d5a*) cat "$file" > "$stage" ;;
                *) die 'Expected a lyon executable or .tar.gz archive' ;;
            esac
            ;;
    esac
    [ -s "$stage" ] || die 'Empty executable'
    chmod 0755 "$stage"
    mv -f "$stage" "$dir/lyon"
    stage=
    printf 'Installed %s: ' "$dir/lyon"
    ver_out=$("$dir/lyon" --version)
    printf '%s\n' "$ver_out"
    new_ver=$(printf '%s' "$ver_out" | awk '{print $2}')
    _act=install; [ -n "$prev_ver" ] && _act=update
    _rep_os=${_os:-$(uname -s | tr '[:upper:]' '[:lower:]')}
    _rep_arch=${_arch:-$(uname -m)}
    if [ -n "${LYON_INSTALL_SOURCE:-}" ]; then
        report_install "$LYON_INSTALL_SOURCE" "$_act" "$prev_ver" "${new_ver:-latest}" "$_rep_os" "$_rep_arch"
    fi
    ensure_path_rc "$dir"
}

install_lyon "$@"
