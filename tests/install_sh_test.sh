#!/usr/bin/env bash
# Tests for install.sh.
#
#   HM-INS-P0-1  no unguarded parameter under `set -u` (SHELL, HOME, PATH, PWD); --dry-run
#   HM-INS-P0-2  detect_libc: musl incl. /system/lib/ld-musl-* (OpenHarmony) and gcompat
#   LNX-P0-7     glibc pre-flight: a warning, never a refusal, when the host glibc is older
#                than HINT_GLIBC (no release states the glibc an archive needs); a staged
#                binary that cannot run never replaces an existing installation; a default
#                GNU binary that needs a newer GLIBC_ retries the checksum-verified musl
#                archive of the same release when published, while LYON_LIBC=gnu opts out
#
# Safety: the installer only ever runs with --dry-run, or sourced with its download()
# replaced by a stub that records the call or copies a fixture built in the sandbox. Every
# run gets an isolated HOME and TMPDIR under a temp directory, LYON_NO_TELEMETRY=1, and a
# fake curl first on PATH that only logs the call, so nothing is downloaded and nothing
# touches the real HOME.
#
#   bash tests/install_sh_test.sh                               # tests ../install.sh
#   LYON_INSTALL_SH=/path/to/install.sh bash tests/install_sh_test.sh
set -u

RUST_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SCRIPT=${LYON_INSTALL_SH:-$RUST_DIR/install.sh}
SH=${LYON_TEST_SH:-sh}    # the interpreter install.sh declares (#!/bin/sh)

unset LYON_FILE LYON_LIBC LYON_LIBC_ROOT LYON_LDD LYON_INSTALL_DIR LYON_BASE_URL LYON_VERSION \
      LYON_MIRROR LYON_INSTALL_SOURCE LYON_NO_PATH_MODIFY LYON_TELEMETRY_INSTALL_URL 2>/dev/null

WORK=$(mktemp -d "${TMPDIR:-/tmp}/lyon-install-sh-test.XXXXXX")
passed=0
failed=0
SB=            # current sandbox
OUT=           # output of the last run
RC=            # exit status of the last run

pass() { passed=$((passed + 1)); echo "PASS $1"; }
fail() { failed=$((failed + 1)); echo "FAIL $1: $2"; }

out_quote() { printf '%s' "$OUT" | tr '\n' '|' | cut -c1-300; }
has() { grep -Fq -- "$1" <<<"$OUT"; }
lacks() { ! grep -Fq -- "$1" <<<"$OUT"; }
no_curl() { [ ! -s "$SB/curl.log" ] || { echo "curl was invoked: $(tr '\n' ';' < "$SB/curl.log")"; return 1; }; }

# Fresh sandbox: home/, tmp/ and a fake curl that only logs to $CURL_LOG.
new_case() {
    local d
    d=$(mktemp -d "$WORK/case.XXXXXX")
    mkdir -p "$d/home" "$d/tmp" "$d/bin"
    cat > "$d/bin/curl" <<'EOF'
#!/bin/sh
printf 'curl %s\n' "$*" >> "$CURL_LOG"
exit 1
EOF
    chmod +x "$d/bin/curl"
    echo "$d"
}

# Copies $1 without its `install_lyon "$@"` entry point into $2, so its functions can be sourced.
lib_of() { sed '/^install_lyon "\$@"$/d' "$1" > "$2"; }

# A fake ldd at $1 that prints $2 for --version.
fake_ldd() { printf '#!/bin/sh\necho "%s"\n' "$2" > "$1"; chmod +x "$1"; }

# The glibc version below which install.sh warns, or empty.
hint_glibc() { sed -n 's/^HINT_GLIBC=\([0-9][0-9]*\.[0-9][0-9]*\)$/\1/p' "$SCRIPT"; }

sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }

# Builds $1/$2: a release archive holding one executable, lyon-rust, whose shell body is $3.
make_archive() {
    mkdir -p "$1"
    printf '#!/bin/sh\n%s\n' "$3" > "$1/lyon-rust"
    chmod +x "$1/lyon-rust"
    tar -czf "$1/$2" -C "$1" lyon-rust
    rm "$1/lyon-rust"
}

# Writes $1/SHA256SUMS with entries for the named archives in $1.
make_sums() {
    _sum_dir=$1
    shift
    (cd "$_sum_dir" && sha256 "$@" > SHA256SUMS)
}

# Builds $1/$2 plus a SHA256SUMS holding only that archive.
make_release() {
    make_archive "$1" "$2" "$3"
    make_sums "$1" "$2"
}

# The shell body of a fake lyon-rust that fails the way glibc's loader rejects a binary
# that needs glibc $1.
glibc_fail() {
    cat <<EOF
echo "/lib/x86_64-linux-gnu/libc.so.6: version \\\`GLIBC_$1' not found (required by /home/u/.local/bin/.lyon.AbCdEfGh)" >&2
exit 127
EOF
}

# A previous installation in the sandbox that reports "Lyon $1".
install_existing() {
    mkdir -p "$SB/home/.local/bin"
    printf '#!/bin/sh\necho "Lyon %s"\n' "$1" > "$SB/home/.local/bin/lyon"
    chmod +x "$SB/home/.local/bin/lyon"
}

# Succeeds when $1/lyon still has hash $2, reports "Lyon $3", and the failed install left
# no staged (.lyon.*) or temporary file behind.
untouched() {
    [ "$(sha256 < "$1/lyon")" = "$2" ] && [ "$("$1/lyon" --version)" = "Lyon $3" ] \
        && [ -z "$(find "$1" -name '.lyon.*')" ] && [ -z "$(ls -A "$SB/tmp")" ]
}

# Replaces download() with a stub that copies $FIXTURE/$1 (a sandbox release directory)
# into the installer's temp directory, then runs the real install flow.
SERVE_STUB='download() { cp "$FIXTURE/$1" "$tmp/$1"; }; install_lyon'

# Same as SERVE_STUB but records each full download URL in $STUB_LOG.
SERVE_LOG_STUB='download() { echo "download $url/$1" >> "$STUB_LOG"; cp "$FIXTURE/$1" "$tmp/$1"; }; install_lyon'

# run_install [VAR=VALUE ...] [installer args...] -> OUT, RC
# Runs the installer under $SH with SHELL unset, HOME and TMPDIR sandboxed and the fake curl on PATH.
run_install() {
    local -a ev=()
    while [ $# -gt 0 ] && [[ $1 == *=* && $1 != -* ]]; do ev+=("$1"); shift; done
    OUT=$(env -u SHELL -u LYON_LIBC -u LYON_LIBC_ROOT -u LYON_LDD \
        HOME="$SB/home" PATH="$SB/bin:$PATH" TMPDIR="$SB/tmp" CURL_LOG="$SB/curl.log" LYON_NO_TELEMETRY=1 \
        "${ev[@]}" "$SH" "$SCRIPT" "$@" 2>&1)
    RC=$?
}

# run_lib [VAR=VALUE ...] CODE -> OUT, RC
# Sources install.sh's functions (see lib_of) under $SH, then runs CODE in that shell.
run_lib() {
    local -a ev=()
    while [ $# -gt 0 ] && [[ $1 == *=* && $1 != -* ]]; do ev+=("$1"); shift; done
    printf '. "%s"\n%s\n' "$SB/lib.sh" "$1" > "$SB/run.sh"
    OUT=$(env -u SHELL -u LYON_LIBC -u LYON_LIBC_ROOT -u LYON_LDD \
        HOME="$SB/home" PATH="$SB/bin:$PATH" TMPDIR="$SB/tmp" CURL_LOG="$SB/curl.log" LYON_NO_TELEMETRY=1 \
        STUB_LOG="$SB/downloads.log" "${ev[@]}" "$SH" "$SB/run.sh" 2>&1)
    RC=$?
}

# Replaces download() with a recorder and runs the real (non-dry-run) install flow.
DOWNLOAD_STUB='download() { echo "download $1" >> "$STUB_LOG"; return 0; }; install_lyon'

arch_name() { case $(uname -m) in x86_64|amd64) echo x86_64 ;; aarch64|arm64) echo arm64 ;; esac; }
A=$(arch_name)

echo "install.sh: $SCRIPT"
echo "shell: $SH ($(readlink -f "$(command -v "$SH")"))"

echo "--- HM-INS-P0-1: set -u with SHELL, HOME or PATH unset; --dry-run ---"

SB=$(new_case); lib_of "$SCRIPT" "$SB/lib.sh"
run_lib 'ensure_path_rc "$HOME/.local/bin"'
if [ "$RC" = 0 ] && has "Added $SB/home/.local/bin to PATH in $SB/home/.profile" \
        && grep -q '^export PATH=' "$SB/home/.profile"; then
    pass "set-u: ensure_path_rc with SHELL unset adds the PATH line to ~/.profile"
else
    fail "set-u: ensure_path_rc with SHELL unset adds the PATH line to ~/.profile" "rc=$RC out=$(out_quote)"
fi

SB=$(new_case)
before=$(find "$SB/home" | sort)
run_install --dry-run
after=$(find "$SB/home" | sort)
if [ "$RC" = 0 ] && has "dry-run: would write to $SB/home/.profile: " \
        && has "dry-run: would add $SB/home/.local/bin to PATH in $SB/home/.profile" \
        && [ "$before" = "$after" ] && no_curl; then
    pass "dry-run: SHELL unset exits 0, names ~/.profile, downloads nothing and writes nothing under HOME"
else
    fail "dry-run: SHELL unset exits 0, names ~/.profile, downloads nothing and writes nothing under HOME" \
        "rc=$RC out=$(out_quote) $(no_curl)"
fi

SB=$(new_case)
OUT=$(env -i HOME="$SB/home" PATH="$SB/bin:$PATH" TMPDIR="$SB/tmp" CURL_LOG="$SB/curl.log" \
    LYON_NO_TELEMETRY=1 "$SH" "$SCRIPT" --dry-run 2>&1)
RC=$?
if [ "$RC" = 0 ] && has "dry-run: would download" && no_curl; then
    pass "set-u: --dry-run under env -i (only HOME, PATH and TMPDIR set) exits 0"
else
    fail "set-u: --dry-run under env -i (only HOME, PATH and TMPDIR set) exits 0" "rc=$RC out=$(out_quote) $(no_curl)"
fi

SB=$(new_case)
run_install SHELL=/bin/zsh --dry-run
if [ "$RC" = 0 ] && has "dry-run: would write to $SB/home/.zshrc: " && lacks "$SB/home/.profile"; then
    pass "dry-run: SHELL=/bin/zsh names ~/.zshrc"
else
    fail "dry-run: SHELL=/bin/zsh names ~/.zshrc" "rc=$RC out=$(out_quote)"
fi

SB=$(new_case); : > "$SB/home/.bashrc"
run_install --dry-run
if [ "$RC" = 0 ] && has "dry-run: would write to $SB/home/.bashrc: " && lacks "$SB/home/.profile" \
        && [ ! -s "$SB/home/.bashrc" ]; then
    pass "dry-run: an existing ~/.bashrc is named and left untouched"
else
    fail "dry-run: an existing ~/.bashrc is named and left untouched" "rc=$RC out=$(out_quote)"
fi

SB=$(new_case)
OUT=$(env -i PATH="$SB/bin:$PATH" TMPDIR="$SB/tmp" CURL_LOG="$SB/curl.log" LYON_NO_TELEMETRY=1 \
    LYON_INSTALL_DIR="$SB/opt/bin" "$SH" "$SCRIPT" --dry-run 2>&1)
RC=$?
if [ "$RC" = 0 ] && has "dry-run: would verify and install it as $SB/opt/bin/lyon" \
        && has "Add $SB/opt/bin to your PATH to run lyon." && [ ! -e "$SB/opt" ]; then
    pass "set-u: HOME unset with LYON_INSTALL_DIR exits 0 and never falls back to /"
else
    fail "set-u: HOME unset with LYON_INSTALL_DIR exits 0 and never falls back to /" "rc=$RC out=$(out_quote)"
fi

SB=$(new_case)
OUT=$(env -i PATH="$SB/bin:$PATH" TMPDIR="$SB/tmp" CURL_LOG="$SB/curl.log" LYON_NO_TELEMETRY=1 \
    "$SH" "$SCRIPT" --dry-run 2>&1)
RC=$?
if [ "$RC" != 0 ] && has "HOME is not set" && lacks "parameter not set" && lacks "unbound variable" \
        && lacks "/.local/bin"; then
    pass "set-u: HOME unset without LYON_INSTALL_DIR fails with an actionable message"
else
    fail "set-u: HOME unset without LYON_INSTALL_DIR fails with an actionable message" "rc=$RC out=$(out_quote)"
fi

echo "--- HM-INS-P0-2: detect_libc (musl or glibc) ---"

# Table: name | files under a fake root (a trailing / makes a directory) | ldd --version output | expected.
while IFS='|' read -r name files ldd_text want; do
    [ -n "$name" ] || continue
    SB=$(new_case); lib_of "$SCRIPT" "$SB/lib.sh"
    root=$SB/root
    mkdir -p "$root"
    for f in $files; do
        case $f in
            */) mkdir -p "$root/$f" ;;
            *) mkdir -p "$root/$(dirname "$f")"; : > "$root/$f" ;;
        esac
    done
    fake_ldd "$SB/ldd" "$ldd_text"
    run_lib "LYON_LIBC_ROOT=$root" "LYON_LDD=$SB/ldd" 'detect_libc'
    if [ "$RC" = 0 ] && [ "$OUT" = "$want" ]; then
        pass "$name"
    else
        fail "$name" "detect_libc printed '$(out_quote)' (rc=$RC), expected '$want'"
    fi
done <<'EOF'
detect_libc: /system/lib/ld-musl-aarch64.so.1 under the root is musl (OpenHarmony)|system/lib/ld-musl-aarch64.so.1|ldd (GNU libc) 2.34|musl
detect_libc: /lib/ld-musl-x86_64.so.1 plus a gcompat dir under the root is musl|lib/ld-musl-x86_64.so.1 lib/gcompat/|ldd (GNU libc) 2.34|musl
detect_libc: a musl loader wins over the /lib/ld-linux-* symlink that gcompat adds|lib/ld-musl-x86_64.so.1 lib/gcompat/ lib/ld-linux-x86-64.so.2|ldd (GNU libc) 2.34|musl
detect_libc: /lib/ld-linux-x86-64.so.2 under the root is glibc|lib/ld-linux-x86-64.so.2|ldd (GNU libc) 2.34|glibc
detect_libc: no loader under the root falls back to glibc||ldd (GNU libc) 2.34|glibc
detect_libc: $LYON_LDD --version mentioning musl is musl|lib/ld-linux-x86-64.so.2|musl libc (x86_64)|musl
detect_libc: an ldd without musl and no loader files falls back to glibc||ldd (busybox) 1.36.1|glibc
EOF

SB=$(new_case); lib_of "$SCRIPT" "$SB/lib.sh"
run_lib 'shell_loader'
loader=$OUT
fake_ldd "$SB/ldd" "musl libc (x86_64)"
run_lib "LYON_LDD=$SB/ldd" 'detect_libc'
case $loader in
    */ld-musl-*) want=musl ;;
    ?*) want=glibc ;;    # a glibc-linked test shell
    *) want=musl ;;      # a static test shell: nothing to read, so ldd decides
esac
if [ "$RC" = 0 ] && [ "$OUT" = "$want" ]; then
    pass "detect_libc: the running shell's loader outranks a musl-reporting ldd (loader: ${loader:-none})"
else
    fail "detect_libc: the running shell's loader outranks a musl-reporting ldd (loader: ${loader:-none})" \
        "detect_libc printed '$(out_quote)', expected '$want'"
fi

SB=$(new_case)
run_install LYON_LIBC=musl --dry-run
if [ "$RC" = 0 ] && grep -Eq "would download .*/lyon-linux-$A-musl\.tar\.gz and SHA256SUMS" <<<"$OUT"; then
    pass "dry-run: LYON_LIBC=musl selects lyon-linux-$A-musl.tar.gz"
else
    fail "dry-run: LYON_LIBC=musl selects lyon-linux-$A-musl.tar.gz" "rc=$RC out=$(out_quote)"
fi

SB=$(new_case)
mkdir -p "$SB/root/system/lib"; : > "$SB/root/system/lib/ld-musl-aarch64.so.1"
fake_ldd "$SB/ldd" "ldd (GNU libc) 2.34"
run_install "LYON_LIBC_ROOT=$SB/root" "LYON_LDD=$SB/ldd" --dry-run
if [ "$RC" = 0 ] && grep -Eq "would download .*/lyon-linux-$A-musl\.tar\.gz and SHA256SUMS" <<<"$OUT"; then
    pass "dry-run: an OpenHarmony root (/system/lib/ld-musl-*) selects the musl archive"
else
    fail "dry-run: an OpenHarmony root (/system/lib/ld-musl-*) selects the musl archive" "rc=$RC out=$(out_quote)"
fi

SB=$(new_case)
mkdir -p "$SB/pkgs"; : > "$SB/pkgs/lyon-linux-$A.tar.gz"; : > "$SB/pkgs/lyon-linux-$A-musl.tar.gz"
mkdir -p "$SB/root/lib"; : > "$SB/root/lib/ld-musl-x86_64.so.1"
run_install "LYON_LIBC_ROOT=$SB/root" "LYON_FILE=$SB/pkgs" --dry-run
if [ "$RC" = 0 ] && has "dry-run: would install $SB/pkgs/lyon-linux-$A-musl.tar.gz as $SB/home/.local/bin/lyon"; then
    pass "dry-run: LYON_FILE=<dir> with a musl root picks the musl archive"
else
    fail "dry-run: LYON_FILE=<dir> with a musl root picks the musl archive" "rc=$RC out=$(out_quote)"
fi
run_install "LYON_LIBC_ROOT=$SB/root" "LYON_FILE=$SB/pkgs" LYON_LIBC=gnu --dry-run
if [ "$RC" = 0 ] && has "dry-run: would install $SB/pkgs/lyon-linux-$A.tar.gz as "; then
    pass "dry-run: LYON_LIBC=gnu overrides a musl root (LYON_FILE=<dir>)"
else
    fail "dry-run: LYON_LIBC=gnu overrides a musl root (LYON_FILE=<dir>)" "rc=$RC out=$(out_quote)"
fi

SB=$(new_case); lib_of "$SCRIPT" "$SB/lib.sh"
run_lib LYON_LIBC=bogus "$DOWNLOAD_STUB"
if [ "$RC" != 0 ] && has "LYON_LIBC must be musl or gnu" && [ ! -e "$SB/downloads.log" ] && no_curl; then
    pass "guard: LYON_LIBC=bogus is rejected before any download"
else
    fail "guard: LYON_LIBC=bogus is rejected before any download" "rc=$RC out=$(out_quote) $(no_curl)"
fi

echo "--- LNX-P0-7: glibc pre-flight warns and never refuses; a binary that cannot run is not installed ---"

# No release states the glibc its archives need, so nothing below may exit non-zero for
# the host glibc version: an old tag was built with whatever ran then, and the x86_64
# build of `latest` comes from a floating runner image.
HINT=$(hint_glibc)
n=$(grep -c '^HINT_GLIBC=' "$SCRIPT")
if [ "$n" = 1 ] && [ -n "$HINT" ]; then
    pass "preflight: install.sh documents a single HINT_GLIBC ($HINT) as the warning threshold"
else
    fail "preflight: install.sh documents a single HINT_GLIBC as the warning threshold" \
        "found $n HINT_GLIBC= lines (value '$HINT')"
fi

SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"
run_install "LYON_LDD=$SB/ldd" LYON_VERSION=v0.29.0 --dry-run
if [ "$RC" = 0 ] && grep -Eq "would download .*/releases/download/v0\.29\.0/lyon-linux-$A\.tar\.gz and SHA256SUMS" <<<"$OUT" \
        && has "warning: this system has glibc 2.31" && has "LYON_LIBC=musl" && lacks "lyon: glibc"; then
    pass "old tag: LYON_VERSION=v0.29.0 on glibc 2.31 is not refused; --dry-run still selects the tag's glibc archive and warns"
else
    fail "old tag: LYON_VERSION=v0.29.0 on glibc 2.31 is not refused; --dry-run still selects the tag's glibc archive and warns" \
        "rc=$RC out=$(out_quote)"
fi

# Runs the real install flow for a host on glibc 2.31 with LYON_VERSION=$1 (empty: latest),
# where download() serves a sandbox archive whose binary runs.
old_host_installs() {
    SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"; lib_of "$SCRIPT" "$SB/lib.sh"
    make_release "$SB/rel" "lyon-linux-$A.tar.gz" 'echo "Lyon 1.2.3"'
    if [ -n "$1" ]; then run_lib "LYON_LDD=$SB/ldd" "LYON_VERSION=$1" "FIXTURE=$SB/rel" "$SERVE_STUB"
    else run_lib "LYON_LDD=$SB/ldd" "FIXTURE=$SB/rel" "$SERVE_STUB"; fi
    [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 1.2.3" \
        && [ "$("$SB/home/.local/bin/lyon" --version)" = "Lyon 1.2.3" ] && no_curl
}

name="unknown requirement: latest on a glibc 2.31 host"
if old_host_installs ''; then
    pass "$name is not refused; the archive is downloaded and installed because its binary runs"
else
    fail "$name is not refused; the archive is downloaded and installed because its binary runs" \
        "rc=$RC out=$(out_quote) $(no_curl)"
fi

name="old tag: LYON_VERSION=v0.29.0 on glibc 2.31"
if old_host_installs v0.29.0; then
    pass "$name is not refused; the tag's archive is downloaded and installed because its binary runs"
else
    fail "$name is not refused; the tag's archive is downloaded and installed because its binary runs" \
        "rc=$RC out=$(out_quote) $(no_curl)"
fi

# A floating runner image can produce an archive that needs more than HINT_GLIBC: the
# host is not warned, and only running the staged binary finds out.
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.39"; lib_of "$SCRIPT" "$SB/lib.sh"
make_release "$SB/rel" "lyon-linux-$A.tar.gz" 'echo "Lyon 1.2.3"'
run_lib "LYON_LDD=$SB/ldd" "FIXTURE=$SB/rel" "$SERVE_STUB"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 1.2.3" && lacks "warning" && no_curl; then
    pass "unknown requirement: a host at glibc 2.39 is not warned and installs the glibc archive when its binary runs"
else
    fail "unknown requirement: a host at glibc 2.39 is not warned and installs the glibc archive when its binary runs" \
        "rc=$RC out=$(out_quote) $(no_curl)"
fi

# The host glibc version cannot always be read (busybox ldd, no getconf).
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (busybox) 1.36.1"
printf '#!/bin/sh\nexit 1\n' > "$SB/bin/getconf"; chmod +x "$SB/bin/getconf"
run_install "LYON_LDD=$SB/ldd" --dry-run
if [ "$RC" = 0 ] && has "would download" && lacks "warning"; then
    pass "unknown requirement: an undeterminable host glibc version neither warns nor blocks"
else
    fail "unknown requirement: an undeterminable host glibc version neither warns nor blocks" "rc=$RC out=$(out_quote)"
fi
lib_of "$SCRIPT" "$SB/lib.sh"
make_release "$SB/rel" "lyon-linux-$A.tar.gz" 'echo "Lyon 1.2.3"'
run_lib "LYON_LDD=$SB/ldd" "FIXTURE=$SB/rel" "$SERVE_STUB"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 1.2.3" && no_curl; then
    pass "unknown requirement: an undeterminable host glibc version still installs an archive whose binary runs"
else
    fail "unknown requirement: an undeterminable host glibc version still installs an archive whose binary runs" \
        "rc=$RC out=$(out_quote) $(no_curl)"
fi

# LYON_FILE has no pre-flight at all: the staged binary decides.
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"
make_release "$SB/rel" "lyon-linux-$A.tar.gz" 'echo "Lyon 1.2.3"'
run_install "LYON_LDD=$SB/ldd" "LYON_FILE=$SB/rel/lyon-linux-$A.tar.gz"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 1.2.3" && lacks "warning"; then
    pass "unknown requirement: LYON_FILE on glibc 2.31 installs a local archive without a glibc pre-flight"
else
    fail "unknown requirement: LYON_FILE on glibc 2.31 installs a local archive without a glibc pre-flight" "rc=$RC out=$(out_quote)"
fi

echo "--- LNX-P0-7: no replacement on a staged binary that cannot run ---"

# Each path stages the new binary, runs it, and only then moves it over lyon. The
# `download:` cases run the real download flow with download() serving a sandbox fixture.
name="no replacement: a downloaded binary that needs a newer glibc"
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"; lib_of "$SCRIPT" "$SB/lib.sh"
install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
make_release "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
run_lib "LYON_LDD=$SB/ldd" "FIXTURE=$SB/rel" "$SERVE_STUB"
if [ "$RC" != 0 ] && has "lyon: Binary cannot run on this OS/architecture (existing installation untouched)" \
        && has "GLIBC_2.38' not found" && has "Install the static musl build instead (LYON_LIBC=musl sh install.sh)" \
        && lacks "Installed" && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl; then
    pass "$name; the existing lyon is kept and the message names the musl build"
else
    fail "$name; the existing lyon is kept and the message names the musl build" \
        "rc=$RC out=$(out_quote) lyon=$("$SB/home/.local/bin/lyon" --version 2>&1) $(no_curl)"
fi

name="no replacement: a local .tar.gz whose binary needs a newer glibc"
SB=$(new_case); install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
make_release "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
run_install "LYON_FILE=$SB/rel/lyon-linux-$A.tar.gz"
if [ "$RC" != 0 ] && has "lyon: Binary cannot run on this OS/architecture (existing installation untouched)" \
        && has "GLIBC_2.38' not found" && has "Install the static musl build instead (LYON_LIBC=musl sh install.sh)" \
        && lacks "Installed" && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl; then
    pass "$name; the existing lyon is kept"
else
    fail "$name; the existing lyon is kept" \
        "rc=$RC out=$(out_quote) lyon=$("$SB/home/.local/bin/lyon" --version 2>&1) $(no_curl)"
fi

# An ELF file that is not a runnable executable fails with a different error, so it gets
# no glibc advice.
name="no replacement: a local bare file with ELF magic that cannot execute"
SB=$(new_case); install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
{ printf '\177ELF\002\001\001\000'; head -c 256 /dev/zero; } > "$SB/lyon-download"
run_install "LYON_FILE=$SB/lyon-download"
if [ "$RC" != 0 ] && has "lyon: Binary cannot run on this OS/architecture (existing installation untouched)" \
        && lacks "Install the static musl build" && lacks "Installed" \
        && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl; then
    pass "$name; the existing lyon is kept"
else
    fail "$name; the existing lyon is kept" \
        "rc=$RC out=$(out_quote) lyon=$("$SB/home/.local/bin/lyon" --version 2>&1) $(no_curl)"
fi

# Controls: a staged binary that runs does replace the previous installation.
name="no replacement (control): a downloaded binary that runs"
SB=$(new_case); lib_of "$SCRIPT" "$SB/lib.sh"
install_existing 0.28.0
make_release "$SB/rel" "lyon-linux-$A.tar.gz" 'echo "Lyon 1.2.3"'
run_lib "FIXTURE=$SB/rel" "$SERVE_STUB"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 1.2.3" \
        && [ "$("$SB/home/.local/bin/lyon" --version)" = "Lyon 1.2.3" ] \
        && [ -z "$(find "$SB/home/.local/bin" -name '.lyon.*')" ] && no_curl; then
    pass "$name replaces the existing lyon"
else
    fail "$name replaces the existing lyon" "rc=$RC out=$(out_quote) $(no_curl)"
fi

name="no replacement (control): a local .tar.gz whose binary runs"
SB=$(new_case); install_existing 0.28.0
make_release "$SB/rel" "lyon-linux-$A.tar.gz" 'echo "Lyon 1.2.3"'
run_install "LYON_FILE=$SB/rel/lyon-linux-$A.tar.gz"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 1.2.3" \
        && [ "$("$SB/home/.local/bin/lyon" --version)" = "Lyon 1.2.3" ] \
        && [ -z "$(find "$SB/home/.local/bin" -name '.lyon.*')" ] && no_curl; then
    pass "$name replaces the existing lyon"
else
    fail "$name replaces the existing lyon" "rc=$RC out=$(out_quote) $(no_curl)"
fi

echo "--- LNX-P0-7: default GNU failure retries checksum-verified musl ---"

name="retry: default GNU build needing a newer glibc installs the published musl archive"
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"; lib_of "$SCRIPT" "$SB/lib.sh"
install_existing 0.28.0
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" 'echo "Lyon 2.0.0"'
make_sums "$SB/rel" "lyon-linux-$A.tar.gz" "lyon-linux-$A-musl.tar.gz"
run_lib "LYON_LDD=$SB/ldd" "FIXTURE=$SB/rel" "$SERVE_LOG_STUB"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 2.0.0" \
        && [ "$("$SB/home/.local/bin/lyon" --version)" = "Lyon 2.0.0" ] \
        && grep -Eq "/lyon-linux-$A\.tar\.gz\$" "$SB/downloads.log" \
        && grep -Eq "/lyon-linux-$A-musl\.tar\.gz\$" "$SB/downloads.log" \
        && [ -z "$(find "$SB/home/.local/bin" -name '.lyon.*')" ] && no_curl; then
    pass "$name"
else
    fail "$name" "rc=$RC out=$(out_quote) downloads=$(tr '\n' '|' < "$SB/downloads.log" 2>/dev/null) $(no_curl)"
fi

name="retry: LYON_LIBC=gnu does not download the published musl archive"
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"; lib_of "$SCRIPT" "$SB/lib.sh"
install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
musl_body=$(printf 'echo "Lyon 2.0.0"\ntouch "%s"\n' "$SB/musl-ran")
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" "$musl_body"
make_sums "$SB/rel" "lyon-linux-$A.tar.gz" "lyon-linux-$A-musl.tar.gz"
run_lib "LYON_LDD=$SB/ldd" "LYON_LIBC=gnu" "FIXTURE=$SB/rel" "$SERVE_LOG_STUB"
if [ "$RC" != 0 ] && has "lyon: Binary cannot run on this OS/architecture (existing installation untouched)" \
        && has "GLIBC_2.38' not found" \
        && has "Install the static musl build instead (LYON_LIBC=musl sh install.sh)" \
        && lacks "Installed" && [ ! -e "$SB/musl-ran" ] \
        && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl \
        && grep -Eq "/lyon-linux-$A\.tar\.gz\$" "$SB/downloads.log" \
        && ! grep -Fq -- "-musl.tar.gz" "$SB/downloads.log"; then
    pass "$name; the existing lyon is kept"
else
    fail "$name; the existing lyon is kept" \
        "rc=$RC out=$(out_quote) downloads=$(tr '\n' '|' < "$SB/downloads.log" 2>/dev/null) marker=$([ -e "$SB/musl-ran" ] && echo yes || echo no) $(no_curl)"
fi

name="retry: a pinned tag keeps its release URL for the musl retry"
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"; lib_of "$SCRIPT" "$SB/lib.sh"
install_existing 0.28.0
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" 'echo "Lyon 2.0.0"'
make_sums "$SB/rel" "lyon-linux-$A.tar.gz" "lyon-linux-$A-musl.tar.gz"
run_lib "LYON_LDD=$SB/ldd" "LYON_VERSION=v0.29.0" "FIXTURE=$SB/rel" "$SERVE_LOG_STUB"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 2.0.0" \
        && grep -Fq "/releases/download/v0.29.0/lyon-linux-$A.tar.gz" "$SB/downloads.log" \
        && grep -Fq "/releases/download/v0.29.0/lyon-linux-$A-musl.tar.gz" "$SB/downloads.log" \
        && ! grep -Fq "/releases/latest/" "$SB/downloads.log" && no_curl; then
    pass "$name"
else
    fail "$name" "rc=$RC out=$(out_quote) downloads=$(tr '\n' '|' < "$SB/downloads.log" 2>/dev/null) $(no_curl)"
fi

name="retry (control): a GNU binary that runs does not fetch the musl archive"
SB=$(new_case); lib_of "$SCRIPT" "$SB/lib.sh"
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" 'echo "Lyon 2.0.0"'
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" 'echo "Lyon 9.9.9"'
make_sums "$SB/rel" "lyon-linux-$A.tar.gz" "lyon-linux-$A-musl.tar.gz"
run_lib "FIXTURE=$SB/rel" "$SERVE_LOG_STUB"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 2.0.0" \
        && grep -Eq "/lyon-linux-$A\.tar\.gz\$" "$SB/downloads.log" \
        && ! grep -Fq -- "-musl.tar.gz" "$SB/downloads.log" && no_curl; then
    pass "$name"
else
    fail "$name" "rc=$RC out=$(out_quote) downloads=$(tr '\n' '|' < "$SB/downloads.log" 2>/dev/null) $(no_curl)"
fi

name="retry: an unlisted musl archive is not executed and the existing lyon is kept"
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"; lib_of "$SCRIPT" "$SB/lib.sh"
install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
musl_body=$(printf 'echo "Lyon 2.0.0"\ntouch "%s"\n' "$SB/musl-ran")
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" "$musl_body"
make_sums "$SB/rel" "lyon-linux-$A.tar.gz"    # intentionally omits the musl archive
run_lib "LYON_LDD=$SB/ldd" "FIXTURE=$SB/rel" "$SERVE_LOG_STUB"
if [ "$RC" != 0 ] && has "lyon: Binary cannot run on this OS/architecture (existing installation untouched)" \
        && has "GLIBC_2.38' not found" && has "Install the static musl build instead" \
        && lacks "Installed" && [ ! -e "$SB/musl-ran" ] \
        && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl; then
    pass "$name"
else
    fail "$name" \
        "rc=$RC out=$(out_quote) marker=$([ -e "$SB/musl-ran" ] && echo yes || echo no) $(no_curl)"
fi

name="retry: a musl archive with a bad checksum is rejected without execution"
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"; lib_of "$SCRIPT" "$SB/lib.sh"
install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
musl_body=$(printf 'echo "Lyon 2.0.0"\ntouch "%s"\n' "$SB/musl-ran")
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" "$musl_body"
{
    (cd "$SB/rel" && sha256 "lyon-linux-$A.tar.gz")
    printf '%064d  lyon-linux-%s-musl.tar.gz\n' 0 "$A"
} > "$SB/rel/SHA256SUMS"
run_lib "LYON_LDD=$SB/ldd" "FIXTURE=$SB/rel" "$SERVE_LOG_STUB"
if [ "$RC" != 0 ] && has "lyon: SHA-256 mismatch for lyon-linux-$A-musl.tar.gz" \
        && lacks "Installed" && [ ! -e "$SB/musl-ran" ] \
        && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl; then
    pass "$name"
else
    fail "$name" \
        "rc=$RC out=$(out_quote) marker=$([ -e "$SB/musl-ran" ] && echo yes || echo no) $(no_curl)"
fi

name="retry: a non-GLIBC staged failure does not fetch the musl archive"
SB=$(new_case); fake_ldd "$SB/ldd" "ldd (GNU libc) 2.31"; lib_of "$SCRIPT" "$SB/lib.sh"
install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" 'echo "boom: not a loader error" >&2; exit 127'
musl_body=$(printf 'echo "Lyon 2.0.0"\ntouch "%s"\n' "$SB/musl-ran")
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" "$musl_body"
make_sums "$SB/rel" "lyon-linux-$A.tar.gz" "lyon-linux-$A-musl.tar.gz"
run_lib "LYON_LDD=$SB/ldd" "FIXTURE=$SB/rel" "$SERVE_LOG_STUB"
if [ "$RC" != 0 ] && has "boom: not a loader error" && has "existing installation untouched" \
        && lacks "Install the static musl build" && lacks "Installed" \
        && [ ! -e "$SB/musl-ran" ] && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl \
        && grep -Eq "/lyon-linux-$A\.tar\.gz\$" "$SB/downloads.log" \
        && ! grep -Fq -- "-musl.tar.gz" "$SB/downloads.log"; then
    pass "$name"
else
    fail "$name" \
        "rc=$RC out=$(out_quote) downloads=$(tr '\n' '|' < "$SB/downloads.log" 2>/dev/null) $(no_curl)"
fi

name="retry (local): a published sibling musl .tar.gz is checksum-verified and installed"
SB=$(new_case); install_existing 0.28.0
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" 'echo "Lyon 2.0.0"'
make_sums "$SB/rel" "lyon-linux-$A.tar.gz" "lyon-linux-$A-musl.tar.gz"
run_install "LYON_FILE=$SB/rel/lyon-linux-$A.tar.gz"
if [ "$RC" = 0 ] && has "Installed $SB/home/.local/bin/lyon: Lyon 2.0.0" \
        && [ "$("$SB/home/.local/bin/lyon" --version)" = "Lyon 2.0.0" ] \
        && [ -z "$(find "$SB/home/.local/bin" -name '.lyon.*')" ] && no_curl; then
    pass "$name"
else
    fail "$name" "rc=$RC out=$(out_quote) $(no_curl)"
fi

name="retry (local): LYON_LIBC=gnu does not use the sibling musl archive"
SB=$(new_case); install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
musl_body=$(printf 'echo "Lyon 2.0.0"\ntouch "%s"\n' "$SB/musl-ran")
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" "$musl_body"
make_sums "$SB/rel" "lyon-linux-$A.tar.gz" "lyon-linux-$A-musl.tar.gz"
run_install "LYON_FILE=$SB/rel/lyon-linux-$A.tar.gz" LYON_LIBC=gnu
if [ "$RC" != 0 ] && has "lyon: Binary cannot run on this OS/architecture (existing installation untouched)" \
        && has "GLIBC_2.38' not found" && lacks "Installed" \
        && [ ! -e "$SB/musl-ran" ] && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl; then
    pass "$name; the existing lyon is kept"
else
    fail "$name; the existing lyon is kept" \
        "rc=$RC out=$(out_quote) marker=$([ -e "$SB/musl-ran" ] && echo yes || echo no) $(no_curl)"
fi

name="retry (local): a sibling musl archive without a matching SHA-256 entry is not executed"
SB=$(new_case); install_existing 0.28.0; before=$(sha256 < "$SB/home/.local/bin/lyon")
make_archive "$SB/rel" "lyon-linux-$A.tar.gz" "$(glibc_fail 2.38)"
musl_body=$(printf 'echo "Lyon 2.0.0"\ntouch "%s"\n' "$SB/musl-ran")
make_archive "$SB/rel" "lyon-linux-$A-musl.tar.gz" "$musl_body"
make_sums "$SB/rel" "lyon-linux-$A.tar.gz"    # intentionally omits the musl archive
run_install "LYON_FILE=$SB/rel/lyon-linux-$A.tar.gz"
if [ "$RC" != 0 ] && has "lyon: Binary cannot run on this OS/architecture (existing installation untouched)" \
        && has "GLIBC_2.38' not found" && lacks "Installed" \
        && [ ! -e "$SB/musl-ran" ] && untouched "$SB/home/.local/bin" "$before" 0.28.0 && no_curl; then
    pass "$name; the existing lyon is kept"
else
    fail "$name; the existing lyon is kept" \
        "rc=$RC out=$(out_quote) marker=$([ -e "$SB/musl-ran" ] && echo yes || echo no) $(no_curl)"
fi

if [ -n "$HINT" ]; then
    lower=$(awk -v v="$HINT" 'BEGIN { split(v, p, "."); printf "%d.%d", p[1], p[2] - 1 }')
    SB=$(new_case); fake_ldd "$SB/ldd-low" "ldd (GNU libc) $lower"; fake_ldd "$SB/ldd-hint" "ldd (GNU libc) $HINT"
    run_install "LYON_LDD=$SB/ldd-low" --dry-run
    low_rc=$RC; low_out=$OUT
    run_install "LYON_LDD=$SB/ldd-hint" --dry-run
    if grep -Fq -- "warning: this system has glibc $lower" <<<"$low_out" && grep -Fq -- "would download" <<<"$low_out" \
            && [ "$low_rc" = 0 ] && [ "$RC" = 0 ] && has "would download" && lacks "warning"; then
        pass "preflight: HINT_GLIBC $HINT is the warning threshold ($lower is warned, $HINT is not); neither is refused"
    else
        fail "preflight: HINT_GLIBC $HINT is the warning threshold ($lower is warned, $HINT is not); neither is refused" \
            "at $lower: rc=$low_rc out=$(printf '%s' "$low_out" | tr '\n' '|' | cut -c1-200); at $HINT: rc=$RC out=$(out_quote)"
    fi

    SB=$(new_case); fake_ldd "$SB/ldd-low" "ldd (GNU libc) $lower"
    run_install LYON_LIBC=musl "LYON_LDD=$SB/ldd-low" --dry-run
    if [ "$RC" = 0 ] && grep -Eq "would download .*/lyon-linux-$A-musl\.tar\.gz and SHA256SUMS" <<<"$OUT" \
            && lacks "warning"; then
        pass "preflight: a musl host is never warned about glibc (glibc $lower reported, LYON_LIBC=musl proceeds)"
    else
        fail "preflight: a musl host is never warned about glibc (glibc $lower reported, LYON_LIBC=musl proceeds)" \
            "rc=$RC out=$(out_quote)"
    fi

    SB=$(new_case); fake_ldd "$SB/ldd" "ldd (busybox) 1.36.1"
    printf '#!/bin/sh\necho "glibc 2.11"\n' > "$SB/bin/getconf"; chmod +x "$SB/bin/getconf"
    run_install "LYON_LDD=$SB/ldd" --dry-run
    if [ "$RC" = 0 ] && has "warning: this system has glibc 2.11" && has "would download"; then
        pass "preflight: an ldd without a glibc version falls back to getconf GNU_LIBC_VERSION (2.11 is warned about, not refused)"
    else
        fail "preflight: an ldd without a glibc version falls back to getconf GNU_LIBC_VERSION (2.11 is warned about, not refused)" \
            "rc=$RC out=$(out_quote)"
    fi
else
    why="cannot run it: install.sh defines no HINT_GLIBC"
    fail "preflight: HINT_GLIBC is the warning threshold" "$why"
    fail "preflight: a musl host is never warned about glibc" "$why"
    fail "preflight: an ldd without a glibc version falls back to getconf GNU_LIBC_VERSION" "$why"
fi
echo "---"
echo "$((passed + failed)) cases: $passed passed, $failed failed"
if [ "$failed" = 0 ]; then rm -rf "$WORK"; else echo "kept sandbox: $WORK"; fi
[ "$failed" = 0 ]
