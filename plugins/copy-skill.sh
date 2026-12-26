#!/bin/sh
# Copies the skill (skill/cosmea/) into every wrapper under plugins/, replacing the copy that is
# there. Run it after any change under skill/cosmea/; client/tests/wrappers.rs fails while a copy
# differs. Takes no argument and reads nothing from the environment but its own location.
#
# A change that adds a wrapper adds its folder name to the list below.
set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
root=$(dirname -- "$here")
source_dir="$root/skill/cosmea"

if [ ! -f "$source_dir/SKILL.md" ]; then
    echo "copy-skill: $source_dir/SKILL.md is missing" >&2
    exit 1
fi

for wrapper in claude codex gemini; do
    target="$here/$wrapper/skills/cosmea"
    if [ -L "$here/$wrapper" ] || [ -L "$here/$wrapper/skills" ] || [ -L "$target" ]; then
        echo "copy-skill: $target is behind a link, not replaced" >&2
        exit 1
    fi
    rm -rf -- "$target"
    mkdir -p -- "$here/$wrapper/skills"
    cp -R -- "$source_dir" "$target"
    find "$target" -name .DS_Store -exec rm -f -- {} +
    echo "copy-skill: $target"
done
