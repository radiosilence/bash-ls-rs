# bash-ls-rs

A language server for bash and POSIX sh, ported from [bash-language-server](https://github.com/bash-lsp/bash-language-server). README.md has the settings and the differences. The [kōan standard](https://github.com/radiosilence/koan/blob/main/STANDARD.md) applies throughout. zsh is out of scope: its grammar, builtins and linting have too little in common with bash's.

## Git

Every change is a squash-merged pull request with signed commits. `main` is merged into a branch; a pushed branch is never rebased or force-pushed. Titles say what the change does, in sentence case.

## Changelog

`CHANGELOG.md` is generated from `changelog.d/` by `mise run changelog`; never edit it by hand. Each pull request adds one fragment, `changelog.d/unreleased/<section>/<pr>-<slug>.md`, holding one `- **Lead.** Detail.` line.

## Releasing

`mise run release patch|minor|major|X.Y.Z`, or the **Release** workflow, opens a `release-vX.Y.Z` pull request that sets the version and cuts the changelog. Merging it releases: CI builds six platforms, signs and notarises the macOS ones, publishes the crate, then the GitHub release with checksums and provenance, and updates the formula in `radiosilence/homebrew-tap`. A release that failed part way is retried by re-running its failed jobs, or by running **CI/CD** on `main`, which releases whatever version is not out. Once the crate is on crates.io only the first works, unless `main` has not moved: a version's crate and archives must come from one commit, and the release fails otherwise.

crates.io takes the crate by trusted publishing: it trusts `ci-cd.yml` in this repository, run in the `crates-io` environment, which only `main` may use, so no registry token is kept. That is configured in the crate's settings on crates.io, which exist only once a version has been published by hand.

It needs these repository secrets. Without them a release fails rather than shipping something unsigned; nothing else uses them.

| Secret | For |
| --- | --- |
| `RELEASE_TOKEN` | A fine-grained token with contents and pull requests read and write here, and contents on `homebrew-tap`. A pull request opened with the workflow's own token starts no workflows |
| `MACOS_CERTIFICATE_P12`, `MACOS_CERTIFICATE_PASSWORD` | The Developer ID Application certificate |
| `APPLE_API_KEY_P8`, `APPLE_API_KEY_ID`, `APPLE_API_ISSUER_ID` | The App Store Connect key that notarises |

## CI/CD

One workflow, `.github/workflows/ci-cd.yml`, ending in `Checks`, the only required status. `changes` decides which domains a diff touches (`rust`, `changelog`, `workflows`, `deps`), each an allowlist of paths; a new top-level source directory must be added there. It also decides whether the run releases: a push to `main` that changes the version publishes it once `Checks` has passed. A pull request runs the checks on Linux and builds nothing; every platform is built, and the audit runs, on `main`.

## Check

- `mise run check`: everything CI checks but the advisory audit. `mise run fast` takes seconds and is what the hooks in `hk.pkl` run.
- `tests/server/reference.rs` compares answers with `tests/reference/`. `mise run reference:record <cli.js>` records them again from a build of bash-language-server; the present ones are from its commit `ca4d3b5` with [#1525](https://github.com/bash-lsp/bash-language-server/pull/1525), which lints every open script.
- `tests/server/editing.rs` covers what happens over time: edits, cancelled runs, settings, the search of the workspace.

## Layout

One loop in `src/server.rs` owns every script, parses it and answers from it. Whatever runs a program or reads the disk at length (ShellCheck, shfmt, `man`, the search of the workspace) runs on a thread, which replies itself or sends the loop an `Event`.

- `document.rs`, `syntax.rs`: a script's text, tree and positions. Everything inside uses tree-sitter's points, whose columns are bytes; UTF-16 stays at the edges of `Document`.
- `declarations.rs`, `inputs.rs`, `rename.rs`: what a script declares, what `read` and `mapfile` set, and what a rename reaches.
- `functions.rs`, `navigation.rs`: what a function takes, which function a call runs, and what follows: signatures, hints and the call hierarchy.
- `checks.rs`, `values.rs`: the server's own diagnostics with their fixes, and what a variable can hold.
- `assists.rs`: refactoring. `structure.rs`, `tokens.rs`: folds, selections, the outline as a tree, and colours.
- `workspace.rs`, `sourcing.rs`, `discovery.rs`: every known script, what sources what, and the search for unopened ones.
- `shellcheck/`, `shfmt.rs`, `words.rs`, `process.rs`: the programs it runs.
- `completion.rs`, `typing.rs`, `commands.rs`: completion, where in a command something is typed, and what well-known commands take. `config.rs`, `shebang.rs`: settings, and which shell a script is for.
- `commands.bin`: Fig's descriptions of commands, made by `tools/commands.mjs` from the `build` folder of the npm package `@withfig/autocomplete` 2.692.3. The descriptions are programs, so run it where they can do no harm: `node --permission --allow-fs-read=<package> --allow-fs-read=<script> --allow-fs-write=<output>`.
- `tasks.rs`: where mise keeps file tasks, and the arguments they declare. `mise.rs`: the tasks `mise run` can run.

## Invariants

- **An edit is linted at once.** Nothing waits for a pause in typing: the run an edit replaces is killed, its children included, and its result is never published.
- **A script is parsed afresh after each edit.** That takes about 11 ms for 2,000 lines, and cannot drift from the text as reusing the old tree can. Reusing it saves about 7% of an edit.
- **What bash-language-server answers is answered alike**, but for references and highlights, and completions that do not fit where they are asked for, unless `DIFFERENCES` in `tests/server/reference.rs` gives the reason. An entry that no longer differs fails too.
- **Settings keep bash-language-server's names and variables**, so an editor set up for it needs no change.
- **A program that is missing or fails costs only its own feature.**
- **A refactoring that might change what a script does is not offered.** `tests/server/analysis.rs` runs each script before and after. The exception is splitting `local x=$(…)`, whose purpose is that a failure is no longer hidden.
- **A diagnostic of this server's own is certain, or is not given.** `checks.rs` gives up on a script as soon as something in it could make the finding wrong. What ShellCheck reports is left to it.
- **A script can be part of another file.** kakehashi then gives it an empty first line and its indentation there, so an edit goes on a line the script has, indented like it.
- **A key costs a few milliseconds.** Completion runs no program for a command it knows, and unpacks only that command's description.
- **ShellCheck's rules are never copied here.** It is GPL and this is MIT; it stays a program that is run.
- **The release archive names are a contract with whatever downloads them**: `bash-ls-rs-<target>.tar.gz`, or `.zip` on Windows.
