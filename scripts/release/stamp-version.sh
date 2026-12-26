#!/bin/sh
# Writes the program's version (client/Cargo.toml, the one source) into every wrapper file that
# repeats it. client/tests/wrappers.rs fails while one differs. `--check` also compares the
# server's version (server/Cargo.toml), which is not stamped.
#
#   sh scripts/release/stamp-version.sh           write the version into every place
#   sh scripts/release/stamp-version.sh --check   write nothing, name each place that differs
#   sh scripts/release/stamp-version.sh --print   print the version
#
# Exit code: 0 done or all equal, 1 a difference or a file that is not as expected, 2 usage.
# Reads nothing from the environment but its own location.
set -eu

# Bytes, not characters: the same result in every locale.
LC_ALL=C
export LC_ALL

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
root=$(dirname -- "$(dirname -- "$here")")

# Every place that repeats the version: a file and the kind of its version line (`kind` below).
# A change that adds a wrapper adds its lines here. The Gemini CLI extension has both version lines
# in one file.
each_place() {
    "$1" plugins/claude/.claude-plugin/plugin.json manifest
    "$1" plugins/claude/.mcp.json arguments
    "$1" plugins/codex/plugin.json manifest
    "$1" plugins/codex/mcp.json arguments
    "$1" plugins/gemini/gemini-extension.json manifest
    "$1" plugins/gemini/gemini-extension.json arguments
}

say() {
    printf 'stamp-version: %s\n' "$1" >&2
}

usage() {
    echo "usage: stamp-version.sh [--check | --print]" >&2
    exit 2
}

# The version line of a kind, as basic regular expressions: the text before the version, the text
# after it, and a word that may be on no other line of the file.
kind() {
    case "$1" in
    manifest)
        word='"version"'
        before='  "version": "'
        after='",'
        ;;
    arguments)
        word='--wrapper-version'
        before=' *"args": \["mcp", "--wrapper-version", "'
        after='"\],\{0,1\}'
        ;;
    *)
        say "unknown kind of place: $1"
        exit 1
        ;;
    esac
}

# Sets `found` to the version text of a place. Returns 1, after one line on stderr, when the file
# is behind a link or does not hold exactly one version line.
look() {
    file="$root/$1"
    folder=$(dirname -- "$file")
    kind "$2"
    if [ -L "$file" ] || [ ! -f "$file" ]; then
        say "$1 is not a regular file"
        return 1
    fi
    if [ "$(cd -- "$folder" && pwd -P)" != "$folder" ]; then
        say "$1 is behind a link"
        return 1
    fi
    if [ "$(grep -c -e "$word" -- "$file")" != 1 ] ||
        [ "$(grep -c -e "^${before}[^\"]*${after}\$" -- "$file")" != 1 ]; then
        say "$1 does not hold exactly one version line of the expected form"
        return 1
    fi
    # Without it, one sed would add the newline and another would not.
    if [ -n "$(tail -c 1 -- "$file")" ]; then
        say "$1 does not end with a newline"
        return 1
    fi
    found=$(sed -n "s/^${before}\([^\"]*\)${after}\$/\1/p" "$file")
}

validate_place() {
    look "$1" "$2" || failed=1
}

check_place() {
    if ! look "$1" "$2"; then
        failed=1
    elif [ "$found" != "$version" ]; then
        say "$1 has version $found, client/Cargo.toml has $version"
        failed=1
    fi
}

stamp_place() {
    look "$1" "$2" || exit 1
    if [ "$found" = "$version" ]; then
        return 0
    fi
    temp=$(mktemp "$file.XXXXXX")
    # First a copy, for the file's mode; the redirection below keeps it.
    cp -p -- "$file" "$temp"
    sed "s/^\(${before}\)[^\"]*\(${after}\)\$/\1${version}\2/" "$file" >"$temp"
    mv -f -- "$temp" "$file"
    temp=''
}

mode=stamp
case "$#" in
0) ;;
1)
    case "$1" in
    --check) mode=check ;;
    --print) mode=print ;;
    *) usage ;;
    esac
    ;;
*) usage ;;
esac

# Sets `found` to the version in the [package] table of a Cargo.toml. Returns 1, after one line
# on stderr, when the file or its folder is behind a link, or unless the file holds exactly one
# line version = "N.N.N" there. A `version` line of a later table is not read.
package_version() {
    folder=$(dirname -- "$root/$1")
    if [ -L "$root/$1" ] || [ ! -f "$root/$1" ]; then
        say "$1 is not a regular file"
        return 1
    fi
    if [ "$(cd -- "$folder" && pwd -P)" != "$folder" ]; then
        say "$1 is behind a link"
        return 1
    fi
    package=$(sed -n '/^\[package\]$/,/^\[/p' "$root/$1")
    line=$(printf '%s\n' "$package" | grep '^[[:space:]]*version[[:space:]]*=' || true)
    # Two lines never pass: the count is of all lines, the form is of one.
    if [ "$(printf '%s\n' "$line" | wc -l | tr -d ' ')" != 1 ] ||
        ! printf '%s\n' "$line" |
        grep -E -q '^version = "[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}"$'; then
        say "$1 does not hold exactly one line version = \"N.N.N\" in [package]"
        return 1
    fi
    found=$(printf '%s\n' "$line" | sed 's/^version = "\(.*\)"$/\1/')
}

package_version client/Cargo.toml || exit 1
version=$found

failed=0
case "$mode" in
print)
    printf '%s\n' "$version"
    ;;
check)
    each_place check_place
    # The server is built from the same tag: one tag, one version. It is written by hand, as
    # client/Cargo.toml is, so stamping leaves it alone and only the check reads it.
    if ! package_version server/Cargo.toml; then
        failed=1
    elif [ "$found" != "$version" ]; then
        say "server/Cargo.toml has version $found, client/Cargo.toml has $version"
        failed=1
    fi
    # The marketplace files hold no version, so they can never disagree.
    for marketplace in .claude-plugin/marketplace.json .agents/plugins/marketplace.json; do
        if [ ! -f "$root/$marketplace" ]; then
            say "$marketplace is not a regular file"
            failed=1
        elif grep -q -e '"version"' -- "$root/$marketplace"; then
            say "$marketplace holds a version, it must hold none"
            failed=1
        fi
    done
    ;;
stamp)
    # Every place is looked at before the first one is written.
    each_place validate_place
    if [ "$failed" = 0 ]; then
        temp=''
        trap 'if [ -n "$temp" ]; then rm -f -- "$temp"; fi' EXIT
        trap 'exit 1' HUP INT TERM
        each_place stamp_place
    fi
    ;;
esac
exit "$failed"
