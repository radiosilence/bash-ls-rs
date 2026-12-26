//! Which shell a script is for: its ShellCheck directive, its `#!` line, or its extension.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use lsp_types::Url;

use crate::shellcheck::directive::Directives;

#[derive(Debug, PartialEq, Eq)]
pub struct Shell {
    pub name: String,
    /// Whether the script itself names it, which ShellCheck reads better than we do.
    pub stated: bool,
}

pub fn shell(uri: &Url, text: &str) -> Shell {
    match directive(text).or_else(|| shebang(text)) {
        // `usage bash` reads the arguments and then runs bash. ShellCheck does not know of it.
        Some(name) if name == "usage" => Shell {
            name: after_usage(text).unwrap_or_else(|| "bash".into()),
            stated: false,
        },
        Some(name) => Shell { name, stated: true },
        None if uri.path().ends_with(".zsh") => Shell {
            name: "zsh".into(),
            stated: false,
        },
        // husky runs its hooks with sh.
        None if uri.path().contains("/.husky/") => Shell {
            name: "sh".into(),
            stated: false,
        },
        None => Shell {
            name: "bash".into(),
            stated: false,
        },
    }
}

/// Whether the grammar reads enough of the shell for its scripts to be worth knowing about.
pub fn is_supported(shell: &str) -> bool {
    matches!(
        shell,
        "sh" | "bash" | "dash" | "ksh" | "zsh" | "csh" | "ash" | "busybox"
    )
}

/// Whether a file's `#!` line names a shell, whatever the file is called.
pub fn is_script(file: &Path) -> bool {
    let mut start = Vec::new();
    let read = File::open(file).and_then(|file| file.take(256).read_to_end(&mut start));
    if read.is_err() || !start.starts_with(b"#!") {
        return false;
    }
    let text = String::from_utf8_lossy(&start);
    let shell = match shebang(&text) {
        Some(name) if name == "usage" => after_usage(&text),
        name => name,
    };
    shell.is_some_and(|shell| is_supported(&shell))
}

/// The shell in `#!/usr/bin/env -S usage bash` or `usage exec sh`.
fn after_usage(text: &str) -> Option<String> {
    let mut words = text.lines().next()?.split_whitespace();
    words.find(|word| word.rsplit('/').next() == Some("usage"))?;
    words
        .find(|word| !matches!(*word, "exec" | "x") && !word.starts_with('-'))?
        .rsplit('/')
        .next()
        .map(str::to_owned)
}

/// A `shell=` directive, which counts only above the script's first command.
fn directive(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim_start)
        .take_while(|line| line.is_empty() || line.starts_with('#'))
        .find_map(|line| Directives::parse(line).shell)
}

/// `bash` from `#!/bin/bash -e` or `#!/usr/bin/env -S bash`.
fn shebang(text: &str) -> Option<String> {
    let line = text.strip_prefix("#!")?.lines().next()?.trim_start();
    let mut words = line.split_whitespace();
    let name = |path: &str| path.rsplit('/').next().map(str::to_owned);
    let interpreter = words
        .next()
        .filter(|path| path.starts_with('/'))
        .and_then(name)?;
    if interpreter == "env" {
        return words.find(|word| *word != "-S").and_then(name);
    }
    Some(interpreter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_names_its_shell_in_several_ways() {
        let shell = |path: &str, text: &str| {
            let uri = Url::parse(&format!("file:///{path}")).unwrap();
            let shell = shell(&uri, text);
            (shell.name, shell.stated)
        };
        for (path, text, name, stated) in [
            ("a.sh", "", "bash", false),
            ("a.zsh", "echo", "zsh", false),
            ("a.zsh", "#!/bin/sh", "sh", true),
            ("a.sh", "#!/bin/bash -e\n", "bash", true),
            ("a.sh", "#! /usr/bin/env -S dash\n", "dash", true),
            ("a.sh", "#!/hint/sh\r\necho", "sh", true),
            (
                "a.sh",
                "#!/bin/sh\n\n  # shellcheck disable=SC1000 shell=ksh\n",
                "ksh",
                true,
            ),
            ("a.sh", "echo\n# shellcheck shell=ksh\n", "bash", false),
            ("a.sh", "#!/usr/bin/python3\n", "python3", true),
            ("a", "#!/usr/bin/env -S usage bash\n", "bash", false),
            ("a", "#!/usr/bin/env -S usage exec sh\n", "sh", false),
            (".husky/pre-commit", "npm test\n", "sh", false),
            ("a", "#!/usr/bin/env -S uv run --script\n", "uv", true),
        ] {
            assert_eq!(
                shell(path, text),
                (name.to_owned(), stated),
                "{path}: {text:?}"
            );
        }
    }
}
