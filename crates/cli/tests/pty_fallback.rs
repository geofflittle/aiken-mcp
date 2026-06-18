//! End-to-end check that the PTY fallback surfaces compile errors the piped
//! run hides. Ignored by default: needs the real `aiken` binary on PATH and
//! network access to resolve stdlib. Run with:
//!
//!     cargo test -p aiken-mcp-cli --test pty_fallback -- --ignored

use aiken_mcp_cli::AikenCliRunner;
use aiken_mcp_core::{diagnostic::Severity, runner::AikenRunner, Project, ProjectRoot};
use std::path::PathBuf;

#[tokio::test]
#[ignore = "needs aiken binary on PATH and network for stdlib"]
async fn check_surfaces_hidden_type_error() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().to_str().unwrap();

    let runner = AikenCliRunner::new();
    let created = runner.new_project(parent, "me/probe").await.unwrap();
    assert!(created.success, "aiken new failed: {created:?}");

    // `aiken new me/probe` creates a folder named after the last path segment.
    let root = format!("{parent}/probe");
    std::fs::write(
        format!("{root}/lib/probe.ak"),
        "pub fn bad() -> Int {\n  let x: Int = \"not an int\"\n  x\n}\n",
    )
    .unwrap();

    let project = Project::new(ProjectRoot::new(PathBuf::from(&root)));
    let outcome = runner.check(&project, None).await.unwrap();

    assert!(!outcome.success, "type error should fail the check");
    assert!(
        !outcome.diagnostics.is_empty(),
        "PTY fallback must surface at least one diagnostic, got none.\nstdout: {}\nstderr: {}",
        outcome.raw_stdout,
        outcome.raw_stderr
    );
    let err = outcome
        .diagnostics
        .iter()
        .find(|d| d.severity == Severity::Error)
        .expect("an Error-severity diagnostic");
    let span = err.span.as_ref().expect("the error carries a span");
    assert!(span.file.ends_with("probe.ak"));
    assert!(span.line >= 1);
}
