# Changelog

## 0.4.2

### Internal

- **One formatting check before a push.** The Claude Code hook that ran before a push is gone, because hk's pre-push hook checks the formatting whoever pushes.
- **Cargo dependencies updated.** `miniz_oxide`, `similar`, `toml`.

## 0.4.1

### Fixed

- **Completion reads `<<<`, indented here-documents and patterns such as `^((a|b)c)$` right.** `cat <<< $HO` offered files and wrote them after what was typed. `sed -i` and `xargs -d` offer what follows them, and `find -` its tests.

## 0.4.0

### Added

- **Subcommands, options and their values are completed for 700 commands**, such as `git checkout` and `docker compose up`, without bash-completion and without running anything.
- **Files are completed** where a command takes them, after `>` and in assignments.

### Changed

- **Completion offers what fits.** Only variables after `$`, only commands where one goes, nothing in comments and prose, and what your scripts declare first.

### Internal

- **The README has a quick start near the top.**

## 0.3.0

### Added

- **It reports calls that cannot be right.** An argument missing that the function asks for with `${1:?}`, an extra one, and a misspelt command or mise task, each with fixes. `enableCallDiagnostics` turns them off. A command that nothing runs can be sourced from the script that defines it, or written.
- **Completing a function of another script adds the `source` line.** Only scripts that do nothing but define things are offered.
- **Hovering over a variable lists the values it is given**, and they are completed in `case` patterns and tests.
- **`mise run` is understood.** Task names and flags are completed, and hover and definition find the task.
- **`source.fixAll` applies every ShellCheck fix**, so an editor can do it on save. An unused function is faded and can be removed.
- **Refactorings that start fewer programs**: `$(<file)`, `{1..9}` and `${0##*/}`.

### Internal

- **The README has the command to install with mise,** and a shorter setup for Zed.

## 0.2.2

### Added

- **Scripts with no ending are found before they are opened,** if their `#!` line names a shell, along with whatever they source. Hidden folders that hold scripts, such as `.mise/tasks`, `.githooks` and `.github`, are searched too.
- **mise tasks know their arguments.** `$usage_version` is completed and leads to the `#USAGE` line that declares it, and ShellCheck no longer says that nothing assigns it.

### Internal

- **The README says how to use the server in Zed and Helix.**

## 0.2.1

### Fixed

- **A script that sources `/dev/stdin` no longer stops the server.** It waited to read from it.
- **Renaming a function reaches those above it that call it.** Their calls kept the old name and no longer ran.

## 0.2.0

### Added

- **Moving a script changes what sources it.** So does moving its folder. Scripts changed outside the editor are read again.
- **Call hierarchy, and links from `source` to its file**, across the scripts that source each other.
- **Function parameters.** What a function takes is read from how it uses `$1`, `$2` and `shift`, and shown while typing a call and as hints on calls.
- **Refactoring.** Extract a variable or a function, inline a variable, invert an `if`, split a declaration from its assignment, and replace backticks, `[` or `function f`, each only where the script does the same after it.
- **Semantic tokens, folding, selection by syntax, a nested outline and formatting of a selection.**

### Changed

- **bash-lsp is now bash-ls-rs.** The program, the crate, the Homebrew formula and the release archives all have the new name, so an editor starts it with `bash-ls-rs start`. The old name was also that of the GitHub organisation behind bash-language-server.
- **References and highlights are of one variable or function**, not of every use of its name.

### Fixed

- **`source "$(dirname "$0")/lib.sh"` is followed.**
- **Turning a ShellCheck rule off for a whole script works in YAML.** The comment went on the line of `run: |` and broke the file.

### Internal

- **Only `main` can publish the crate.** The publish job runs in a GitHub environment that no other branch may use, and crates.io trusts only that environment.

## 0.1.0

### Added

- **A language server for bash.** Completion, hover, navigation, renaming, ShellCheck diagnostics and fixes, and shfmt formatting, answering as bash-language-server does, from one binary without Node.

### Internal

- **Releases publish to crates.io.** CI signs in with its own GitHub identity through crates.io's trusted publishing, so no registry token is stored.
