//! Parsing of Aiken CLI output.
//!
//! When stdout is non-TTY (which it is when invoked from this MCP server),
//! `aiken check` emits a structured JSON document per the schema returned by
//! `aiken check --show-json-schema`. We parse that whenever possible and
//! fall back to a line-based scanner for human-formatted output.
//!
//! Keep parsers small and well-tested. When Aiken's output format changes,
//! only this module needs updating.

use serde::Deserialize;

use aiken_mcp_core::diagnostic::{Diagnostic, Severity, SourceSpan};
use aiken_mcp_core::runner::{TestResult, TX_CPU_LIMIT, TX_MEM_LIMIT};

fn mem_pct(mem: Option<u64>) -> Option<f64> {
    mem.map(|m| m as f64 / TX_MEM_LIMIT as f64 * 100.0)
}

fn cpu_pct(cpu: Option<u64>) -> Option<f64> {
    cpu.map(|c| c as f64 / TX_CPU_LIMIT as f64 * 100.0)
}

/// Best-effort extraction of diagnostics from `aiken check` output.
/// Scans stdout + stderr for lines that look like compiler diagnostics.
pub fn parse_check(stdout: &str, stderr: &str) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for raw in stdout.lines().chain(stderr.lines()) {
        if let Some(d) = try_parse_diag_line(raw) {
            out.push(d);
        }
    }
    out
}

fn try_parse_diag_line(line: &str) -> Option<Diagnostic> {
    let trimmed = line.trim_start();
    let (severity, rest) = if let Some(rest) = trimmed.strip_prefix("error:") {
        (Severity::Error, rest)
    } else if let Some(rest) = trimmed.strip_prefix("warning:") {
        (Severity::Warning, rest)
    } else {
        return None;
    };

    Some(Diagnostic {
        severity,
        message: rest.trim().to_string(),
        span: None,
        code: None,
    })
}

/// Parse Aiken's miette-style diagnostic report.
///
/// This is the human-readable report Aiken prints to a TTY. The non-TTY
/// (piped) run emits JSON test results but NO compile-error text, so we re-run
/// under a PTY and feed the (ANSI-stripped) output here.
///
/// Layout per diagnostic, after ANSI stripping. Errors open with a code line
/// ("Error aiken::check::type_mismatch"), then a severity-marker line (U+00D7),
/// then the real message on a U+2570 U+2500 U+25B6 line, then a span line of
/// the form U+256D U+2500 "[path:line:col]". Warnings open at a U+26A0 marker
/// line that already carries the message and have no aiken code line.
pub fn parse_miette(text: &str) -> Vec<Diagnostic> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut pending_code: Option<String> = None;
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();

        if let Some(code) = parse_miette_code(t) {
            pending_code = Some(code);
            i += 1;
            continue;
        }

        let severity = miette_severity(t);
        let Some(severity) = severity else {
            i += 1;
            continue;
        };

        // Message starts as the text trailing the marker; for errors the real
        // message lives on the following `\-->` line, so prefer that.
        let mut message = strip_marker(t).to_string();
        let code = if severity == Severity::Error {
            pending_code.take()
        } else {
            None
        };
        let mut span = None;

        let mut j = i + 1;
        while j < lines.len() {
            let tj = lines[j].trim();
            if miette_severity(tj).is_some() || parse_miette_code(tj).is_some() {
                break;
            }
            if let Some(arrow_msg) = tj.strip_prefix("\u{2570}\u{2500}\u{25b6}") {
                let m = arrow_msg.trim();
                if !m.is_empty() {
                    message = m.to_string();
                }
            }
            if span.is_none() {
                if let Some(s) = parse_miette_span(tj) {
                    span = Some(s);
                }
            }
            j += 1;
        }

        out.push(Diagnostic {
            severity,
            message,
            span,
            code,
        });
        i = j;
    }
    out
}

/// Severity from a miette marker line: `x` (U+00D7) is an error, the warning
/// sign (U+26A0) is a warning. Returns None for any other line.
fn miette_severity(trimmed: &str) -> Option<Severity> {
    if trimmed.starts_with('\u{00d7}') {
        Some(Severity::Error)
    } else if trimmed.starts_with('\u{26a0}') {
        Some(Severity::Warning)
    } else {
        None
    }
}

fn strip_marker(trimmed: &str) -> &str {
    trimmed
        .trim_start_matches(['\u{00d7}', '\u{26a0}'])
        .trim()
}

/// Extract the `aiken::...` code from an `Error aiken::check::type_mismatch`
/// header line.
fn parse_miette_code(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix("Error")?.trim_start();
    let code = rest.split_whitespace().next()?;
    code.starts_with("aiken::").then(|| code.to_string())
}

/// Parse a span from the `|-[path:line:col]` box-drawing line.
fn parse_miette_span(trimmed: &str) -> Option<SourceSpan> {
    // The line opens with U+256D U+2500 '[' before the location.
    let after = trimmed.split_once("\u{256d}\u{2500}[")?.1;
    let inner = after.split_once(']')?.0;
    let (rest, col) = inner.rsplit_once(':')?;
    let (path, line) = rest.rsplit_once(':')?;
    Some(SourceSpan {
        file: path.to_string(),
        line: line.parse().ok()?,
        column: col.parse().ok()?,
        end_line: None,
        end_column: None,
    })
}

/// Parse `aiken check` JSON output (emitted when stdout is non-TTY).
/// Returns parsed test results when JSON parsing succeeds; falls back to
/// line-based parsing otherwise.
pub fn parse_test(stdout: &str) -> Vec<TestResult> {
    if let Some(v) = try_parse_test_json(stdout) {
        return v;
    }
    parse_test_lines(stdout)
}

fn try_parse_test_json(stdout: &str) -> Option<Vec<TestResult>> {
    let trimmed = stdout.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let parsed: AikenCheckJson = serde_json::from_str(trimmed).ok()?;
    let mut out = Vec::new();
    let modules = parsed.cmd_check.modules.unwrap_or_default();
    for module in modules {
        for test in module.test {
            let mem = test.execution_units.as_ref().and_then(|u| u.mem);
            let cpu = test.execution_units.as_ref().and_then(|u| u.cpu);
            out.push(TestResult {
                name: format!("{}::{}", module.name, test.title),
                passed: test.status.eq_ignore_ascii_case("pass")
                    || test.status.eq_ignore_ascii_case("passed"),
                mem,
                cpu,
                mem_pct_of_tx_limit: mem_pct(mem),
                cpu_pct_of_tx_limit: cpu_pct(cpu),
                message: test.assertion,
            });
        }
    }
    Some(out)
}

fn parse_test_lines(stdout: &str) -> Vec<TestResult> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_prefix("PASS ") {
            out.push(TestResult {
                name: name.split_whitespace().next().unwrap_or(name).to_string(),
                passed: true,
                mem: None,
                cpu: None,
                mem_pct_of_tx_limit: None,
                cpu_pct_of_tx_limit: None,
                message: None,
            });
        } else if let Some(name) = trimmed.strip_prefix("FAIL ") {
            out.push(TestResult {
                name: name.split_whitespace().next().unwrap_or(name).to_string(),
                passed: false,
                mem: None,
                cpu: None,
                mem_pct_of_tx_limit: None,
                cpu_pct_of_tx_limit: None,
                message: None,
            });
        }
    }
    out
}

/// Best-effort artifact path extraction.
pub fn parse_artifacts(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|l| l.contains("plutus.json"))
        .map(|l| l.trim().to_string())
        .collect()
}

#[derive(Debug, Deserialize)]
struct AikenCheckJson {
    #[serde(rename = "command[check]")]
    cmd_check: CmdCheck,
}

#[derive(Debug, Deserialize)]
struct CmdCheck {
    #[serde(default)]
    modules: Option<Vec<ModuleEntry>>,
}

#[derive(Debug, Deserialize)]
struct ModuleEntry {
    name: String,
    #[serde(default)]
    test: Vec<TestEntry>,
}

#[derive(Debug, Deserialize)]
struct TestEntry {
    title: String,
    status: String,
    #[serde(default)]
    execution_units: Option<ExecUnits>,
    #[serde(default)]
    assertion: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExecUnits {
    #[serde(default)]
    mem: Option<u64>,
    #[serde(default)]
    cpu: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_error_line() {
        let out = parse_check("error: undefined variable foo\n", "");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].severity, Severity::Error);
        assert!(out[0].message.contains("undefined variable foo"));
    }

    #[test]
    fn parses_warning_line() {
        let out = parse_check("", "warning: unused import\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].severity, Severity::Warning);
    }

    #[test]
    fn parses_test_pass_fail_lines() {
        let stdout = "PASS test_one\nsome other line\nFAIL test_two\n";
        let tests = parse_test(stdout);
        assert_eq!(tests.len(), 2);
        assert!(tests[0].passed);
        assert!(!tests[1].passed);
    }

    #[test]
    fn parses_miette_error_and_warning() {
        // ANSI-stripped miette report (a todo warning, then a type error),
        // matching the real `aiken check` TTY output.
        let report = "\
  \u{26a0} I found a todo left in the code.
    \u{256d}\u{2500}[./validators/placeholder.ak:9:5]
 9 \u{2502}     todo @\"mint logic goes here\"
    \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}
  help: You probably want to replace that with actual code.

        Error aiken::check::type_mismatch (link)

  \u{00d7} While trying to make sense of your code...
  \u{2570}\u{2500}\u{25b6} I struggled to unify the types of two expressions.

   \u{256d}\u{2500}[./lib/akprobe.ak:2:16]
 2 \u{2502}   let x: Int = \"not an int\"
   \u{2570}\u{2500}\u{2500} expected type 'Int'
   \u{2570}\u{2500}\u{2500}\u{2500}\u{2500}
  help: I am inferring the following type:
";
        let diags = parse_miette(report);
        assert_eq!(diags.len(), 2, "want one warning and one error");

        let warn = &diags[0];
        assert_eq!(warn.severity, Severity::Warning);
        assert!(warn.message.contains("todo"));
        assert_eq!(warn.code, None);
        let wspan = warn.span.as_ref().expect("warning span");
        assert_eq!(wspan.file, "./validators/placeholder.ak");
        assert_eq!(wspan.line, 9);
        assert_eq!(wspan.column, 5);

        let err = &diags[1];
        assert_eq!(err.severity, Severity::Error);
        assert!(err.message.contains("unify"), "got: {}", err.message);
        assert_eq!(err.code.as_deref(), Some("aiken::check::type_mismatch"));
        let espan = err.span.as_ref().expect("error span");
        assert_eq!(espan.file, "./lib/akprobe.ak");
        assert_eq!(espan.line, 2);
        assert_eq!(espan.column, 16);
    }

    #[test]
    fn parses_test_json_with_budget() {
        let stdout = r#"{"command[check]":{"modules":[
            {"name":"foo","test":[
                {"kind":"unit","title":"adds_two","status":"pass","on_failure":"fail",
                 "execution_units":{"mem":1234,"cpu":5678}}
            ]}
        ]}}"#;
        let tests = parse_test(stdout);
        assert_eq!(tests.len(), 1);
        assert!(tests[0].passed);
        assert_eq!(tests[0].mem, Some(1234));
        assert_eq!(tests[0].cpu, Some(5678));
        assert_eq!(tests[0].name, "foo::adds_two");
    }
}
