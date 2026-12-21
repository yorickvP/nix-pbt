//! Property-based and differential testing of Nix builtins.
//!
//! Every property builds a Nix expression, evaluates it with each configured
//! evaluator (see [`eval`]), and checks that
//!
//! 1. no evaluator crashed or timed out,
//! 2. all evaluators agree with the first one (the *reference*), and
//! 3. the result matches the Rust model of the builtin, when there is one.
//!
//! With `NIX_PBT_MODEL_REPORT`, an agreed value or evaluation error that
//! contradicts the model is recorded separately. See [`check`].
//!
//! Evaluation errors are compared only by *whether* an error happened, never
//! by message, since messages differ legitimately between implementations.

pub mod eval;
pub mod generators;
pub mod store;
pub mod value;

pub use eval::{Evaluator, Outcome, evaluators};
pub use generators::*;
pub use value::{
    NixValue, nix_eq, nix_float_literal, nix_int_literal, nix_list, nix_string_literal,
};

use serde_json::Value as Json;
use std::fmt::Write as _;

/// What the model says an expression should evaluate to.
#[derive(Debug, Clone)]
pub enum Expect {
    /// Evaluates to this value (compared via its JSON form).
    Value(Json),
    /// Throws an evaluation error.
    Error,
    /// No model for this input: only check that the evaluators agree.
    Unspecified,
}

impl Expect {
    pub fn value(v: impl Into<Json>) -> Self {
        Expect::Value(v.into())
    }
}

impl<T: Into<Json>, E> From<Result<T, E>> for Expect {
    fn from(r: Result<T, E>) -> Self {
        match r {
            Ok(v) => Expect::Value(v.into()),
            Err(_) => Expect::Error,
        }
    }
}

/// Evaluate `expr` on every evaluator and check the three properties above.
///
/// Set `NIX_PBT_MODEL_REPORT` to a JSON lines file to keep checking
/// agreement against a reference that differs from the model. This
/// requires at least two evaluators and also applies to [`check_true`].
///
/// Panics (failing the Hegel test case) with a report listing each
/// evaluator's outcome on failure. Otherwise returns the reference
/// evaluator's outcome, for properties that build on it.
pub fn check(expr: &str, expect: impl Into<Expect>) -> Outcome {
    check_with(expr, expect.into(), eval::eval_all)
}

/// [`check`], with the evaluators running one after the other.
///
/// For fresh git repositories: while read-write fix adds a tree to the store
/// at the same time, a long-running CppNix session sometimes reads an empty
/// `flake.nix` from it ("syntax error, unexpected end of file"). Not
/// reproduced outside the harness yet.
pub fn check_one_at_a_time(expr: &str, expect: impl Into<Expect>) -> Outcome {
    check_with(expr, expect.into(), eval::eval_each)
}

fn check_with(expr: &str, expect: Expect, eval: fn(&[Evaluator], &str) -> Vec<Outcome>) -> Outcome {
    let evs = evaluators();
    let report = model_report(evs.len());
    let outcomes = eval(evs, expr);
    log(evs, expr, &outcomes);

    if let Some(report) = report
        && model_only_mismatch(&expect, &outcomes)
    {
        use std::io::Write;
        let entry = serde_json::json!({
            "expr": expr,
            "reference": evs[0].name,
            "outcome": outcomes[0].describe(),
            "model": describe_expect(&expect),
        });
        let mut line = entry.to_string();
        line.push('\n');
        report
            .lock()
            .unwrap()
            .write_all(line.as_bytes())
            .unwrap_or_else(|e| panic!("NIX_PBT_MODEL_REPORT: {e}"));
        return outcomes.into_iter().next().unwrap();
    }

    let mut problems = Vec::new();
    let reference = &outcomes[0];
    for (ev, out) in evs.iter().zip(&outcomes) {
        if let Outcome::Crash(_) = out {
            problems.push(format!("{} crashed or timed out", ev.name));
        } else if !out.agrees_with(reference) {
            problems.push(format!("{} disagrees with {}", ev.name, evs[0].name));
        }
        if !matches_model(&expect, out) {
            problems.push(format!("{} disagrees with the model", ev.name));
        }
    }

    if !problems.is_empty() {
        let mut report = String::new();
        let _ = writeln!(report, "\nexpression:\n  {expr}\n");
        let _ = writeln!(report, "model:\n  {}\n", describe_expect(&expect));
        for (ev, out) in evs.iter().zip(&outcomes) {
            let _ = writeln!(report, "{}:\n  {}\n", ev.name, out.describe());
        }
        let _ = write!(report, "problems:\n  {}", problems.join("\n  "));
        panic!("{report}");
    }
    outcomes.into_iter().next().unwrap()
}

fn matches_model(expect: &Expect, out: &Outcome) -> bool {
    match (expect, out) {
        (Expect::Unspecified, _) => true,
        (Expect::Error, Outcome::Error(_)) => true,
        (Expect::Value(want), Outcome::Value(got)) => want == got,
        _ => false,
    }
}

fn model_only_mismatch(expect: &Expect, outcomes: &[Outcome]) -> bool {
    let [reference, subjects @ ..] = outcomes else {
        return false;
    };
    !subjects.is_empty()
        && matches!(reference, Outcome::Error(_) | Outcome::Value(_))
        && !matches_model(expect, reference)
        && subjects.iter().all(|out| out.agrees_with(reference))
}

#[test]
fn report_only_unanimous_model_mismatches() {
    use Outcome::{Crash, Error, Unparseable, Value};
    let value = || Value(1.into());
    let error = || Error("rejected".into());
    let report = |outcomes: &[Outcome]| model_only_mismatch(&Expect::Error, outcomes);
    assert!(report(&[value(), value()]));
    assert!(model_only_mismatch(
        &Expect::value(1),
        &[error(), Error("another diagnostic".into())]
    ));
    assert!(!report(&[value()]));
    assert!(!report(&[error(), error()]));
    assert!(!report(&[value(), Value(2.into())]));
    assert!(!report(&[value(), value(), error()]));
    assert!(!report(&[value(), Crash("timeout".into())]));
    assert!(!report(&[Crash("signal".into()), error()]));
    let invalid = || Unparseable("bad JSON".into());
    assert!(!report(&[invalid(), invalid()]));
    assert!(!model_only_mismatch(
        &Expect::Unspecified,
        &[value(), value()]
    ));
}

fn model_report(count: usize) -> Option<&'static std::sync::Mutex<std::fs::File>> {
    use std::sync::{Mutex, OnceLock};
    static REPORT: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
    REPORT
        .get_or_init(|| {
            let path = std::env::var_os("NIX_PBT_MODEL_REPORT")?;
            assert!(
                count >= 2,
                "NIX_PBT_MODEL_REPORT requires at least two evaluators"
            );
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap_or_else(|e| panic!("NIX_PBT_MODEL_REPORT: {e}"));
            Some(Mutex::new(file))
        })
        .as_ref()
}

/// A named command from a `name=command args...;...` list in the
/// environment variable `var`, like `NIX_PBT_EVALUATORS` but for tests that
/// drive a CLI directly (e.g. `NIX_PBT_FLAKE_LOCK`).
pub struct NamedCommand {
    pub name: String,
    pub argv: Vec<String>,
}

pub fn commands(var: &str) -> Vec<NamedCommand> {
    std::env::var(var)
        .unwrap_or_default()
        .split(';')
        .filter(|e| !e.trim().is_empty())
        .map(|entry| {
            let (name, cmd) = entry
                .split_once('=')
                .unwrap_or_else(|| panic!("{var} entry {entry:?} is not name=command"));
            NamedCommand {
                name: name.trim().to_string(),
                argv: shell_words::split(cmd).unwrap_or_else(|e| panic!("{var}: {e}")),
            }
        })
        .collect()
}

impl NamedCommand {
    /// Run in `dir`; returns whether it succeeded, and its stderr.
    pub fn run_in(&self, dir: &std::path::Path) -> (bool, String) {
        let out = std::process::Command::new(&self.argv[0])
            .args(&self.argv[1..])
            .current_dir(dir)
            .env("NO_COLOR", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap_or_else(|e| panic!("could not run {}: {e}", self.argv[0]));
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

/// Skip this test case if `tag` is listed in `NIX_PBT_SKIP` (comma
/// separated). Tests call this for classes of inputs with a known
/// divergence, so a run can get past them and find new ones, e.g.
/// `NIX_PBT_SKIP=circular-import cargo test --test flakes`.
pub fn skip_known(tc: &hegel::TestCase, tag: &str) {
    if is_skipped(tag) {
        tc.assume(false);
    }
}

/// Whether `tag` is listed in `NIX_PBT_SKIP`, for generators that can
/// avoid a known divergence up front rather than rejecting test cases.
pub fn is_skipped(tag: &str) -> bool {
    let skip = std::env::var("NIX_PBT_SKIP").unwrap_or_default();
    skip.split(',').any(|t| t.trim() == tag)
}

/// The checkout: the paths in test expressions (`./servers`) are relative to
/// it. `NIX_PBT_ROOT` names it for test binaries run outside of `cargo test`.
pub fn root() -> std::path::PathBuf {
    std::env::var_os("NIX_PBT_ROOT")
        .map_or_else(|| env!("CARGO_MANIFEST_DIR").into(), Into::into)
}

/// Where tests create files (generated flakes, file trees): `NIX_PBT_TMPDIR`,
/// or the system temporary directory. nix-shell deletes its `TMPDIR` on
/// exit, so set this to keep the trees of failing tests around.
pub fn tmp_dir() -> std::path::PathBuf {
    std::env::var_os("NIX_PBT_TMPDIR")
        .map(Into::into)
        .unwrap_or_else(std::env::temp_dir)
}

/// Shorthand for a law expressed in Nix: `expr` must evaluate to `true`.
pub fn check_true(expr: &str) {
    check(expr, Expect::value(true));
}

/// Lowercase hex SHA-256, as `builtins.hashString "sha256"` returns it.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Append every evaluation to the file named by `NIX_PBT_LOG`, as JSON
/// lines `{"expr": ..., "<evaluator>": "<outcome>", ...}`. Useful to find
/// what made Hegel report a flaky test.
fn log(evs: &[Evaluator], expr: &str, outcomes: &[Outcome]) {
    static LOG: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> =
        std::sync::OnceLock::new();
    let file = LOG.get_or_init(|| {
        let path = std::env::var_os("NIX_PBT_LOG")?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap_or_else(|e| panic!("NIX_PBT_LOG: {e}"));
        Some(std::sync::Mutex::new(file))
    });
    if let Some(file) = file {
        let mut entry = serde_json::Map::new();
        entry.insert("expr".into(), expr.into());
        for (ev, out) in evs.iter().zip(outcomes) {
            entry.insert(ev.name.clone(), out.describe().into());
        }
        use std::io::Write as _;
        let _ = writeln!(file.lock().unwrap(), "{}", Json::Object(entry));
    }
}

fn describe_expect(e: &Expect) -> String {
    match e {
        Expect::Value(v) => v.to_string(),
        Expect::Error => "<evaluation error>".into(),
        Expect::Unspecified => "<unspecified, differential only>".into(),
    }
}
