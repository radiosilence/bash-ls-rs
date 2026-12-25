//! Formatting with shfmt.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Result, bail};
use lsp_types::{FormattingOptions, Position, Range, TextEdit};
use similar::{DiffTag, TextDiff};
use tree_sitter::Point;

use crate::config::{Dialect, Shfmt, Style};
use crate::document::Document;
use crate::process::{self, Finished};

const LIMIT: Duration = Duration::from_secs(10);

/// The formatted text of the script at `file`, if it has one; none if there is no shfmt.
pub fn format(
    text: String,
    file: Option<&Path>,
    options: &FormattingOptions,
    shfmt: &Shfmt,
) -> Result<Option<String>> {
    let mut command = Command::new(&shfmt.path.0);
    command.args(arguments(file, options, shfmt)).arg("-");
    match process::run(command, text, LIMIT, None)? {
        Finished::Exited {
            success: true,
            stdout,
            ..
        } => Ok(Some(stdout)),
        Finished::Exited { stderr, .. } => bail!("{}", stderr.trim()),
        Finished::Missing => {
            tracing::warn!(
                "there is no program \"{}\", so scripts are not formatted",
                shfmt.path.0
            );
            Ok(None)
        }
        Finished::Stopped { .. } => bail!("stopped after {} s", LIMIT.as_secs()),
    }
}

fn arguments(file: Option<&Path>, options: &FormattingOptions, shfmt: &Shfmt) -> Vec<String> {
    let mut arguments = shfmt.additional_arguments.0.clone();
    let mut style = Some(shfmt.style.clone());
    let mut simplify = shfmt.simplify_code;
    if let Some(file) = file.filter(|_| !shfmt.ignore_editorconfig) {
        arguments.push(format!("--filename={}", file.display()));
        // shfmt too reads one or the other: any setting of its own there replaces ours.
        if let Some((written, dialect)) = editorconfig(file) {
            simplify = false;
            arguments.extend(dialect.map(|dialect| format!("-ln={dialect}")));
            style = None;
            arguments.extend(flags(&written));
        }
    }
    // The editor reads `.editorconfig` for this itself, so what it says is already right.
    let indent = if options.insert_spaces {
        options.tab_size
    } else {
        0
    };
    arguments.push(format!("-i={indent}"));
    if simplify {
        arguments.push("-s".into());
    }
    if let Some(style) = style {
        arguments.extend(flags(&style));
        let dialect = match style.language_dialect {
            Dialect::Auto => "auto",
            Dialect::Bash => "bash",
            Dialect::Posix => "posix",
            Dialect::Mksh => "mksh",
            Dialect::Bats => "bats",
        };
        arguments.push(format!("-ln={dialect}"));
    }
    arguments
}

fn flags(style: &Style) -> impl Iterator<Item = String> + use<> {
    [
        (style.binary_next_line, "-bn"),
        (style.case_indent, "-ci"),
        (style.func_next_line, "-fn"),
        (style.keep_padding, "-kp"),
        (style.space_redirects, "-sr"),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, flag)| flag.to_owned())
}

/// shfmt's settings in the `.editorconfig` files that cover `file`, if there are any.
fn editorconfig(file: &Path) -> Option<(Style, Option<String>)> {
    let properties = ec4rs::properties_of(file)
        .inspect_err(|error| {
            tracing::warn!("cannot read .editorconfig for {}: {error}", file.display())
        })
        .ok()?;
    let raw = |key: &str| properties.get_raw_for_key(key).filter_unset().into_option();
    let flag = |key| raw(key).map(|value| value.eq_ignore_ascii_case("true"));
    let flags = [
        "binary_next_line",
        "switch_case_indent",
        "function_next_line",
        "keep_padding",
        "space_redirects",
    ]
    .map(flag);
    let dialect = raw("shell_variant").map(str::to_owned);
    if dialect.is_none() && flags.iter().all(Option::is_none) {
        return None;
    }
    let [
        binary_next_line,
        case_indent,
        func_next_line,
        keep_padding,
        space_redirects,
    ] = flags.map(Option::unwrap_or_default);
    let style = Style {
        language_dialect: Dialect::Auto,
        binary_next_line,
        case_indent,
        func_next_line,
        keep_padding,
        space_redirects,
    };
    Some((style, dialect))
}

/// The one edit that turns the document into `formatted`: the lines between those that agree at
/// its start and its end, so that a cursor elsewhere stays where it is.
pub fn edit(document: &Document, formatted: &str) -> Option<TextEdit> {
    let text = document.text();
    if text == formatted {
        return None;
    }
    let old: Vec<&str> = text.split_inclusive('\n').collect();
    let new: Vec<&str> = formatted.split_inclusive('\n').collect();
    let before = old
        .iter()
        .zip(&new)
        .take_while(|(old, new)| old == new)
        .count();
    let after = old[before..]
        .iter()
        .rev()
        .zip(new[before..].iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let at = |row: usize| {
        document.position(if row < old.len() {
            Point { row, column: 0 }
        } else {
            document.end()
        })
    };
    let replacement = new[before..new.len() - after].concat();
    Some(TextEdit::new(
        Range::new(at(before), at(old.len() - after)),
        replacement,
    ))
}

/// The edits to the lines of `range` alone. A change that reaches beyond it is left out whole.
pub fn edits_within(text: &str, formatted: &str, range: Range) -> Vec<TextEdit> {
    let last = if range.end.character == 0 && range.end.line > range.start.line {
        range.end.line - 1
    } else {
        range.end.line
    };
    let before: Vec<&str> = text.split_inclusive('\n').collect();
    let lines: Vec<&str> = formatted.split_inclusive('\n').collect();
    let line = |row: usize| Position::new(u32::try_from(row).unwrap_or(u32::MAX), 0);
    TextDiff::from_slices(&before, &lines)
        .ops()
        .iter()
        .filter(|change| change.tag() != DiffTag::Equal)
        .flat_map(|change| {
            let (old, new) = (change.old_range(), change.new_range());
            // Lines that differ only in their spaces can be taken one by one. Any others may have
            // been joined or split, and make sense only together.
            let words = |line: &str| line.split_whitespace().collect::<String>();
            if old.len() == new.len()
                && (old.clone().zip(new.clone()))
                    .all(|(old, new)| words(before[old]) == words(lines[new]))
            {
                old.zip(new)
                    .map(|(old, new)| (old..old + 1, new..new + 1))
                    .collect()
            } else {
                vec![(old, new)]
            }
        })
        .filter_map(|(old, new)| {
            let edited = Range::new(line(old.start), line(old.end));
            let is_within = edited.start.line >= range.start.line
                && edited.end.line <= last + 1
                && edited.start.line <= last;
            is_within.then(|| TextEdit::new(edited, lines[new].concat()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(insert_spaces: bool) -> FormattingOptions {
        FormattingOptions {
            tab_size: 2,
            insert_spaces,
            ..FormattingOptions::default()
        }
    }

    #[test]
    fn settings_come_from_editorconfig_or_the_editor_but_not_both() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("a.sh");
        let shfmt = Shfmt {
            simplify_code: true,
            style: Style {
                case_indent: true,
                language_dialect: Dialect::Bash,
                ..Style::default()
            },
            ..Shfmt::default()
        };
        let filename = format!("--filename={}", file.display());
        let write = |text: &str| {
            std::fs::write(
                folder.path().join(".editorconfig"),
                format!("root = true\n[*]\n{text}"),
            )
            .unwrap()
        };

        assert_eq!(
            arguments(None, &options(false), &shfmt),
            ["-i=0", "-s", "-ci", "-ln=bash"]
        );
        write("indent_size = 8\n");
        assert_eq!(
            arguments(Some(&file), &options(true), &shfmt),
            [&filename, "-i=2", "-s", "-ci", "-ln=bash"]
        );
        write("space_redirects = true\nswitch_case_indent = false\nshell_variant = mksh\n");
        assert_eq!(
            arguments(Some(&file), &options(true), &shfmt),
            [&filename, "-ln=mksh", "-sr", "-i=2"]
        );
        let ignoring = Shfmt {
            ignore_editorconfig: true,
            ..shfmt
        };
        assert_eq!(
            arguments(Some(&file), &options(true), &ignoring),
            ["-i=2", "-s", "-ci", "-ln=bash"]
        );
    }

    #[test]
    fn an_edit_covers_only_the_lines_that_change() {
        let edit = |old: &str, new: &str| {
            edit(&Document::new(old.into()), new).map(|edit| (edit.range, edit.new_text))
        };
        let range = |from, to| Range::new(Position::new(from, 0), Position::new(to, 0));
        assert_eq!(edit("a\n", "a\n"), None);
        assert_eq!(
            edit("a\n  b\nc\n", "a\nb\nc\n"),
            Some((range(1, 2), "b\n".into()))
        );
        assert_eq!(
            edit("a\n\n\nb\n", "a\n\nb\n"),
            Some((range(2, 3), String::new()))
        );
        assert_eq!(
            edit("a\nb", "a\nb\n"),
            Some((
                Range::new(Position::new(1, 0), Position::new(1, 1)),
                "b\n".into()
            ))
        );
    }
}
