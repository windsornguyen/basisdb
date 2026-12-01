//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Runs sqllogictest files on BasisDB's in-process session and counts, per
//! record, whether it passed, failed or was refused as unsupported.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use basisdb_mvcc::Value;
use basisdb_sql::logical::LType;
use basisdb_sql::session::Output;
use sqllogictest::{
    Condition, Control, DB, DBOutput, DefaultColumnType, ParseError, Record, RecordOutput,
    ResultMode, Runner, TestError, TestErrorKind,
};

use crate::engine::{InProcess, StatementError};

/// The engine name `onlyif` and `skipif` match, since BasisDB targets
/// Postgres semantics.
const ENGINE: &str = "postgresql";

/// The SQLSTATE of a construct BasisDB refuses rather than approximates.
const UNSUPPORTED: &str = "0A000";

const UNDEFINED_TABLE: &str = "42P01";

/// The reason given for a record whose table was never created because an
/// earlier statement was refused.
const REFUSED_SETUP: &str = "Its table was not created, because an earlier statement was refused.";

/// The error a record carries, which the crate does not export by name.
type AnyError = Arc<dyn std::error::Error + Send + Sync>;

/// BasisDB's session as the runner's database.
pub struct Session(InProcess);

/// A statement that did not run, or a session that did not start.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("The in-process session did not start: {0}")]
    Start(#[from] std::io::Error),
    #[error(transparent)]
    Statement(#[from] StatementError),
}

impl DB for Session {
    type Error = SessionError;
    type ColumnType = DefaultColumnType;

    fn run(&mut self, sql: &str) -> Result<DBOutput<DefaultColumnType>, SessionError> {
        Ok(match self.0.execute(sql)? {
            Output::Rows { columns, rows } => DBOutput::Rows {
                types: columns.iter().map(|(_, ty)| column_type(*ty)).collect(),
                rows: rows.iter().map(|row| row.iter().map(format_value).collect()).collect(),
            },
            Output::Affected { rows, .. } => DBOutput::StatementComplete(rows),
            Output::Done { .. } => DBOutput::StatementComplete(0),
        })
    }

    fn engine_name(&self) -> &str {
        ENGINE
    }

    fn error_sql_state(err: &SessionError) -> Option<String> {
        match err {
            SessionError::Start(_) => None,
            SessionError::Statement(e) => Some(e.sqlstate().to_owned()),
        }
    }
}

fn column_type(ty: LType) -> DefaultColumnType {
    match ty {
        LType::Int | LType::Numeric | LType::Bool => DefaultColumnType::Integer,
        LType::Text => DefaultColumnType::Text,
        _ => DefaultColumnType::Any,
    }
}

/// A value as the corpus writes it, which follows SQLite: truth values are
/// integers and an empty string is spelled out.
fn format_value(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Bool(b) => u8::from(*b).to_string(),
        Value::Int(n) => n.to_string(),
        Value::Float(x) => format!("{:.3}", x.get()),
        Value::Str(s) if s.is_empty() => "(empty)".into(),
        Value::Str(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

/// What the records of one file did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileReport {
    pub records: usize,
    pub passed: usize,
    pub failed: usize,
    /// Records BasisDB refused with SQLSTATE 0A000, or that read a table an
    /// earlier refusal left uncreated.
    pub refused: usize,
    /// Records `onlyif` or `skipif` keep from Postgres.
    pub skipped: usize,
    pub first_failure: Option<u32>,
}

/// How many records each refusal reason accounts for.
pub type Reasons = BTreeMap<String, usize>;

/// A file the runner could not read.
#[derive(Debug, thiserror::Error)]
pub enum SltError {
    #[error("The file could not be read: {0}")]
    Read(#[from] std::io::Error),
    #[error("The file does not parse as sqllogictest: {0}")]
    Parse(#[from] ParseError),
    /// Only statements and queries may fail, so any other record failing
    /// means the file uses a directive this runner does not handle.
    #[error("A record that is not a statement or a query failed: {0}")]
    Record(#[from] TestError),
}

enum Verdict {
    Passed,
    Failed(u32),
    Refused(String),
    Skipped,
}

/// Runs every record of `path` on a fresh session, adding each refusal's
/// reason to `reasons`.
pub fn run_file(path: &Path, reasons: &mut Reasons) -> Result<FileReport, SltError> {
    let script = trim_conditions(&basisdb_core::fs::read_to_string(path)?);
    let name = path.display().to_string();
    let records = sqllogictest::parse_with_name::<DefaultColumnType>(&script, name)?;
    let mut runner = Runner::new(|| async { Ok(Session(InProcess::new()?)) });
    // The corpus writes one value per line, as the reference runner prints them.
    runner.run(Record::Control(Control::ResultMode(ResultMode::ValueWise)))?;
    let mut halts = Halts::default();
    let mut report = FileReport::default();
    let mut refused_before = false;
    for mut record in records {
        match &mut record {
            Record::Condition(condition) => halts.pending.push(condition.clone()),
            Record::Halt { .. } if halts.stops() => break,
            Record::Halt { .. } => {}
            Record::Statement { conditions, .. } | Record::Query { conditions, .. } => {
                halts.strip(conditions);
                let verdict = judge(runner.run(record), refused_before);
                refused_before |= matches!(verdict, Verdict::Refused(_));
                report.count(verdict, reasons);
            }
            _ => {
                runner.run(record)?;
            }
        }
    }
    Ok(report)
}

/// The reference runner reads only a condition's label, so text after it,
/// such as a trailing comment, is dropped before the stricter parser sees it.
fn trim_conditions(script: &str) -> String {
    let mut trimmed = String::with_capacity(script.len());
    for line in script.lines() {
        let mut tokens = line.split_whitespace();
        match (tokens.next(), tokens.next()) {
            (Some(directive @ ("onlyif" | "skipif")), Some(label)) => {
                trimmed.push_str(directive);
                trimmed.push(' ');
                trimmed.push_str(label);
            }
            _ => trimmed.push_str(line),
        }
        trimmed.push('\n');
    }
    trimmed
}

/// The parser leaves the conditions before a `halt` pending, so they land on
/// the next record. This applies them to the halt instead.
#[derive(Default)]
struct Halts {
    pending: Vec<Condition>,
    leaked: usize,
}

impl Halts {
    /// Whether the halt just read applies to Postgres.
    fn stops(&mut self) -> bool {
        let stops = self.pending.iter().all(applies);
        self.leaked += self.pending.len();
        self.pending.clear();
        stops
    }

    /// Drops the conditions a halt already consumed from the next record.
    fn strip(&mut self, conditions: &mut Vec<Condition>) {
        conditions.drain(..self.leaked.min(conditions.len()));
        self.leaked = 0;
        self.pending.clear();
    }
}

fn applies(condition: &Condition) -> bool {
    match condition {
        Condition::OnlyIf { label } => label == ENGINE,
        Condition::SkipIf { label } => label != ENGINE,
    }
}

fn judge(
    result: Result<RecordOutput<DefaultColumnType>, TestError>,
    refused_before: bool,
) -> Verdict {
    let error = match &result {
        Ok(RecordOutput::Nothing) => return Verdict::Skipped,
        Ok(RecordOutput::Statement { error, .. } | RecordOutput::Query { error, .. }) => {
            error.clone()
        }
        Ok(_) => None,
        Err(e) => match e.kind() {
            TestErrorKind::Fail { err, .. } | TestErrorKind::ErrorMismatch { err, .. } => Some(err),
            _ => None,
        },
    };
    if let Some(reason) = error.and_then(|e| refusal(&e, refused_before)) {
        return Verdict::Refused(reason);
    }
    match result {
        Ok(_) => Verdict::Passed,
        Err(e) => Verdict::Failed(e.location().line()),
    }
}

/// Why BasisDB refused a statement, if the error is a refusal. An expected
/// error met by a refusal counts as refused, so refusals never pass.
fn refusal(error: &AnyError, refused_before: bool) -> Option<String> {
    let Some(SessionError::Statement(e)) = error.downcast_ref::<SessionError>() else {
        return None;
    };
    match e.sqlstate() {
        UNSUPPORTED => Some(e.to_string()),
        UNDEFINED_TABLE if refused_before => Some(REFUSED_SETUP.into()),
        _ => None,
    }
}

impl FileReport {
    fn count(&mut self, verdict: Verdict, reasons: &mut Reasons) {
        match verdict {
            Verdict::Skipped => {
                self.skipped += 1;
                return;
            }
            Verdict::Passed => self.passed += 1,
            Verdict::Failed(line) => {
                self.failed += 1;
                self.first_failure.get_or_insert(line);
            }
            Verdict::Refused(reason) => {
                self.refused += 1;
                *reasons.entry(reason).or_default() += 1;
            }
        }
        self.records += 1;
    }

    fn add(&mut self, other: &FileReport) {
        self.records += other.records;
        self.passed += other.passed;
        self.failed += other.failed;
        self.refused += other.refused;
        self.skipped += other.skipped;
    }
}

/// The reports of a set of files, written as Markdown tables.
pub struct Summary<'a> {
    pub files: &'a [(String, FileReport)],
    pub reasons: &'a Reasons,
    /// How many refusal reasons to list, most frequent first.
    pub top: usize,
}

impl fmt::Display for Summary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "| File | Records | Passed | Failed | Refused | Skipped | First failure |")?;
        writeln!(f, "|---|--:|--:|--:|--:|--:|--:|")?;
        let mut total = FileReport::default();
        for (name, report) in self.files {
            let line = report.first_failure.map_or("-".into(), |line| line.to_string());
            write_row(f, name, report, &line)?;
            total.add(report);
        }
        write_row(f, "**Total**", &total, "")?;
        writeln!(
            f,
            "\nPassed {} of {} records run ({}), refused {} ({}).",
            total.passed,
            total.records,
            percent(total.passed, total.records),
            total.refused,
            percent(total.refused, total.records),
        )?;
        let mut reasons: Vec<_> = self.reasons.iter().collect();
        reasons.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        writeln!(f, "\n| Refusal | Records |\n|---|--:|")?;
        for (reason, count) in reasons.into_iter().take(self.top) {
            writeln!(f, "| {} | {count} |", reason.replace('|', "\\|"))?;
        }
        Ok(())
    }
}

/// `part` of `whole` as a percentage with one decimal.
fn percent(part: usize, whole: usize) -> String {
    let tenths = part * 1000 / whole.max(1);
    format!("{}.{}%", tenths / 10, tenths % 10)
}

fn write_row(f: &mut fmt::Formatter<'_>, name: &str, r: &FileReport, line: &str) -> fmt::Result {
    writeln!(
        f,
        "| {name} | {} | {} | {} | {} | {} | {line} |",
        r.records, r.passed, r.failed, r.refused, r.skipped
    )
}
