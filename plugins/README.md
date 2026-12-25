# Wrappers

One folder per agent product. A wrapper holds no program and no logic: it tells the product to
start `cosmea mcp` (the board over stdin and stdout, lead side only) and gives it the skill. The
program itself is not included and must be on `PATH`; the wrapper does not download it.

Install the program first: from the latest release or from a checkout of this repository (see
the top-level [README](../README.md), "Quick start"). From a checkout:

```
cargo build --release -p cosmea --locked
cp target/release/cosmea ~/.local/bin/cosmea.new && mv ~/.local/bin/cosmea.new ~/.local/bin/cosmea
cosmea login --server <board address>
```

`cosmea init --register claude --wrappers <path to checkout>` (see `client/README.md`, "Setting a
computer up") can then register the wrappers for you.

| Folder | Product |
|---|---|
| `claude/` | Claude Code plugin |
| `codex/` | Codex plugin |
| `gemini/` | Gemini CLI extension |

The wrappers live in this public repository. The Claude Code plugin's manifest and the
marketplace file are validated in CI with `claude plugin validate --strict`. The repository's
tests (`client/tests/init.rs`) run the commands `cosmea init` issues against stand-in programs,
not the real products:

| Product | Run against a stand-in by the tests | Shown below, run by no test |
|---|---|---|
| Claude Code | `claude plugin marketplace add <folder>`, `claude plugin install cosmea@cosmea` | none |
| Codex | `codex mcp add cosmea -- <program> mcp` (the MCP server, not the plugin) | `codex plugin marketplace add`, `codex plugin add` |
| Gemini CLI | `gemini extensions install <folder>/plugins/gemini --consent --skip-settings` | the same command without `--consent --skip-settings` |

Tried by hand with the real product: the Claude Code plugin only, installed from a local checkout
through `cosmea init` on macOS and used to post, review and approve tasks. Not tried yet: the
Codex and Gemini CLI wrappers with the real products, and adding this repository as a marketplace
or extension source by its address.

## `claude/`: the Claude Code plugin

- `.claude-plugin/plugin.json`: name, version, one optional setting (`board_address`).
- `.mcp.json`: one stdio server, `cosmea mcp --wrapper-version <version>`, started without a
  shell. The setting goes to the program as the environment variable `COSMEA_SERVER`.
- `skills/cosmea/`: a copy of `skill/cosmea/` (see below).

The marketplace file is `.claude-plugin/marketplace.json` at the repository root (the place Claude
Code requires); its one entry points at `./plugins/claude`. Use it from a local checkout of this
repository, as `cosmea init` does (`claude plugin marketplace add <folder>`, then
`claude plugin install cosmea@cosmea`).

What the plugin deliberately does not have: hooks, agents, commands, monitors, a `bin/` folder, an
`engines` key, a setting for the token or the pool size. The token never passes through the
plugin: `cosmea login` stores it, and `cosmea mcp` reads it.

**The setting.** Empty (the default) means: use this computer's one stored sign-in. A person
signed in to several board servers fills in the address of one. Claude Code passes an empty
setting as an empty variable, which the program reads as "not set"; the program, not the plugin,
checks the address (https, or http to this computer) and refuses anything else, including a
placeholder that was left unreplaced.

**Version.** `version` in `plugin.json` and the value after `--wrapper-version` in `.mcp.json`
equal the program's version (`client/Cargo.toml`). `cosmea mcp` answers every tool call with a fixed message when the
wrapper's major or minor version is another than its own. After changing the program's version
run `scripts/release/stamp-version.sh`: it writes that version into these two places, the
Codex plugin's two and the Gemini CLI extension's two (`--check` only compares, and the release
build stops when a place differs).
Neither marketplace file may hold a version of its own.

## `codex/`: the Codex plugin

- `plugin.json`: name, version, description, author.
- `mcp.json`: one stdio server, `cosmea mcp --wrapper-version <version>`, started without a shell.
- `skills/cosmea/`: a copy of `skill/cosmea/` (see below).

The marketplace file is `.agents/plugins/marketplace.json` at the repository root; its one entry
points at `./plugins/codex`. It is meant to be used from a local checkout of this repository
(not yet tested, see below):

```
codex plugin marketplace add <path to checkout>
codex plugin add cosmea@cosmea
```

**Not tried with a real Codex.** The files follow Codex's published format and the tests below
read them, but nobody has installed the plugin yet. Whether the Codex CLI loads a plugin with a
stdio server from such a marketplace is open.

What the plugin deliberately does not have: a `hooks/` folder (Codex finds one by itself, with no
line in the manifest), agents, scripts, an `.app.json`, `extensions` in the manifest, and in `mcp.json` any
variable, header or working folder. The token never passes through the plugin, as above.

**No setting.** Codex's format has no setting a person fills in, so the plugin uses this
computer's one stored sign-in. When the computer is signed in to several board servers, `cosmea mcp`
refuses every board call (it asks which server, and the plugin's fixed entry cannot say) until only
one sign-in is left.

**Version.** `version` in `plugin.json` and the value after `--wrapper-version` in `mcp.json`
equal the program's version, and so the Claude Code plugin's; `scripts/release/stamp-version.sh`
writes them.

## `gemini/`: the Gemini CLI extension

- `gemini-extension.json`: name, version, description, one stdio server
  (`cosmea mcp --wrapper-version <version>`, started without a shell), the name of the context
  file, and one optional setting (the board server's address).
- `GEMINI.md`: the context file, a short text Gemini CLI reads in every session while the
  extension is active. It repeats the safety rules and points at the skill.
- `skills/cosmea/`: a copy of `skill/cosmea/` (see below).

There is no marketplace file: Gemini CLI installs an extension from a folder or a repository. It
is meant to be installed from a local checkout of this repository:

```
gemini extensions install <path to checkout>/plugins/gemini
```

**Not yet tested:** installing from a local checkout. The files follow the published format and
the tests below read them, but nobody has installed the extension with a real Gemini CLI yet, so
the command above is from the vendor's pages.

What the extension deliberately does not have: hooks, commands, sub-agents, a `policies/` folder,
`excludeTools`, `trust` (an extension cannot set it, so Gemini CLI's own question before a tool
call stays), and an `env` block. The token never passes through the extension, as above.

**The setting.** Empty is meant to mean: use this computer's one stored sign-in. A person signed
in to several board servers fills in the address of one; Gemini CLI passes it to the program as
the environment variable `COSMEA_SERVER`, and the program checks it, as above. Not yet tested: whether
Gemini CLI lets it stay empty.

**Version.** `version` and the value after `--wrapper-version`, both in `gemini-extension.json`,
equal the program's version, and so the two plugins'; `scripts/release/stamp-version.sh` writes
them.

## The skill copy

`plugins/copy-skill.sh` replaces each wrapper's `skills/cosmea/` with `skill/cosmea/`. Run it
after any change to the skill:

```
sh plugins/copy-skill.sh
```

## Checks

`client/tests/wrappers.rs` reads these files and fails when: the plugin folder holds any file
besides the two manifests and the skill copy (the Finder's `.DS_Store` file aside); the copy
differs from `skill/`; `.mcp.json` is anything but the one fixed entry; `plugin.json` has another
key or another setting; a version differs from the program's; the marketplace entry is not the
relative path; the skill holds Claude Code's inline command form (an exclamation mark and a
backtick, which Claude Code would run when it loads the skill). It checks the Codex plugin's files
and its marketplace file the same way, then the Gemini CLI extension's files, and that all three
carry one version.
`client/tests/mcp_bridge.rs` checks that the program never uses an empty or unreplaced setting as
an address. CI also runs `claude plugin validate --strict` on the Claude Code plugin and its
marketplace file (not on the Codex or Gemini files), inside the worker image, with no network and no sign-in.

These are tripwires for mistakes in the files, not a proof that an installed plugin is ours: a
person who installs from someone else's copy is outside what they can show.
