//! Settings, by the names bash-language-server gives them, so an editor set up for it needs no change.
//!
//! They come in layers: the defaults, the environment, `initializationOptions`, then the editor's
//! `bashIde` settings. Each layer changes only what it names, and one that cannot be read is
//! refused whole with a warning, leaving those before it.

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

pub const SECTION: &str = "bashIde";

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// How many of the workspace's scripts are read ahead of being opened; 0 reads none.
    pub background_analysis_max_files: usize,
    pub background_analysis_ignore: Vec<String>,
    /// Report calls that give a function the wrong number of arguments, and commands that nothing
    /// defines.
    pub enable_call_diagnostics: bool,
    /// Report a `source` whose file cannot be worked out.
    pub enable_source_error_diagnostics: bool,
    pub glob_pattern: Trimmed,
    pub log_level: LogLevel,
    /// Offer every script's declarations in every other, rather than only those it sources.
    pub include_all_workspace_symbols: bool,
    pub shellcheck_external_sources: bool,
    pub shellcheck_arguments: Arguments,
    /// Empty turns linting off.
    pub shellcheck_path: Trimmed,
    pub shfmt: Shfmt,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            background_analysis_max_files: 500,
            background_analysis_ignore: vec!["**/node_modules/**".into(), "**/.git/**".into()],
            enable_call_diagnostics: true,
            enable_source_error_diagnostics: false,
            glob_pattern: Trimmed("**/*@(.sh|.inc|.bash|.command)".into()),
            log_level: LogLevel::default(),
            include_all_workspace_symbols: false,
            shellcheck_external_sources: true,
            shellcheck_arguments: Arguments::default(),
            shellcheck_path: Trimmed("shellcheck".into()),
            shfmt: Shfmt::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Shfmt {
    /// Empty turns formatting off.
    pub path: Trimmed,
    pub additional_arguments: Arguments,
    pub ignore_editorconfig: bool,
    #[serde(flatten)]
    pub style: Style,
    pub simplify_code: bool,
}

impl Default for Shfmt {
    fn default() -> Self {
        Self {
            path: Trimmed("shfmt".into()),
            additional_arguments: Arguments::default(),
            ignore_editorconfig: false,
            style: Style::default(),
            simplify_code: false,
        }
    }
}

/// The part of shfmt's settings that `.editorconfig` can hold too.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Style {
    pub language_dialect: Dialect,
    pub binary_next_line: bool,
    pub case_indent: bool,
    pub func_next_line: bool,
    pub keep_padding: bool,
    pub space_redirects: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Dialect {
    #[default]
    Auto,
    Bash,
    Posix,
    Mksh,
    Bats,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    #[default]
    Info,
    Warning,
    Error,
}

/// A setting that means the same with spaces around it.
#[derive(Clone, Debug, PartialEq)]
pub struct Trimmed(pub String);

impl<'de> Deserialize<'de> for Trimmed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(String::deserialize(deserializer)?.trim().to_owned()))
    }
}

/// Command-line arguments, as a list or as one string split at spaces.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Arguments(pub Vec<String>);

impl<'de> Deserialize<'de> for Arguments {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Written {
            Line(String),
            List(Vec<String>),
        }
        let list = match Written::deserialize(deserializer)? {
            Written::Line(line) => line.split(' ').map(str::to_owned).collect(),
            Written::List(list) => list,
        };
        let trimmed = list.iter().map(|argument| argument.trim().to_owned());
        Ok(Self(
            trimmed.filter(|argument| !argument.is_empty()).collect(),
        ))
    }
}

/// The layers read so far. The editor's own settings replace the last set it sent.
#[derive(Default)]
pub struct Layers {
    base: Map<String, Value>,
}

impl Layers {
    /// The environment variables bash-language-server reads.
    pub fn from_environment(variable: impl Fn(&str) -> Option<String>) -> Self {
        let text = |name: &str| variable(name).map(Value::String);
        let flag =
            |name: &str| variable(name).map(|value| Value::Bool(value == "true" || value == "1"));
        let mut shfmt = Map::new();
        let mut base = Map::new();
        let set = |map: &mut Map<String, Value>, key: &str, value: Option<Value>| {
            map.extend(value.map(|value| (key.to_owned(), value)));
        };
        let files = variable("BACKGROUND_ANALYSIS_MAX_FILES").map(|files| {
            files
                .trim()
                .parse::<u64>()
                .map_or(Value::String(files), Value::from)
        });
        set(&mut base, "backgroundAnalysisMaxFiles", files);
        set(
            &mut base,
            "enableSourceErrorDiagnostics",
            flag("ENABLE_SOURCE_ERROR_DIAGNOSTICS"),
        );
        set(
            &mut base,
            "enableCallDiagnostics",
            flag("ENABLE_CALL_DIAGNOSTICS"),
        );
        set(&mut base, "globPattern", text("GLOB_PATTERN"));
        set(
            &mut base,
            "includeAllWorkspaceSymbols",
            flag("INCLUDE_ALL_WORKSPACE_SYMBOLS"),
        );
        set(&mut base, "logLevel", text("BASH_IDE_LOG_LEVEL"));
        set(
            &mut base,
            "shellcheckArguments",
            text("SHELLCHECK_ARGUMENTS"),
        );
        set(
            &mut base,
            "shellcheckExternalSources",
            flag("SHELLCHECK_EXTERNAL_SOURCES"),
        );
        set(&mut base, "shellcheckPath", text("SHELLCHECK_PATH"));
        set(&mut shfmt, "path", text("SHFMT_PATH"));
        set(
            &mut shfmt,
            "ignoreEditorconfig",
            flag("SHFMT_IGNORE_EDITORCONFIG"),
        );
        set(
            &mut shfmt,
            "languageDialect",
            text("SHFMT_LANGUAGE_DIALECT"),
        );
        set(&mut shfmt, "binaryNextLine", flag("SHFMT_BINARY_NEXT_LINE"));
        set(&mut shfmt, "caseIndent", flag("SHFMT_CASE_INDENT"));
        set(&mut shfmt, "funcNextLine", flag("SHFMT_FUNC_NEXT_LINE"));
        set(&mut shfmt, "keepPadding", flag("SHFMT_KEEP_PADDING"));
        set(&mut shfmt, "simplifyCode", flag("SHFMT_SIMPLIFY_CODE"));
        set(&mut shfmt, "spaceRedirects", flag("SHFMT_SPACE_REDIRECTS"));
        base.insert("shfmt".into(), Value::Object(shfmt));
        Self { base }
    }

    /// Adds a layer the later ones build on, if the result can be read.
    pub fn add(&mut self, layer: &Value) -> Result<()> {
        let base = merged(&self.base, layer)?;
        read(&base)?;
        self.base = base;
        Ok(())
    }

    /// The configuration with `layer` on top.
    pub fn with(&self, layer: &Value) -> Result<Config> {
        read(&merged(&self.base, layer)?)
    }
}

fn merged(base: &Map<String, Value>, layer: &Value) -> Result<Map<String, Value>> {
    let mut merged = base.clone();
    if layer.is_null() {
        return Ok(merged);
    }
    for (key, value) in layer.as_object().context("settings are not an object")? {
        match (merged.get_mut(key), value) {
            (Some(Value::Object(below)), Value::Object(value)) => below.extend(value.clone()),
            _ => {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    Ok(merged)
}

fn read(settings: &Map<String, Value>) -> Result<Config> {
    Ok(serde_json::from_value(json!(settings))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_layer_changes_only_what_it_names() {
        let mut layers = Layers::from_environment(|name| match name {
            "SHELLCHECK_PATH" => Some(" /bin/sc ".into()),
            "SHFMT_CASE_INDENT" => Some("1".into()),
            "BACKGROUND_ANALYSIS_MAX_FILES" => Some("7".into()),
            _ => None,
        });
        layers
            .add(&json!({ "shfmt": { "languageDialect": "bash" } }))
            .unwrap();
        let config = layers
            .with(&json!({ "backgroundAnalysisMaxFiles": 0, "unknown": 1 }))
            .unwrap();
        assert_eq!(config.shellcheck_path.0, "/bin/sc");
        assert_eq!(config.background_analysis_max_files, 0);
        assert!(config.shfmt.style.case_indent);
        assert_eq!(config.shfmt.style.language_dialect, Dialect::Bash);
        assert_eq!(config.glob_pattern, Config::default().glob_pattern);
    }

    #[test]
    fn a_layer_that_cannot_be_read_changes_nothing() {
        for layer in [
            json!([]),
            json!("invalid"),
            json!({ "backgroundAnalysisMaxFiles": -1 }),
            json!({ "shfmt": [] }),
            json!({ "shfmt": { "languageDialect": "invalid" } }),
            json!({ "shellcheckArguments": [1] }),
            json!({ "shfmt": { "additionalArguments": null } }),
        ] {
            let mut layers = Layers::default();
            assert!(layers.add(&layer).is_err(), "{layer} was accepted");
            assert_eq!(layers.with(&Value::Null).unwrap(), Config::default());
        }
    }

    #[test]
    fn arguments_are_a_list_or_a_line() {
        for arguments in [json!(" -e  SC1090 "), json!(["-e", " SC1090", ""])] {
            let config = Layers::default()
                .with(&json!({ "shellcheckArguments": arguments }))
                .unwrap();
            assert_eq!(config.shellcheck_arguments.0, ["-e", "SC1090"]);
        }
    }
}
