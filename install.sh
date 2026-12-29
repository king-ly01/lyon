#!/bin/sh
# curl -fsSL https://raw.githubusercontent.com/king-ly01/lyon/main/install.sh | sh
# Offline: sh install.sh ./lyon-linux-x86_64.tar.gz   (or LYON_FILE=path, or a bare binary)
# Preview:  sh install.sh --dry-run   runs every step but downloads, extracts and writes nothing.
# Voice:    the built-in offline sensevoice-small model + sherpa-onnx v2.0.4 runtime are
#           installed too (SHA-256 verified); pass --skip-voice (or LYON_SKIP_VOICE=1) to opt out.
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

# --- voice bundle ----------------------------------------------------------------
# The one offline model Lyon ships with and the pinned runtime it runs on. The same
# digests are constants in src/voice.rs; the installers refuse anything else.
SENSEVOICE_ARCHIVE=sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2
SENSEVOICE_SHA256=7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e
SENSEVOICE_DIR=sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17
SHERPA_RELEASE=https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4
SHERPA_MODELS=https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models

# Sets voice_runtime (archive name), voice_runtime_dir and voice_runtime_sha256 for
# this host, or leaves them empty where no prebuilt runtime exists.
voice_runtime_for_host() {
    voice_runtime= voice_runtime_dir= voice_runtime_sha256=
    case $(uname -s)/$(uname -m) in
        Linux/x86_64|Linux/amd64)
            voice_runtime=sherpa-onnx-v2.0.4-linux-x64-shared-no-tts.tar.bz2
            voice_runtime_dir=sherpa-onnx-v2.0.4-linux-x64-shared-no-tts
            voice_runtime_sha256=cfcec5d93bf52bd3d4653fe766a6cf6018ca2986563a4245617b9353c1eb1327 ;;
        Linux/aarch64|Linux/arm64)
            # v2.0.4 ships the CPU build as "-shared-cpu"; there is no "-shared-no-tts" aarch64 asset.
            voice_runtime=sherpa-onnx-v2.0.4-linux-aarch64-shared-cpu.tar.bz2
            voice_runtime_dir=sherpa-onnx-v2.0.4-linux-aarch64-shared-cpu
            voice_runtime_sha256=e17a7c8a8871863f7d6ea5521d33b1ac9700dbf5ee131772834fbe17a1eced4e ;;
        Darwin/arm64|Darwin/x86_64)
            voice_runtime=sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts.tar.bz2
            voice_runtime_dir=sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts
            voice_runtime_sha256=45b7e718e7cc33421b1f19351578b8fbe74badc7672e58eb1f61314254c93a0d ;;
    esac
}

# The per-user directory Lyon's /voice looks the model and runtime up in, resolved
# exactly like src/voice.rs `voice_data_dir`: LYON_VOICE_DIR, XDG_DATA_HOME, HOME,
# then (no home at all) a per-user `lyon-voice-<user>` below the temp dir that
# lyon creates 0700 and refuses unless it is a real directory owned by us. Never
# a relative `lyon/voice` (the CWD) or a shared `/tmp/lyon-voice`.
voice_data_dir() {
    _vd_voice=${LYON_VOICE_DIR:-}
    if [ -n "$_vd_voice" ]; then _vd_voice=$(printf '%s' "$_vd_voice" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//'); fi
    if [ -n "$_vd_voice" ]; then printf '%s' "$_vd_voice"
    elif [ -n "${XDG_DATA_HOME:-}" ]; then printf '%s/lyon/voice' "$XDG_DATA_HOME"
    elif [ -n "${HOME:-}" ]; then printf '%s/.local/share/lyon/voice' "$HOME"
    else
        _vd_user=${USER:-${USERNAME:-$(id -u 2>/dev/null || echo user)}}
        _vd_user=$(printf '%s' "$_vd_user" | sed -e 's/[^A-Za-z0-9]/_/g')
        printf '%s/lyon-voice-%s' "${TMPDIR:-/tmp}" "$_vd_user"
    fi
}

# The no-home fallback root is created 0700 up front (a umask-created 0755 root is
# refused by lyon's discovery, which only trusts a 0700 owner-only directory), and
# only when it is a real directory owned by us: a planted symlink, or someone
# else's directory there already, stops the install instead of writing into it.
# Owner uid of $1 in a portable way (BSD/macOS `stat` has no `-c`; GNU's has no `-f`).
voice_root_owner() {
    stat -c %u "$1" 2>/dev/null || stat -f %u "$1" 2>/dev/null
}

voice_parent_owner() {
    stat -c %u "$1" 2>/dev/null || stat -f %u "$1" 2>/dev/null
}

# The parent that hosts the no-home fallback root and the staging trees: it must
# be a real directory owned by us or root, and writable by others only through the
# sticky bit (as /tmp is). A parent anyone can write to without the sticky bit lets
# another user swap the root or a staging tree for their own between checks.
voice_tmp_parent_safe() {
    _vtp_owner=$(voice_parent_owner "$1") || return 1
    [ -d "$1" ] && [ ! -L "$1" ] || return 1
    case $_vtp_owner in
        "$(id -u)" | 0) ;;
        *) return 1 ;;
    esac
    _vtp_mode=$(stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1" 2>/dev/null) || return 1
    # The last three octal digits are user, group, other; a fourth (leading) one
    # carries the sticky bit (1), setgid (2) and setuid (4).
    _vtp_sticky=0
    case $_vtp_mode in
        [0-7][0-7][0-7][0-7]) _vtp_sticky=$(( ${_vtp_mode%???} % 2 )); _vtp_mode=${_vtp_mode#?} ;;
    esac
    case $_vtp_mode in
        [0-7][0-7][0-7]) ;;
        *) return 1 ;;
    esac
    _vtp_group=${_vtp_mode#?}; _vtp_group=${_vtp_group%?}
    _vtp_other=${_vtp_mode#??}
    # World-writable is only tolerable under the sticky bit (1), which stops
    # another user from renaming or deleting entries they do not own.
    [ $(( (_vtp_other % 8) / 2 % 2 )) -eq 1 ] && [ "$_vtp_sticky" -ne 1 ] && return 1
    # Group-writable without sticky is only safe when the directory is owned by
    # our exclusive user-private group (uid==euid, gid==egid, and no other user
    # belongs to that group in /etc/group or /etc/passwd), matching src/voice.rs.
    if [ $(( (_vtp_group % 8) / 2 % 2 )) -eq 1 ] && [ "$_vtp_sticky" -ne 1 ]; then
        _vtp_gid=$(stat -c %g "$1" 2>/dev/null || stat -f %g "$1" 2>/dev/null) || return 1
        [ "$_vtp_owner" = "$(id -u)" ] && [ "$_vtp_gid" = "$(id -g)" ] || return 1
        _vtp_me=$(id -un 2>/dev/null || true)
        [ -n "$_vtp_me" ] || return 1
        _vtp_gline=$(awk -F: -v g="$_vtp_gid" '$3==g {print $4; found=1; exit} END {if (!found) print "__MISSING__"}' /etc/group 2>/dev/null)
        [ "$_vtp_gline" != "__MISSING__" ] || return 1
        case ",$_vtp_gline," in
            ",," | ",$_vtp_me,") ;;
            *) return 1 ;;
        esac
        _vtp_other_p=$(awk -F: -v g="$_vtp_gid" -v u="$(id -u)" '$4==g && $3!=u {print $1; exit}' /etc/passwd 2>/dev/null)
        [ -z "$_vtp_other_p" ] || return 1
    fi
    return 0
}

# Whether an existing fallback root is safe to trust: every entry below it is a
# real directory or regular file owned by us. A symlink, a device, or a file
# another user owns is something planted in a root that used to be writable, and
# tightening the root to 0700 now does not remove it; the already-installed check
# would then trust a decoder or model nobody verified. Only directories descend.
voice_root_contents_ours() {
    _vrc_find=$(find "$1" \! -user "$(id -u)" -print 2>/dev/null) && [ -z "$_vrc_find" ] || return 1
    _vrc_find=$(find "$1" \( \! -type d \! -type f \) -print 2>/dev/null) && [ -z "$_vrc_find" ] || return 1
    return 0
}

voice_root_private() {
    _vr_root=$(voice_data_dir)
    case "$_vr_root" in
        "${TMPDIR:-/tmp}"/lyon-voice-*|/tmp/lyon-voice-*) ;;
        *) return 0 ;;
    esac
    voice_tmp_parent_safe "${TMPDIR:-/tmp}" || {
        printf 'lyon: voice bundle: %s is not a private directory to create %s in, refusing it\n' "${TMPDIR:-/tmp}" "$_vr_root" >&2
        return 1
    }
    if [ -e "$_vr_root" ] || [ -L "$_vr_root" ]; then
        [ -d "$_vr_root" ] && [ ! -L "$_vr_root" ] || {
            printf 'lyon: voice bundle: %s is not a real directory, refusing it\n' "$_vr_root" >&2; return 1; }
        [ "$(voice_root_owner "$_vr_root")" = "$(id -u)" ] || {
            printf 'lyon: voice bundle: %s is owned by another user, refusing it\n' "$_vr_root" >&2; return 1; }
        voice_root_contents_ours "$_vr_root" || {
            printf 'lyon: voice bundle: %s holds files that are not ours (planted in a shared root), refusing it\n' "$_vr_root" >&2; return 1; }
        chmod 700 "$_vr_root" || {
            printf 'lyon: voice bundle: could not restrict %s to 0700\n' "$_vr_root" >&2; return 1; }
    else
        mkdir -m 700 "$_vr_root" 2>/dev/null || {
            printf 'lyon: voice bundle: could not create private %s\n' "$_vr_root" >&2; return 1; }
    fi
}

# A complete model tree: the non-empty int8 ONNX graph and its token table (the two
# files lyon's /voice loads); a directory that merely exists proves nothing.
voice_model_complete() {
    [ -s "$1/model.int8.onnx" ] && [ -s "$1/tokens.txt" ]
}

# A complete runtime tree, mirroring `runtime_complete_for` in src/voice.rs exactly:
# the non-empty offline decoder, and ONE of lib/ or bin/ holding BOTH shared
# libraries the loader needs there (`has_dependencies`): a non-empty
# `*onnxruntime*` and a non-empty `*sherpa-onnx*` library of THIS host's format
# (.so on Linux, .dylib on macOS), directly inside it. A stub, a half-unpacked
# archive, a library split across the two directories, or another platform's
# libraries is not installed.
voice_runtime_complete() {
    [ -s "$1/bin/sherpa-onnx-offline" ] || return 1
    voice_runtime_dir_complete "$1/lib" || voice_runtime_dir_complete "$1/bin"
}

# Whether $1 (lib or bin) holds a non-empty shared library of this host's format
# whose name contains $2.
voice_runtime_lib() {
    case "$(uname -s)" in
        Darwin) [ -n "$(find "$1" -maxdepth 1 -name "*$2*.dylib" -type f -size +0c 2>/dev/null | head -n 1)" ] ;;
        *) [ -n "$(find "$1" -maxdepth 1 -name "*$2*.so*" -type f -size +0c 2>/dev/null | head -n 1)" ] ;;
    esac
}

voice_runtime_dir_complete() {
    [ -d "$1" ] && voice_runtime_lib "$1" onnxruntime && voice_runtime_lib "$1" sherpa-onnx
}

# Validates a staged or installed tree for its payload: `model` or `runtime`.
voice_payload_ok() {
    case $1 in
        model) voice_model_complete "$2" ;;
        runtime) voice_runtime_complete "$2" ;;
        *) return 1 ;;
    esac
}

# Downloads $1 from $2 (an HTTPS release base) into $tmp, checks it against $3 and
# extracts it under $4 as a directory named $5 ($4 is models/ or runtime/ inside the
# voice data dir, matching where lyon's /voice looks the model and runtime up).
# Every hop stays HTTPS. $6 is `model` or `runtime`: the staged tree is validated
# for that payload before it replaces the installed one, so an archive that is
# digest-correct but incomplete never publishes a half-install.
fetch_verified() {
    _fv_name=$1 _fv_base=$2 _fv_sha=$3 _fv_dest=$4 _fv_dir=$5 _fv_kind=$6
    # Goes through the installer's one `download` path (so a local archive, a
    # fixture-served install or a stubbed download stays entirely offline) with
    # the bundle's own base URL and protocol scope.
    _fv_proto='=https'
    case $_fv_base in
        https://?*) ;;
        http://*)
            _fv_host=${_fv_base#http://}; _fv_host=${_fv_host%%/*}
            case ${_fv_host%%:*} in localhost|127.0.0.1) _fv_proto='=https,http' ;; *) die 'Use HTTPS for remote downloads' ;; esac ;;
        *) die 'Expected an HTTPS repository URL' ;;
    esac
    _fv_saved_url=${url:-} _fv_saved_proto=${proto:-}
    url=$_fv_base proto=$_fv_proto
    download "$_fv_name" || { url=$_fv_saved_url proto=$_fv_saved_proto; printf 'lyon: voice bundle: could not download %s\n' "$_fv_name" >&2; return 1; }
    url=$_fv_saved_url proto=$_fv_saved_proto
    _fv_actual=$(sha256_file "$tmp/$_fv_name")
    _fv_actual=${_fv_actual%% *}
    [ "$_fv_actual" = "$_fv_sha" ] || { printf 'lyon: voice bundle: SHA-256 mismatch for %s\n' "$_fv_name" >&2; return 1; }
    command -v bzip2 >/dev/null 2>&1 || tar -tjf "$tmp/$_fv_name" >/dev/null 2>&1 \
        || { printf 'lyon: voice bundle: bzip2 is required to unpack %s\n' "$_fv_name" >&2; return 1; }
    voice_root_private || return 1
    # The staging tree is unpacked under the temp parent whatever the voice root
    # is, so that parent is validated on its own here, right before mktemp: a
    # directory other users can write to without the sticky bit would let them
    # swap the staged tree for one with their own decoder before it is validated.
    voice_tmp_parent_safe "${TMPDIR:-/tmp}" || {
        printf 'lyon: voice bundle: %s is not a private directory to unpack %s in\n' "${TMPDIR:-/tmp}" "$_fv_name" >&2
        return 1
    }
    mkdir -p "$_fv_dest" || return 1
    # Unpack into a staging directory, validate the extracted tree, then swap its
    # top-level directory into place: a half-extracted tree is never mistaken for
    # an installed model or runtime, and an existing one is replaced as a whole.
    _fv_stage=$(mktemp -d "${TMPDIR:-/tmp}/lyon-voice.XXXXXXXX") || return 1
    tar -xjf "$tmp/$_fv_name" -C "$_fv_stage" \
        || { rm -rf "$_fv_stage"; printf 'lyon: voice bundle: could not unpack %s\n' "$_fv_name" >&2; return 1; }
    [ -d "$_fv_stage/$_fv_dir" ] || { rm -rf "$_fv_stage"; printf 'lyon: voice bundle: %s does not contain %s\n' "$_fv_name" "$_fv_dir" >&2; return 1; }
    voice_payload_ok "$_fv_kind" "$_fv_stage/$_fv_dir" \
        || { rm -rf "$_fv_stage"; printf 'lyon: voice bundle: %s lacks the required %s files\n' "$_fv_name" "$_fv_kind" >&2; return 1; }
    rm -rf "$_fv_dest/$_fv_dir.new" && mv -f "$_fv_stage/$_fv_dir" "$_fv_dest/$_fv_dir.new" \
        && rm -rf "$_fv_dest/$_fv_dir" && mv -f "$_fv_dest/$_fv_dir.new" "$_fv_dest/$_fv_dir"
    _fv_rc=$?
    rm -rf "$_fv_stage"
    [ "$_fv_rc" -eq 0 ] || { printf 'lyon: voice bundle: could not place %s under %s\n' "$_fv_dir" "$_fv_dest" >&2; return 1; }
}

# Installs the built-in offline voice model and runtime unless --skip-voice was given.
# Voice is an add-on: a failure is reported, not fatal, so the CLI itself is kept.
# Removes legacy voice models inside $1 (anything other than sensevoice-small /
# $SENSEVOICE_DIR), never following symlinks.
cleanup_legacy_voice_models_dir() {
    _clm_dir=$1
    [ -d "$_clm_dir" ] && [ ! -L "$_clm_dir" ] || return 0
    for _clm_entry in "$_clm_dir"/* "$_clm_dir"/.*; do
        [ -e "$_clm_entry" ] || [ -L "$_clm_entry" ] || continue
        _clm_name=${_clm_entry##*/}
        case "$_clm_name" in
            .|..|sensevoice-small|"$SENSEVOICE_DIR") continue ;;
        esac
        [ ! -L "$_clm_entry" ] || continue
        rm -rf "$_clm_entry" 2>/dev/null || true
    done
}

# Cleans obsolete voice models (whisper-*, paraformer-*, stale staging/downloads),
# obsolete runtimes (anything without v2.0.4), and legacy cache/config voice model
# dirs on every install/upgrade. Never follows symlinks.
cleanup_legacy_voice_models() {
    _cl_root=$1
    [ -d "$_cl_root" ] && [ ! -L "$_cl_root" ] || return 0
    cleanup_legacy_voice_models_dir "$_cl_root/models"
    if [ -d "$_cl_root/runtime" ] && [ ! -L "$_cl_root/runtime" ]; then
        for _cl_entry in "$_cl_root/runtime"/* "$_cl_root/runtime"/.*; do
            [ -e "$_cl_entry" ] || [ -L "$_cl_entry" ] || continue
            _cl_name=${_cl_entry##*/}
            case "$_cl_name" in
                .|..|bin|lib|*v2.0.4*) continue ;;
            esac
            [ ! -L "$_cl_entry" ] || continue
            rm -rf "$_cl_entry" 2>/dev/null || true
        done
    fi
    if [ -n "${XDG_CACHE_HOME:-}" ]; then
        cleanup_legacy_voice_models_dir "$XDG_CACHE_HOME/lyon/voice/models"
    elif [ -n "${HOME:-}" ]; then
        cleanup_legacy_voice_models_dir "$HOME/.cache/lyon/voice/models"
    fi
    if [ -n "${XDG_CONFIG_HOME:-}" ]; then
        cleanup_legacy_voice_models_dir "$XDG_CONFIG_HOME/lyon/voice/models"
    elif [ -n "${HOME:-}" ]; then
        cleanup_legacy_voice_models_dir "$HOME/.config/lyon/voice/models"
    fi
}

install_voice() {
    if [ -n "${skip_voice:-}" ]; then
        [ -n "${dry_run:-}" ] && printf 'dry-run: would skip the voice bundle (--skip-voice)\n'
        return 0
    fi
    voice_runtime_for_host
    _vd=$(voice_data_dir)
    if [ -z "$voice_runtime" ]; then
        printf 'lyon: no prebuilt sherpa-onnx runtime for %s/%s; run /voice inside lyon later\n' "$(uname -s)" "$(uname -m)" >&2
        return 0
    fi
    if [ -n "${dry_run:-}" ]; then
        printf 'dry-run: would download %s/%s and %s/%s, verify SHA-256 and install them under %s/models and %s/runtime\n' \
            "$SHERPA_RELEASE" "$voice_runtime" "$SHERPA_MODELS" "$SENSEVOICE_ARCHIVE" "$_vd" "$_vd"
        return 0
    fi
    # The already-installed check below trusts the tree under $_vd, so the root is
    # validated first: a complete but symlinked or foreign-owned fallback tree is
    # refused instead of being reported as installed (what lyon would refuse too).
    # Voice is an add-on: the refusal is reported, the CLI install still succeeds.
    if ! voice_root_private; then
        printf 'lyon: voice bundle not installed; /voice inside lyon will offer to download it\n' >&2
        return 0
    fi
    if (voice_model_complete "$_vd/models/$SENSEVOICE_DIR" || voice_model_complete "$_vd/models/sensevoice-small") && voice_runtime_complete "$_vd/runtime/$voice_runtime_dir"; then
        cleanup_legacy_voice_models "$_vd"
        printf 'Voice model already installed (%s)\n' "$_vd"
        return 0
    fi
    # The model lives in <voice>/models/ and the runtime in <voice>/runtime/, the
    # two directories lyon's /voice searches. An incomplete tree (directory present,
    # files missing) is replaced as a whole, never left behind as "installed".
    # Each asset is installed on its own: a refused root or a failed download of
    # one asset never writes, deletes or reports the other as installed.
    _iv_rc=0
    fetch_verified "$SENSEVOICE_ARCHIVE" "$SHERPA_MODELS" "$SENSEVOICE_SHA256" "$_vd/models" "$SENSEVOICE_DIR" model || _iv_rc=$?
    fetch_verified "$voice_runtime" "$SHERPA_RELEASE" "$voice_runtime_sha256" "$_vd/runtime" "$voice_runtime_dir" runtime || _iv_rc=$?
    if [ "$_iv_rc" -eq 0 ]; then
        cleanup_legacy_voice_models "$_vd"
        printf 'Installed offline voice model (sensevoice-small int8 + sherpa-onnx v2.0.4) under %s\n' "$_vd"
    else
        printf 'lyon: voice bundle not installed; /voice inside lyon will offer to download it\n' >&2
    fi
}

cleanup() {
    if [ -n "${stage:-}" ]; then rm -f "$stage"; fi
    [ -z "${tmp:-}" ] || rm -rf "$tmp"
}

# Appends "# Lyon CLI" and the PATH line to an rc file, after a blank line when given a
# third argument. --dry-run only reports the write.
rc_append() {
    if [ -L "$1" ]; then
        printf 'lyon: refusing to write PATH setup to symbolic link %s\n' "$1" >&2
        return 1
    fi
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
    # Installer reporting is opt-in, matching the runtime: LYON_TELEMETRY=1 is
    # required and every suppression variable wins.
    [ "${LYON_TELEMETRY:-}" = "1" ] || return 0
    [ -z "${LYON_NO_TELEMETRY:-}" ] || return 0
    [ -z "${DO_NOT_TRACK:-}" ] || return 0
    [ -z "${CI:-}" ] || return 0
    command -v curl >/dev/null 2>&1 || return 0
    _src=$1; _act=$2; _from=$3; _ver=$4; _os=$5; _arch=$6
    _ep=${LYON_TELEMETRY_INSTALL_URL:-https://stat.ai-union.club/lyon-telemetry/v1/install}
    case $_ep in https://*) ;; *) return 0 ;; esac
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
    _nl=$(printf '\nX'); _nl=${_nl%X}
    _cr=$(printf '\rX'); _cr=${_cr%X}
    case $_dir in
        *"$_nl"*|*"$_cr"*|*"$(printf '\t')"*)
            printf 'lyon: refusing unsafe install path for shell startup file\n' >&2
            printf 'Add %s to your PATH to run lyon.\n' "$_dir"
            return 0
            ;;
    esac
    _escaped=$(printf '%s' "$_dir" | sed "s/'/'\\\\''/g")
    _line="export PATH='$_escaped':\"\$PATH\""
    _updated=
    for _rc in "$HOME/.zshrc" "$HOME/.bashrc" "$HOME/.profile"; do
        if [ -L "$_rc" ]; then
            continue
        fi
        if [ -f "$_rc" ] || { [ "$_rc" = "$HOME/.zshrc" ] && [ "$(uname -s)" = "Darwin" ]; }; then
            if ! grep -Fxq "$_line" "$_rc" 2>/dev/null; then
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
        if [ ! -L "$_default_rc" ] && ! grep -Fxq "$_line" "$_default_rc" 2>/dev/null; then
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
    dry_run= skip_voice=${LYON_SKIP_VOICE:-}
    while :; do
        case ${1:-} in
            --dry-run) dry_run=1; shift ;;
            --skip-voice) skip_voice=1; shift ;;
            *) break ;;
        esac
    done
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
        install_voice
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
    install_voice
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
    # Offline install (a local archive or binary): the voice bundle is left for
    # `/voice` inside lyon, which offers to download it; nothing is fetched here.
    printf 'lyon: voice bundle not installed (offline install); /voice inside lyon will offer to download it\n' >&2
    ensure_path_rc "$dir"
}

install_lyon "$@"
