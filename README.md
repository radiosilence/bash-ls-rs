# bash-ls-rs

A language server for bash: completion, hover, navigation, renaming, [ShellCheck](https://www.shellcheck.net) diagnostics and fixes, and formatting with [shfmt](https://github.com/mvdan/sh). It is a port of [bash-language-server](https://github.com/bash-lsp/bash-language-server) to Rust, takes the same settings and gives the same answers.

## Why

bash-language-server waits half a second after each edit before it runs ShellCheck, and needs Node. This one starts ShellCheck at once, stops the run that an edit has made out of date, and is one binary.

| From an edit to its warnings | bash-language-server | bash-ls-rs | ShellCheck alone |
| --- | --- | --- | --- |
| 8 lines | 526 ms | 24 ms | 23 ms |
| 276 lines | 655 ms | 129 ms | 117 ms |

Medians on an M1 Pro.

## Installing

```sh
cargo install --locked --git https://github.com/radiosilence/bash-ls-rs
```

Diagnostics need `shellcheck` on the `PATH` and formatting needs `shfmt`; the rest works without them. An editor starts the server with `bash-ls-rs start`, as it would `bash-language-server start`.

It is for bash and POSIX sh. A zsh script is read as bash, which gets much of it right, and ShellCheck does not support it.

## Settings

An editor sends these under `bashIde`, or as `initializationOptions`. The environment variables are read first, so either overrides them.

| Setting | Variable | Default | |
| --- | --- | --- | --- |
| `backgroundAnalysisMaxFiles` | `BACKGROUND_ANALYSIS_MAX_FILES` | `500` | How many of the workspace's scripts to read before they are opened; `0` reads none |
| `backgroundAnalysisIgnore` | | `["**/node_modules/**", "**/.git/**"]` | Paths it leaves out |
| `globPattern` | `GLOB_PATTERN` | `**/*@(.sh\|.inc\|.bash\|.command)` | Which files are scripts |
| `includeAllWorkspaceSymbols` | `INCLUDE_ALL_WORKSPACE_SYMBOLS` | `false` | Offer every script's declarations in every other, not only in those that source it |
| `enableSourceErrorDiagnostics` | `ENABLE_SOURCE_ERROR_DIAGNOSTICS` | `false` | Report a `source` whose file cannot be worked out |
| `logLevel` | `BASH_IDE_LOG_LEVEL` | `info` | `debug`, `info`, `warning` or `error`, written to stderr |
| `shellcheckPath` | `SHELLCHECK_PATH` | `shellcheck` | Empty turns linting off |
| `shellcheckArguments` | `SHELLCHECK_ARGUMENTS` | none | A list, or one string split at spaces |
| `shellcheckExternalSources` | `SHELLCHECK_EXTERNAL_SOURCES` | `true` | Let ShellCheck read the files a script sources |
| `shfmt.path` | `SHFMT_PATH` | `shfmt` | Empty turns formatting off |
| `shfmt.additionalArguments` | | none | A list, or one string split at spaces |
| `shfmt.ignoreEditorconfig` | `SHFMT_IGNORE_EDITORCONFIG` | `false` | Otherwise shfmt's settings in `.editorconfig` replace those below |
| `shfmt.languageDialect` | `SHFMT_LANGUAGE_DIALECT` | `auto` | `auto`, `bash`, `posix`, `mksh` or `bats` |
| `shfmt.binaryNextLine` | `SHFMT_BINARY_NEXT_LINE` | `false` | Start a line with `&&` or a pipe rather than end one with it |
| `shfmt.caseIndent` | `SHFMT_CASE_INDENT` | `false` | Indent the patterns of a `case` |
| `shfmt.funcNextLine` | `SHFMT_FUNC_NEXT_LINE` | `false` | Put a function's `{` on a line of its own |
| `shfmt.keepPadding` | `SHFMT_KEEP_PADDING` | `false` | Keep columns lined up |
| `shfmt.simplifyCode` | `SHFMT_SIMPLIFY_CODE` | `false` | Simplify as well as format |
| `shfmt.spaceRedirects` | `SHFMT_SPACE_REDIRECTS` | `false` | Put a space after a redirect |

With [bash-completion](https://github.com/scop/bash-completion) installed, a command's options are completed too. For a command it does not know, `BASH_LSP_COMPLETE_LONGOPTS=1` lets it run the command with `--help` to find them.

## Where it differs from bash-language-server

- There is no `explainshellEndpoint`: hover shows man pages and `help`, and never sends a command to a website.
- A `bashIde` setting changes only itself. In bash-language-server, sending any of them puts the rest back to their defaults, whatever the environment says.
- Formatting edits the lines that change instead of replacing the file, which keeps the cursor and folds where they are.
- Logs go to stderr rather than through the protocol.

## What it runs

ShellCheck, shfmt, `man` and bash's own `help`, never the script being edited, and nothing over the network. bash-completion may run the command whose options it completes, as it does in a terminal; it is given only a plain command name, in an empty folder.

## Tests

`tests/reference/` holds bash-language-server's answers at every word of every script in its own test suite, and `tests/server/reference.rs` compares this server's with them. [CLAUDE.md](CLAUDE.md) says how they are recorded.

## Licence

MIT, in [LICENSE](LICENSE), which also credits the projects this is ported from.
