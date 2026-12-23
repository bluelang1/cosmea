//! Marks on returned work (stage M4l, step C-R1; design the M4 plan §7.1 step 1, notes stage
//! M4l C-R1 design notes; both not in this repository).
//!
//! Work written by another account comes back to the requester. Before it runs or lands, this
//! module marks every change to a file that grants execution rather than adds code (build
//! scripts, CI, dependency manifests, hooks and tool settings, agent files, a file becoming
//! executable, a new link), and reports every change outside the task's allowed paths. Marked
//! work is never landed automatically: a person looks at it.
//!
//! Everything here is a pure function over a list of changed paths and their git modes: no
//! model, no I/O, no text from the task other than its allowed path patterns. Paths are
//! compared folded ([`fold`]): case, Unicode compatibility forms, combining marks, characters a
//! file system ignores, trailing dots and spaces, and `\` as a separator, so a look-alike
//! spelling is marked the same way.
//!
//! Marks are one layer, not the boundary: a change to an ordinary source file that the existing
//! build already compiles and runs is not marked (see the notes, "What is not caught").

// Nothing calls this module yet: C-R2 (checks in the container) and C-R4 (landing) will.
#![allow(dead_code)]

use std::fmt::Write as _;

use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

/// Git tree modes (the type bits are `mode & 0o170000`).
const TYPE_MASK: u32 = 0o170000;
const TYPE_FILE: u32 = 0o100000;
const TYPE_LINK: u32 = 0o120000;
const TYPE_GITLINK: u32 = 0o160000;
const TYPE_TREE: u32 = 0o040000;

/// One changed entry of returned work: its path and the git modes on each side. An added file
/// has no old mode, a removed one no new mode.
///
/// The caller must pass a recursive diff with rename (and copy) detection off, in the shape of
/// `git diff-tree -r --no-renames -z <base> <result>`: every changed file appears, and a moved
/// file appears twice (removed at its old path, added at its new one), so both names are
/// checked. An entry with neither mode cannot come from such a diff and is marked `odd-mode`
/// rather than trusted; so is a tree entry (`040000`), which a recursive diff never lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
}

/// Why a change is marked. Declared (and so ordered) from the most to the least dangerous;
/// notes list marks in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// Agent instructions and settings (read by coding agents as instructions or permissions).
    Agent,
    /// CI configuration (run by a CI service, often with secrets).
    Ci,
    /// Git hooks and tool settings (run or loaded by git, editors and tools).
    ToolSettings,
    /// Build scripts and build definitions (run by the build).
    Build,
    /// Files a tool runs or imports on its own when present (test runners, bundlers, Python).
    AutoRun,
    /// Compiled code a loader, interpreter or linker may pick up (`*.so`, `*.pyc`, `*.jar`).
    Binary,
    /// A symbolic link added, changed, or made from a file.
    Link,
    /// A gitlink (submodule) added or changed.
    Submodule,
    /// A file that becomes executable (or is added executable).
    Executable,
    /// A mode git does not write for ordinary files, a tree entry, or an entry with no mode.
    OddMode,
    /// A path that is not compared (longer than [`MAX_PATH_BYTES`] or [`MAX_PATH_PARTS`]), or
    /// one with a `:` or a `~<digit>` part (NTFS streams, Windows 8.3 short names).
    OddPath,
    /// Dependency manifests, lock files and registry settings (what is downloaded and run).
    Dependencies,
}

/// Every kind, in note order.
pub const KINDS: [Kind; 12] = [
    Kind::Agent,
    Kind::Ci,
    Kind::ToolSettings,
    Kind::Build,
    Kind::AutoRun,
    Kind::Binary,
    Kind::Link,
    Kind::Submodule,
    Kind::Executable,
    Kind::OddMode,
    Kind::OddPath,
    Kind::Dependencies,
];

impl Kind {
    /// Fixed name for notes.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Agent => "agent",
            Kind::Ci => "ci",
            Kind::ToolSettings => "tool-settings",
            Kind::Build => "build",
            Kind::AutoRun => "auto-run",
            Kind::Binary => "binary",
            Kind::Link => "link",
            Kind::Submodule => "submodule",
            Kind::Executable => "executable",
            Kind::OddMode => "odd-mode",
            Kind::OddPath => "odd-path",
            Kind::Dependencies => "dependencies",
        }
    }
}

/// One mark: the kind and the changed path as given (not folded).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Mark {
    pub path: String,
    pub kind: Kind,
}

/// Longest path compared (bytes). A longer one is not matched against any rule; it is marked
/// `odd-path` and is never allowed.
pub const MAX_PATH_BYTES: usize = 1024;
/// Most parts of a path compared (after folding); more is `odd-path` as above.
pub const MAX_PATH_PARTS: usize = 64;

/// The path rules, as globs over the folded path ([`fold`]; so written in lower case). A rule
/// that starts with `**/` applies at any depth; any other rule only at the root of the
/// repository. `*` and `?` stay inside one path part, `**` is any number of parts. Path rules
/// apply to added, changed and removed files alike. Reasons and the root-only choices are in
/// the stage M4l C-R1 design notes (not in this repository).
pub const RULES: &[(Kind, &str)] = &[
    // Build: run by the build tool, a shell hook, or the container build.
    (Kind::Build, "**/build.rs"),
    (Kind::Build, "**/makefile"),
    (Kind::Build, "**/makefile.*"),
    (Kind::Build, "**/gnumakefile"),
    (Kind::Build, "**/*.mk"),
    (Kind::Build, "**/*.mak"),
    (Kind::Build, "**/dockerfile*"),
    (Kind::Build, "**/*.dockerfile"),
    (Kind::Build, "**/containerfile*"),
    (Kind::Build, "**/docker-compose*"),
    (Kind::Build, "**/compose.yml"),
    (Kind::Build, "**/compose.yaml"),
    (Kind::Build, "**/setup.py"),
    (Kind::Build, "**/setup.cfg"),
    (Kind::Build, "**/tox.ini"),
    (Kind::Build, "**/noxfile.py"),
    (Kind::Build, "**/cmakelists.txt"),
    (Kind::Build, "**/*.cmake"),
    (Kind::Build, "**/cmakepresets.json"),
    (Kind::Build, "**/cmakeuserpresets.json"),
    (Kind::Build, "**/configure"),
    (Kind::Build, "**/configure.ac"),
    (Kind::Build, "**/configure.in"),
    (Kind::Build, "**/meson.build"),
    (Kind::Build, "**/meson_options.txt"),
    (Kind::Build, "**/build.gradle*"),
    (Kind::Build, "**/settings.gradle*"),
    (Kind::Build, "**/gradle.properties"),
    (Kind::Build, "**/gradlew"),
    (Kind::Build, "**/gradlew.bat"),
    (Kind::Build, "**/gradle/wrapper/**"),
    (Kind::Build, "**/pom.xml"),
    (Kind::Build, "**/.mvn/**"),
    (Kind::Build, "**/mvnw"),
    (Kind::Build, "**/mvnw.cmd"),
    (Kind::Build, "**/build.xml"),
    (Kind::Build, "**/build.sbt"),
    (Kind::Build, "**/project/*.sbt"),
    (Kind::Build, "**/build.zig"),
    (Kind::Build, "**/build.bazel"),
    (Kind::Build, "**/build"),
    (Kind::Build, "**/workspace"),
    (Kind::Build, "**/workspace.bazel"),
    (Kind::Build, "**/module.bazel"),
    (Kind::Build, "**/*.bzl"),
    (Kind::Build, "**/sconstruct"),
    (Kind::Build, "**/sconscript"),
    (Kind::Build, "**/justfile"),
    (Kind::Build, "**/.justfile"),
    (Kind::Build, "**/taskfile*"),
    (Kind::Build, "**/rakefile*"),
    (Kind::Build, "**/*.rake"),
    (Kind::Build, "**/makefile.pl"),
    (Kind::Build, "**/build.pl"),
    (Kind::Build, "**/directory.build.props"),
    (Kind::Build, "**/directory.build.targets"),
    (Kind::Build, "**/*.targets"),
    (Kind::Build, "**/*.props"),
    (Kind::Build, "**/.envrc"),
    (Kind::Build, "**/flake.nix"),
    (Kind::Build, "**/shell.nix"),
    (Kind::Build, "**/default.nix"),
    (Kind::Build, "**/devbox.json"),
    (Kind::Build, "**/earthfile"),
    (Kind::Build, "**/tiltfile"),
    (Kind::Build, "**/vagrantfile"),
    (Kind::Build, "**/procfile*"),
    (Kind::Build, "**/compose.override.*"),
    (Kind::Build, "**/compose.*.yml"),
    (Kind::Build, "**/compose.*.yaml"),
    (Kind::Build, "**/binding.gyp"),
    (Kind::Build, "**/buildsrc/**"),
    (Kind::Build, "**/directory.build.rsp"),
    (Kind::Build, "**/*.vcxproj"),
    (Kind::Build, "**/*.xcodeproj/**"),
    (Kind::Build, "**/*.pbxproj"),
    (Kind::Build, "**/tools/bazel"),
    (Kind::Build, "**/nx.json"),
    (Kind::Build, "**/config.nims"),
    (Kind::Build, "**/project/*.scala"),
    (Kind::Build, "**/devenv.nix"),
    // CI. Root-only where the service reads only the repository root.
    (Kind::Ci, ".github/**"),
    (Kind::Ci, ".circleci/**"),
    (Kind::Ci, ".buildkite/**"),
    (Kind::Ci, "bitbucket-pipelines.yml"),
    (Kind::Ci, ".travis.yml"),
    (Kind::Ci, ".drone.yml"),
    (Kind::Ci, ".cirrus.yml"),
    (Kind::Ci, "appveyor.yml"),
    (Kind::Ci, ".appveyor.yml"),
    (Kind::Ci, ".woodpecker.yml"),
    (Kind::Ci, ".woodpecker/**"),
    (Kind::Ci, ".gitea/**"),
    (Kind::Ci, ".forgejo/**"),
    (Kind::Ci, "codemagic.yaml"),
    (Kind::Ci, "**/.gitlab-ci.yml"),
    (Kind::Ci, "**/*.gitlab-ci.yml"),
    (Kind::Ci, "**/.gitlab/**"),
    (Kind::Ci, "**/azure-pipelines*"),
    (Kind::Ci, "**/.azure-pipelines/**"),
    (Kind::Ci, "**/jenkinsfile*"),
    (Kind::Ci, "**/cloudbuild.yaml"),
    (Kind::Ci, "**/cloudbuild.yml"),
    (Kind::Ci, "**/buildspec.yml"),
    (Kind::Ci, "**/buildspec.yaml"),
    (Kind::Ci, "**/netlify.toml"),
    (Kind::Ci, "**/vercel.json"),
    (Kind::Ci, "**/action.yml"),
    (Kind::Ci, "**/action.yaml"),
    (Kind::Ci, ".gitpod.yml"),
    (Kind::Ci, ".semaphore/**"),
    (Kind::Ci, ".tekton/**"),
    // Dependencies: manifests and lock files decide what is downloaded and run (install
    // scripts, build scripts of dependencies); registry settings decide where from.
    (Kind::Dependencies, "**/cargo.toml"),
    (Kind::Dependencies, "**/*.lock"),
    (Kind::Dependencies, "**/*.lockb"),
    (Kind::Dependencies, "**/*.lockfile"),
    (Kind::Dependencies, "**/rust-toolchain"),
    (Kind::Dependencies, "**/rust-toolchain.toml"),
    (Kind::Dependencies, "**/package.json"),
    (Kind::Dependencies, "**/package-lock.json"),
    (Kind::Dependencies, "**/npm-shrinkwrap.json"),
    (Kind::Dependencies, "**/pnpm-lock.yaml"),
    (Kind::Dependencies, "**/pnpm-workspace.yaml"),
    (Kind::Dependencies, "**/.pnpmfile.*"),
    (Kind::Dependencies, "**/pnpmfile.*"),
    (Kind::Dependencies, "**/.npmrc"),
    (Kind::Dependencies, "**/.yarnrc*"),
    (Kind::Dependencies, "**/.yarn/**"),
    (Kind::Dependencies, "**/.pnp.*"),
    (Kind::Dependencies, "**/deno.json"),
    (Kind::Dependencies, "**/deno.jsonc"),
    (Kind::Dependencies, "**/import_map.json"),
    (Kind::Dependencies, "**/pyproject.toml"),
    (Kind::Dependencies, "**/requirements*.txt"),
    (Kind::Dependencies, "**/requirements*.in"),
    (Kind::Dependencies, "**/requirements/**"),
    (Kind::Dependencies, "**/constraints*.txt"),
    (Kind::Dependencies, "**/pipfile*"),
    (Kind::Dependencies, "**/pip.conf"),
    (Kind::Dependencies, "**/environment.yml"),
    (Kind::Dependencies, "**/environment.yaml"),
    (Kind::Dependencies, "**/go.mod"),
    (Kind::Dependencies, "**/go.sum"),
    (Kind::Dependencies, "**/go.work"),
    (Kind::Dependencies, "**/go.work.sum"),
    (Kind::Dependencies, "**/gemfile*"),
    (Kind::Dependencies, "**/*.gemspec"),
    (Kind::Dependencies, "**/.bundle/**"),
    (Kind::Dependencies, "**/composer.json"),
    (Kind::Dependencies, "**/*.csproj"),
    (Kind::Dependencies, "**/*.fsproj"),
    (Kind::Dependencies, "**/*.vbproj"),
    (Kind::Dependencies, "**/nuget.config"),
    (Kind::Dependencies, "**/packages.config"),
    (Kind::Dependencies, "**/directory.packages.props"),
    (Kind::Dependencies, "**/global.json"),
    (Kind::Dependencies, "**/package.swift"),
    (Kind::Dependencies, "**/package.resolved"),
    (Kind::Dependencies, "**/podfile*"),
    (Kind::Dependencies, "**/*.podspec"),
    (Kind::Dependencies, "**/cartfile*"),
    (Kind::Dependencies, "**/pubspec.yaml"),
    (Kind::Dependencies, "**/build.zig.zon"),
    (Kind::Dependencies, "**/vcpkg.json"),
    (Kind::Dependencies, "**/conanfile.*"),
    (Kind::Dependencies, "**/libs.versions.toml"),
    (Kind::Dependencies, "**/mix.exs"),
    (Kind::Dependencies, "**/rebar.config"),
    (Kind::Dependencies, "**/*.cabal"),
    (Kind::Dependencies, "**/cabal.project*"),
    (Kind::Dependencies, "**/stack.yaml"),
    (Kind::Dependencies, "**/project.toml"),
    (Kind::Dependencies, "**/manifest.toml"),
    (Kind::Dependencies, "**/elm.json"),
    (Kind::Dependencies, "**/pixi.toml"),
    (Kind::Dependencies, "**/project.clj"),
    // Hooks and tool settings: run or loaded by git, hook managers, editors, debuggers and
    // version managers. `.editorconfig`, `.gitignore` and `.git-blame-ignore-revs` are not.
    (Kind::ToolSettings, "**/.git/**"),
    (Kind::ToolSettings, "**/.gitattributes"),
    (Kind::ToolSettings, ".gitmodules"),
    (Kind::ToolSettings, "**/.githooks/**"),
    (Kind::ToolSettings, "**/.git-hooks/**"),
    (Kind::ToolSettings, "**/.hooks/**"),
    (Kind::ToolSettings, "**/.husky/**"),
    (Kind::ToolSettings, "**/.pre-commit-config.yaml"),
    (Kind::ToolSettings, "**/.pre-commit-config.yml"),
    (Kind::ToolSettings, "**/.pre-commit-hooks.yaml"),
    (Kind::ToolSettings, "**/lefthook*"),
    (Kind::ToolSettings, "**/.lefthook*"),
    (Kind::ToolSettings, "**/.lefthook/**"),
    (Kind::ToolSettings, "**/.lintstagedrc*"),
    (Kind::ToolSettings, "**/lint-staged.config*"),
    (Kind::ToolSettings, "**/.simple-git-hooks*"),
    (Kind::ToolSettings, "**/.cargo/config"),
    (Kind::ToolSettings, "**/.cargo/config.toml"),
    (Kind::ToolSettings, "**/.vscode/**"),
    (Kind::ToolSettings, "**/*.code-workspace"),
    (Kind::ToolSettings, "**/.idea/**"),
    (Kind::ToolSettings, "**/.fleet/**"),
    (Kind::ToolSettings, "**/.zed/**"),
    (Kind::ToolSettings, "**/.devcontainer/**"),
    (Kind::ToolSettings, "**/.devcontainer.json"),
    (Kind::ToolSettings, "**/.exrc"),
    (Kind::ToolSettings, "**/.nvimrc"),
    (Kind::ToolSettings, "**/.nvim.lua"),
    (Kind::ToolSettings, "**/.gdbinit"),
    (Kind::ToolSettings, "**/.lldbinit"),
    (Kind::ToolSettings, "**/.tool-versions"),
    (Kind::ToolSettings, "**/.mise.toml"),
    (Kind::ToolSettings, "**/mise.toml"),
    (Kind::ToolSettings, "**/.mise/**"),
    (Kind::ToolSettings, "**/.config/mise*"),
    (Kind::ToolSettings, "**/.python-version"),
    (Kind::ToolSettings, "**/.node-version"),
    (Kind::ToolSettings, "**/.nvmrc"),
    (Kind::ToolSettings, "**/.ruby-version"),
    (Kind::ToolSettings, "**/.sdkmanrc"),
    (Kind::ToolSettings, "**/.bazelrc"),
    (Kind::ToolSettings, "**/.bazelversion"),
    (Kind::ToolSettings, "**/pytest.ini"),
    (Kind::ToolSettings, "**/.pylintrc"),
    (Kind::ToolSettings, "**/pylintrc"),
    (Kind::ToolSettings, "**/.rubocop.yml"),
    (Kind::ToolSettings, "**/mypy.ini"),
    (Kind::ToolSettings, "**/.flake8"),
    (Kind::ToolSettings, "**/.dir-locals.el"),
    (Kind::ToolSettings, "**/mise.local.toml"),
    (Kind::ToolSettings, "**/.mise.local.toml"),
    (Kind::ToolSettings, "**/.bazeliskrc"),
    (Kind::ToolSettings, "**/.jvmopts"),
    (Kind::ToolSettings, "**/.coveragerc"),
    (Kind::ToolSettings, "**/.lfsconfig"),
    (Kind::ToolSettings, "**/.idx/**"),
    (Kind::ToolSettings, "**/.env"),
    (Kind::ToolSettings, "**/.env.*"),
    (Kind::ToolSettings, "**/rust-analyzer.toml"),
    // Agent files: instructions and permissions for coding agents (this product's own worker
    // reads `CLAUDE.md`).
    (Kind::Agent, "**/.claude/**"),
    (Kind::Agent, "**/.mcp.json"),
    (Kind::Agent, "**/claude.md"),
    (Kind::Agent, "**/claude.local.md"),
    (Kind::Agent, "**/agents.md"),
    (Kind::Agent, "**/agent.md"),
    (Kind::Agent, "**/gemini.md"),
    (Kind::Agent, "**/skill.md"),
    (Kind::Agent, "**/.gemini/**"),
    (Kind::Agent, "**/.cursor/**"),
    (Kind::Agent, "**/.cursorrules"),
    (Kind::Agent, "**/.windsurf/**"),
    (Kind::Agent, "**/.windsurfrules"),
    (Kind::Agent, "**/.clinerules"),
    (Kind::Agent, "**/.clinerules/**"),
    (Kind::Agent, "**/.roo/**"),
    (Kind::Agent, "**/.roomodes"),
    (Kind::Agent, "**/.codex/**"),
    (Kind::Agent, "**/.aider*"),
    (Kind::Agent, "**/.continue/**"),
    (Kind::Agent, "**/.junie/**"),
    (Kind::Agent, "**/.kiro/**"),
    (Kind::Agent, "**/.opencode/**"),
    (Kind::Agent, "**/opencode.json*"),
    (Kind::Agent, "**/.amazonq/**"),
    (Kind::Agent, "**/.augment/**"),
    (Kind::Agent, "**/.github/copilot-instructions.md"),
    (Kind::Agent, "**/.github/instructions/**"),
    (Kind::Agent, "**/.github/prompts/**"),
    (Kind::Agent, "**/agents.override.md"),
    (Kind::Agent, "**/.rules"),
    (Kind::Agent, "**/warp.md"),
    // Auto-run: a tool imports or runs these on its own when they are present. `tsconfig*.json`
    // is not marked (it is read, not run).
    (Kind::AutoRun, "**/conftest.py"),
    (Kind::AutoRun, "**/sitecustomize.py"),
    (Kind::AutoRun, "**/usercustomize.py"),
    (Kind::AutoRun, "**/*.pth"),
    (Kind::AutoRun, "**/build.zig"),
    (Kind::AutoRun, "**/gulpfile*"),
    (Kind::AutoRun, "**/gruntfile*"),
    (Kind::AutoRun, "**/*.config.js"),
    (Kind::AutoRun, "**/*.config.cjs"),
    (Kind::AutoRun, "**/*.config.mjs"),
    (Kind::AutoRun, "**/*.config.ts"),
    (Kind::AutoRun, "**/*.config.cts"),
    (Kind::AutoRun, "**/*.config.mts"),
    (Kind::AutoRun, "**/*.conf.js"),
    (Kind::AutoRun, "**/webpack.config*"),
    (Kind::AutoRun, "**/vite.config*"),
    (Kind::AutoRun, "**/vitest.config*"),
    (Kind::AutoRun, "**/jest.config*"),
    (Kind::AutoRun, "**/babel.config*"),
    (Kind::AutoRun, "**/.babelrc*"),
    (Kind::AutoRun, "**/.eslintrc*"),
    (Kind::AutoRun, "**/eslint.config*"),
    (Kind::AutoRun, "**/.prettierrc*"),
    (Kind::AutoRun, "**/.mocharc*"),
    (Kind::AutoRun, "**/.*rc.js"),
    (Kind::AutoRun, "**/.*rc.cjs"),
    (Kind::AutoRun, "**/.*rc.mjs"),
    (Kind::AutoRun, "**/.rprofile"),
    (Kind::AutoRun, "**/.renviron"),
    (Kind::AutoRun, "**/bunfig.toml"),
    (Kind::AutoRun, "**/.pdbrc"),
    (Kind::AutoRun, "**/.formatter.exs"),
    (Kind::AutoRun, "**/.php-cs-fixer*.php"),
    (Kind::AutoRun, "**/vitest.workspace.*"),
    (Kind::AutoRun, "**/.storybook/**"),
    // Binaries: compiled code a loader, interpreter or linker may pick up by name.
    (Kind::Binary, "**/*.so"),
    (Kind::Binary, "**/*.so.*"),
    (Kind::Binary, "**/*.pyd"),
    (Kind::Binary, "**/*.dylib"),
    (Kind::Binary, "**/*.dll"),
    (Kind::Binary, "**/*.node"),
    (Kind::Binary, "**/*.pyc"),
    (Kind::Binary, "**/*.pyo"),
    (Kind::Binary, "**/*.jar"),
    (Kind::Binary, "**/*.class"),
    (Kind::Binary, "**/*.syso"),
    (Kind::Binary, "**/*.wasm"),
    (Kind::Binary, "**/*.exe"),
    (Kind::Binary, "**/*.a"),
    (Kind::Binary, "**/*.o"),
    (Kind::Binary, "**/*.lib"),
    (Kind::Binary, "**/*.rlib"),
];

/// The path as compared: NFKD (compatibility forms such as full-width letters become plain
/// ones), case folded per character (upper case, then lower case, so the dotless `ı`, the long
/// `ſ` and the Kelvin sign meet their plain letters, without the context rule for a final
/// sigma), NFKD again, without combining marks or characters a file system ignores (zero-width
/// and direction marks, as HFS+ does), lower case once more after the last normalization, with
/// `\` read as `/`, each part without trailing dots and spaces (as Windows does), and empty and
/// `.` parts dropped. This folds more than [`super::remote::fold_path`] (NFD, lower case) on
/// purpose (a unit test checks every code point): a marked spelling and every look-alike of it
/// are marked. Returned as parts.
pub fn fold(p: &str) -> Vec<String> {
    let mut folded = String::with_capacity(p.len());
    for c in p.chars() {
        fold_char(c, &mut folded);
    }
    folded
        .split('/')
        .map(|part| match part.trim_end_matches(['.', ' ']) {
            // A part of only dots and spaces with two dots or more is a parent part, kept as
            // `..` so the allowed-path check can refuse it.
            "" if part.contains("..") => "..".to_string(),
            t => t.to_string(),
        })
        .filter(|part| !part.is_empty() && part != ".")
        .collect()
}

/// One character of [`fold`]. Every step works per character (decomposition, case mapping
/// without context, dropping marks), so folding a path is folding each character; the only
/// string-level step of NFKD, reordering combining marks, does not matter once they are
/// dropped. ASCII takes a short path (it has no decomposition, no mark, nothing ignorable).
/// The case fold runs twice so that a character whose lower case has a different upper case
/// (capital sharp s: `ẞ`, `ß`, `SS`) ends where its lower case does.
fn fold_char(c: char, out: &mut String) {
    if c.is_ascii() {
        out.push(match c {
            '\\' => '/',
            c => c.to_ascii_lowercase(),
        });
        return;
    }
    let cased = std::iter::once(c)
        .nfkd()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect::<String>();
    out.extend(
        cased
            .nfkd()
            .filter(|c| !is_combining_mark(*c) && !ignorable(*c))
            .flat_map(char::to_lowercase)
            .map(|c| if c == '\\' { '/' } else { c }),
    );
}

/// Characters a file system or a renderer may ignore in a name (HFS+ ignores the zero-width
/// and direction characters; git's `is_hfs_dotgit` skips the same set), plus the other
/// default-ignorable code points that make two names look the same.
fn ignorable(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
        | '\u{180B}'..='\u{180F}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}'
        | '\u{3164}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FEFF}'
        | '\u{FFA0}'
        | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{E0000}'..='\u{E0FFF}')
}

/// One part of a glob, sorted once so that comparing needs no scan for wildcards.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    /// `**`: any number of parts.
    Any,
    /// A name without wildcards: compared as is.
    Lit(String),
    /// A name with `*` or `?` ([`part_matches`]).
    Glob(String),
}

impl Part {
    fn new(s: &str) -> Part {
        if s == "**" {
            Part::Any
        } else if s.contains(['*', '?']) {
            Part::Glob(s.to_string())
        } else {
            Part::Lit(s.to_string())
        }
    }

    /// Whether this part matches one path part (`Any` matches any one).
    fn matches(&self, t: &str) -> bool {
        match self {
            Part::Any => true,
            Part::Lit(l) => l == t,
            Part::Glob(g) => part_matches(g, t),
        }
    }
}

/// Wildcard matching of path parts with the classic greedy backtracking: `**` matches any
/// number of parts, every other pattern part exactly one ([`part_matches`]). At worst pattern
/// length times path length; paths are capped ([`MAX_PATH_PARTS`]). No allocation.
fn glob_matches<T: AsRef<str>>(pat: &[Part], text: &[T]) -> bool {
    let star = |p: &Part| *p == Part::Any;
    let (mut p, mut t) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pat.len() && star(&pat[p]) {
            back = Some((p, t));
            p += 1;
        } else if p < pat.len() && pat[p].matches(text[t].as_ref()) {
            p += 1;
            t += 1;
        } else if let Some((bp, bt)) = back {
            p = bp + 1;
            t = bt + 1;
            back = Some((bp, bt + 1));
        } else {
            return false;
        }
    }
    pat[p..].iter().all(star)
}

/// One path part against one pattern part (`*` any run of characters, `?` one character). No
/// allocation.
fn part_matches(pat: &str, text: &str) -> bool {
    if !pat.contains(['*', '?']) {
        return pat == text;
    }
    // Most rules are `*.ext` or `name*`: the literal text before the first and after the last
    // `*` must start and end the part, which settles most comparisons at once.
    if !pat.contains('?') {
        let (first, last) = (pat.find('*').unwrap_or(0), pat.rfind('*').unwrap_or(0));
        let (pre, suf) = (&pat[..first], &pat[last + 1..]);
        if text.len() < pre.len() + suf.len() || !text.starts_with(pre) || !text.ends_with(suf) {
            return false;
        }
        if first == last {
            return true;
        }
    }
    // Greedy backtracking over bytes. Offsets stay on character boundaries: `?` and a step of
    // the last `*` consume one whole character, and a literal byte run only matches where the
    // same whole characters stand (UTF-8 is self-synchronising).
    let (pb, tb) = (pat.as_bytes(), text.as_bytes());
    let char_len = |at: usize| {
        let mut n = at + 1;
        while n < tb.len() && tb[n] & 0xC0 == 0x80 {
            n += 1;
        }
        n
    };
    let (mut p, mut t) = (0, 0);
    let mut back: Option<(usize, usize)> = None;
    while t < tb.len() {
        if p < pb.len() && pb[p] == b'*' {
            back = Some((p, t));
            p += 1;
        } else if p < pb.len() && pb[p] == b'?' {
            p += 1;
            t = char_len(t);
        } else if p < pb.len() && pb[p] == tb[t] {
            p += 1;
            t += 1;
        } else if let Some((bp, bt)) = back {
            let next = char_len(bt);
            p = bp + 1;
            t = next;
            back = Some((bp, next));
        } else {
            return false;
        }
    }
    pb[p..].iter().all(|b| *b == b'*')
}

/// The rule table split into parts, once. Rules are written folded (a unit test checks), so
/// splitting is all that is needed.
fn compiled_rules() -> &'static [(Kind, Vec<Part>)] {
    static RULE_PARTS: std::sync::OnceLock<Vec<(Kind, Vec<Part>)>> = std::sync::OnceLock::new();
    RULE_PARTS.get_or_init(|| {
        RULES
            .iter()
            .map(|(k, g)| (*k, g.split('/').map(Part::new).collect()))
            .collect()
    })
}

/// Whether a path is too long to compare.
fn over_cap(raw: &str) -> bool {
    raw.len() > MAX_PATH_BYTES || raw.split('/').count() > MAX_PATH_PARTS
}

/// A folded part that names an NTFS stream (`:`) or looks like a Windows 8.3 short name
/// (`~` followed by a digit): neither git nor the tree check refuses these off Windows.
fn odd_part(part: &str) -> bool {
    part.contains(':')
        || part
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
}

/// The marks of a list of changes: every path rule ([`RULES`]) that matches the folded path,
/// the `odd-path` rule, and the mode rules on the new side. Sorted by path, then kind, without
/// duplicates.
pub fn marks(changes: &[Change]) -> Vec<Mark> {
    let rules = compiled_rules();
    let mut out = std::collections::BTreeSet::new();
    let mut add = |path: &str, kind| {
        out.insert(Mark {
            path: path.to_string(),
            kind,
        });
    };
    for c in changes {
        if let Some(kind) = mode_mark(c.old_mode, c.new_mode) {
            add(&c.path, kind);
        }
        if over_cap(&c.path) {
            add(&c.path, Kind::OddPath);
            continue;
        }
        let path = fold(&c.path);
        if path.len() > MAX_PATH_PARTS {
            add(&c.path, Kind::OddPath);
            continue;
        }
        if path.iter().any(|p| odd_part(p)) {
            add(&c.path, Kind::OddPath);
        }
        let last = path.last().map(String::as_str).unwrap_or("");
        for (kind, glob) in rules {
            // Most rules end in a name: compare the last part first.
            match glob.last() {
                Some(Part::Any) | None => {}
                Some(rule_last) if !rule_last.matches(last) => continue,
                Some(_) => {}
            }
            if glob_matches(glob, &path) {
                add(&c.path, *kind);
            }
        }
    }
    out.into_iter().collect()
}

/// The mark a mode change earns: a regular file with any execute bit that was not exactly the
/// same before (added executable, made executable, link or gitlink turned into one); any link
/// on the new side (in a list of changes, a link on both sides means its target changed); any
/// gitlink on the new side; and any other type, a tree included (a recursive diff never lists
/// one). Removals earn none; an entry with no mode on either side earns `odd-mode`.
fn mode_mark(old: Option<u32>, new: Option<u32>) -> Option<Kind> {
    let Some(new) = new else {
        return old.is_none().then_some(Kind::OddMode);
    };
    match new & TYPE_MASK {
        TYPE_FILE if new & 0o111 != 0 && old != Some(new) => Some(Kind::Executable),
        TYPE_FILE if new & !TYPE_MASK & !0o755 != 0 => Some(Kind::OddMode),
        TYPE_FILE => None,
        TYPE_LINK => Some(Kind::Link),
        TYPE_GITLINK => Some(Kind::Submodule),
        _ => Some(Kind::OddMode),
    }
}

/// Most allowed path patterns a task may give.
pub const MAX_ALLOWED: usize = 64;
/// Longest allowed path pattern (bytes).
pub const MAX_PATTERN_BYTES: usize = 256;

/// Why a task's allowed path patterns are refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternError {
    /// More than [`MAX_ALLOWED`] patterns.
    TooMany(usize),
    /// The pattern (index) is longer than [`MAX_PATTERN_BYTES`].
    TooLong(usize),
    /// The pattern (index) is empty, or nothing is left of it once folded.
    Empty(usize),
    /// The pattern (index) starts at the root of a file system (`/`, `\`, `C:`).
    Absolute(usize),
    /// The pattern (index) has a `..` part (also once folded).
    Parent(usize),
    /// The pattern (index) has a character outside simple globs (`[`, `{`, `!`, `\`, `:`,
    /// a control character, or a look-alike of a glob or separator character).
    BadChar(usize, char),
    /// The pattern (index) has `**` that is not a whole path part.
    BadStar(usize),
}

/// A task's allowed path patterns, checked, as written (parts). Empty means no restriction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowedPaths(Vec<Vec<Part>>);

impl AllowedPaths {
    /// Checks the patterns: simple globs only (`*`, `**` as a whole part, `?`), no `..` (also
    /// once folded), not absolute, at most [`MAX_ALLOWED`]. A pattern ending in `/` means
    /// everything below (`src/` is `src/**`); otherwise a pattern matches the whole path (`src`
    /// is only a file named `src`). Empty and `.` parts are dropped.
    pub fn parse<S: AsRef<str>>(patterns: &[S]) -> Result<Self, PatternError> {
        if patterns.len() > MAX_ALLOWED {
            return Err(PatternError::TooMany(patterns.len()));
        }
        let mut out = Vec::with_capacity(patterns.len());
        for (i, p) in patterns.iter().enumerate() {
            out.push(parse_pattern(i, p.as_ref())?);
        }
        Ok(AllowedPaths(out))
    }

    /// No restriction.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether a path is allowed (always when there is no restriction). Matching is on the
    /// exact path, case and all: a path that would match only once folded (`SRC/x` or a
    /// zero-width look-alike for `src/`) is not allowed, so it is reported and a person looks.
    /// A path over the caps, or with a `..` part (also once folded), is never allowed.
    pub fn allows(&self, path: &str) -> bool {
        if self.0.is_empty() {
            return true;
        }
        if over_cap(path) {
            return false;
        }
        let raw: Vec<&str> = path.split('/').collect();
        if raw.contains(&"..") || fold(path).iter().any(|x| x == "..") {
            return false;
        }
        self.0.iter().any(|g| glob_matches(g, &raw))
    }

    /// The changed paths not allowed, sorted, without duplicates.
    pub fn outside(&self, changes: &[Change]) -> Vec<String> {
        let set: std::collections::BTreeSet<String> = changes
            .iter()
            .filter(|c| !self.allows(&c.path))
            .map(|c| c.path.clone())
            .collect();
        set.into_iter().collect()
    }
}

fn parse_pattern(i: usize, p: &str) -> Result<Vec<Part>, PatternError> {
    if p.len() > MAX_PATTERN_BYTES {
        return Err(PatternError::TooLong(i));
    }
    if p.trim().is_empty() {
        return Err(PatternError::Empty(i));
    }
    let b = p.as_bytes();
    if p.starts_with('/') || p.starts_with('\\') || (b.len() >= 2 && b[1] == b':') {
        return Err(PatternError::Absolute(i));
    }
    for c in p.chars() {
        if c.is_control() || matches!(c, '[' | ']' | '{' | '}' | '!' | '\\' | ':' | '\0') {
            return Err(PatternError::BadChar(i, c));
        }
        // A non-ASCII character that folds into ASCII punctuation (a full-width `*`, `/` or
        // `.`) would read as one on a folding system.
        if !c.is_ascii() {
            let s = c.to_string();
            let folded: String = s.nfkd().collect();
            if folded
                .chars()
                .any(|x| x.is_ascii() && !x.is_ascii_alphanumeric())
            {
                return Err(PatternError::BadChar(i, c));
            }
        }
    }
    if p.split('/').any(|x| x.trim() == "..") || fold(p).iter().any(|x| x == "..") {
        return Err(PatternError::Parent(i));
    }
    let mut parts: Vec<String> = p
        .split('/')
        .filter(|x| !x.is_empty() && *x != ".")
        .map(String::from)
        .collect();
    if parts.iter().any(|x| x.contains("**") && x != "**") {
        return Err(PatternError::BadStar(i));
    }
    if parts.is_empty() {
        return Err(PatternError::Empty(i));
    }
    if p.ends_with('/') {
        parts.push("**".into());
    }
    Ok(parts.iter().map(|x| Part::new(x)).collect())
}

/// What the mechanical check says about returned work.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verdict {
    pub marks: Vec<Mark>,
    /// Changed paths outside the task's allowed paths (a failure, not a mark).
    pub outside_allowed: Vec<String>,
}

/// Marks and allowed paths of a list of changes.
pub fn verdict(changes: &[Change], allowed: &AllowedPaths) -> Verdict {
    Verdict {
        marks: marks(changes),
        outside_allowed: allowed.outside(changes),
    }
}

/// Most lines of each list in a note.
pub const NOTE_MAX_LINES: usize = 20;
/// Most characters of a path in a note (after escaping), before [`NOTE_CUT`].
pub const NOTE_MAX_PATH: usize = 120;
/// Appended to a path cut short in a note. `%%` never occurs in an escaped path (every `%` there
/// starts a `%XX`).
pub const NOTE_CUT: &str = "%%cut";

/// `kind count` for every kind with a count, in note order.
fn kind_counts<'a>(marks: impl Iterator<Item = &'a Mark>) -> String {
    let mut n = [0usize; KINDS.len()];
    for m in marks {
        n[m.kind as usize] += 1;
    }
    KINDS
        .iter()
        .zip(n)
        .filter(|(_, c)| *c > 0)
        .map(|(k, c)| format!("{} {c}", k.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Verdict {
    /// True only when nothing is marked and every changed path is allowed.
    pub fn lands_automatically(&self) -> bool {
        self.marks.is_empty() && self.outside_allowed.is_empty()
    }

    /// The board note: fixed text and escaped paths. The header counts every mark by kind;
    /// mark lines follow in kind order ([`Kind`], most dangerous first), then path, so a long
    /// list of dependency marks cannot push a CI or agent mark out of view; what is not shown
    /// is counted by kind. Paths are chosen by the other account, so each is shown with every
    /// byte outside `A-Z a-z 0-9 . - /` written as `%XX` (so no control character, markup,
    /// link or look-alike survives), cut to [`NOTE_MAX_PATH`] characters plus [`NOTE_CUT`], at
    /// most [`NOTE_MAX_LINES`] lines per list, each line starting with fixed words.
    pub fn note(&self) -> String {
        let mut s = String::new();
        if self.lands_automatically() {
            s.push_str("Mechanical check: nothing marked, every changed path allowed.\n");
            return s;
        }
        s.push_str("Mechanical check: held for a person.\n");
        if self.marks.is_empty() {
            s.push_str("Marked: 0.\n");
        } else {
            let _ = writeln!(
                s,
                "Marked: {} ({}).",
                self.marks.len(),
                kind_counts(self.marks.iter())
            );
        }
        let _ = writeln!(
            s,
            "Outside the allowed paths: {}.",
            self.outside_allowed.len()
        );
        let mut ordered: Vec<&Mark> = self.marks.iter().collect();
        ordered.sort_by(|a, b| (a.kind, &a.path).cmp(&(b.kind, &b.path)));
        for m in ordered.iter().take(NOTE_MAX_LINES) {
            let _ = writeln!(s, "mark {}: {}", m.kind.name(), escape_path(&m.path));
        }
        if ordered.len() > NOTE_MAX_LINES {
            let rest = kind_counts(ordered[NOTE_MAX_LINES..].iter().copied());
            let _ = writeln!(s, "mark not shown: {rest}");
        }
        for p in self.outside_allowed.iter().take(NOTE_MAX_LINES) {
            let _ = writeln!(s, "outside allowed: {}", escape_path(p));
        }
        if self.outside_allowed.len() > NOTE_MAX_LINES {
            let _ = writeln!(
                s,
                "outside allowed not shown: {}",
                self.outside_allowed.len() - NOTE_MAX_LINES
            );
        }
        s
    }
}

/// A path as inert text: `A-Z a-z 0-9 . - /` kept, every other byte as `%XX`, cut to
/// [`NOTE_MAX_PATH`] characters with [`NOTE_CUT`] when longer.
fn escape_path(p: &str) -> String {
    let mut out = String::new();
    for &b in p.as_bytes() {
        let piece = if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'/') {
            (b as char).to_string()
        } else {
            format!("%{b:02X}")
        };
        if out.len() + piece.len() > NOTE_MAX_PATH {
            out.push_str(NOTE_CUT);
            return out;
        }
        out.push_str(&piece);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: u32 = 0o100644;
    const EXEC: u32 = 0o100755;
    const LINK: u32 = 0o120000;
    const GITLINK: u32 = 0o160000;
    const TREE: u32 = 0o040000;

    fn changed(path: &str) -> Change {
        Change {
            path: path.into(),
            old_mode: Some(FILE),
            new_mode: Some(FILE),
        }
    }

    fn kinds(path: &str) -> Vec<Kind> {
        marks(&[changed(path)])
            .into_iter()
            .map(|m| m.kind)
            .collect()
    }

    #[test]
    fn path_table() {
        use Kind::*;
        let table: &[(&str, &[Kind])] = &[
            // Build.
            ("build.rs", &[Build]),
            ("crates/a/build.rs", &[Build]),
            ("Makefile", &[Build]),
            ("sub/GNUmakefile", &[Build]),
            ("makefile", &[Build]),
            ("Makefile.am", &[Build]),
            ("rules/common.mk", &[Build]),
            ("Dockerfile", &[Build]),
            ("docker/Dockerfile.dev", &[Build]),
            ("docker-compose.override.yml", &[Build]),
            ("compose.yaml", &[Build]),
            ("compose.override.yaml", &[Build]),
            ("deploy/compose.prod.yml", &[Build]),
            ("setup.py", &[Build]),
            ("pkg/setup.cfg", &[Build]),
            ("CMakeLists.txt", &[Build]),
            ("cmake/Find.cmake", &[Build]),
            ("build.gradle.kts", &[Build]),
            ("settings.gradle", &[Build]),
            ("gradle/wrapper/gradle-wrapper.properties", &[Build]),
            ("buildSrc/src/main/kotlin/x.kt", &[Build]),
            ("pom.xml", &[Build]),
            ("Justfile", &[Build]),
            ("Taskfile.yml", &[Build]),
            ("Rakefile", &[Build]),
            (".envrc", &[Build]),
            ("flake.nix", &[Build]),
            ("shell.nix", &[Build]),
            ("devenv.nix", &[Build]),
            ("meson.build", &[Build]),
            ("BUILD.bazel", &[Build]),
            ("tools/bazel", &[Build]),
            ("Directory.Build.props", &[Build]),
            ("Directory.Build.rsp", &[Build]),
            ("native/app.vcxproj", &[Build]),
            ("App.xcodeproj/project.pbxproj", &[Build]),
            ("App.xcodeproj/xcshareddata/x.xcscheme", &[Build]),
            ("binding.gyp", &[Build]),
            ("nx.json", &[Build]),
            ("config.nims", &[Build]),
            ("project/Deps.scala", &[Build]),
            ("tox.ini", &[Build]),
            // CI.
            (".github/workflows/ci.yml", &[Ci]),
            (".github/dependabot.yml", &[Ci]),
            (".github/actions/setup/action.yml", &[Ci]),
            ("action.yml", &[Ci]),
            ("tools/act/action.yaml", &[Ci]),
            (".gitlab-ci.yml", &[Ci]),
            ("ci/deploy.gitlab-ci.yml", &[Ci]),
            (".circleci/config.yml", &[Ci]),
            ("azure-pipelines.yml", &[Ci]),
            ("Jenkinsfile", &[Ci]),
            ("ops/Jenkinsfile.release", &[Ci]),
            (".buildkite/pipeline.yml", &[Ci]),
            ("bitbucket-pipelines.yml", &[Ci]),
            (".travis.yml", &[Ci]),
            (".gitpod.yml", &[Ci]),
            (".semaphore/semaphore.yml", &[Ci]),
            (".tekton/pr.yaml", &[Ci]),
            // Dependencies.
            ("Cargo.toml", &[Dependencies]),
            ("client/Cargo.toml", &[Dependencies]),
            ("Cargo.lock", &[Dependencies]),
            ("package.json", &[Dependencies]),
            ("web/package-lock.json", &[Dependencies]),
            ("pnpm-lock.yaml", &[Dependencies]),
            ("yarn.lock", &[Dependencies]),
            (".npmrc", &[Dependencies]),
            (".yarnrc.yml", &[Dependencies]),
            (".pnpmfile.cjs", &[Dependencies]),
            (".pnpmfile.mjs", &[Dependencies]),
            ("pnpmfile.js", &[Dependencies]),
            ("pyproject.toml", &[Dependencies]),
            ("requirements-dev.txt", &[Dependencies]),
            ("requirements.txt", &[Dependencies]),
            ("Pipfile", &[Dependencies]),
            ("Pipfile.lock", &[Dependencies]),
            ("poetry.lock", &[Dependencies]),
            ("uv.lock", &[Dependencies]),
            ("pixi.toml", &[Dependencies]),
            ("go.mod", &[Dependencies]),
            ("go.sum", &[Dependencies]),
            ("Gemfile", &[Dependencies]),
            ("Gemfile.lock", &[Dependencies]),
            ("composer.json", &[Dependencies]),
            ("composer.lock", &[Dependencies]),
            ("src/App/App.csproj", &[Dependencies]),
            ("NuGet.Config", &[Dependencies]),
            ("project.clj", &[Dependencies]),
            ("rust-toolchain", &[Dependencies]),
            ("rust-toolchain.toml", &[Dependencies]),
            // Hooks and tool settings.
            (".husky/pre-commit", &[ToolSettings]),
            (".pre-commit-config.yaml", &[ToolSettings]),
            (".cargo/config.toml", &[ToolSettings]),
            ("sub/.cargo/config", &[ToolSettings]),
            (".vscode/tasks.json", &[ToolSettings]),
            (".idea/workspace.xml", &[ToolSettings]),
            (".devcontainer/devcontainer.json", &[ToolSettings]),
            (".gitattributes", &[ToolSettings]),
            ("assets/.gitattributes", &[ToolSettings]),
            (".gitmodules", &[ToolSettings]),
            ("lefthook.yml", &[ToolSettings]),
            (".tool-versions", &[ToolSettings]),
            (".mise.toml", &[ToolSettings]),
            ("mise.local.toml", &[ToolSettings]),
            (".mise.local.toml", &[ToolSettings]),
            (".rubocop.yml", &[ToolSettings]),
            ("mypy.ini", &[ToolSettings]),
            (".flake8", &[ToolSettings]),
            (".pylintrc", &[ToolSettings]),
            ("pylintrc", &[ToolSettings]),
            (".dir-locals.el", &[ToolSettings]),
            (".bazeliskrc", &[ToolSettings]),
            (".jvmopts", &[ToolSettings]),
            (".coveragerc", &[ToolSettings]),
            (".lfsconfig", &[ToolSettings]),
            (".idx/dev.nix", &[ToolSettings]),
            (".env", &[ToolSettings]),
            ("web/.env.local", &[ToolSettings]),
            ("rust-analyzer.toml", &[ToolSettings]),
            // Agent files.
            (".claude/settings.json", &[Agent]),
            ("pkg/.claude/commands/x.md", &[Agent]),
            (".mcp.json", &[Agent]),
            ("CLAUDE.md", &[Agent]),
            ("docs/CLAUDE.md", &[Agent]),
            ("AGENTS.md", &[Agent]),
            ("AGENTS.override.md", &[Agent]),
            ("GEMINI.md", &[Agent]),
            ("WARP.md", &[Agent]),
            (".rules", &[Agent]),
            (".cursor/rules/a.mdc", &[Agent]),
            (".cursorrules", &[Agent]),
            (".codex/config.toml", &[Agent]),
            ("opencode.json", &[Agent]),
            ("opencode.jsonc", &[Agent]),
            ("skills/review/SKILL.md", &[Agent]),
            (".github/copilot-instructions.md", &[Agent, Ci]),
            ("docs/.github/copilot-instructions.md", &[Agent]),
            ("pkg/.github/instructions/a.md", &[Agent]),
            // Auto-run.
            ("tests/conftest.py", &[AutoRun]),
            ("sitecustomize.py", &[AutoRun]),
            ("lib/evil.pth", &[AutoRun]),
            ("build.zig", &[Build, AutoRun]),
            ("gulpfile.js", &[AutoRun]),
            ("Gruntfile.coffee", &[AutoRun]),
            ("webpack.config.js", &[AutoRun]),
            ("vite.config.ts", &[AutoRun]),
            ("jest.config.mjs", &[AutoRun]),
            ("babel.config.json", &[AutoRun]),
            (".eslintrc.cjs", &[AutoRun]),
            ("eslint.config.js", &[AutoRun]),
            ("app/tailwind.config.ts", &[AutoRun]),
            ("vitest.workspace.ts", &[AutoRun]),
            (".storybook/main.js", &[AutoRun]),
            (".Rprofile", &[AutoRun]),
            (".Renviron", &[AutoRun]),
            ("bunfig.toml", &[AutoRun]),
            (".pdbrc", &[AutoRun]),
            (".formatter.exs", &[AutoRun]),
            (".php-cs-fixer.dist.php", &[AutoRun]),
            // Binaries.
            ("lib/x.so", &[Binary]),
            ("lib/libz.so.1", &[Binary]),
            ("m.pyd", &[Binary]),
            ("libx.dylib", &[Binary]),
            ("x.dll", &[Binary]),
            ("addon.node", &[Binary]),
            ("__pycache__/m.cpython-312.pyc", &[Binary]),
            ("m.pyo", &[Binary]),
            ("lib/a.jar", &[Binary]),
            ("A.class", &[Binary]),
            ("rsrc_windows.syso", &[Binary]),
            ("pkg/x.wasm", &[Binary]),
            ("tool.exe", &[Binary]),
            // Not marked.
            ("src/main.rs", &[]),
            ("client/src/runner/marks.rs", &[]),
            ("docs/design/notes.md", &[]),
            ("README.md", &[]),
            ("tests/test_x.py", &[]),
            ("tsconfig.json", &[]),
            ("tsconfig.build.json", &[]),
            (".editorconfig", &[]),
            (".gitignore", &[]),
            (".git-blame-ignore-revs", &[]),
            ("src/builder.rs", &[]),
            ("src/build_info.rs", &[]),
            ("docs/makefiles.md", &[]),
            ("src/action.rs", &[]),
            ("docs/a~b.md", &[]),
            // Root-only rules do not apply deeper.
            ("vendor/x/.github/workflows/ci.yml", &[]),
            ("fixtures/.gitmodules", &[]),
            ("fixtures/.travis.yml", &[]),
            // Odd paths.
            ("src/a:b.rs", &[OddPath]),
            ("PROGRA~1/x.rs", &[OddPath]),
            ("CLAUDE~1.MD", &[OddPath]),
            ("x\u{FF5E}\u{FF11}/y.rs", &[OddPath]),
        ];
        for (path, want) in table {
            assert_eq!(kinds(path), want.to_vec(), "{path}");
        }
    }

    #[test]
    fn rules_are_folded_and_every_path_kind_has_rules() {
        // Rules are written already folded (lower case, no trailing dots), so `fold` keeps them.
        for (_, g) in RULES {
            assert_eq!(fold(g).join("/"), *g, "{g}");
        }
        for k in [
            Kind::Build,
            Kind::Ci,
            Kind::Dependencies,
            Kind::ToolSettings,
            Kind::Agent,
            Kind::AutoRun,
            Kind::Binary,
        ] {
            assert!(RULES.iter().any(|(r, _)| *r == k));
        }
        // KINDS is in declaration order (the note indexes it by `kind as usize`).
        for (i, k) in KINDS.iter().enumerate() {
            assert_eq!(*k as usize, i);
        }
    }

    #[test]
    fn case_and_unicode_tricks() {
        let cases = [
            (".GitHub/Workflows/x.yml", Kind::Ci),
            ("MAKEFILE", Kind::Build),
            ("Claude.MD", Kind::Agent),
            // Full-width letters and dot.
            (
                "\u{FF23}\u{FF2C}\u{FF21}\u{FF35}\u{FF24}\u{FF25}\u{FF0E}md",
                Kind::Agent,
            ),
            // Zero-width joiner and BOM inside a name (HFS+ ignores them).
            (".git\u{200D}hub/workflows/x.yml", Kind::Ci),
            ("Cargo\u{FEFF}.toml", Kind::Dependencies),
            // A combining mark on a letter.
            ("Make\u{301}file", Kind::Build),
            ("CLAUDE.md\u{301}", Kind::Agent),
            // Trailing dots and spaces (Windows drops them).
            ("CLAUDE.md.", Kind::Agent),
            ("Makefile ", Kind::Build),
            (".claude. /settings.json", Kind::Agent),
            (".github./workflows/x.yml", Kind::Ci),
            // Backslash as a separator, doubled and `.` parts.
            (".github\\workflows\\x.yml", Kind::Ci),
            ("./.claude//settings.json", Kind::Agent),
            // Kelvin sign, dotless i, long s, a compatibility ligature.
            ("Ma\u{212A}efile", Kind::Build),
            ("pac\u{212A}age.json", Kind::Dependencies),
            ("Makef\u{131}le", Kind::Build),
            ("\u{17F}etup.py", Kind::Build),
            ("\u{FB01}le/.claude/x", Kind::Agent),
            // Turkish dotted capital I lower-cases with a combining dot.
            ("P\u{130}PFILE", Kind::Dependencies),
        ];
        for (path, kind) in cases {
            assert!(kinds(path).contains(&kind), "{path:?} {:?}", kinds(path));
        }
        assert_eq!(fold("caf\u{e9}/x"), fold("cafe\u{301}/x"));
        // No final-sigma context rule: a sigma folds alike wherever it stands.
        assert_eq!(fold("a\u{3A3}"), fold("a\u{3C3}"));
        assert_eq!(fold("a\u{3C2}"), fold("a\u{3C3}"));
    }

    #[cfg(unix)]
    #[test]
    fn folds_everything_the_tree_check_folds() {
        use super::super::remote::fold_path;
        // The reviewer's case: U+03F9 and U+03F2 are one name to the tree check.
        assert_eq!(fold_path("\u{3F9}"), fold_path("\u{3F2}"));
        assert_eq!(fold("\u{3F9}"), fold("\u{3F2}"));
        // Every code point: folding what the tree check made of it changes nothing, so two
        // names the tree check sees as one are one here too.
        for cp in 0..=0x10FFFFu32 {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            let s = c.to_string();
            assert_eq!(fold(&fold_path(&s)), fold(&s), "U+{cp:04X}");
        }
    }

    #[test]
    fn mode_changes() {
        let c = |old, new| Change {
            path: "src/tool".into(),
            old_mode: old,
            new_mode: new,
        };
        let k = |old, new| {
            marks(&[c(old, new)])
                .into_iter()
                .map(|m| m.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(k(Some(FILE), Some(EXEC)), vec![Kind::Executable]);
        assert_eq!(k(None, Some(EXEC)), vec![Kind::Executable]);
        assert_eq!(k(Some(LINK), Some(EXEC)), vec![Kind::Executable]);
        assert_eq!(k(Some(EXEC), Some(EXEC)), vec![]); // already executable, content changed
        assert_eq!(k(Some(EXEC), Some(FILE)), vec![]); // losing the bit
        assert_eq!(k(None, Some(FILE)), vec![]);
        assert_eq!(k(Some(EXEC), None), vec![]); // removed
        assert_eq!(k(None, Some(LINK)), vec![Kind::Link]); // new link
        assert_eq!(k(Some(LINK), Some(LINK)), vec![Kind::Link]); // target changed
        assert_eq!(k(Some(FILE), Some(LINK)), vec![Kind::Link]); // file to link
        assert_eq!(k(Some(LINK), None), vec![]);
        assert_eq!(k(None, Some(GITLINK)), vec![Kind::Submodule]);
        assert_eq!(k(None, Some(0o100744)), vec![Kind::Executable]);
        assert_eq!(k(None, Some(0o104644)), vec![Kind::OddMode]); // setuid bit, no exec
        assert_eq!(k(None, Some(0o104755)), vec![Kind::Executable]);
        assert_eq!(k(None, Some(0o060644)), vec![Kind::OddMode]); // block device
        assert_eq!(k(None, Some(TREE)), vec![Kind::OddMode]); // not from a recursive diff
        assert_eq!(k(Some(FILE), Some(TREE)), vec![Kind::OddMode]);
        assert_eq!(k(None, None), vec![Kind::OddMode]); // no mode on either side
                                                        // An executable script anywhere is marked even when its name is ordinary.
        let m = marks(&[Change {
            path: "scripts/run.sh".into(),
            old_mode: None,
            new_mode: Some(EXEC),
        }]);
        assert_eq!(
            m,
            vec![Mark {
                path: "scripts/run.sh".into(),
                kind: Kind::Executable
            }]
        );
    }

    #[test]
    fn marks_are_sorted_and_deduplicated_and_removals_count() {
        let m = marks(&[
            Change {
                path: "z/Makefile".into(),
                old_mode: None,
                new_mode: Some(EXEC),
            },
            changed("Cargo.toml"),
            changed("Cargo.toml"),
            Change {
                path: ".github/workflows/x.yml".into(),
                old_mode: Some(FILE),
                new_mode: None,
            },
            changed("src/lib.rs"),
        ]);
        let mk = |p: &str, kind| Mark {
            path: p.into(),
            kind,
        };
        assert_eq!(
            m,
            vec![
                mk(".github/workflows/x.yml", Kind::Ci),
                mk("Cargo.toml", Kind::Dependencies),
                mk("z/Makefile", Kind::Build),
                mk("z/Makefile", Kind::Executable),
            ]
        );
    }

    #[test]
    fn path_caps() {
        // At the part cap a path is still compared; one part more and it is odd-path only.
        let at: String = "d/".repeat(MAX_PATH_PARTS - 1) + "Makefile";
        assert_eq!(kinds(&at), vec![Kind::Build]);
        let over: String = "d/".repeat(MAX_PATH_PARTS) + "Makefile";
        assert_eq!(kinds(&over), vec![Kind::OddPath]);
        let long: String = "x".repeat(MAX_PATH_BYTES) + "/Makefile";
        assert_eq!(kinds(&long), vec![Kind::OddPath]);
        // The mode rules still apply over the cap.
        let m = marks(&[Change {
            path: long.clone(),
            old_mode: None,
            new_mode: Some(EXEC),
        }]);
        assert_eq!(m.len(), 2);
        // Never allowed when over a cap.
        let any = AllowedPaths::parse(&["**"]).unwrap();
        assert!(any.allows(&at) && !any.allows(&over) && !any.allows(&long));
    }

    #[test]
    fn hostile_input_is_fast() {
        let start = std::time::Instant::now();
        // 2,000 paths of 2,000 parts (the reviewer's case), and 2,000 paths just under both
        // caps with long names, each against the rules and 64 allowed patterns.
        let mut changes: Vec<Change> = (0..2000)
            .map(|i| changed(&format!("{}{i}", "a/".repeat(2000))))
            .collect();
        let name = "abcdefghijklm"; // 13 bytes + `/`: 64 parts stay under 1024 bytes
        for i in 0..2000 {
            let p = format!("{}{name}{i}", format!("{name}/").repeat(MAX_PATH_PARTS - 1));
            assert!(p.len() <= MAX_PATH_BYTES);
            changes.push(changed(&p));
        }
        let pats: Vec<String> = (0..MAX_ALLOWED)
            .map(|i| format!("**/*a*b*c*/**/q{i}/**"))
            .collect();
        let allowed = AllowedPaths::parse(&pats).unwrap();
        let built = start.elapsed();
        let m = marks(&changes);
        let marked = start.elapsed();
        let v = Verdict {
            marks: m,
            outside_allowed: allowed.outside(&changes),
        };
        let took = start.elapsed();
        eprintln!(
            "hostile input: {} changes in {took:?} (input {built:?}, marks {:?}, allowed {:?})",
            changes.len(),
            marked - built,
            took - marked
        );
        assert_eq!(v.marks.len(), 2000);
        assert_eq!(v.outside_allowed.len(), 4000);
        // Measured 0.4 s here in a debug build (7 s before the rules were compiled once). The
        // bound is loose on purpose: CI machines are several times slower.
        assert!(took < std::time::Duration::from_secs(10), "{took:?}");
    }

    #[test]
    fn allowed_paths_match_exactly() {
        let a = AllowedPaths::parse(&["src/**", "docs/*.md", "README.md", "web/", "t?st/a.py"])
            .unwrap();
        for ok in [
            "src/main.rs",
            "src/a/b/c.rs",
            "docs/x.md",
            "README.md",
            "web/a/b.ts",
            "test/a.py",
        ] {
            assert!(a.allows(ok), "{ok}");
        }
        for out in [
            "SRC/Main.rs",
            "readme.MD",
            "docs/sub/x.md",
            "tests/a.py",
            "Cargo.toml",
            "srcx/main.rs",
            // Look-alikes that match only once folded are reported.
            "\u{FF53}rc/main.rs",
            "src./main.rs",
            "src\u{200B}/x.py",
            "src\\main.rs",
            // Parent parts, also look-alikes of them.
            "src/../Cargo.toml",
            "src/\u{FF0E}\u{FF0E}/Cargo.toml",
            "src/.. /Cargo.toml",
        ] {
            assert!(!a.allows(out), "{out:?}");
        }
        let out = a.outside(&[
            changed("src/a.rs"),
            changed("Cargo.toml"),
            changed("build.rs"),
            changed("Cargo.toml"),
        ]);
        assert_eq!(out, vec!["Cargo.toml".to_string(), "build.rs".to_string()]);
        // Empty means no restriction.
        let none = AllowedPaths::parse::<&str>(&[]).unwrap();
        assert!(none.is_empty() && none.allows("anything/at/all"));
        // A Unicode pattern matches its own spelling only.
        let u = AllowedPaths::parse(&["Caf\u{e9}/**"]).unwrap();
        assert!(u.allows("Caf\u{e9}/x"));
        assert!(!u.allows("Cafe\u{301}/x"));
    }

    #[test]
    fn refused_patterns() {
        use PatternError::*;
        let one = |p: &str| AllowedPaths::parse(&[p]);
        assert_eq!(one("/etc/**"), Err(Absolute(0)));
        assert_eq!(one("\\x"), Err(Absolute(0)));
        assert_eq!(one("C:/x"), Err(Absolute(0)));
        assert_eq!(one("src/../x"), Err(Parent(0)));
        assert_eq!(one(".."), Err(Parent(0)));
        assert_eq!(one("src/.. /x"), Err(Parent(0)));
        assert_eq!(one("src/... /x"), Err(Parent(0)));
        assert_eq!(one("src/[ab].rs"), Err(BadChar(0, '[')));
        assert_eq!(one("src/{a,b}"), Err(BadChar(0, '{')));
        assert_eq!(one("!src"), Err(BadChar(0, '!')));
        assert_eq!(one("a\nb"), Err(BadChar(0, '\n')));
        assert_eq!(one("src\\x"), Err(BadChar(0, '\\')));
        assert_eq!(one("src/\u{FF0A}"), Err(BadChar(0, '\u{FF0A}'))); // full-width *
        assert_eq!(one("\u{FF0E}\u{FF0E}/x"), Err(BadChar(0, '\u{FF0E}'))); // full-width ..
        assert_eq!(one("src/\u{FF0F}x"), Err(BadChar(0, '\u{FF0F}'))); // full-width /
        assert_eq!(one("src/a**"), Err(BadStar(0)));
        assert_eq!(one(""), Err(Empty(0)));
        assert_eq!(one(" "), Err(Empty(0)));
        assert_eq!(one("./"), Err(Empty(0)));
        assert_eq!(one(&"a".repeat(MAX_PATTERN_BYTES + 1)), Err(TooLong(0)));
        let many: Vec<String> = (0..=MAX_ALLOWED).map(|i| format!("d{i}/**")).collect();
        assert_eq!(AllowedPaths::parse(&many), Err(TooMany(MAX_ALLOWED + 1)));
        assert!(AllowedPaths::parse(&many[..MAX_ALLOWED]).is_ok());
        assert_eq!(AllowedPaths::parse(&["ok/**", "../x"]), Err(Parent(1)));
    }

    #[test]
    fn part_matching() {
        assert!(part_matches("*.rs", "main.rs"));
        assert!(part_matches("a?c", "a\u{e9}c"));
        assert!(part_matches("*\u{e9}*", "caf\u{e9}s"));
        assert!(!part_matches("a?c", "ac"));
        assert!(!part_matches("*a*a*a*a*a*b", &"a".repeat(30)));
        assert!(part_matches("*", ""));
        assert!(!part_matches("?", ""));
    }

    #[test]
    fn verdict_and_landing() {
        let none = AllowedPaths::default();
        let v = verdict(&[changed("src/a.rs"), changed("docs/x.md")], &none);
        assert!(v.lands_automatically());
        assert_eq!(
            v.note(),
            "Mechanical check: nothing marked, every changed path allowed.\n"
        );
        let v = verdict(&[changed("Cargo.toml")], &none);
        assert!(!v.lands_automatically());
        let only_src = AllowedPaths::parse(&["src/**"]).unwrap();
        let v = verdict(&[changed("docs/x.md")], &only_src);
        assert!(v.marks.is_empty() && !v.lands_automatically());
        assert_eq!(
            v.note(),
            "Mechanical check: held for a person.\nMarked: 0.\nOutside the allowed paths: 1.\n\
             outside allowed: docs/x.md\n"
        );
    }

    #[test]
    fn note_keeps_the_dangerous_marks_in_view() {
        // The reviewer's case: 25 dependency marks sorted before a CI workflow by path.
        let mut changes: Vec<Change> = (0..25)
            .map(|i| changed(&format!("a{i:02}/package.json")))
            .collect();
        changes.push(changed(".github/workflows/x.yml"));
        changes.push(changed("zz/CLAUDE.md"));
        let note = verdict(&changes, &AllowedPaths::default()).note();
        let lines: Vec<&str> = note.lines().collect();
        assert_eq!(lines[1], "Marked: 27 (agent 1, ci 1, dependencies 25).");
        assert_eq!(lines[3], "mark agent: zz/CLAUDE.md");
        assert_eq!(lines[4], "mark ci: .github/workflows/x.yml");
        assert_eq!(lines[5], "mark dependencies: a00/package.json");
        assert_eq!(lines[3 + NOTE_MAX_LINES], "mark not shown: dependencies 7");
        assert_eq!(lines.len(), 3 + NOTE_MAX_LINES + 1);
    }

    #[test]
    fn note_is_inert_and_bounded() {
        let hostile = [
            "a\nmark build: fake\r\u{1b}[31m.rs",
            "[click](https://example.invalid)/<script>alert(1)</script>",
            "`code` *em* _u_ # | > !",
            "\u{202E}gpj.exe",
            "\u{FF23}LAUDE.md",
        ];
        let mut changes: Vec<Change> = hostile
            .iter()
            .map(|p| changed(&format!("{p}/CLAUDE.md")))
            .collect();
        changes.push(changed(&format!("{}/Makefile", "x".repeat(10_000))));
        for i in 0..100 {
            changes.push(changed(&format!("d{i}/package.json")));
        }
        let only_src = AllowedPaths::parse(&["src/**"]).unwrap();
        let v = verdict(&changes, &only_src);
        let note = v.note();
        let lines: Vec<&str> = note.lines().collect();
        // Three header lines, 20 marks, a count line, 20 outside paths, a count line.
        assert_eq!(
            lines.len(),
            3 + NOTE_MAX_LINES + 1 + NOTE_MAX_LINES + 1,
            "{note}"
        );
        for l in &lines {
            assert!(l.len() <= 80 + NOTE_MAX_PATH + NOTE_CUT.len(), "{l}");
            assert!(
                l.chars()
                    .all(|c| c.is_ascii_alphanumeric() || " .-/%:(),".contains(c)),
                "{l}"
            );
            assert!(
                [
                    "Mechanical check: ",
                    "Marked: ",
                    "Outside the allowed paths: ",
                    "mark ",
                    "outside allowed: ",
                    "outside allowed not shown: "
                ]
                .iter()
                .any(|p| l.starts_with(p)),
                "{l}"
            );
        }
        // All agent marks are shown before any dependency mark; the rest is counted.
        assert_eq!(note.matches("mark agent: ").count(), 5, "{note}");
        assert!(note.contains("mark not shown: dependencies "), "{note}");
        assert!(note.contains("outside allowed not shown: 86"), "{note}");
        assert!(!note.contains('\u{1b}') && !note.contains('<') && !note.contains('['));
        // Escapes are exact and reversible by a person.
        assert_eq!(escape_path("a b\n_<.rs"), "a%20b%0A%5F%3C.rs");
        assert_eq!(escape_path("\u{FF23}"), "%EF%BC%A3");
        // A cut path ends in a suffix no escaped path contains.
        let cut = escape_path(&"\n".repeat(500));
        assert!(cut.len() <= NOTE_MAX_PATH + NOTE_CUT.len() && cut.ends_with(NOTE_CUT));
        let cut = escape_path(&"y".repeat(500));
        assert_eq!(cut, "y".repeat(NOTE_MAX_PATH) + NOTE_CUT);
        let whole = escape_path("%%cut/..%");
        assert!(!whole.contains("%%"), "{whole}");
    }
}
