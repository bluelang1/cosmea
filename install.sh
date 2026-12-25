#!/bin/sh
# Installs the cosmea client from a release on GitHub:
#
#     curl -fsSL https://raw.githubusercontent.com/bluelang1/cosmea/main/install.sh | sh
#
# You can read this script before running it: download it, read it, then `sh install.sh`.
#
# Settings (environment variables, all optional):
#   COSMEA_VERSION      the release to install, such as 0.1.1 or v0.1.1 (default: the newest
#                       release, pre-releases included)
#   COSMEA_INSTALL_DIR  the folder to install into, an absolute path (default: ~/.local/bin)
#
# What it does: picks the file for this system and CPU (macOS or Linux, arm64 or x64),
# downloads it and the release's SHA256SUMS over https into a temporary folder, checks the
# file's SHA-256 against its line in SHA256SUMS, writes it under a new name in the install folder
# and moves it over `cosmea` there (overwriting a program in place has made macOS kill the new
# one at start), then runs `cosmea --version`.
#
# What the checksum proves: that the download is complete and undamaged. SHA256SUMS comes from
# the same release as the file, so it does not protect against a release that was tampered with.
#
# What it never does: use sudo, change shell profile files, install or start a service, or ask
# for a token. As root it refuses unless COSMEA_INSTALL_DIR is set, so that root does not get a
# copy in its own home folder by accident.
#
# The whole script is one function called on the last line: a download cut short runs nothing.

set -eu

cosmea_install() {
    repo="bluelang1/cosmea"
    tmp=""
    new=""
    trap 'cosmea_cleanup' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    need uname
    need mktemp
    need awk
    need chmod
    need mv
    need mkdir
    need grep
    need sed
    need tr
    need head
    if ! command -v curl >/dev/null 2>&1; then
        die "curl is needed to download the release; install curl and run this again"
    fi

    os="$(uname -s)"
    case "$os" in
        Darwin) os="darwin" ;;
        Linux) os="linux" ;;
        *) die "this system ($os) is not supported: release files exist for macOS and Linux only" ;;
    esac
    cpu="$(uname -m)"
    case "$cpu" in
        arm64 | aarch64) cpu="arm64" ;;
        x86_64 | amd64) cpu="x64" ;;
        *) die "this CPU ($cpu) is not supported: release files exist for arm64 and x64 only" ;;
    esac
    file="cosmea-$os-$cpu"
    say "System: $os, CPU: $cpu, file: $file"

    if [ -n "${COSMEA_INSTALL_DIR:-}" ]; then
        dir="$COSMEA_INSTALL_DIR"
        case "$dir" in
            /*) ;;
            *) die "COSMEA_INSTALL_DIR must be an absolute path, not: $dir" ;;
        esac
    else
        if [ "$(id -u)" = "0" ]; then
            die "refusing to install as root into root's own home folder; run as your user, or set COSMEA_INSTALL_DIR to the folder you want"
        fi
        if [ -z "${HOME:-}" ]; then
            die "HOME is not set; set COSMEA_INSTALL_DIR to the folder to install into"
        fi
        dir="$HOME/.local/bin"
    fi

    if [ -n "${COSMEA_VERSION:-}" ]; then
        tag="$(as_tag "$COSMEA_VERSION")" ||
            die "COSMEA_VERSION must look like 0.1.1 or v0.1.1, not: $COSMEA_VERSION"
        say "Version: $tag (from COSMEA_VERSION)"
    else
        say "Looking up the newest release of $repo"
        tag="$(newest_tag)" ||
            die "could not find the newest release (GitHub may be limiting requests); set COSMEA_VERSION, such as COSMEA_VERSION=0.1.1, and run this again"
        say "Version: $tag (the newest release)"
    fi

    tmp="$(mktemp -d)"
    base="https://github.com/$repo/releases/download/$tag"
    say "Downloading $file and SHA256SUMS from $base"
    fetch "$base/$file" "$tmp/$file" || die "could not download $base/$file"
    fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "could not download $base/SHA256SUMS"

    say "Checking the SHA-256 of $file against SHA256SUMS"
    expected="$(awk -v name="$file" '$2 == name { print $1 }' "$tmp/SHA256SUMS")"
    case "$expected" in
        "") die "SHA256SUMS of $tag has no line for $file; nothing was installed" ;;
        *"
"*) die "SHA256SUMS of $tag has more than one line for $file; nothing was installed" ;;
    esac
    if [ "${#expected}" -ne 64 ] || ! is_hex "$expected"; then
        die "the line for $file in SHA256SUMS is not a SHA-256; nothing was installed"
    fi
    actual="$(sha256 "$tmp/$file")"
    if [ "$actual" != "$expected" ]; then
        die "the SHA-256 of the downloaded $file is $actual, but SHA256SUMS says $expected; nothing was installed"
    fi
    say "Checksum OK (this shows the download is complete and undamaged, not who made the release)"

    say "Installing into $dir"
    mkdir -p "$dir" || die "could not create $dir"
    if [ ! -w "$dir" ]; then
        die "$dir is not writable by you; set COSMEA_INSTALL_DIR to a folder you can write to (this script never uses sudo)"
    fi
    target="$dir/cosmea"
    if [ -d "$target" ]; then
        die "$target is a folder; nothing was installed"
    fi
    replaced=""
    if [ -e "$target" ]; then
        replaced="yes"
    fi
    # A new file beside the old one, then a rename over it: a running program keeps its file.
    new="$dir/cosmea.new.$$"
    mv -f "$tmp/$file" "$new" || die "could not write $new"
    chmod 755 "$new"
    mv -f "$new" "$target" || die "could not move $new over $target"
    new=""
    say "Installed $target"

    version="$("$target" --version)" ||
        die "$target was installed, but \`$target --version\` failed"
    say "$version"

    case ":${PATH:-}:" in
        *":$dir:"*) ;;
        *)
            say ""
            say "$dir is not on your PATH. Add this line to your shell's startup file (this script does not change it):"
            say "    export PATH=\"$dir:\$PATH\""
            ;;
    esac
    if [ -n "$replaced" ]; then
        say ""
        say "A cosmea runner that was already running keeps the old program until it is restarted (for a runner service: run \`cosmea runner service install\` again)."
    fi
    say ""
    say "Next, on this computer: cosmea init --server <board address>"
}

cosmea_cleanup() {
    if [ -n "${new:-}" ]; then
        rm -f "$new"
    fi
    if [ -n "${tmp:-}" ]; then
        rm -rf "$tmp"
    fi
}

say() {
    printf '%s\n' "$1"
}

die() {
    printf 'cosmea install: %s\n' "$1" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "the command $1 is needed but was not found"
}

# Prints vX.Y.Z for X.Y.Z or vX.Y.Z (digits only); fails on anything else.
as_tag() {
    case "$1" in
        "" | *[!0-9v.]*) return 1 ;;
    esac
    printf '%s\n' "$1" | grep -Eq '^v?[0-9]+\.[0-9]+\.[0-9]+$' || return 1
    case "$1" in
        v*) printf '%s\n' "$1" ;;
        *) printf 'v%s\n' "$1" ;;
    esac
}

# The newest release, pre-releases included. GitHub's "latest release" leaves pre-releases out,
# and every release below 1.0.0 is one, so this asks the API for the newest entry of the list.
# Without a token GitHub allows few such requests an hour; then this fails and the caller asks
# for COSMEA_VERSION.
newest_tag() {
    json="$(fetch_stdout "https://api.github.com/repos/$repo/releases?per_page=1")" || return 1
    # One JSON member per line whether GitHub sends the list indented or on one line. A
    # "tag_name" inside a text field has its quotes escaped, so it cannot match at a line start.
    found="$(printf '%s\n' "$json" |
        tr ',' '\n' |
        tr '{' '\n' |
        sed -n 's/^[[:space:]]*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*$/\1/p' |
        head -n 1)"
    as_tag "$found"
}

fetch() {
    curl --proto '=https' --tlsv1.2 -fsSL -o "$2" "$1"
}

fetch_stdout() {
    curl --proto '=https' --tlsv1.2 -fsSL "$1"
}

is_hex() {
    case "$1" in
        *[!0-9a-f]*) return 1 ;;
    esac
    return 0
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sum="$(sha256sum "$1")" || die "sha256sum failed on $1"
    elif command -v shasum >/dev/null 2>&1; then
        sum="$(shasum -a 256 "$1")" || die "shasum failed on $1"
    else
        die "neither sha256sum nor shasum was found, so the download cannot be checked; nothing was installed"
    fi
    printf '%s\n' "${sum%% *}"
}

cosmea_install "$@"
