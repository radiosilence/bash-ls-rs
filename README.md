# bash-ls-rs

A language server for bash: completion, hover, navigation, renaming, [ShellCheck](https://www.shellcheck.net) diagnostics and fixes, and formatting with [shfmt](https://github.com/mvdan/sh). It is a port of [bash-language-server](https://github.com/bash-lsp/bash-language-server) to Rust, takes the same settings, and does more with what it knows about a script.

## Why use it

ShellCheck reads one script and knows bash very well. This server also knows your project: which functions there are, what they take, which script has them, and what mise can run. It uses that as you type:

```bash
announce() {
  local what=${1:?} where=${2:?}
  echo "$what, $where"
}

announce hello            # `announce` fails without `where`.
announce hello world now  # `announce` takes 2 arguments, and ignores this.
anounce hello world       # Nothing here is called `anounce`. Did you mean `announce`?
```

- **You see what a function takes.** The calls above are shown as `announce what: hello where: world`, though bash has no named parameters.
- **It completes the commands you run.** `git ch` offers `checkout` and `cherry-pick`, and `docker compose up --` its options, each with what it does. It knows 700 commands without running them.
- **You can call what you have not sourced.** Choose a function from another script and the `source` line is added.
- **You can change a script without breaking it.** Rename a function in every script that calls it, extract one from a few lines, or move a file and have what sources it follow.
- **Warnings keep up with you.** ShellCheck starts at once rather than after half a second, so the first findings in a short script take 38 ms instead of 543.
- **It is one small binary.** There is no Node to install. It starts in 4 ms and takes 12 MB of memory, against 176 ms and 230 MB.

It would rather say nothing than be wrong: where `eval`, or a `source` it cannot follow, could make a call right after all, it does not report it.

If you use bash-language-server, your settings work as they are. [Speed](#speed) and [Capabilities](#capabilities) compare the two in full.

## Quick start

```sh
brew install radiosilence/tap/bash-ls-rs
# or, with ShellCheck and shfmt
mise use -g github:radiosilence/bash-ls-rs shellcheck shfmt
# or
cargo install --locked bash-ls-rs
```

Then have your editor run `bash-ls-rs start`. In Zed, that is these settings:

```json
{
  "lsp": {
    "bash-language-server": {
      "binary": { "path": "bash-ls-rs", "arguments": ["start"] }
    }
  },
  "languages": {
    "Shell Script": {
      "inlay_hints": { "enabled": true },
      "semantic_tokens": "combined"
    }
  }
}
```

[Editors](#editors) has more on Zed, including shell inside YAML and other files, and the settings for Helix. Anywhere else, use it where you would `bash-language-server`.

Diagnostics need `shellcheck` on the `PATH` and formatting needs `shfmt`; the rest works without them.

## What it does

Everything bash-language-server does, and:

- **Parameters.** It reads what a function takes from how the function uses `$1`, `$2` and `shift`. `local name=$1 greeting=${2:-hello}` makes `greet name [greeting]`, shown while you type a call and as hints on the calls there are.
- **Calls that cannot be right.** It reports a call that leaves out an argument its function asks for with `${1:?}` or gives more than it takes, and a misspelt command, each with fixes. On a command that nothing runs it offers to source the script that defines it, or to write the function. It says nothing where it cannot be sure, such as in a script that uses `eval` or sources a file it cannot find. `# bash-ls-rs disable=missing-argument` on the line above turns a check off there, or for the whole script when it is at the top.
- **Completion that fits.** Subcommands, options and their values for 700 commands, also after `sudo` or `env`. Files where a command takes them, from the script's folder and the workspace's, and only folders after `cd`. Only variables after `$`, only commands where one goes, and nothing in prose. What your scripts declare comes before what the system has.
- **Completing what is not sourced yet.** A function of a script that only defines things is offered everywhere in the project, and choosing it adds the `source` line.
- **Values.** Hovering over a variable lists what it is set to, where every place that sets it can be read: an assignment, a loop, the calls of its function, or the `choices` of a mise task. The same values are completed as `case` patterns and beside `=` in a test.
- **Every fix at once.** The action `source.fixAll` applies all of ShellCheck's own fixes, which an editor can do as it saves. A function ShellCheck finds unused is faded and can be removed.
- **References to the thing, not its name.** A `local x` and a global `x` are two variables, in references and highlights as in renaming. Uses above a global's declaration count, since a function can run after it.
- **Call hierarchy**, across the scripts that source each other.
- **Refactoring.** Extract a variable or a function, inline a variable, invert an `if`, split `local x=$(…)`, replace backticks, `[` or `function f`, and start fewer programs: `$(<file)` for `$(cat file)`, `{1..9}` for `$(seq 9)`, `${0##*/}` for `$(basename "$0")`. Bash makes much depend on where a word is expanded, so each is offered only where the script is known to do the same after it. Splitting `local` is the exception: it is there to stop hiding a failure.
- **Moving files.** Renaming a script or its folder changes the `source` lines and `# shellcheck source=` directives that find it, and the path in each opens the file. A path that starts with a variable is changed only where the variable is the script's own folder.
- **Scripts with no ending.** Before they are opened it finds those whose `#!` line names a shell, such as mise's file tasks and git hooks, and what they source, whatever that is called. It looks in hidden folders known to hold scripts, among them `.mise/tasks`, `.githooks` and `.github`.
- **mise tasks.** After `mise run`, task names and their flags are completed, hover and definition find the task, and a misspelt name is reported. The arguments a `#USAGE` line declares are variables: `$usage_version` is completed, its hover and definition are that line, and ShellCheck's warning that nothing assigns it is left out. A relative `source` is also looked for in the folder mise runs the task in.
- **Semantic tokens** that tell functions, builtins and programs apart. A command that nothing runs has none.
- **Folding, growing the selection by syntax, a nested outline, and formatting a selection.**

It is for bash and POSIX sh. A zsh script is read as bash, which gets much of it right, and ShellCheck does not support it.

It works on scripts inside other files too, through [kakehashi](https://github.com/atusy/kakehashi) or its [extension for Zed](https://github.com/radiosilence/zed-kakehashi).

## Speed

Medians on an M1 Pro against bash-language-server 5.8.1, both with ShellCheck 0.12.0. The requests are for a script of 3,000 lines with 300 functions.

| | bash-language-server | bash-ls-rs |
| --- | ---: | ---: |
| Start | 176 ms | 4 ms |
| Memory | 230 MB | 12 MB |
| From an edit to ShellCheck's findings, 10 lines | 543 ms | 38 ms |
| The same, 300 lines | 653 ms | 136 ms |
| Completion | 17 ms | 1.7 ms |
| Go to definition | 17 ms | 1.7 ms |
| References | 18 ms | 1.9 ms |
| Outline | 20 ms | 4.3 ms |
| Rename | 4.8 ms | 1.3 ms |

Most of the time to findings is ShellCheck's own. bash-language-server also waits 500 ms after each edit; this server starts at once and stops the run an edit makes useless. `python3 tests/bench.py` measures it again.

## Capabilities

As each server lists them when it starts.

| | bash-language-server | bash-ls-rs |
| --- | :-: | :-: |
| Completion, hover, definition, references, highlights | ✓ | ✓ |
| Rename, formatting, outline, workspace symbols | ✓ | ✓ |
| ShellCheck's findings and fixes | ✓ | ✓ |
| Changes sent in part rather than as the whole file | | ✓ |
| Signature help, inlay hints | | ✓ |
| Call hierarchy, document links | | ✓ |
| Refactoring | | ✓ |
| Diagnostics of its own, with fixes | | ✓ |
| Fixing everything on save | | ✓ |
| Updating `source` when a file moves | | ✓ |
| Semantic tokens, folding, selection ranges | | ✓ |
| Formatting a selection | | ✓ |

## Editors

### Zed

For shell inside other files, such as a workflow's `run:` or a mise task in TOML, install [zed-kakehashi](https://github.com/radiosilence/zed-kakehashi), which uses this server when it is installed.

For shell scripts themselves, Zed runs a `bash-language-server` of its own. The settings in [Quick start](#quick-start) put this server in its place.

Zed looks for the program on the `PATH` of your login shell. Give the path that `which bash-ls-rs` prints if it does not find it, or if a project has a file or folder called `bash-ls-rs` at its top, which Zed would take instead.

Zed keeps the name `bash-language-server` in its menus; the version shown there tells the two apart. Parameter hints and colours by meaning are off in Zed by default, and the `languages` part of those settings turns them on.

To apply ShellCheck's fixes on save, add this to `Shell Script`. Quoting a variable can change what a script does, so look over what it changed:

```json
"code_actions_on_format": { "source.fixAll.shellcheck": true }
```

### Helix

In `languages.toml`:

```toml
[language-server.bash-ls-rs]
command = "bash-ls-rs"
args = ["start"]

[[language]]
name = "bash"
language-servers = ["bash-ls-rs"]
```

## Settings

An editor sends these under `bashIde`, or as `initializationOptions`. The environment variables are read first, so either overrides them.

| Setting | Variable | Default | |
| --- | --- | --- | --- |
| `backgroundAnalysisMaxFiles` | `BACKGROUND_ANALYSIS_MAX_FILES` | `500` | How many of the workspace's scripts to read before they are opened; `0` reads none |
| `backgroundAnalysisIgnore` | | `["**/node_modules/**", "**/.git/**"]` | Paths it leaves out |
| `globPattern` | `GLOB_PATTERN` | `**/*@(.sh\|.inc\|.bash\|.command)` | Which files are scripts. Setting it turns off the search for scripts with no ending |
| `includeAllWorkspaceSymbols` | `INCLUDE_ALL_WORKSPACE_SYMBOLS` | `false` | Offer every script's declarations in every other, not only in those that source it |
| `enableSourceErrorDiagnostics` | `ENABLE_SOURCE_ERROR_DIAGNOSTICS` | `false` | Report a `source` whose file cannot be worked out |
| `enableCallDiagnostics` | `ENABLE_CALL_DIAGNOSTICS` | `true` | Report calls with the wrong number of arguments, and commands and mise tasks that do not exist |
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

The options of a command this server does not know come from [bash-completion](https://github.com/scop/bash-completion), if it is installed. For one that does not know it either, `BASH_LSP_COMPLETE_LONGOPTS=1` lets it run the command with `--help` to find them.

## Where it differs from bash-language-server

- References and highlights are those of the one variable or function at the cursor. bash-language-server gives every use of the name.
- Renaming a function, from its definition or below, also changes calls of it in functions above it. bash-language-server leaves them with the old name. They keep it if they might run before the function is defined, or if the script may not define it.
- `source "$(dirname "$0")/lib.sh"` is followed, as `source "$folder/lib.sh"` is by both.
- A script that does not end in `.sh`, `.bash`, `.inc`, `.command` or `.bats`, and is not in a folder of mise tasks, is read again when one that does changes, or when it is opened.
- Completion offers only what fits where it is asked for. bash-language-server offers every function, variable and program anywhere.
- There is no `explainshellEndpoint`: hover shows man pages and `help`, and never sends a command to a website.
- A `bashIde` setting changes only itself. In bash-language-server, sending any of them puts the rest back to their defaults, whatever the environment says.
- Formatting edits the lines that change instead of replacing the file, which keeps the cursor and folds where they are.
- Logs go to stderr rather than through the protocol.

## What it runs

ShellCheck, shfmt, `man` and bash's own `help`, never the script being edited, and nothing over the network. bash-completion may run the command whose options it completes, as it does in a terminal; it is given only a plain command name, in an empty folder.

## Tests

`tests/reference/` holds bash-language-server's answers at every word of every script in its own test suite, and `tests/server/reference.rs` compares this server's with them. [CLAUDE.md](CLAUDE.md) says how they are recorded.

## Licence

MIT, in [LICENSE](LICENSE), which also credits the projects this is ported from. The descriptions of commands are [Fig's](https://github.com/withfig/autocomplete), under the MIT licence in [src/commands.LICENSE](src/commands.LICENSE). They are from May 2025, so a newer option can be missing.
