# Problem: aiken_check returns no diagnostics on compile errors

Filed 2026-06-18 from a downstream project (sundae-v4). A `.ak` file with a type
error caused `aiken check` to exit non-zero, but `mcp__aiken__aiken_check`
returned `success: false` with an EMPTY `diagnostics` array and the warning
"aiken check failed but no diagnostics were parsed". The caller had no idea what
was wrong. `script -q /dev/null aiken check` (a pty) was the only way to see the
actual error.

## Root cause

`aiken check` renders output differently by target (see `aiken check --help`):

- Non-TTY (piped, as the MCP runs it): TEST RESULTS print as a JSON object, but a
  COMPILE / TYPE error prints NOTHING beyond the "Compiling ..." lines. The
  miette diagnostic report is TTY-only.
- TTY: full miette diagnostic report prints, but test results are
  human-readable, not JSON.

The runner `crates/cli/src/process.rs` (`AikenCliRunner::run`) uses
`cmd.output()` with `Stdio::piped()`. So it always runs non-TTY. It correctly
gets JSON test results but STRUCTURALLY cannot capture compile-error text.

Confirmed empirically:
- Piped `aiken check` on a file with a type error => only "Compiling" lines, no
  error, exit 1. Env vars do not help (tested CLICOLOR_FORCE=1, FORCE_COLOR=1,
  NO_COLOR=1; all still hide it).
- Same project under `script -q /dev/null aiken check` => full miette report
  (× ... Error aiken::check::type_mismatch, with source span and help).
- There is no structured-error flag. `--show-json-schema` documents only the
  success/test object, not type errors.

## Second, independent defect: the parser

Even if the error text were captured, `crates/cli/src/parse.rs::parse_check`
would not parse it. It only recognizes lines starting with `error:` or
`warning:`. Aiken's actual format is miette-style:

    × While trying to make sense of your code...
    ╰─▶ I struggled to unify the types of two expressions.
       ╭─[./path/file.ak:139:8]
    ...
      Error aiken::check::type_mismatch

So `parse_check` needs to understand the miette layout (severity from the
"Error"/"⚠" marker and the `aiken::...` code, message from the body, span from
the `╭─[path:line:col]` line).

## Recommended fix

A PTY fallback. Do NOT switch the primary run to a PTY: that flips test output
back to human-readable and breaks `parse_test` (JSON). Instead:

1. Keep the existing non-TTY `cmd.output()` run for JSON test results + success.
2. Detect the hidden-compile-error signature: `success == false` AND parsed
   diagnostics empty AND parsed tests empty.
3. On that signature, run `aiken check` a SECOND time under a PTY (e.g.
   `portable-pty`), strip ANSI escapes, and parse the miette report into
   `diagnostics`.
4. Extend `parse_check` (or add `parse_miette`) to read the miette format:
   severity, `aiken::...` code, message, and `path:line:col` span.

Same applies to `build` (uses `parse_check` too).

## Affected files

- `crates/cli/src/process.rs` (`AikenCliRunner::run`, `check`, `build`)
- `crates/cli/src/parse.rs` (`parse_check` / new miette parser)
- `Cargo.toml` (add `portable-pty` and an ANSI-strip dep, e.g.
  `strip-ansi-escapes`)

## Acceptance criteria

- `aiken_check` on a file with a type error returns `success: false` and at least
  one `Diagnostic` with severity Error, a message, and a span (path/line/col).
- Test-result JSON parsing is unchanged for projects that compile.
- A regression test covers a known type error and asserts a non-empty
  `diagnostics`.

## Repro

    aiken new me/probe && cd probe
    # add validators/broken.ak with `let x: Int = "not an int"`
    aiken check 2>&1            # only "Compiling" lines, exit 1, error hidden
    script -q /dev/null aiken check   # full error report visible
