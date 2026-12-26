#!/bin/sh
# Prints one version's entry of CHANGELOG.md, or one subsection of it, without its heading and
# without blank lines around it. The release workflow checks with it that a tag has an entry, and
# puts the entry's `### Upgrading` into the release notes.
#
#   sh scripts/release/changelog-section.sh 0.1.3             the whole entry, as it is
#   sh scripts/release/changelog-section.sh 0.1.3 Upgrading   its `### Upgrading`
#
# An entry goes from its line `## <version> - <YYYY-MM-DD>` to the next `## ` line, a subsection to
# the next `### ` or `## ` line. An entry without the subsection prints nothing and is no failure;
# an entry with no text at all is one.
#
# A `## ` or `### ` line inside a code block (``` or ~~~) is no such line, except the heading of a
# version (`## N.N.N - `): it ends an entry in any case, and one whose code block is then still
# open is refused.
#
# GitHub shows each line break of a release's text as one. So the wrapped lines of a subsection
# are joined: a line that starts with two spaces or more goes to the end of the line before it.
# Not so a line that starts an item (`- `, `* `, `+ `, `1. `, `1) `), a line of a table (`|`), a
# quote (`>`) or a heading (`#`), nor the line after one of these three, a line of a code block,
# or a line after a blank one. After a blank line, four spaces or more start an indented code
# block, which stays too, as does a paragraph indented that far.
#
# Exit code: 0 done, 1 no such entry, or a version or file that is not as expected, 2 usage.
# Reads nothing from the environment but its own location.
set -eu

# Bytes, not characters: the same result in every locale.
LC_ALL=C
export LC_ALL

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
file=$(dirname -- "$(dirname -- "$here")")/CHANGELOG.md

refuse() {
    printf 'changelog-section: %s\n' "$1" >&2
    exit 1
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
# First the characters, so that the version is one line when its form is checked.
case "$version" in
*[!0-9.]*) refuse "'$version' is not a version N.N.N" ;;
esac
if ! printf '%s\n' "$version" | grep -E -q '^[0-9]+\.[0-9]+\.[0-9]+$'; then
    refuse "'$version' is not a version N.N.N"
fi

if [ -L "$file" ] || { [ -e "$file" ] && [ ! -f "$file" ]; }; then
    refuse "CHANGELOG.md is not a regular file"
fi
if [ ! -r "$file" ]; then
    refuse "cannot read CHANGELOG.md"
fi

# Headings are compared as text, never as a pattern: the dots of a version are dots. Nothing is
# printed before the whole file is read, so a refusal prints nothing. The exit codes 3 to 5 are
# this program's own; awk has others for a file it cannot read.
#
# `fence` is the mark that opened the code block the line is in, empty outside one: only the same
# mark, as long or longer and with nothing after it, closes the block. `fenced` is also true for
# the two lines with the marks.
status=0
awk -v entry="## $version - " -v section="$section" '
    {
        sub(/\r$/, "")
        line = $0
        sub(/^[ \t]+/, "", line)
    }
    fence != "" && /^## [0-9]+\.[0-9]+\.[0-9]+ - / {
        if (inside) unclosed = 1
        fence = ""
    }
    {
        fenced = fence != ""
        code = line
        # A block may be the first thing of an item.
        while (!fenced && match(code, /^([-*+]|[0-9]+[.)])[ \t]+/)) code = substr(code, RLENGTH + 1)
        if (match(code, /^(````*|~~~~*)/)) {
            after = substr(code, RLENGTH + 1)
            if (fenced) {
                if (index(code, fence) == 1 && after !~ /[^ \t]/) fence = ""
            } else if (code ~ /^~/ || after !~ /`/) {
                fence = substr(code, 1, RLENGTH)
                fenced = 1
            }
        }
    }
    !fenced && /^##/ {
        heading = $0
        sub(/[ \t]+$/, "", heading)
    }
    !fenced && /^## / {
        inside = index(heading, entry) == 1
        if (inside) {
            entries++
            date = substr(heading, length(entry) + 1)
            dated += date ~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/
        }
        wanted = section == ""
        next
    }
    inside && /[^ \t]/ {
        filled = 1
    }
    !fenced && /^### / && section != "" {
        wanted = heading == "### " section
        next
    }
    inside && wanted && !/[^ \t]/ {
        blank = blank "\n"
        wrapped = 0
        next
    }
    inside && wanted {
        # `wrapped`: the line before this one is text that this one may go on.
        item = line ~ /^([-*+]|[0-9]+[.)]) /
        apart = fenced || line ~ /^[|>#]/ || (!wrapped && /^    /)
        if (section != "" && wrapped && !apart && !item && /^  /) {
            text = text " " line
        } else {
            text = text (text == "" ? "" : "\n" blank) $0
        }
        blank = ""
        wrapped = !apart
    }
    END {
        if (entries != 1 || dated != 1) exit 3
        if (unclosed || (inside && fence != "")) exit 5
        if (!filled) exit 4
        if (text != "") print text
    }
' "$file" || status=$?
case "$status" in
0) ;;
3) refuse "CHANGELOG.md does not hold exactly one heading '## $version - <YYYY-MM-DD>'" ;;
4) refuse "the entry of $version in CHANGELOG.md is empty" ;;
5) refuse "the entry of $version in CHANGELOG.md has a code block that is not closed" ;;
*) refuse "cannot read CHANGELOG.md" ;;
esac
