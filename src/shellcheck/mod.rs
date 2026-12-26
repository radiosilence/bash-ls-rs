//! Running ShellCheck as the script is typed.
//!
//! There is no pause before a run: ShellCheck takes about 25 ms on a short script, so each change
//! starts one at once and stops the one it replaces. A few workers share the runs, so opening many
//! scripts does not start as many processes.

mod actions;
pub mod directive;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use lsp_types::{
    CodeActionOrCommand, CodeDescription, Diagnostic, DiagnosticSeverity, DiagnosticTag,
    NumberOrString, Position, Range, TextEdit, Url,
};
use serde::Deserialize;

use crate::document::Document;
use crate::process::{self, Finished};
use crate::{shebang, tasks};

pub use actions::{FIX_ALL, actions, command_at, fix_all, unique};

/// Longer than any script should need; without it one that follows many sources could run on.
const LIMIT: Duration = Duration::from_secs(10);

/// How a run is set up, which is the same for every script.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub program: String,
    pub arguments: Vec<String>,
    /// Whether it reads the files a script sources.
    pub external_sources: bool,
    pub root: Option<PathBuf>,
}

/// One script to lint, at one version.
struct Job {
    uri: Url,
    version: i32,
    text: String,
    settings: Arc<Settings>,
    missing: Arc<AtomicBool>,
    cancelled: Receiver<()>,
}

/// A finished run. One that failed has no findings, and one that was replaced is not reported.
pub struct Linted {
    pub uri: Url,
    pub version: i32,
    settings: Arc<Settings>,
    pub findings: Vec<Finding>,
}

pub struct Linter {
    settings: Arc<Settings>,
    /// Set once the program turns out not to exist, so that it is looked for once.
    missing: Arc<AtomicBool>,
    jobs: Sender<Job>,
    /// Dropping a script's sender cancels its run.
    running: HashMap<Url, Sender<()>>,
}

impl Linter {
    pub fn new(settings: Settings, report: impl Fn(Linted) + Clone + Send + 'static) -> Self {
        let (jobs, queue) = unbounded::<Job>();
        let workers =
            std::thread::available_parallelism().map_or(2, |cores| (cores.get() / 2).clamp(1, 4));
        for _ in 0..workers {
            let (queue, report) = (queue.clone(), report.clone());
            std::thread::spawn(move || {
                for job in queue {
                    match job.run() {
                        Ok(Some(linted)) => report(linted),
                        Ok(None) => {}
                        Err(error) => {
                            tracing::error!("ShellCheck failed on {}: {error:#}", job.uri);
                            report(job.nothing());
                        }
                    }
                }
            });
        }
        Self {
            settings: Arc::new(settings),
            missing: Arc::default(),
            jobs,
            running: HashMap::new(),
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Lints this version of a script in place of any earlier one.
    pub fn lint(&mut self, uri: &Url, version: i32, text: &str) {
        let (cancel, cancelled) = bounded(0);
        self.running.insert(uri.clone(), cancel);
        let job = Job {
            uri: uri.clone(),
            version,
            text: text.to_owned(),
            settings: self.settings.clone(),
            missing: self.missing.clone(),
            cancelled,
        };
        self.jobs
            .send(job)
            .expect("the workers run for as long as this sender exists");
    }

    /// Whether a run was this linter's, not one's that a change of settings has replaced.
    pub fn ran(&self, linted: &Linted) -> bool {
        Arc::ptr_eq(&self.settings, &linted.settings)
    }

    pub fn cancel(&mut self, uri: &Url) {
        self.running.remove(uri);
    }
}

impl Job {
    fn nothing(&self) -> Linted {
        Linted {
            uri: self.uri.clone(),
            version: self.version,
            settings: self.settings.clone(),
            findings: Vec::new(),
        }
    }

    fn run(&self) -> Result<Option<Linted>> {
        let nothing = self.nothing();
        if self.cancelled.try_recv() == Err(crossbeam_channel::TryRecvError::Disconnected) {
            return Ok(None);
        }
        let shell = shebang::shell(&self.uri, &self.text);
        // ShellCheck reports a stated shell it does not support better than silence would.
        let lintable = matches!(
            shell.name.as_str(),
            "sh" | "bash" | "dash" | "ksh" | "busybox"
        );
        if self.missing.load(Ordering::Relaxed) || !(shell.stated || lintable) {
            return Ok(Some(nothing));
        }

        let Settings {
            program,
            arguments,
            external_sources,
            root,
        } = &*self.settings;
        let mut command = Command::new(program);
        let chooses_shell = arguments
            .iter()
            .any(|argument| argument.starts_with("--shell") || argument.starts_with("-s"));
        if !shell.stated && !chooses_shell {
            command.arg(format!("--shell={}", shell.name));
        }
        command.arg("--format=json1");
        if *external_sources {
            command.arg("--external-sources");
        }
        let file = self.uri.to_file_path().ok();
        for folder in root
            .as_deref()
            .into_iter()
            .chain(file.as_deref().and_then(Path::parent))
            .chain(file.as_deref().and_then(tasks::project))
        {
            command.arg(format!("--source-path={}", folder.display()));
        }
        command.args(arguments).arg("-");

        let (stdout, stderr) =
            match process::run(command, self.text.clone(), LIMIT, Some(&self.cancelled))? {
                Finished::Exited { stdout, stderr, .. } => (stdout, stderr),
                Finished::Missing => {
                    if !self.missing.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            "there is no program \"{program}\", so scripts are not linted"
                        );
                    }
                    return Ok(Some(nothing));
                }
                Finished::Stopped { timed_out: true } => {
                    bail!("stopped after {} s", LIMIT.as_secs())
                }
                Finished::Stopped { timed_out: false } => return Ok(None),
            };
        // It exits with 1 when it has findings, so only its output says whether it worked.
        let mut report: Report =
            serde_json::from_str(&stdout).with_context(|| format!("it said: {}", stderr.trim()))?;
        report
            .comments
            .retain(|finding| !is_argument(finding, &self.text));
        Ok(Some(Linted {
            findings: report.comments,
            ..nothing
        }))
    }
}

/// Whether a finding is that nothing assigns a variable (SC2154) which mise sets for the task.
fn is_argument(finding: &Finding, text: &str) -> bool {
    finding.code == 2154
        && finding
            .message
            .split_whitespace()
            .next()
            .is_some_and(|name| {
                name.starts_with("usage_")
                    && tasks::is_argument(&Document::new(text.to_owned()), name)
            })
}

#[derive(Deserialize)]
struct Report {
    comments: Vec<Finding>,
}

/// ShellCheck's `json1` comment. Lines and columns count from 1, and columns count characters.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    #[serde(flatten)]
    at: Place,
    level: String,
    code: u32,
    message: String,
    fix: Option<Fix>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Place {
    line: u32,
    column: u32,
    end_line: u32,
    end_column: u32,
}

#[derive(Clone, Debug, Deserialize)]
struct Fix {
    replacements: Vec<Replacement>,
}

#[derive(Clone, Debug, Deserialize)]
struct Replacement {
    #[serde(flatten)]
    at: Place,
    replacement: String,
}

impl Place {
    fn range(self, document: &Document) -> Range {
        let position = |line: u32, column: u32| {
            let line = line.saturating_sub(1);
            let text = document.line(line as usize).unwrap_or_default();
            let units: usize = text
                .chars()
                .take(column.saturating_sub(1) as usize)
                .map(char::len_utf16)
                .sum();
            Position::new(line, u32::try_from(units).unwrap_or(u32::MAX))
        };
        Range::new(
            position(self.line, self.column),
            position(self.end_line, self.end_column),
        )
    }
}

/// A finding as the editor shows it, and what can be done about it.
pub struct Reported {
    pub id: String,
    pub diagnostic: Diagnostic,
    pub actions: Vec<CodeActionOrCommand>,
    /// The edits of its own fix, for fixing everything at once.
    pub fix: Option<Vec<TextEdit>>,
}

impl Finding {
    fn diagnostic(&self, document: &Document) -> (String, Diagnostic) {
        let range = self.at.range(document);
        let Range { start, end } = range;
        let id = format!(
            "shellcheck|{}|{}:{}-{}:{}",
            self.code, start.line, start.character, end.line, end.character
        );
        let diagnostic = Diagnostic {
            range,
            severity: Some(match self.level.as_str() {
                "warning" => DiagnosticSeverity::WARNING,
                "info" => DiagnosticSeverity::INFORMATION,
                "style" => DiagnosticSeverity::HINT,
                _ => DiagnosticSeverity::ERROR,
            }),
            code: Some(NumberOrString::String(format!("SC{}", self.code))),
            code_description: Url::parse(&format!(
                "https://www.shellcheck.net/wiki/SC{}",
                self.code
            ))
            .ok()
            .map(|href| CodeDescription { href }),
            source: Some("shellcheck".into()),
            message: self.message.clone(),
            // What is never used or reached, which editors fade.
            tags: matches!(self.code, 2034 | 2317 | 2329).then(|| vec![DiagnosticTag::UNNECESSARY]),
            data: Some(serde_json::json!({ "id": id })),
            ..Diagnostic::default()
        };
        (id, diagnostic)
    }
}
