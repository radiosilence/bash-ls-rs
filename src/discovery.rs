//! Finding the workspace's scripts before they are opened.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use globset::{Glob, GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};

use crate::config::Config;

/// Enough for a large repository; a home folder opened by mistake is given up on.
const MOST_FOLDERS: usize = 10_000;
const LIMIT: Duration = Duration::from_secs(10);

pub struct Pattern {
    files: GlobMatcher,
    ignored: GlobSet,
    /// Hidden files and folders are skipped unless the pattern was chosen by hand, since one that
    /// was may be there for them.
    skip_hidden: bool,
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
            skip_hidden: config.glob_pattern == Config::default().glob_pattern,
            most: config.background_analysis_max_files,
        })
    }

    /// The matching files under `root`, those nearest to it first. Stops when `stopped` says so.
    pub fn find(&self, root: &Path, stopped: impl Fn() -> bool) -> Vec<PathBuf> {
        let deadline = Instant::now() + LIMIT;
        let mut found = Vec::new();
        let mut folders = VecDeque::from([root.to_owned()]);
        let mut linked = HashSet::new();
        let real_root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let mut read = 0;
        while let Some(folder) = folders.pop_front() {
            if found.len() >= self.most || stopped() {
                break;
            }
            if read >= MOST_FOLDERS || Instant::now() >= deadline {
                tracing::warn!(
                    "stopped looking for scripts after {read} folders; name large ones in backgroundAnalysisIgnore"
                );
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
                if self.skip_hidden && entry.file_name().as_encoded_bytes().starts_with(b".") {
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
                    // `folder/**` matches what is in the folder rather than the folder.
                    if self.ignored.is_match(relative) || self.ignored.is_match(relative.join("_"))
                    {
                        continue;
                    }
                    // A link back into the workspace leads to what is found anyway, and following
                    // it could go round for ever.
                    let is_new = !kind.is_symlink()
                        || path.canonicalize().is_ok_and(|real| {
                            !real.starts_with(&real_root)
                                && !real_root.starts_with(&real)
                                && linked.insert(real)
                        });
                    if is_new {
                        folders.push_back(path);
                    }
                } else if self.files.is_match(relative)
                    && !self.ignored.is_match(relative)
                    && path.is_file()
                {
                    found.push(path);
                }
            }
        }
        found.truncate(self.most);
        found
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
            let found = Pattern::new(config).unwrap().find(root, || false);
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
}
