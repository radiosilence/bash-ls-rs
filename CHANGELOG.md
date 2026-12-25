# Changelog

## 0.1.0

### Added

- **A language server for bash.** Completion, hover, navigation, renaming, ShellCheck diagnostics and fixes, and shfmt formatting, answering as bash-language-server does, from one binary without Node.

### Internal

- **Releases publish to crates.io.** CI signs in with its own GitHub identity through crates.io's trusted publishing, so no registry token is stored.
