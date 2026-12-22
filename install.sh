#!/bin/sh
# curl -fsSL https://raw.githubusercontent.com/king-ly01/lyon/main/install.sh | sh
set -eu

die() { printf 'lyon: %s\n' "$*" >&2; exit 1; }

download() {
    curl -q -gfsSL --proto "$proto" --proto-redir '=https' -o "$tmp/$1" "$url/$1"
}

cleanup() {
    if [ -n "$stage" ]; then rm -f "$stage"; fi
    rm -rf "$tmp"
}

install_lyon() {
    case $(uname -s) in
        Linux) os=linux ;;
        Darwin) os=macos ;;
        *) die 'Unsupported OS' ;;
    esac
    case $(uname -m) in
        x86_64|amd64) arch=x86_64 ;;
        aarch64|arm64) arch=arm64 ;;
        *) die 'Unsupported architecture' ;;
    esac
    asset=lyon-$os-$arch.tar.gz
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
    stage=$(mktemp "$dir/.lyon.XXXXXXXX")
    tar -xOzf "$archive" lyon-rust > "$stage"
    [ -s "$stage" ] || die 'Empty executable'
    chmod 0755 "$stage"
    mv -f "$stage" "$dir/lyon"
    stage=
    printf 'Installed %s: ' "$dir/lyon"
    "$dir/lyon" --version
    case :$PATH: in
        *:"$dir":*) ;;
        *) printf 'Add %s to your PATH to run lyon.\n' "$dir" ;;
    esac
}

install_lyon
