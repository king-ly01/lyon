#!/bin/sh
# curl -fsSL https://raw.githubusercontent.com/king-ly01/lyon/main/install.sh | sh
# Offline: sh install.sh ./lyon-linux-x86_64.tar.gz   (or LYON_FILE=path, or a bare binary)
# Preview:  sh install.sh --dry-run   runs every step but downloads, extracts and writes nothing.
set -eu
# SHELL is unset in containers, cron, `env -i` and OpenHarmony sub-shells; set -u would abort on it.
: "${SHELL:=/bin/sh}"

die() { printf 'lyon: %s\n' "$*" >&2; exit 1; }

# The message for a staged binary that cannot run. glibc's loader names the missing
# GLIBC_ version, which the static musl build does not need.
staged_failure() {
    printf 'Binary cannot run on this OS/architecture (existing installation untouched): %s' "$1"
    case $1 in *GLIBC_*) printf ' Install the static musl build instead (LYON_LIBC=musl sh install.sh).' ;; esac
}

# True when the staged binary's output is glibc's loader naming a missing GLIBC_ version.
glibc_missing() {
    case $1 in *GLIBC_*) ;; *) return 1 ;; esac
    case $1 in *"not found"*) return 0 ;; esac
    return 1
}

# Prints the lower-case SHA-256 recorded for file $2 in checksum list $1; exits 1 when the
# entry is missing, duplicated or malformed.
sum_for() {
    awk -v file="$2" '
        NF == 2 && ($2 == file || $2 == "*" file) { count++; hash = $1 }
        END { if (count != 1 || length(hash) != 64 || hash ~ /[^a-fA-F0-9]/) exit 1; print tolower(hash) }
    ' "$1"
}

# Prints SHA-256 and name for file $1 (the usual sha256sum format).
sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum < "$1"
    elif command -v shasum >/dev/null 2>&1; then shasum -a 256 < "$1"
    else die 'Install sha256sum or shasum first'
    fi
}

# Validates that archive $1 holds only a regular file named lyon-rust and extracts it into
# a fresh staged file in $dir. Sets stage and archive.
stage_archive() {
    archive=$1
    members=$(tar -tzf "$archive") || die 'Archive is corrupt or not a .tar.gz'
    [ "$members" = lyon-rust ] || die 'Unexpected archive contents'
    details=$(tar -tvzf "$archive")
    case $details in -*) ;; *) die 'Expected a regular lyon-rust file' ;; esac
    [ -z "${stage:-}" ] || rm -f "$stage"
    stage=$(mktemp "$dir/.lyon.XXXXXXXX")
    tar -xOzf "$archive" lyon-rust > "$stage"
    [ -s "$stage" ] || die 'Empty executable'
    chmod 0755 "$stage"
}

download() {
    curl -q -gfsSL --proto "$proto" --proto-redir '=https' --tlsv1.2 -o "$tmp/$1" "$url/$1"
}

cleanup() {
    if [ -n "${stage:-}" ]; then rm -f "$stage"; fi
    [ -z "${tmp:-}" ] || rm -rf "$tmp"
}

# Appends "# Lyon CLI" and the PATH line to an rc file, after a blank line when given a
# third argument. --dry-run only reports the write.
rc_append() {
    if [ -n "${dry_run:-}" ]; then
        printf 'dry-run: would write to %s: %s\n' "$1" "$2"
        return 0
    fi
    { [ -z "${3:-}" ] || printf '\n'; printf '# Lyon CLI\n%s\n' "$2"; } >> "$1" 2>/dev/null
}

# Sets dir: LYON_INSTALL_DIR, else $HOME/.local/bin. HOME may be unset; never fall back to "/".
install_dir() {
    if [ -n "${LYON_INSTALL_DIR:-}" ]; then dir=$LYON_INSTALL_DIR
    elif [ -n "${HOME:-}" ]; then dir=$HOME/.local/bin
    else die 'HOME is not set; set HOME or LYON_INSTALL_DIR to choose the install directory'
    fi
    case "$dir" in /*) ;; *) dir=${PWD:-$(pwd)}/$dir ;; esac
}

# --- libc detection --------------------------------------------------------------
# Tests inject LYON_LIBC_ROOT (prefix of every filesystem probe) and LYON_LDD (the ldd command).

# Prints the ELF interpreter (PT_INTERP) of the running shell, or nothing when the shell
# is static or /proc is unavailable. musl's is ld-musl-*, glibc's is ld-linux-*.
shell_loader() {
    grep -a -o -E '/[A-Za-z0-9_./-]*ld-(musl|linux)[A-Za-z0-9_.-]*' "/proc/$$/exe" 2>/dev/null | head -n 1
}

# Prints musl or glibc. In order: a HarmonyOS kernel, the loader this shell runs on
# (not under LYON_LIBC_ROOT, which describes another system), $LYON_LDD --version
# mentioning musl, then musl loaders under ${LYON_LIBC_ROOT}. gcompat adds a
# glibc-looking /lib/ld-linux-* to a musl system, so a musl loader anywhere means musl.
detect_libc() {
    case $(uname -s) in HarmonyOS|OpenHarmony|OHOS) echo musl; return 0 ;; esac
    if [ -z "${LYON_LIBC_ROOT:-}" ]; then
        case $(shell_loader) in
            */ld-musl-*) echo musl; return 0 ;;
            ?*) echo glibc; return 0 ;;
        esac
    fi
    if command -v "${LYON_LDD:-ldd}" >/dev/null 2>&1 && "${LYON_LDD:-ldd}" --version 2>&1 | grep -qi musl; then
        echo musl
        return 0
    fi
    for _loader in "${LYON_LIBC_ROOT:-}"/lib/ld-musl-*.so.1 "${LYON_LIBC_ROOT:-}"/system/lib/ld-musl-*; do
        if [ -e "$_loader" ]; then echo musl; return 0; fi
    done
    echo glibc
}

# Sets libc to musl or empty: LYON_LIBC=musl|gnu forces one, otherwise detect_libc decides.
select_libc() {
    case ${LYON_LIBC:-} in
        musl) libc=musl ;;
        gnu) libc= ;;
        '') libc=$(detect_libc); [ "$libc" = musl ] || libc= ;;
        *) die 'LYON_LIBC must be musl or gnu' ;;
    esac
}

# No release states the glibc its archives need, so the installer cannot know it before
# downloading: a pinned old tag was built with whatever ran then, and `latest` is built on
# runner images that change over time. So the installer refuses no glibc version before
# downloading. HINT_GLIBC is the glibc of Ubuntu 24.04; hosts with an older one get a
# warning. An archive is installed only if its binary runs here (see install_lyon). The
# musl archives are static and skip this.
HINT_GLIBC=2.39

# Prints the host glibc version (e.g. 2.39), or nothing when it cannot be determined.
glibc_version() {
    _ldd=${LYON_LDD:-ldd}
    _out=
    command -v "$_ldd" >/dev/null 2>&1 && _out=$("$_ldd" --version 2>&1)
    _v=$(printf '%s\n' "$_out" | awk 'tolower($0) ~ /glibc|gnu libc/ && match($0, /[0-9]+\.[0-9]+/) { print substr($0, RSTART, RLENGTH); exit }')
    # busybox ldd reports no glibc version; ask glibc itself.
    [ -n "$_v" ] || _v=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk 'NR == 1 { print $2 }')
    if [ -n "$_v" ]; then printf '%s\n' "$_v"; fi
}

# Succeeds when glibc version $1 is at least $2 (compares major, then minor).
glibc_at_least() {
    awk -v have="$1" -v need="$2" 'BEGIN {
        split(have, h, "."); split(need, n, ".")
        if (h[1] + 0 != n[1] + 0) exit (h[1] + 0 < n[1] + 0)
        exit (h[2] + 0 < n[2] + 0)
    }'
}

# Warns, never fails, when the host glibc is older than HINT_GLIBC.
glibc_hint() {
    [ "$os" = linux ] && [ "$libc" != musl ] || return 0
    _have=$(glibc_version)
    [ -n "$_have" ] && ! glibc_at_least "$_have" "$HINT_GLIBC" || return 0
    printf 'lyon: warning: this system has glibc %s and %s may need a newer one; a release does not state the glibc its archives need. The archive is installed only if its binary runs here, so an existing lyon is kept otherwise. The static build needs no glibc: LYON_LIBC=musl sh install.sh\n' "$_have" "$asset" >&2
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
    case :${PATH:-}: in
        *:"$_dir":*) return 0 ;;
    esac
    # Without HOME there is no rc file to edit: say so instead of touching / or failing.
    if [ "${LYON_NO_PATH_MODIFY:-}" = "1" ] || [ -z "${HOME:-}" ]; then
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
                rc_append "$_rc" "$_line" blank && _updated="${_updated:+$_updated, }$_rc"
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
            rc_append "$_default_rc" "$_line" && _updated="$_default_rc"
        fi
    fi
    if [ -n "$_updated" ]; then
        if [ -n "${dry_run:-}" ]; then
            printf 'dry-run: would add %s to PATH in %s.\n' "$_dir" "$_updated"
            return 0
        fi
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
    dry_run=
    if [ "${1:-}" = --dry-run ]; then dry_run=1; shift; fi
    file=${LYON_FILE:-${1:-}}
    if [ -n "$file" ]; then
        install_from_file "$file"
        return
    fi
    case $(uname -s) in
        Linux) os=linux ;;
        # HarmonyOS PC shares the Linux kernel and ABI; detect_libc knows its libc is musl.
        HarmonyOS|OpenHarmony|OHOS) os=linux ;;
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
    if [ "$os" = linux ]; then select_libc; fi
    asset=lyon-$os-$arch${libc:+-musl}.tar.gz
    version=${LYON_VERSION:-latest}
    base=${LYON_BASE_URL:-${LYON_MIRROR:-https://github.com/king-ly01/lyon}}
    install_dir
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
    glibc_hint

    # --dry-run: everything above ran for real; nothing below downloads, extracts or writes.
    if [ -n "$dry_run" ]; then
        printf 'dry-run: would download %s/%s and SHA256SUMS\n' "$url" "$asset"
        printf 'dry-run: would verify and install it as %s/lyon\n' "$dir"
        ensure_path_rc "$dir"
        return 0
    fi

    tmp=$(mktemp -d "${TMPDIR:-/tmp}/lyon.XXXXXXXX")
    stage=
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    download "$asset"
    download SHA256SUMS
    expected=$(sum_for "$tmp/SHA256SUMS" "$asset") || die "Missing or ambiguous SHA-256 for $asset"
    archive=$tmp/$asset
    actual=$(sha256_file "$archive")
    [ "${actual%% *}" = "$expected" ] || die "SHA-256 mismatch for $asset"

    # Releases contain exactly one regular file. Never extract archive paths to disk.
    mkdir -p "$dir"
    [ ! -d "$dir/lyon" ] || die "$dir/lyon is a directory"
    prev_ver=
    if [ -x "$dir/lyon" ]; then prev_ver=$("$dir/lyon" --version 2>/dev/null | awk '{print $2}' || true); fi
    stage_archive "$archive"
    # Verify the staged binary actually executes on this OS/arch BEFORE overwriting any existing installation.
    if ! ver_out=$("$stage" --version 2>&1); then
        _failed_run=$ver_out
        _musl_asset=
        if [ "$os" = linux ] && [ "$libc" != musl ] && [ "${LYON_LIBC:-}" != gnu ] \
                && glibc_missing "$_failed_run"; then
            _musl_asset=lyon-$os-$arch-musl.tar.gz
        fi
        if [ -z "$_musl_asset" ]; then
            die "$(staged_failure "$_failed_run")"
        fi
        # Default glibc archive cannot run here: retry the static musl archive from the
        # same release (a pinned tag keeps its URL) only when published with a valid checksum.
        _musl_expected=
        if download "$_musl_asset" 2>/dev/null && [ -f "$tmp/$_musl_asset" ] \
                && _musl_expected=$(sum_for "$tmp/SHA256SUMS" "$_musl_asset"); then
            _musl_actual=$(sha256_file "$tmp/$_musl_asset")
            [ "${_musl_actual%% *}" = "$_musl_expected" ] || die "SHA-256 mismatch for $_musl_asset"
            stage_archive "$tmp/$_musl_asset"
            if ! ver_out=$("$stage" --version 2>&1); then
                die "$(staged_failure "$ver_out")"
            fi
        else
            die "$(staged_failure "$_failed_run")"
        fi
    fi
    mv -f "$stage" "$dir/lyon"
    stage=
    printf 'Installed %s: %s\n' "$dir/lyon" "$ver_out"
    new_ver=$(printf '%s' "$ver_out" | awk '{print $2}')
    _act=install; [ -n "$prev_ver" ] && _act=update
    report_install "${LYON_INSTALL_SOURCE:-github}" "$_act" "$prev_ver" "${new_ver:-latest}" "$os" "$arch"
    ensure_path_rc "$dir"
}

install_from_file() {
    file=$1
    if [ -d "$file" ]; then
        case $(uname -s) in
            Linux) _os=linux ;;
            HarmonyOS|OpenHarmony|OHOS) _os=linux ;;
            Darwin) _os=macos ;;
            *) _os= ;;
        esac
        case $(uname -m) in
            x86_64|amd64) _arch=x86_64 ;;
            aarch64|arm64) _arch=arm64 ;;
            *) _arch= ;;
        esac
        libc=
        if [ "$_os" = linux ]; then select_libc; fi
        _preferred="$file/lyon-$_os-$_arch${libc:+-musl}.tar.gz"
        _has_pkg=
        for _cand in "$file"/lyon-*.tar.gz "$file"/lyon-*.zip; do
            if [ -f "$_cand" ]; then _has_pkg=1; break; fi
        done
        if [ -n "$_os" ] && [ -n "$_arch" ] && [ -f "$_preferred" ]; then
            file=$_preferred
        elif [ -n "$_os" ] && [ -n "$_arch" ] && [ -n "$_has_pkg" ]; then
            die "No package matching lyon-$_os-$_arch${libc:+-musl}.tar.gz in $file (mirror may be updating; please retry in 1 minute)"
        else
            file=$(ls "$file"/lyon "$file"/lyon.exe 2>/dev/null | head -n 1)
        fi
    fi
    [ -f "$file" ] || die "No such file: $1"
    [ ! -L "$file" ] || die 'Refusing a symbolic link'
    install_dir
    if [ -n "${dry_run:-}" ]; then
        printf 'dry-run: would install %s as %s/lyon\n' "$file" "$dir"
        ensure_path_rc "$dir"
        return 0
    fi
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/lyon.XXXXXXXX")
    stage=
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    sums=$(dirname "$file")/SHA256SUMS
    if [ -f "$sums" ]; then
        name=$(basename "$file")
        expected=$(sum_for "$sums" "$name") || die "Missing or ambiguous SHA-256 for $name"
        actual=$(sha256_file "$file")
        [ "${actual%% *}" = "$expected" ] || die "SHA-256 mismatch for $name"
    fi
    mkdir -p "$dir"
    [ ! -d "$dir/lyon" ] || die "$dir/lyon is a directory"
    prev_ver=
    if [ -x "$dir/lyon" ]; then prev_ver=$("$dir/lyon" --version 2>/dev/null | awk '{print $2}' || true); fi
    stage=
    case $file in
        *.tar.gz)
            stage_archive "$file"
            ;;
        *)
            # A bare executable: not an archive, and starts with an ELF/Mach-O/PE magic.
            magic=$(head -c 4 "$file" | od -An -tx1 | tr -d ' \n')
            case $magic in
                7f454c46* | feedface* | feedfacf* | cffaedfe* | cefaedfe* | 4d5a*)
                    stage=$(mktemp "$dir/.lyon.XXXXXXXX")
                    cat "$file" > "$stage"
                    ;;
                *) die 'Expected a lyon executable or .tar.gz archive' ;;
            esac
            ;;
    esac
    [ -s "$stage" ] || die 'Empty executable'
    chmod 0755 "$stage"
    # Verify the staged binary actually executes on this OS/arch BEFORE overwriting any existing installation.
    if ! ver_out=$("$stage" --version 2>&1); then
        _failed_run=$ver_out
        _retry_file=
        _name=${file##*/}
        if [ "${LYON_LIBC:-}" != gnu ]; then
            case $_name in
                lyon-linux-*-musl.tar.gz) ;;
                lyon-linux-*.tar.gz)
                    if glibc_missing "$_failed_run"; then
                        _cand=${file%.tar.gz}-musl.tar.gz
                        if [ -f "$_cand" ] && [ ! -L "$_cand" ]; then _retry_file=$_cand; fi
                    fi
                    ;;
            esac
        fi
        if [ -n "$_retry_file" ]; then
            # Only a published, checksum-verified sibling musl archive is tried.
            _rname=${_retry_file##*/}
            _rsums=$(dirname "$_retry_file")/SHA256SUMS
            _rexpected=
            if [ -f "$_rsums" ] && _rexpected=$(sum_for "$_rsums" "$_rname"); then
                _ractual=$(sha256_file "$_retry_file")
                [ "${_ractual%% *}" = "$_rexpected" ] || die "SHA-256 mismatch for $_rname"
                stage_archive "$_retry_file"
                if ! ver_out=$("$stage" --version 2>&1); then
                    die "$(staged_failure "$ver_out")"
                fi
            else
                die "$(staged_failure "$_failed_run")"
            fi
        else
            die "$(staged_failure "$_failed_run")"
        fi
    fi
    mv -f "$stage" "$dir/lyon"
    stage=
    printf 'Installed %s: %s\n' "$dir/lyon" "$ver_out"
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
