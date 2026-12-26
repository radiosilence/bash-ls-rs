//! mise's file tasks: where they are kept, and the arguments their `#USAGE` lines declare.

use std::path::Path;

use crate::declarations::{Kind, Symbol};
use crate::document::{Document, Span};

/// The folders mise looks in unless told otherwise, as paths from the project's own.
pub const FOLDERS: [&str; 5] = [
    "mise-tasks",
    ".mise-tasks",
    ".mise/tasks",
    ".config/mise/tasks",
    "mise/tasks",
];

/// The project a task belongs to, which is the folder mise runs it in.
pub fn project(task: &Path) -> Option<&Path> {
    task.ancestors().skip(1).find_map(|folder| {
        let tasks = FOLDERS.iter().find(|tasks| folder.ends_with(tasks))?;
        folder
            .ancestors()
            .nth(Path::new(tasks).components().count())
    })
}

/// The variables mise sets from a task's arguments, each declared by the line that describes it.
///
/// mise reads one block of these lines, which anything but its own markers and bare `#`s ends.
pub fn arguments(document: &Document) -> Vec<Symbol> {
    let mut found = Vec::new();
    // What the braces around a line belong to.
    let mut around: Vec<&str> = Vec::new();
    let mut begun = false;
    let mut start = 0;
    for line in document.text().split_inclusive('\n') {
        let place = start..start + line.trim_end().len();
        start += line.len();
        let Some(said) = marked(line, "USAGE") else {
            if begun && marked(line, "MISE").is_none() && line.trim_end() != "#" {
                break;
            }
            continue;
        };
        begun = true;
        if said == "}" {
            around.pop();
            continue;
        }
        // An `arg` of a flag is the flag's value, which the flag's own variable holds.
        if !around.contains(&"flag")
            && let Some(name) = variable(said)
        {
            found.push(Symbol {
                name,
                kind: Kind::Variable,
                span: Span {
                    start: document.point_at(place.start),
                    end: document.point_at(place.end),
                },
                container: None,
            });
        }
        if said.ends_with('{') {
            around.push(said.split_whitespace().next().unwrap_or_default());
        }
    }
    found
}

/// The values a task's argument can have, if its usage lists them.
pub fn choices(document: &Document, name: &str) -> Option<Vec<String>> {
    if !name.starts_with("usage_") {
        return None;
    }
    let argument = arguments(document)
        .into_iter()
        .find(|argument| argument.name == name)?;
    let mut row = argument.span.start.row;
    let mut said = usage(document.line(row)?)?;
    if after_choices(said).is_none() {
        if !said.ends_with('{') {
            return None;
        }
        loop {
            row += 1;
            said = usage(document.line(row)?)?;
            if said == "}" {
                return None;
            }
            if said.starts_with("choices") {
                break;
            }
        }
    }
    let listed = after_choices(said)?;
    let listed = listed.split('}').next()?;
    let choices: Vec<String> = if listed.contains('"') {
        listed
            .split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect()
    } else {
        listed.split_whitespace().map(str::to_owned).collect()
    };
    (!choices.is_empty()).then_some(choices)
}

pub fn is_argument(document: &Document, name: &str) -> bool {
    name.starts_with("usage_")
        && arguments(document)
            .iter()
            .any(|argument| argument.name == name)
}

/// What a `#USAGE`, `# USAGE` or `# [USAGE]` line says.
pub fn usage(line: &str) -> Option<&str> {
    marked(line, "USAGE")
}

pub fn marked<'l>(line: &'l str, marker: &str) -> Option<&'l str> {
    let rest = line.strip_prefix('#')?.trim_start();
    let said = rest.strip_prefix(marker).or_else(|| {
        rest.strip_prefix('[')?
            .strip_prefix(marker)?
            .strip_prefix(']')
    })?;
    said.starts_with(char::is_whitespace).then(|| said.trim())
}

/// What follows `choices`, but for one in quotes, as in a sentence of help.
fn after_choices(said: &str) -> Option<&str> {
    said.match_indices("choices")
        .find(|(at, _)| said[..*at].matches('"').count().is_multiple_of(2))
        .map(|(at, found)| &said[at + found.len()..])
}

/// `usage_dry_run` from `flag "-n --dry-run"`, `usage_file` from `arg "<file>"`.
fn variable(said: &str) -> Option<String> {
    let (kind, rest) = said.split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let written = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split_whitespace().next()?,
    };
    let name = match kind {
        // `<file>`, `[file]…`, `[files...]`, `-- <file>` or `[-- file]`. Of several, the first names it.
        "arg" => written
            .split(['>', ']'])
            .next()?
            .trim_matches(|c: char| "<[.…-".contains(c) || c.is_whitespace()),
        // `-o --output <file>`, `--output=<file>`, or `out: --output <file>`, which names it `out`.
        "flag" => {
            let mut words = written.split_whitespace();
            let named = words.clone().next().and_then(|word| word.strip_suffix(':'));
            named
                .or_else(|| words.clone().find_map(|word| word.strip_prefix("--")))
                .or_else(|| words.find_map(|word| word.strip_prefix('-')))?
                .split(['=', '[', '<', '.', '…'])
                .next()?
        }
        _ => return None,
    };
    let is_name = |character: char| character.is_ascii_alphanumeric() || "-_".contains(character);
    (!name.is_empty() && name.chars().all(is_name)).then(|| format!("usage_{}", snake(name)))
}

/// `api_key` from `api-key`, `apiKey` or `API_KEY`, as usage writes it.
fn snake(name: &str) -> String {
    let letters: Vec<char> = name.chars().collect();
    let mut written = String::new();
    // Digits belong to the letters before them.
    let mut after_lowercase = false;
    for (at, letter) in letters.iter().enumerate() {
        if "-_".contains(*letter) {
            if !written.is_empty() && !written.ends_with('_') {
                written.push('_');
            }
            continue;
        }
        let starts_word = letter.is_uppercase()
            && (after_lowercase || letters.get(at + 1).is_some_and(|next| next.is_lowercase()));
        if letter.is_alphabetic() {
            after_lowercase = letter.is_lowercase();
        }
        if starts_word && !written.is_empty() && !written.ends_with('_') {
            written.push('_');
        }
        written.push(letter.to_ascii_lowercase());
    }
    written.trim_end_matches('_').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_lines_declare_variables() {
        let document = Document::new(
            "#!/usr/bin/env bash\n\
             #MISE description=\"Release\"\n\
             #USAGE arg \"<version>\" help=\"patch, minor or major\"\n\
             # USAGE arg \"[files]...\" var=#true\n\
             # [USAGE] flag \"-n --dry-run\" help=\"Change nothing\"\n\
             #USAGE flag \"-o --output <file>\"\n\
             #USAGE flag \"-v\"\n\
             #USAGE arg <api-key> {\n\
             #USAGE   choices \"a\" \"b\"\n\
             #USAGE }\n\
             #USAGE complete \"version\" run=\"echo\"\n\
             #\n\
             #MISE quiet=true\n\
             #USAGE flag \"--user\" {\n\
             #USAGE   arg \"<no>\"\n\
             #USAGE }\n\
             #USAGE arg \"<FILE>\"\n\
             #USAGE arg \"<apiHTTPToken>\"\n\
             #USAGE arg \"<s3Bucket>\"\n\
             #USAGE arg \"<from> <to>\"\n\
             #USAGE flag \"--log=<file>\"\n\
             #USAGE flag \"--colour[=<when>]\"\n\
             #USAGE flag \"out: -o --destination <file>\"\n\
             #USAGE arg \"[more...]\"\n\
             #USAGE arg \"[-- rest]\"\n\
             # NOUSAGE arg \"<no>\"\n\
             #USAGE arg \"<no>\"\n"
                .into(),
        );
        let names: Vec<_> = arguments(&document)
            .into_iter()
            .map(|argument| argument.name)
            .collect();
        assert_eq!(
            names,
            [
                "usage_version",
                "usage_files",
                "usage_dry_run",
                "usage_output",
                "usage_v",
                "usage_api_key",
                "usage_user",
                "usage_file",
                "usage_api_http_token",
                "usage_s3_bucket",
                "usage_from",
                "usage_log",
                "usage_colour",
                "usage_out",
                "usage_more",
                "usage_rest"
            ]
        );
    }

    #[test]
    fn a_task_belongs_to_the_folder_its_tasks_are_in() {
        for (task, folder) in [
            ("/a/mise-tasks/b", Some("/a")),
            ("/a/mise-tasks/b/c", Some("/a")),
            ("/a/.config/mise/tasks/b", Some("/a")),
            ("/a/.mise/tasks/b/c", Some("/a")),
            ("/a/tasks/b", None),
            ("/a/mise-tasks", None),
        ] {
            assert_eq!(project(Path::new(task)), folder.map(Path::new), "{task}");
        }
    }
}
