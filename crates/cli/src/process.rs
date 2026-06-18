use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::debug;

use aiken_mcp_core::{
    AikenRunner, BuildOutcome, CheckOutcome, CoreError, CoreResult, FmtOutcome, NewProjectOutcome,
    Project, UplcOutcome, TX_CPU_LIMIT, TX_MEM_LIMIT,
};

use crate::parse;

/// `AikenRunner` implementation that shells out to the `aiken` binary.
///
/// Binary path resolves once at construction. Default lookup uses `PATH`;
/// tests + alternative installs can override via `with_binary`.
#[derive(Debug, Clone)]
pub struct AikenCliRunner {
    binary: PathBuf,
}

impl AikenCliRunner {
    pub fn new() -> Self {
        Self {
            binary: PathBuf::from("aiken"),
        }
    }

    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    pub fn binary(&self) -> &PathBuf {
        &self.binary
    }

    async fn run<I, S>(&self, project: Option<&Project>, args: I) -> CoreResult<RawCommand>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new(&self.binary);
        cmd.args(args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(project) = project {
            cmd.current_dir(project.root.as_path());
        }

        debug!(?cmd, "spawning aiken process");

        let output = cmd.output().await.map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => CoreError::AikenNotInstalled,
            _ => CoreError::Io(err),
        })?;

        Ok(RawCommand {
            success: output.status.success(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn run_in_dir<I, S>(&self, dir: &str, args: I) -> CoreResult<RawCommand>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new(&self.binary);
        cmd.args(args);
        cmd.current_dir(dir);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let output = cmd.output().await.map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => CoreError::AikenNotInstalled,
            _ => CoreError::Io(err),
        })?;
        Ok(RawCommand {
            success: output.status.success(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn run_with_stdin<I, S>(&self, args: I, stdin_payload: &str) -> CoreResult<RawCommand>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new(&self.binary);
        cmd.args(args);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => CoreError::AikenNotInstalled,
            _ => CoreError::Io(err),
        })?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_payload.as_bytes()).await?;
            stdin.shutdown().await?;
        }

        let output = child.wait_with_output().await?;
        Ok(RawCommand {
            success: output.status.success(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Re-run an aiken subcommand under a pseudo-terminal so the TTY-only
    /// miette diagnostic report is emitted, then strip ANSI escapes. Used as a
    /// fallback when the piped run hides compile errors: non-TTY `aiken check`
    /// prints JSON test results but NO compile-error text (see
    /// docs/2026-06-18-check-hides-compile-errors.md).
    async fn run_pty(&self, project: &Project, args: Vec<String>) -> CoreResult<String> {
        let binary = self.binary.clone();
        let cwd = project.root.as_path().to_path_buf();
        tokio::task::spawn_blocking(move || run_pty_blocking(&binary, &cwd, &args))
            .await
            .map_err(|e| CoreError::Io(std::io::Error::other(e)))?
    }
}

impl Default for AikenCliRunner {
    fn default() -> Self {
        Self::new()
    }
}

/// Blocking PTY run. `portable-pty` is synchronous, so the async wrapper calls
/// this on a blocking thread.
fn run_pty_blocking(binary: &Path, cwd: &Path, args: &[String]) -> CoreResult<String> {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::Read;

    let pty = native_pty_system();
    let pair = pty
        .openpty(PtySize {
            // Wide enough that miette does not wrap the `path:line:col` span
            // line, which the parser depends on.
            rows: 24,
            cols: 220,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(pty_err)?;

    let mut cmd = CommandBuilder::new(binary);
    for a in args {
        cmd.arg(a);
    }
    cmd.cwd(cwd);

    let mut child = pair.slave.spawn_command(cmd).map_err(pty_err)?;
    // Drop the slave so the child is the only writer; without this the reader
    // below never sees EOF.
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().map_err(pty_err)?;
    let mut raw = Vec::new();
    reader.read_to_end(&mut raw).map_err(CoreError::Io)?;
    let _ = child.wait();
    drop(pair.master);

    let stripped = strip_ansi_escapes::strip(&raw);
    Ok(String::from_utf8_lossy(&stripped).into_owned())
}

fn pty_err(e: impl std::fmt::Display) -> CoreError {
    CoreError::Io(std::io::Error::other(e.to_string()))
}

#[derive(Debug)]
struct RawCommand {
    success: bool,
    #[allow(dead_code)]
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[async_trait]
impl AikenRunner for AikenCliRunner {
    async fn check(&self, project: &Project, filter: Option<&str>) -> CoreResult<CheckOutcome> {
        let mut args = vec!["check".to_string()];
        if let Some(f) = filter {
            args.push("-m".to_string());
            args.push(f.to_string());
        }
        let raw = self.run(Some(project), &args).await?;
        let mut diagnostics = parse::parse_check(&raw.stdout, &raw.stderr);
        let tests = parse::parse_test(&raw.stdout);
        // Hidden-compile-error signature: the run failed but the piped output
        // carried neither diagnostics nor test results. Re-run under a PTY to
        // capture the miette report aiken only prints to a TTY.
        if !raw.success && diagnostics.is_empty() && tests.is_empty() {
            if let Ok(pty_out) = self.run_pty(project, args).await {
                diagnostics = parse::parse_miette(&pty_out);
            }
        }
        Ok(CheckOutcome {
            success: raw.success,
            diagnostics,
            tests,
            tx_mem_limit: TX_MEM_LIMIT,
            tx_cpu_limit: TX_CPU_LIMIT,
            raw_stdout: raw.stdout,
            raw_stderr: raw.stderr,
        })
    }

    async fn build(&self, project: &Project) -> CoreResult<BuildOutcome> {
        let raw = self.run(Some(project), ["build"]).await?;
        let mut diagnostics = parse::parse_check(&raw.stdout, &raw.stderr);
        if !raw.success && diagnostics.is_empty() {
            if let Ok(pty_out) = self.run_pty(project, vec!["build".to_string()]).await {
                diagnostics = parse::parse_miette(&pty_out);
            }
        }
        Ok(BuildOutcome {
            success: raw.success,
            diagnostics,
            artifacts: parse::parse_artifacts(&raw.stdout),
            raw_stdout: raw.stdout,
            raw_stderr: raw.stderr,
        })
    }

    async fn fmt(&self, source: &str) -> CoreResult<FmtOutcome> {
        let raw = self.run_with_stdin(["fmt", "--stdin"], source).await?;
        Ok(FmtOutcome {
            success: raw.success,
            formatted_source: if raw.success { Some(raw.stdout) } else { None },
            raw_stderr: raw.stderr,
        })
    }

    async fn uplc_decode(&self, project: &Project, target: &str) -> CoreResult<UplcOutcome> {
        let raw = self.run(Some(project), ["uplc", "decode", target]).await?;
        Ok(UplcOutcome {
            success: raw.success,
            uplc: raw.stdout,
            raw_stderr: raw.stderr,
        })
    }

    async fn new_project(&self, parent_dir: &str, name: &str) -> CoreResult<NewProjectOutcome> {
        let raw = self.run_in_dir(parent_dir, ["new", name]).await?;
        let created_path = if raw.success {
            Some(format!("{}/{}", parent_dir.trim_end_matches('/'), name))
        } else {
            None
        };
        Ok(NewProjectOutcome {
            success: raw.success,
            created_path,
            raw_stdout: raw.stdout,
            raw_stderr: raw.stderr,
        })
    }

    async fn version(&self) -> CoreResult<String> {
        let raw = self.run(None, ["--version"]).await?;
        if !raw.success {
            return Err(CoreError::AikenProcessFailed {
                exit_code: raw.exit_code,
                stderr: raw.stderr,
            });
        }
        Ok(raw.stdout.trim().to_string())
    }
}
