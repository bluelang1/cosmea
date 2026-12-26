#!/bin/sh
# Packs the wrappers and the skill for a release, as they are in this checkout:
#
#   sh scripts/release/pack-wrappers.sh <out-dir>
#
#   cosmea-<wrapper>-plugin.tar.gz   one folder cosmea-<wrapper>-plugin/ = plugins/<wrapper>/
#   cosmea-skill.tar.gz              one folder cosmea/ = skill/cosmea/ plus skill/LICENSE
#
# Each archive holds the Apache License 2.0 text as LICENSE at its top (plugins/LICENSE).
#
#   LICENSE.md                       the license of the binaries, copied as it is
#   THIRD_PARTY_LICENSES.md          the notices of the packages built into the binaries
#
# These two go out beside the binaries of a release (the files are not packed: a person reads
# them where they are downloaded).
#
# <out-dir> must be new or empty. The names hold no version: the release workflow lists them.
# Prints the file names. Exit code: 0 packed, 1 refused (nothing written), 2 usage.
#
# The Gemini CLI extension is packed like the plugins: one top folder, no platform in the name. It
# is for a person to unpack, not for Gemini CLI to fetch from a release.
set -eu

LC_ALL=C
export LC_ALL
# macOS: no `._` files in the archives.
COPYFILE_DISABLE=1
export COPYFILE_DISABLE
umask 022

# A change that adds a wrapper adds its folder name here and its files in only_known_files.
wrappers='claude codex gemini'

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
root=$(dirname -- "$(dirname -- "$here")")

refuse() {
    printf 'pack-wrappers: %s\n' "$1" >&2
    exit 1
}

# Only folders and regular files: a link could bring in a file from outside the tree.
only_plain_files() {
    odd=$(find "$1" \( ! -type d ! -type f \) -o -name .DS_Store)
    if [ -n "$odd" ]; then
        refuse "not a plain file or folder: $odd"
    fi
}

# What a wrapper holds besides its copy of the skill, by name. Anything else is refused, also what
# .gitignore hides: Gemini CLI keeps the setting's value in a `.env` in the extension's folder, and
# the products run or read some folders (hooks/, policies/) without a line in the manifest.
only_known_files() {
    wrapper_dir="plugins/$1"
    case "$1" in
    claude) set -- ! -path ./.claude-plugin ! -path ./.claude-plugin/plugin.json ! -path ./.mcp.json ;;
    codex) set -- ! -path ./mcp.json ! -path ./plugin.json ;;
    gemini) set -- ! -path ./GEMINI.md ! -path ./gemini-extension.json ;;
    *) refuse "no list of files for $wrapper_dir" ;;
    esac
    extra=$(cd -- "$root/$wrapper_dir" && find . "$@" ! -path ./LICENSE ! -path . ! -path ./skills \
        ! -path ./skills/cosmea ! -path './skills/cosmea/*')
    if [ -n "$extra" ]; then
        refuse "$wrapper_dir holds more than the wrapper: $extra"
    fi
}

# Every archive carries the Apache License 2.0 text of plugins/LICENSE, byte for byte.
same_license() {
    [ -f "$root/$1" ] && cmp -s "$root/plugins/LICENSE" "$root/$1" ||
        refuse "$1 is missing or differs from plugins/LICENSE"
}

if [ "$#" != 1 ] || [ -z "$1" ]; then
    echo "usage: pack-wrappers.sh <out-dir>" >&2
    exit 2
fi
# A leading dash would read as an option.
case "$1" in
/*) out="$1" ;;
*) out="./$1" ;;
esac

sh "$here/stamp-version.sh" --check || refuse "the versions do not agree"

only_plain_files "$root/skill/cosmea"
hidden=$(find "$root/skill/cosmea" -name '.*')
[ -z "$hidden" ] || refuse "a hidden file or folder in the skill: $hidden"
same_license skill/LICENSE
for wrapper in $wrappers; do
    only_plain_files "$root/plugins/$wrapper"
    only_known_files "$wrapper"
    same_license "plugins/$wrapper/LICENSE"
    diff -r "$root/skill/cosmea" "$root/plugins/$wrapper/skills/cosmea" >&2 ||
        refuse "plugins/$wrapper/skills/cosmea differs from skill/cosmea: run sh plugins/copy-skill.sh"
done

if [ -L "$out" ]; then
    refuse "$out is a link"
elif [ -d "$out" ]; then
    [ -z "$(ls -A "$out")" ] || refuse "$out is not empty"
elif [ -e "$out" ]; then
    refuse "$out is not a folder"
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
mkdir "$work/stage" "$work/done"

# pack <folder> <top folder in the archive> <archive name> [<license file to add at the top>]
# In two steps, not a pipe: a pipe would hide a failure of tar.
pack() {
    cp -R "$1" "$work/stage/$2"
    if [ "$#" = 4 ]; then
        cp "$4" "$work/stage/$2/LICENSE"
    fi
    tar -cf "$work/$3.tar" -C "$work/stage" "$2"
    gzip -n <"$work/$3.tar" >"$work/done/$3.tar.gz"
}

for wrapper in $wrappers; do
    pack "$root/plugins/$wrapper" "cosmea-$wrapper-plugin" "cosmea-$wrapper-plugin"
done
# skill/LICENSE stays beside skill/cosmea/, whose every file the skill's word rules check.
pack "$root/skill/cosmea" cosmea cosmea-skill "$root/skill/LICENSE"
for notice in LICENSE.md THIRD_PARTY_LICENSES.md; do
    [ -f "$root/$notice" ] && [ ! -L "$root/$notice" ] || refuse "$notice is missing or not a plain file"
    cp "$root/$notice" "$work/done/$notice"
done

# Nothing is written to <out-dir> before every file is complete.
[ -d "$out" ] || mkdir -p -m 0755 "$out"
cp "$work/done/"* "$out/"
ls "$work/done"
