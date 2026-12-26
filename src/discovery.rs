//! Finding the workspace's scripts before they are opened.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use globset::{Glob, GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};

use crate::config::Config;
use crate::{shebang, tasks};

/// Enough for a large repository; a home folder opened by mistake is given up on.
const MOST_FOLDERS: usize = 10_000;
const LIMIT: Duration = Duration::from_secs(10);

/// The hidden folders where projects keep scripts, beside those of mise's tasks. The rest are mostly
/// caches and copies.
const HIDDEN: [&str; 8] = [
    ".github",
    ".gitlab",
    ".circleci",
    ".buildkite",
    ".devcontainer",
    ".githooks",
    ".husky",
    ".claude/hooks",
];

/// Scripts that have neither an ending nor a `#!` line, by name.
const NAMES: [&str; 9] = [
    ".bash_aliases",
    ".bash_login",
    ".bash_logout",
    ".bash_profile",
    ".bashrc",
    ".envrc",
    ".profile",
    "APKBUILD",
    "PKGBUILD",
];

pub struct Pattern {
    files: GlobMatcher,
    ignored: GlobSet,
    /// Whether the pattern was chosen by hand, which makes it the only thing that says what a script
    /// is. Otherwise most hidden files and folders are skipped, and a file with no ending is a
    /// script if its `#!` line says so.
    is_chosen: bool,
    most: usize,
}

impl Pattern {
    pub fn new(config: &Config) -> Result<Self> {
        let glob = |pattern: &str| -> Result<Glob> {
            Ok(GlobBuilder::new(&alternatives(pattern))
                .literal_separator(true)
                .build()?)
        };
        let mut ignored = GlobSetBuilder::new();
        for pattern in &config.background_analysis_ignore {
            ignored.add(glob(pattern)?);
        }
        Ok(Self {
            files: glob(&config.glob_pattern.0)?.compile_matcher(),
            ignored: ignored.build()?,
            is_chosen: config.glob_pattern != Config::default().glob_pattern,
            most: config.background_analysis_max_files,
        })
    }

    /// The matching files under `root`, those nearest to it first. Stops when `stopped` says so.
    /// With them, whether they are all there are.
    pub fn find(&self, root: &Path, stopped: impl Fn() -> bool) -> (Vec<PathBuf>, bool) {
        let deadline = Instant::now() + LIMIT;
        let mut found = Vec::new();
        let mut folders = VecDeque::from([root.to_owned()]);
        let mut linked = HashSet::new();
        let real_root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        // A link back into the workspace leads to what is found anyway, and following it could go
        // round for ever.
        let leads_out = |link: &Path, linked: &mut HashSet<PathBuf>| {
            link.canonicalize().is_ok_and(|real| {
                !real.starts_with(&real_root)
                    && !real_root.starts_with(&real)
                    && linked.insert(real)
            })
        };
        let mut read = 0;
        let mut is_all = true;
        while let Some(folder) = folders.pop_front() {
            if found.len() >= self.most || stopped() {
                is_all = false;
                break;
            }
            if read >= MOST_FOLDERS || Instant::now() >= deadline {
                tracing::warn!(
                    "stopped looking for scripts after {read} folders; name large ones in backgroundAnalysisIgnore"
                );
                is_all = false;
                break;
            }
            read += 1;
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(std::fs::DirEntry::file_name);
            for entry in entries {
                let path = entry.path();
                let Ok(relative) = path.strip_prefix(root) else {
                    continue;
                };
                let name = entry.file_name();
                let in_husky = folder.ends_with(".husky");
                // Husky's hooks need no `#!` line. In `_` it keeps what it generates.
                let known = NAMES.iter().any(|known| name == *known)
                    || in_husky && path.extension().is_none();
                if in_husky && name == "_" && !self.is_chosen {
                    continue;
                }
                if !self.is_chosen && !known && name.as_encoded_bytes().starts_with(b".") {
                    let kept = HIDDEN.iter().chain(&tasks::FOLDERS).map(Path::new);
                    for kept in kept.filter(|kept| kept.starts_with(&name)) {
                        let path = folder.join(kept);
                        let is_link = (folder.canonicalize().ok().zip(path.canonicalize().ok()))
                            .is_some_and(|(folder, real)| real != folder.join(kept));
                        if path.is_dir()
                            && !self.ignores(root, &path)
                            && (!is_link || leads_out(&path, &mut linked))
                        {
                            folders.push_back(path);
                        }
                    }
                    continue;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let is_folder = if kind.is_symlink() {
                    path.is_dir()
                } else {
                    kind.is_dir()
                };
                if is_folder {
                    if self.ignores(root, &path) {
                        continue;
                    }
                    if !kind.is_symlink() || leads_out(&path, &mut linked) {
                        folders.push_back(path);
                    }
                } else if !self.ignored.is_match(relative)
                    && path.is_file()
                    && (self.files.is_match(relative)
                        || !self.is_chosen
                            && (known || path.extension().is_none() && shebang::is_script(&path)))
                {
                    found.push(path);
                }
            }
        }
        is_all &= found.len() <= self.most;
        found.truncate(self.most);
        (found, is_all)
    }

    fn ignores(&self, root: &Path, folder: &Path) -> bool {
        // `folder/**` matches what is in the folder rather than the folder.
        folder.strip_prefix(root).is_ok_and(|relative| {
            self.ignored.is_match(relative) || self.ignored.is_match(relative.join("_"))
        })
    }
}

/// `@(a|b)`, the way bash and Node's globs write alternatives, as `{a,b}`.
fn alternatives(pattern: &str) -> String {
    let mut written = String::with_capacity(pattern.len());
    let mut open = false;
    let mut characters = pattern.chars().peekable();
    while let Some(character) = characters.next() {
        written.push(match character {
            '@' if characters.peek() == Some(&'(') => {
                characters.next();
                open = true;
                '{'
            }
            '|' if open => ',',
            ')' if open => {
                open = false;
                '}'
            }
            character => character,
        });
    }
    written
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_found_nearest_first_without_ignored_hidden_or_looping_folders() {
        let folder = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = folder.path();
        for file in [
            "z.sh",
            "a/b/deep.bash",
            "a/lib.inc",
            "a/notes.txt",
            "node_modules/x.sh",
            ".hidden/x.sh",
            "a.sh/readme",
        ] {
            std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            std::fs::write(root.join(file), "").unwrap();
        }
        std::fs::write(outside.path().join("linked.sh"), "").unwrap();
        std::os::unix::fs::symlink(root, root.join("a/loop")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("a/outside")).unwrap();
        std::os::unix::fs::symlink(outside.path(), outside.path().join("again")).unwrap();

        let find = |config: &Config| -> Vec<String> {
            let found = Pattern::new(config).unwrap().find(root, || false).0;
            found
                .iter()
                .map(|path| path.strip_prefix(root).unwrap().display().to_string())
                .collect()
        };
        assert_eq!(
            find(&Config::default()),
            ["z.sh", "a/lib.inc", "a/b/deep.bash", "a/outside/linked.sh"]
        );
        assert_eq!(
            find(&Config {
                background_analysis_max_files: 1,
                ..Config::default()
            }),
            ["z.sh"]
        );
        let chosen = Config {
            glob_pattern: crate::config::Trimmed("**/x.sh".into()),
            ..Config::default()
        };
        assert_eq!(find(&chosen), [".hidden/x.sh"]);
    }

    #[test]
    fn scripts_without_an_ending_are_found_by_what_they_say() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        for (file, text) in [
            (".envrc", "use mise"),
            (".secret", "#!/bin/sh"),
            ("LICENSE", "MIT"),
            ("PKGBUILD", "pkgname=a"),
            ("bin/tool", "#!/bin/sh"),
            ("bin/other", "#!/usr/bin/env python3"),
            ("mise-tasks/ios/build", "#!/usr/bin/env bash"),
            ("mise-tasks/release", "#!/usr/bin/env -S usage bash"),
            ("mise-tasks/icon", "#!/usr/bin/env -S uv run --script"),
            (".mise/tasks/test", "#!/usr/bin/env bash"),
            (".mise/installs/tool", "#!/usr/bin/env bash"),
            (".config/mise/tasks/lint", "#!/usr/bin/env bash"),
            (".config/other/lint", "#!/usr/bin/env bash"),
            (".githooks/pre-commit", "#!/bin/sh"),
            (".github/scripts/check.sh", ""),
            (".husky/pre-commit", "npm test"),
            (".husky/_/pre-commit", "#!/usr/bin/env sh"),
        ] {
            std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            std::fs::write(root.join(file), text).unwrap();
        }
        std::os::unix::fs::symlink("mise-tasks", root.join(".mise-tasks")).unwrap();
        let find = |config: &Config| -> Vec<String> {
            let mut found: Vec<_> = Pattern::new(config)
                .unwrap()
                .find(root, || false)
                .0
                .iter()
                .map(|path| path.strip_prefix(root).unwrap().display().to_string())
                .collect();
            found.sort();
            found
        };
        assert_eq!(
            find(&Config::default()),
            [
                ".config/mise/tasks/lint",
                ".envrc",
                ".githooks/pre-commit",
                ".github/scripts/check.sh",
                ".husky/pre-commit",
                ".mise/tasks/test",
                "PKGBUILD",
                "bin/tool",
                "mise-tasks/ios/build",
                "mise-tasks/release",
            ]
        );
        let chosen = Config {
            glob_pattern: crate::config::Trimmed("**/*.sh".into()),
            ..Config::default()
        };
        assert_eq!(find(&chosen), [".github/scripts/check.sh"]);
    }
}
