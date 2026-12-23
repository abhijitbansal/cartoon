//! `cargo build` / `cargo check` / `cargo clippy` adapter.
//!
//! Injects `--message-format=json` unless the user already passed their own
//! `--message-format`; a user override is honored only when it's a JSON
//! flavor ("json", "json-diagnostic-short", ...) — anything else (human,
//! short) sends diagnostics to stderr as unparseable text, which is always
//! an `Err`, empty stdout or not. rustc then emits one JSON object per line
//! on stdout; cargo keeps its own progress banners — "Compiling foo",
//! "Finished dev [...]" — on stderr.
//!
//! Only `reason: "compiler-message"` lines carry diagnostics.
//! `compiler-artifact` / `build-script-executed` / `build-finished` lines
//! are noise for counting but still prove the stream really is cargo JSON —
//! a clean, warning-free build emits none of the former, so gating "is this
//! cargo JSON at all" on `compiler-message` alone would wrongly bail on
//! every successful build. Summary messages ("aborting due to 1 previous
//! error", "N warnings emitted") are also `compiler-message` but restate
//! counts already tallied per-diagnostic; they're recognized by text shape,
//! not by span/code absence, because a real span-less error (`linking with
//! \`cc\` failed`) must still be counted. Workspaces / `--all-targets`
//! recompile and re-emit the identical diagnostic once per compilation
//! unit; dedup on (loc, rule, msg) before counting.
use super::{basename, diagnostics, Adapter, AdapterReport, ParseOutcome, Prepared};
use crate::runner::Captured;
use anyhow::{bail, Result};
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

pub struct CargoBuild;

impl Adapter for CargoBuild {
    fn name(&self) -> &'static str {
        "cargo-build"
    }
    fn matches(&self) -> &'static str {
        "cargo build | check | clippy (--message-format=json)"
    }
    fn detect(&self, argv: &[String]) -> bool {
        match argv.first() {
            Some(first) if basename(first) == "cargo" => {
                matches!(subcommand(argv), Some("build" | "check" | "clippy"))
            }
            _ => false,
        }
    }
    fn prepare(&self, mut argv: Vec<String>) -> Prepared {
        if message_format_value(&argv).is_none() {
            // clippy's trailing `-- -D warnings` (rustc-level lint flags) must
            // stay last and untouched, so insert before the `--` separator
            // rather than appending blindly.
            let insert_at = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
            argv.insert(insert_at, "--message-format=json".to_string());
        }
        Prepared {
            argv,
            artifact: None,
        }
    }
    fn parse(&self, captured: &Captured, prepared: &Prepared) -> Result<ParseOutcome> {
        if let Some(fmt) = message_format_value(&prepared.argv) {
            if !fmt.starts_with("json") {
                bail!(
                    "cargo ran with --message-format={fmt}; cartoon only parses JSON message formats"
                );
            }
        }

        let runner = runner_label(&prepared.argv);

        if captured.stdout.trim().is_empty() {
            // With a JSON format confirmed above, empty stdout is either a
            // genuinely clean build (exit 0) or a failure that never got far
            // enough to emit any compiler JSON (missing manifest, ...) — the
            // latter's explanation lives only in stderr.
            let value = diagnostics::build_value(runner, Vec::new(), 0, 0);
            let unexplained_failure = !captured.status.success();
            return Ok(ParseOutcome {
                report: AdapterReport::Value(value),
                passthrough_stdout: None, // nothing to pass through: stdout was empty
                passthrough_stderr: (unexplained_failure && !captured.stderr.is_empty())
                    .then(|| captured.stderr.clone()),
            });
        }

        let (diags, errors, warnings, found_cargo_json) = parse_lines(&captured.stdout)?;
        if !found_cargo_json {
            bail!(
                "no recognized cargo JSON (compiler-message/-artifact, build-finished, ...) \
                 found in stdout — unexpected output?"
            );
        }

        let matched = errors + warnings;
        let value = diagnostics::build_value(runner, diags, errors, warnings);
        // A failed run with zero matched diagnostics (linker error, missing
        // manifest, ...) means the JSON stream never explained the failure —
        // pass the raw streams through rather than reporting a clean 0/0.
        let unexplained_failure = !captured.status.success() && matched == 0;

        Ok(ParseOutcome {
            report: AdapterReport::Value(value),
            passthrough_stdout: (unexplained_failure && !captured.stdout.is_empty())
                .then(|| captured.stdout.clone()),
            passthrough_stderr: if unexplained_failure {
                (!captured.stderr.is_empty()).then(|| captured.stderr.clone())
            } else {
                // Normal path: stderr is cargo's "Compiling .../Finished ..."
                // progress noise unless it actually carries diagnostic text.
                stderr_has_diagnostic_text(&captured.stderr).then(|| captured.stderr.clone())
            },
        })
    }
}

/// The value of a `--message-format` flag already present in argv, in either
/// `--message-format value` or `--message-format=value` form. `None` when
/// the flag isn't present at all.
fn message_format_value(argv: &[String]) -> Option<&str> {
    for (i, a) in argv.iter().enumerate() {
        if let Some(v) = a.strip_prefix("--message-format=") {
            return Some(v);
        }
        if a == "--message-format" {
            return argv.get(i + 1).map(String::as_str);
        }
    }
    None
}

/// argv[1] is normally the subcommand, but `cargo +nightly build` inserts a
/// toolchain selector first — skip past it so detection and the runner label
/// both still see "build" regardless of where `prepare` injected its flag.
fn subcommand(argv: &[String]) -> Option<&str> {
    match argv.get(1).map(String::as_str) {
        Some(tok) if tok.starts_with('+') => argv.get(2).map(String::as_str),
        other => other,
    }
}

fn runner_label(argv: &[String]) -> &'static str {
    match subcommand(argv) {
        Some("check") => "cargo-check",
        Some("clippy") => "cargo-clippy",
        _ => "cargo-build",
    }
}

fn stderr_has_diagnostic_text(stderr: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^(warning|error)(\[|:)").unwrap())
        .is_match(stderr)
}

fn is_recognized_reason(reason: &str) -> bool {
    matches!(
        reason,
        "compiler-message" | "compiler-artifact" | "build-script-executed" | "build-finished"
    )
}

/// cargo's own restatements of counts already tallied per-diagnostic
/// ("aborting due to 1 previous error", "N warnings emitted") — recognized
/// by message text, not by absent span/code, since a real span-less error
/// (a linker failure, "cannot find crate") must still be counted.
fn is_summary_message(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^\d+ warnings? emitted").unwrap());
    text.starts_with("aborting due to") || re.is_match(text)
}

#[derive(Deserialize)]
struct CargoMessage {
    message: String,
    level: String,
    code: Option<CargoCode>,
    #[serde(default)]
    spans: Vec<CargoSpan>,
    #[serde(default)]
    children: Vec<CargoChild>,
}

/// A `help:` / `note:` sub-diagnostic attached to a compiler message.
#[derive(Deserialize)]
struct CargoChild {
    message: String,
    level: String,
    #[serde(default)]
    spans: Vec<CargoChildSpan>,
}

#[derive(Deserialize)]
struct CargoChildSpan {
    #[serde(default)]
    suggested_replacement: Option<String>,
}

#[derive(Deserialize)]
struct CargoCode {
    code: String,
}

#[derive(Deserialize)]
struct CargoSpan {
    file_name: String,
    #[serde(default)]
    is_primary: bool,
    line_start: u64,
    column_start: u64,
    #[serde(default)]
    label: Option<String>,
}

/// Most linker output lines kept in one error's message.
const LINKER_LINES: usize = 30;

/// A linker command line: one line of many quoted arguments.
fn is_command_line(line: &str) -> bool {
    line.matches("\" \"").count() >= 3
}

/// Lines that name a missing symbol: ld64, GNU ld / lld, MSVC.
fn names_symbol(line: &str) -> bool {
    const MARKERS: &[&str] = &[
        "Undefined symbols",
        "referenced from",
        "undefined reference",
        "undefined symbol",
        "unresolved external",
        "duplicate symbol",
    ];
    MARKERS.iter().any(|m| line.contains(m))
}

/// The line saying who refers to the symbol named on line `at`: below it
/// (ld64, lld) or above it (GNU ld).
fn caller_of(lines: &[&str], at: usize) -> Option<usize> {
    let below = lines.get(at + 1);
    if below.is_some_and(|l| lines[at].ends_with(':') || l.starts_with(">>>")) {
        Some(at + 1)
    } else {
        at.checked_sub(1)
            .filter(|&i| lines[i].contains("in function"))
    }
}

/// The lines of a long linker message worth keeping: the first symbol and its
/// caller, then the other symbols, then whatever still fits.
fn linker_keep(lines: &[&str]) -> Vec<bool> {
    let symbols: Vec<usize> = (0..lines.len())
        .filter(|&i| names_symbol(lines[i]))
        .collect();
    // ld64 opens with a header before the first name.
    let first = symbols
        .iter()
        .position(|&i| !lines[i].starts_with("Undefined symbols"));
    let head = first.map_or(symbols.len(), |p| p + 1);
    let caller = first.and_then(|p| caller_of(lines, symbols[p]));
    let by_priority = symbols[..head]
        .iter()
        .copied()
        .chain(caller)
        .chain(symbols[head..].iter().copied())
        .chain(0..lines.len());
    let mut keep = vec![false; lines.len()];
    let mut kept = 0;
    for i in by_priority {
        if kept == LINKER_LINES {
            break;
        }
        if !keep[i] {
            keep[i] = true;
            kept += 1;
        }
    }
    keep
}

/// A linker error's notes: everything the linker said, without the command
/// line it was run with, cut to `LINKER_LINES`.
fn linker_msg(text: &str, children: &[CargoChild]) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut command_omitted = false;
    for child in children {
        for line in child.message.lines().map(str::trim) {
            if is_command_line(line) {
                command_omitted = true;
            } else if !line.is_empty() && !line.starts_with("some arguments are omitted") {
                lines.push(line);
            }
        }
    }
    let keep = linker_keep(&lines);
    let mut out = text.to_string();
    if command_omitted {
        out.push_str("; linker command omitted (see raw_log)");
    }
    for (line, _) in lines.iter().zip(&keep).filter(|(_, k)| **k) {
        out.push_str("; ");
        out.push_str(line);
    }
    if lines.len() > LINKER_LINES {
        let symbols = lines
            .iter()
            .zip(&keep)
            .filter(|(line, kept)| !**kept && names_symbol(line))
            .count();
        let named = if symbols > 0 {
            format!(", {symbols} of them name a symbol")
        } else {
            String::new()
        };
        out.push_str(&format!(
            "; \u{2026} +{} linker lines omitted{named} (see raw_log)",
            lines.len() - LINKER_LINES
        ));
    }
    out
}

/// An error's one-line message plus what the human renderer shows around
/// it: the primary span label (`expected \`i32\`, found \`&str\``) and the
/// `help:` / `note:` children (with a single suggested replacement inline,
/// as rustc renders it). Lint-boilerplate children (`... on by default`,
/// `for further information visit <url>`) carry no fix signal and are left
/// out.
fn compact_error_msg(text: &str, primary_label: Option<&str>, children: &[CargoChild]) -> String {
    let mut out = text.to_string();
    if let Some(label) = primary_label.filter(|l| !l.is_empty() && *l != text) {
        out.push_str(&format!(" ({label})"));
    }
    for child in children {
        if child.level != "help" && child.level != "note" {
            continue;
        }
        let first = child.message.lines().next().unwrap_or("").trim();
        if first.is_empty()
            || first.ends_with("on by default")
            || first.starts_with("for further information visit")
        {
            continue;
        }
        out.push_str(&format!("; {}: {first}", child.level));
        let replacements: Vec<&str> = child
            .spans
            .iter()
            .filter_map(|s| s.suggested_replacement.as_deref())
            .filter(|r| !r.is_empty() && !r.contains('\n'))
            .collect();
        if let [only] = replacements.as_slice() {
            out.push_str(&format!(": `{only}`"));
        }
    }
    out
}

/// Returns (diagnostics, errors, warnings, found any recognized cargo JSON
/// line). The last flag answers "was this a real `--message-format=json`
/// stream at all" — any of `compiler-message` / `compiler-artifact` /
/// `build-script-executed` / `build-finished` counts, since a clean build
/// emits only the latter three.
fn parse_lines(stdout: &str) -> Result<(Vec<Value>, u64, u64, bool)> {
    let mut diagnostics = Vec::new();
    let mut errors: u64 = 0;
    let mut warnings: u64 = 0;
    let mut found_cargo_json = false;
    let mut seen: HashSet<(String, String, String)> = HashSet::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue; // not JSON at all (a banner/progress line slipped onto stdout)
        };
        let Some(reason) = value.get("reason").and_then(Value::as_str) else {
            continue;
        };
        if is_recognized_reason(reason) {
            found_cargo_json = true;
        }
        if reason != "compiler-message" {
            continue;
        }
        let Some(msg_value) = value.get("message") else {
            continue;
        };
        let msg: CargoMessage = match serde_json::from_value(msg_value.clone()) {
            Ok(m) => m,
            // Shape drift in a compiler-message object is worse than silent
            // under-counting — surface it.
            Err(e) => bail!("cargo JSON shape mismatch: {e}"),
        };
        if msg.level != "error" && msg.level != "warning" {
            continue; // "note" / "help" carry no counted severity.
        }
        let text = msg.message.lines().next().unwrap_or("").to_string();
        if is_summary_message(&text) {
            continue;
        }
        let span = msg
            .spans
            .iter()
            .find(|s| s.is_primary)
            .or_else(|| msg.spans.first());
        let loc = span
            .map(|s| format!("{}:{}:{}", s.file_name, s.line_start, s.column_start))
            .unwrap_or_default();
        let rule = msg.code.map(|c| c.code).unwrap_or_default();

        let linker = (msg.level == "error" && text.starts_with("linking with "))
            .then(|| linker_msg(&text, &msg.children));
        // Workspaces / --all-targets recompile and re-report the same
        // diagnostic once per compilation unit; keep the first occurrence.
        // Two binaries' link errors share their first line, so they are told
        // apart by what the linker said.
        let key = linker.clone().unwrap_or_else(|| text.clone());
        if !seen.insert((loc.clone(), rule.clone(), key)) {
            continue;
        }
        let shown = if msg.level == "error" {
            errors += 1;
            // Errors keep the context needed to fix them; warnings stay
            // one line each.
            linker.unwrap_or_else(|| {
                compact_error_msg(&text, span.and_then(|s| s.label.as_deref()), &msg.children)
            })
        } else {
            warnings += 1;
            text
        };
        diagnostics.push(json!({
            "loc": loc,
            "severity": msg.level,
            "rule": rule,
            "msg": shown,
        }));
    }
    Ok((diagnostics, errors, warnings, found_cargo_json))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    // One compiler-artifact line (noise), one E0308 error whose primary span
    // is the second of two spans, one clippy warning, one unused_variables
    // warning, two summary lines (empty spans, null code — must not double
    // count), and a trailing build-finished line.
    const FIXTURE: &str = r#"
{"reason":"compiler-artifact","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"profile":{},"features":[],"filenames":[],"executable":null,"fresh":false}
{"reason":"compiler-message","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"message":{"rendered":"error[E0308]: mismatched types\n","children":[],"code":{"code":"E0308","explanation":null},"level":"error","message":"mismatched types","spans":[{"file_name":"src/lib.rs","line_start":5,"column_start":1,"is_primary":false},{"file_name":"src/main.rs","line_start":10,"column_start":5,"is_primary":true}]}}
{"reason":"compiler-message","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"message":{"rendered":"warning: unneeded `return` statement\n","children":[],"code":{"code":"clippy::needless_return","explanation":null},"level":"warning","message":"unneeded `return` statement","spans":[{"file_name":"src/lib.rs","line_start":42,"column_start":9,"is_primary":true}]}}
{"reason":"compiler-message","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"message":{"rendered":"warning: unused variable: `x`\n","children":[],"code":{"code":"unused_variables","explanation":null},"level":"warning","message":"unused variable: `x`","spans":[{"file_name":"src/main.rs","line_start":20,"column_start":9,"is_primary":true}]}}
{"reason":"compiler-message","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"message":{"rendered":"error: aborting due to 1 previous error\n","children":[],"code":null,"level":"error","message":"aborting due to 1 previous error","spans":[]}}
{"reason":"compiler-message","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"message":{"rendered":"warning: 2 warnings emitted\n","children":[],"code":null,"level":"warning","message":"2 warnings emitted","spans":[]}}
{"reason":"build-finished","success":false}
"#;

    // A clean, warning-free build: only compiler-artifact and build-finished
    // lines, no compiler-message at all.
    const CLEAN_BUILD_FIXTURE: &str = r#"
{"reason":"compiler-artifact","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"profile":{},"features":[],"filenames":[],"executable":null,"fresh":false}
{"reason":"build-finished","success":true}
"#;

    // The same warning re-reported for two compilation units (lib + test
    // target under --all-targets).
    const DUPLICATE_DIAGNOSTIC_FIXTURE: &str = r#"
{"reason":"compiler-message","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"message":{"rendered":"warning: unused variable: `x`\n","children":[],"code":{"code":"unused_variables","explanation":null},"level":"warning","message":"unused variable: `x`","spans":[{"file_name":"src/main.rs","line_start":20,"column_start":9,"is_primary":true}]}}
{"reason":"compiler-message","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"message":{"rendered":"warning: unused variable: `x`\n","children":[],"code":{"code":"unused_variables","explanation":null},"level":"warning","message":"unused variable: `x`","spans":[{"file_name":"src/main.rs","line_start":20,"column_start":9,"is_primary":true}]}}
{"reason":"build-finished","success":true}
"#;

    // A span-less error that is NOT a summary restatement — must still count.
    const LINK_ERROR_FIXTURE: &str = r#"
{"reason":"compiler-message","package_id":"foo 0.1.0 (path+file:///repo)","target":{"name":"foo"},"message":{"rendered":"error: linking with `cc` failed: exit status: 1\n","children":[],"code":null,"level":"error","message":"linking with `cc` failed: exit status: 1","spans":[]}}
{"reason":"build-finished","success":false}
"#;

    #[test]
    fn detects_build_check_clippy_only() {
        assert!(CargoBuild.detect(&argv(&["cargo", "build"])));
        assert!(CargoBuild.detect(&argv(&["cargo", "check", "--all-targets"])));
        assert!(CargoBuild.detect(&argv(&["cargo", "clippy"])));
        assert!(CargoBuild.detect(&argv(&["/usr/local/bin/cargo", "build"])));
        assert!(CargoBuild.detect(&argv(&["cargo", "+nightly", "build"])));
        assert!(!CargoBuild.detect(&argv(&["cargo", "test"])));
        assert!(!CargoBuild.detect(&argv(&["cargo", "run"])));
        assert!(!CargoBuild.detect(&argv(&["cargo", "publish"])));
        assert!(!CargoBuild.detect(&argv(&["cargo"])));
        assert!(!CargoBuild.detect(&argv(&["cargo", "+nightly"])));
        assert!(!CargoBuild.detect(&argv(&["rustc", "build"])));
    }

    #[test]
    fn prepare_appends_when_no_double_dash() {
        let p = CargoBuild.prepare(argv(&["cargo", "build"]));
        assert_eq!(p.argv, argv(&["cargo", "build", "--message-format=json"]));
        assert!(p.artifact.is_none());
    }

    #[test]
    fn prepare_inserts_before_double_dash_for_clippy() {
        let p = CargoBuild.prepare(argv(&[
            "cargo",
            "clippy",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]));
        assert_eq!(
            p.argv,
            argv(&[
                "cargo",
                "clippy",
                "--all-targets",
                "--message-format=json",
                "--",
                "-D",
                "warnings",
            ])
        );
    }

    #[test]
    fn prepare_respects_user_message_format() {
        let p = CargoBuild.prepare(argv(&["cargo", "build", "--message-format", "human"]));
        assert_eq!(
            p.argv,
            argv(&["cargo", "build", "--message-format", "human"])
        );
        let p = CargoBuild.prepare(argv(&["cargo", "build", "--message-format=human"]));
        assert_eq!(p.argv, argv(&["cargo", "build", "--message-format=human"]));
    }

    fn captured(stdout: &str, stderr: &str, success: bool) -> Captured {
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(if success { 0 } else { 256 })
        };
        #[cfg(not(unix))]
        let status = std::process::Command::new(if success { "true" } else { "false" })
            .status()
            .unwrap();
        Captured {
            stdout: stdout.into(),
            stderr: stderr.into(),
            status,
        }
    }

    #[test]
    fn parses_mixed_fixture() {
        let prepared = CargoBuild.prepare(argv(&["cargo", "build"]));
        let out = CargoBuild
            .parse(&captured(FIXTURE, "", true), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        assert_eq!(v["runner"], "cargo-build");
        assert_eq!(v["summary"]["errors"], 1);
        assert_eq!(v["summary"]["warnings"], 2);
        let diags = v["diagnostics"].as_array().unwrap();
        assert_eq!(diags.len(), 3);
        assert_eq!(diags[0]["loc"], "src/main.rs:10:5");
        assert_eq!(diags[0]["rule"], "E0308");
        assert!(diags.iter().any(|d| d["rule"] == "clippy::needless_return"));
        assert!(out.passthrough_stdout.is_none());
    }

    fn fixture_diags(name: &str) -> Vec<Value> {
        let stdout = std::fs::read_to_string(format!(
            "{}/tests/fixtures/cargo-build/{}",
            env!("CARGO_MANIFEST_DIR"),
            name
        ))
        .unwrap();
        let prepared = CargoBuild.prepare(argv(&["cargo", "build"]));
        let out = CargoBuild
            .parse(&captured(&stdout, "", false), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        v["diagnostics"].as_array().unwrap().clone()
    }

    #[test]
    fn error_msg_carries_primary_span_label() {
        let diags = fixture_diags("mismatched-types.json");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0]["loc"], "src/main.rs:7:18");
        assert_eq!(
            diags[0]["msg"],
            "mismatched types (expected `i32`, found `&str`)"
        );
    }

    #[test]
    fn error_msg_carries_child_help_with_suggestion() {
        let diags = fixture_diags("borrow-and-unused.json");
        let e = diags.iter().find(|d| d["severity"] == "error").unwrap();
        assert_eq!(e["rule"], "E0382");
        assert_eq!(
            e["msg"],
            "borrow of moved value: `v` (value borrowed here after move); \
             help: consider cloning the value if the performance cost is acceptable: `.clone()`"
        );
        // Warnings stay one-line: no label/help noise added.
        let w = diags
            .iter()
            .find(|d| d["msg"] == "unused variable: `x`")
            .expect("warning msg unchanged");
        assert_eq!(w["severity"], "warning");
    }

    #[test]
    fn error_msg_keeps_notes_but_drops_on_by_default_and_url_noise() {
        const WITH_NOTES: &str = r#"
{"reason":"compiler-message","package_id":"foo","target":{"name":"foo"},"message":{"rendered":"","children":[{"children":[],"code":null,"level":"note","message":"`#[deny(clippy::x)]` on by default","rendered":null,"spans":[]},{"children":[],"code":null,"level":"help","message":"for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#x","rendered":null,"spans":[]},{"children":[],"code":null,"level":"note","message":"required by a bound in `foo`","rendered":null,"spans":[]}],"code":{"code":"E0277","explanation":null},"level":"error","message":"the trait bound `X: Y` is not satisfied","spans":[{"file_name":"src/lib.rs","line_start":3,"column_start":5,"is_primary":true,"label":null}]}}
{"reason":"build-finished","success":false}
"#;
        let prepared = CargoBuild.prepare(argv(&["cargo", "build"]));
        let out = CargoBuild
            .parse(&captured(WITH_NOTES, "", false), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        assert_eq!(
            v["diagnostics"][0]["msg"],
            "the trait bound `X: Y` is not satisfied; note: required by a bound in `foo`"
        );
    }

    #[test]
    fn runner_label_reflects_subcommand() {
        let prepared = CargoBuild.prepare(argv(&["cargo", "clippy"]));
        let out = CargoBuild
            .parse(&captured(FIXTURE, "", true), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        assert_eq!(v["runner"], "cargo-clippy");
    }

    #[test]
    fn runner_label_skips_leading_toolchain_token() {
        let prepared = CargoBuild.prepare(argv(&["cargo", "+nightly", "clippy"]));
        let out = CargoBuild
            .parse(&captured(FIXTURE, "", true), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        assert_eq!(v["runner"], "cargo-clippy");
    }

    #[test]
    fn clean_build_with_only_artifact_and_finished_lines_is_zero_counts() {
        let prepared = CargoBuild.prepare(argv(&["cargo", "build"]));
        let out = CargoBuild
            .parse(&captured(CLEAN_BUILD_FIXTURE, "", true), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        assert_eq!(v["summary"]["errors"], 0);
        assert_eq!(v["summary"]["warnings"], 0);
        assert!(v.get("diagnostics").is_none());
        assert!(out.passthrough_stdout.is_none());
        assert!(out.passthrough_stderr.is_none());
    }

    #[test]
    fn duplicate_diagnostic_across_compilation_units_counted_once() {
        let prepared = CargoBuild.prepare(argv(&["cargo", "build", "--all-targets"]));
        let out = CargoBuild
            .parse(&captured(DUPLICATE_DIAGNOSTIC_FIXTURE, "", true), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        assert_eq!(v["summary"]["warnings"], 1);
        assert_eq!(v["diagnostics"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn spanless_link_error_is_counted_not_treated_as_summary() {
        let prepared = CargoBuild.prepare(argv(&["cargo", "build"]));
        let out = CargoBuild
            .parse(&captured(LINK_ERROR_FIXTURE, "", false), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        assert_eq!(v["summary"]["errors"], 1);
        let diags = v["diagnostics"].as_array().unwrap();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0]["msg"], "linking with `cc` failed: exit status: 1");
        // A matched diagnostic explains the failure, so this is NOT an
        // unexplained failure despite the nonzero exit — no raw passthrough.
        assert!(out.passthrough_stdout.is_none());
    }

    #[test]
    fn linker_error_keeps_the_symbols_and_drops_the_command_line() {
        let diags = fixture_diags("linker-error.json");
        assert_eq!(diags.len(), 1);
        let msg = diags[0]["msg"].as_str().unwrap();
        assert!(msg.starts_with("linking with `cc` failed"), "{msg}");
        assert!(msg.contains("_missing_symbol_abc"), "{msg}");
        assert!(msg.contains("_other_missing_symbol"), "{msg}");
        assert!(msg.contains("rl::main"), "{msg}");
        assert!(!msg.contains("-dead_strip"), "{msg}");
        assert!(msg.contains("linker command omitted"), "{msg}");
    }

    /// Hand-authored in the GNU ld shape, with `count` missing symbols and the
    /// command line and linker output in one note.
    fn gnu_link_error(bin: &str, count: usize) -> String {
        let mut note = String::from(
            "LC_ALL=\"C\" \"cc\" \"-m64\" \"/t/symbols.o\" \"-o\" \"/t/out\" \"-nodefaultlibs\"\n",
        );
        for i in 0..count {
            note.push_str(&format!(
                "/usr/bin/ld: {bin}.o: in function `main`:\nmain.rs:(.text+0x{i}): undefined reference to `missing_{i}'\n"
            ));
        }
        note.push_str("collect2: error: ld returned 1 exit status\n");
        json!({
            "reason": "compiler-message",
            "message": {
                "message": "linking with `cc` failed: exit status: 1",
                "level": "error",
                "code": null,
                "spans": [],
                "children": [{"message": note, "level": "note", "spans": []}],
            },
        })
        .to_string()
    }

    fn link_diags(stdout: &str) -> Vec<Value> {
        let prepared = CargoBuild.prepare(argv(&["cargo", "build"]));
        let out = CargoBuild
            .parse(&captured(stdout, "", false), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        v["diagnostics"].as_array().unwrap().clone()
    }

    #[test]
    fn a_long_linker_note_is_cut_with_a_marker_and_keeps_symbols_first() {
        let diags = link_diags(&gnu_link_error("a", 25));
        let msg = diags[0]["msg"].as_str().unwrap();
        for i in 0..25 {
            assert!(msg.contains(&format!("`missing_{i}'")), "{i}: {msg}");
        }
        assert!(msg.contains("linker lines omitted"), "{msg}");
        assert!(!msg.contains("-nodefaultlibs"), "{msg}");
    }

    #[test]
    fn many_missing_symbols_keep_a_caller_and_count_the_names_cut() {
        let diags = fixture_diags("linker-40-symbols.json");
        let msg = diags[0]["msg"].as_str().unwrap();
        assert!(msg.contains("_missing_00"), "{msg}");
        assert!(msg.contains("rl40::main"), "no caller: {msg}");
        // 40 symbols, a header and one caller against 30 lines.
        assert!(msg.contains("12 of them name a symbol"), "{msg}");
    }

    #[test]
    fn link_errors_of_two_binaries_are_both_listed() {
        let both = format!("{}\n{}", gnu_link_error("a", 1), gnu_link_error("b", 1));
        assert_eq!(link_diags(&both).len(), 2);
    }

    #[test]
    fn human_format_output_is_error() {
        let prepared = CargoBuild.prepare(argv(&["cargo", "build", "--message-format", "human"]));
        let human = "warning: unused variable: `x`\n --> src/main.rs:3:5\n";
        assert!(CargoBuild
            .parse(&captured(human, "", true), &prepared)
            .is_err());
    }

    #[test]
    fn user_non_json_message_format_errors_even_with_empty_stdout() {
        // Human format sends everything to stderr; stdout is empty. The old
        // "stdout empty => Ok 0/0" shortcut must not swallow this.
        let prepared = CargoBuild.prepare(argv(&["cargo", "build", "--message-format", "human"]));
        let stderr = "error: could not compile `foo` due to previous error\n";
        assert!(CargoBuild
            .parse(&captured("", stderr, false), &prepared)
            .is_err());
    }

    #[test]
    fn unexplained_failure_passes_raw_streams_through() {
        // Missing manifest / linker failure: cargo aborts before emitting any
        // JSON — the real explanation lives only in stderr. Also covers the
        // empty-stdout + nonzero-exit case.
        let prepared = CargoBuild.prepare(argv(&["cargo", "build"]));
        let stderr = "error: could not find `Cargo.toml` in `/tmp` or any parent directory\n";
        let out = CargoBuild
            .parse(&captured("", stderr, false), &prepared)
            .unwrap();
        let AdapterReport::Value(v) = out.report else {
            panic!("expected value report")
        };
        assert_eq!(v["summary"]["errors"], 0);
        assert_eq!(v["summary"]["warnings"], 0);
        assert!(out.passthrough_stdout.is_none());
        assert_eq!(out.passthrough_stderr.as_deref(), Some(stderr));
    }

    #[test]
    fn progress_noise_stderr_is_dropped_when_explained() {
        let prepared = CargoBuild.prepare(argv(&["cargo", "build"]));
        let stderr = "   Compiling foo v0.1.0 (/repo)\n    Finished dev [unoptimized] target(s)\n";
        let out = CargoBuild
            .parse(&captured(FIXTURE, stderr, true), &prepared)
            .unwrap();
        assert!(out.passthrough_stderr.is_none());
    }

    fn status_ok() -> std::process::ExitStatus {
        std::process::Command::new("true").status().unwrap()
    }

    #[test]
    fn compiler_message_that_no_longer_fits_the_struct_is_an_error() {
        let stdout = "{\"reason\":\"compiler-message\",\"message\":\"not an object\"}\n";
        let cap = Captured {
            stdout: stdout.into(),
            stderr: String::new(),
            status: status_ok(),
        };
        let prepared = CargoBuild.prepare(vec!["cargo".into(), "build".into()]);
        assert!(CargoBuild.parse(&cap, &prepared).is_err());
    }
}
