#!/bin/sh
# Prints one version's entry of CHANGELOG.md, or one subsection of it, without its heading and
# without blank lines around it. The release workflow checks with it that a tag has an entry, and
# puts the entry's `### Upgrading` into the release notes.
#
#   sh scripts/release/changelog-section.sh 0.1.3             the whole entry
#   sh scripts/release/changelog-section.sh 0.1.3 Upgrading   its `### Upgrading`
#
# An entry goes from its line `## <version> - <date>` to the next `## ` line, a subsection to the
# next `### ` or `## ` line. An entry without the subsection prints nothing and is no failure.
#
# Exit code: 0 done, 1 no such entry, or a version or file that is not as expected, 2 usage.
# Reads nothing from the environment but its own location.
set -eu

# Bytes, not characters: the same result in every locale.
LC_ALL=C
export LC_ALL

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
file=$(dirname -- "$(dirname -- "$here")")/CHANGELOG.md

say() {
    printf 'changelog-section: %s\n' "$1" >&2
}

usage() {
    echo "usage: changelog-section.sh <version> [<subsection>]" >&2
    exit 2
}

case "$#" in
1) section='' ;;
2)
    section="$2"
    # Plain words only: awk reads a backslash in a value given with -v.
    case "$section" in
    '' | *[!A-Za-z\ ]*) usage ;;
    esac
    ;;
*) usage ;;
esac

version="$1"
valid=yes
# First the characters, so that the version is one line when its form is checked.
case "$version" in
*[!0-9.]*) valid=no ;;
esac
if [ "$valid" = no ] ||
    ! printf '%s\n' "$version" | grep -E -q '^[0-9]+\.[0-9]+\.[0-9]+$'; then
    say "'$version' is not a version N.N.N"
    exit 1
fi

if [ -L "$file" ] || [ ! -f "$file" ]; then
    say "CHANGELOG.md is not a regular file"
    exit 1
fi

# Headings are compared as text, never as a pattern: the dots of a version are dots. Nothing is
# printed before the whole file is read, so a refusal prints nothing.
if ! awk -v entry="## $version - " -v section="$section" '
    /^##/ {
        heading = $0
        sub(/[ \t\r]+$/, "", heading)
    }
    /^## / {
        inside = index(heading, entry) == 1
        entries += inside
        wanted = section == ""
        next
    }
    /^### / && section != "" {
        wanted = heading == "### " section
        next
    }
    inside && wanted {
        if ($0 ~ /^[ \t\r]*$/) {
            blank = blank "\n"
        } else {
            text = text (text == "" ? "" : blank) $0 "\n"
            blank = ""
        }
    }
    END {
        if (entries != 1) exit 1
        printf "%s", text
    }
' "$file"; then
    say "CHANGELOG.md does not hold exactly one heading '## $version - <date>'"
    exit 1
fi
