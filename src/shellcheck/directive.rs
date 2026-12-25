//! ShellCheck's directives: `# shellcheck disable=SC2086 source=lib.sh`.

/// What a directive comment says that matters here.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Directives {
    pub source: Option<String>,
    pub source_path: Option<String>,
    pub shell: Option<String>,
    disabled: Vec<String>,
}

impl Directives {
    pub fn parse(comment: &str) -> Self {
        let mut directives = Self::default();
        let Some(rest) = body(comment) else {
            return directives;
        };
        for (key, value) in rest
            .split('#')
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|word| word.split_once('='))
            .filter(|(_, value)| !value.is_empty())
        {
            let first = |slot: &mut Option<String>| {
                slot.get_or_insert_with(|| value.to_owned());
            };
            match key {
                "source" => first(&mut directives.source),
                "source-path" => first(&mut directives.source_path),
                "shell" => first(&mut directives.shell),
                "disable" => directives
                    .disabled
                    .extend(value.split(',').map(str::to_owned)),
                _ => {}
            }
        }
        directives
    }

    pub fn disables(&self, code: u32) -> bool {
        self.disabled
            .iter()
            .any(|rule| covers(rule, code) == Some(true))
    }
}

/// What follows `# shellcheck ` in a comment.
fn body(comment: &str) -> Option<&str> {
    let rest = comment
        .strip_prefix('#')?
        .trim_start()
        .strip_prefix("shellcheck")?;
    rest.starts_with(char::is_whitespace)
        .then(|| rest.trim_start())
}

/// Whether `rule` (`SC2086`, `2086`, `SC2000-SC2099` or `all`) covers `code`; none if it is not a rule.
fn covers(rule: &str, code: u32) -> Option<bool> {
    if rule == "all" {
        return Some(true);
    }
    let number = |rule: &str| {
        let digits = rule.strip_prefix("SC").unwrap_or(rule);
        (digits.len() == 4)
            .then(|| digits.parse::<u32>().ok())
            .flatten()
    };
    match rule.split_once('-') {
        Some((start, end)) => Some((number(start)?..=number(end)?).contains(&code)),
        None => Some(number(rule)? == code),
    }
}

/// What adding a rule to a line that may hold a `disable` list comes to.
#[derive(Debug, PartialEq, Eq)]
pub enum Extended {
    /// The line has no list that can be added to.
    NoList,
    Covered,
    Line(String),
}

/// Adds `code` to a line's `disable` list, leaving the rest of the line as it is.
pub fn disable(line: &str, code: u32) -> Extended {
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    let Some(rest) = body(&line[indent..]).filter(|_| !line.ends_with('\\')) else {
        return Extended::NoList;
    };
    let mut at = line.len() - rest.len();
    for word in words(rest) {
        let start = at + word.start;
        let word = &rest[word];
        if word.starts_with('#') {
            break;
        }
        let Some(list) = word.strip_prefix("disable=") else {
            continue;
        };
        let Some(covered) = list
            .split(',')
            .map(|rule| covers(rule, code))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        if covered.contains(&true) {
            return Extended::Covered;
        }
        let added = format!("SC{code}");
        let mut rules: Vec<&str> = list.split(',').chain([added.as_str()]).collect();
        rules.sort_by_key(|rule| {
            rule.trim_start_matches("SC")
                .get(..4)
                .and_then(|digits| digits.parse::<u32>().ok())
        });
        at = start + "disable=".len();
        return Extended::Line(format!(
            "{}{}{}",
            &line[..at],
            rules.join(","),
            &line[at + list.len()..]
        ));
    }
    Extended::NoList
}

/// The words of a directive. A quoted path is part of one word, whatever it contains.
fn words(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut words = Vec::new();
    let mut start = None;
    let mut quote = None;
    for (at, character) in text.char_indices() {
        match quote {
            Some(open) if character == open => quote = None,
            Some(_) => {}
            None if character.is_whitespace() => {
                words.extend(start.take().map(|start| start..at));
                continue;
            }
            None if matches!(character, '"' | '\'') => quote = Some(character),
            None => {}
        }
        start.get_or_insert(at);
    }
    words.extend(start.map(|start| start..text.len()));
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directive_is_read_up_to_its_explanation() {
        let directives =
            Directives::parse("# shellcheck disable=SC1090,SC2000-SC2002 source=a.sh # shell=dash");
        assert!(
            directives.disables(1090) && directives.disables(2001) && !directives.disables(2003)
        );
        assert_eq!(directives.source.as_deref(), Some("a.sh"));
        assert_eq!(directives.shell, None);
    }

    #[test]
    fn a_directive_without_a_value_does_not_hide_a_later_one() {
        let directives = Directives::parse("# shellcheck source= shell= source=a.sh");
        assert_eq!(directives.source.as_deref(), Some("a.sh"));
        assert_eq!(directives.shell, None);
    }

    #[test]
    fn other_comments_are_not_directives() {
        for comment in [
            "# a comment",
            "# shellcheckdisable=SC1000",
            "# see shellcheck disable=SC1000",
        ] {
            assert_eq!(
                Directives::parse(comment),
                Directives::default(),
                "{comment}"
            );
        }
    }

    #[test]
    fn a_rule_is_added_in_order_and_the_rest_of_the_line_is_kept() {
        let line = |line: &str| Extended::Line(line.to_owned());
        assert_eq!(
            disable("# shellcheck disable=SC2086", 2034),
            line("# shellcheck disable=SC2034,SC2086")
        );
        assert_eq!(
            disable(
                "\t#shellcheck source=\"a # b.sh\" disable=SC1000 # why",
                2034
            ),
            line("\t#shellcheck source=\"a # b.sh\" disable=SC1000,SC2034 # why"),
        );
        assert_eq!(
            disable("# shellcheck disable=SC2000-SC2100", 2034),
            Extended::Covered
        );
        assert_eq!(disable("# shellcheck disable=all", 2034), Extended::Covered);
        assert_eq!(
            disable("# shellcheck shell=bash # disable=SC1000", 2034),
            Extended::NoList
        );
        assert_eq!(
            disable("# shellcheck disable=$RULES", 2034),
            Extended::NoList
        );
        assert_eq!(
            disable("# shellcheck disable=SC1000 \\", 2034),
            Extended::NoList
        );
    }
}
