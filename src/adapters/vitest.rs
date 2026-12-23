use super::jest::{self, ConsoleEntry, ErrorDetail};
use super::report::{is_noise_frame, Failure, TestReport};
use super::{basename, Adapter, ParseOutcome, Prepared};
use crate::runner::Captured;
use anyhow::{Context, Result};
use regex::Regex;
use std::path::PathBuf;
use std::sync::OnceLock;

pub struct Vitest;

impl Adapter for Vitest {
    fn name(&self) -> &'static str {
        "vitest"
    }
    fn matches(&self) -> &'static str {
        "vitest run | npx vitest run | bunx vitest run"
    }
    fn detect(&self, argv: &[String]) -> bool {
        // Bare `vitest` is watch mode; only `vitest run` is a one-shot batch.
        let rest = match argv {
            [first, rest @ ..] if basename(first) == "vitest" => rest,
            [first, second, rest @ ..]
                if matches!(basename(first), "npx" | "bunx" | "pnpx")
                    && basename(second) == "vitest" =>
            {
                rest
            }
            _ => return false,
        };
        rest.iter().any(|a| a == "run") && !rest.iter().any(|a| a == "--watch" || a == "-w")
    }
    fn prepare(&self, mut argv: Vec<String>) -> Prepared {
        if user_reporting(&argv) {
            // The user chose their own reporter/output file: leave argv
            // alone; parse() reads their JSON file, or stdout.
            return Prepared {
                argv,
                artifact: None,
            };
        }
        // vitest >= 4 writes `--reporter=json` output to a file under the
        // project (.vitest/json/output.json) instead of stdout, so always
        // name the file: a temp file, never one in the user's repo. The
        // default reporter keeps vitest's human report (and console output)
        // on stdout/stderr. Works on vitest 3 and 5.
        let artifact = tempfile::Builder::new()
            .prefix("cartoon-vitest-")
            .suffix(".json")
            .tempfile()
            .ok();
        if let Some(f) = &artifact {
            let insert_at = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
            for flag in [
                format!("--outputFile.json={}", f.path().display()),
                "--reporter=json".into(),
                "--reporter=default".into(),
            ] {
                argv.insert(insert_at, flag);
            }
        } else {
            argv.push("--reporter=json".into());
        }
        Prepared {
            argv,
            artifact: artifact.map(super::Artifact::File),
        }
    }
    fn parse(&self, captured: &Captured, prepared: &Prepared) -> Result<ParseOutcome> {
        let file = prepared
            .artifact_path()
            .or_else(|| user_json_output(&prepared.argv));
        let json = match &file {
            Some(p) => std::fs::read_to_string(p).context("vitest JSON report missing")?,
            None => captured.stdout.clone(),
        };
        // With the default reporter on stdout, console output of each test
        // is printed there as `stdout | file > test` blocks.
        let consoles = if file.is_some() {
            vitest_console_entries(&captured.stdout)
        } else {
            Vec::new()
        };
        // Assertion diffs and `Caused by` chains are only in the default
        // reporter's failure blocks on stderr.
        let details = error_details(&captured.stderr);
        let mut report = jest::parse_json_detailed(&json, "vitest", &consoles, &details)?;
        // Errors thrown outside any test (a suite hook, a leaked timer, an
        // unhandled rejection) fail the run but are absent from the JSON
        // report.
        let mut outside = unclaimed_errors(&mut report, &details);
        outside.extend(unhandled_errors(&captured.stderr));
        if !outside.is_empty() {
            // They explain a `success: false`: drop the generic placeholder.
            let before = report.failures.len();
            report.failures.retain(|f| f.id != jest::RUN_FAILED_ID);
            let dropped = (before - report.failures.len()) as u64;
            report.failed = report.failed.saturating_sub(dropped);
            report.failed += outside.len() as u64;
            report.failures.extend(outside);
        }
        let unexplained = jest::explain_run_failure(&mut report, &captured.stderr, "ERROR: ");
        Ok(ParseOutcome {
            report: super::AdapterReport::Tests(report),
            // stdout was the JSON payload (or, with our injected file
            // reporter, vitest's human summary); stderr was its failure
            // detail. Both consumed unless the failure is otherwise
            // unexplained.
            passthrough_stdout: (unexplained && file.is_some() && !captured.stdout.is_empty())
                .then(|| captured.stdout.clone()),
            passthrough_stderr: (unexplained && !captured.stderr.is_empty())
                .then(|| captured.stderr.clone()),
        })
    }
}

/// A user-supplied `--reporter` or `--outputFile` (any form).
fn user_reporting(argv: &[String]) -> bool {
    argv.iter().any(|a| {
        let name = a.split('=').next().unwrap_or(a);
        name == "--reporter" || name == "--outputFile" || name.starts_with("--outputFile.")
    })
}

/// The JSON report path from a user's `--outputFile=<p>`,
/// `--outputFile.json=<p>` or the two-token forms.
fn user_json_output(argv: &[String]) -> Option<PathBuf> {
    for (i, a) in argv.iter().enumerate() {
        for flag in ["--outputFile.json", "--outputFile"] {
            if let Some(v) = a.strip_prefix(&format!("{flag}=")) {
                return Some(PathBuf::from(v));
            }
            if a == flag {
                return argv.get(i + 1).map(PathBuf::from);
            }
        }
    }
    None
}

/// `stdout | src/ok.test.js > suite > test` blocks from vitest's default
/// reporter, up to the next blank line.
fn vitest_console_entries(stdout: &str) -> Vec<ConsoleEntry> {
    static HEAD: OnceLock<Regex> = OnceLock::new();
    let head = HEAD.get_or_init(|| Regex::new(r"^(stdout|stderr) \| (\S+)(?: > (.+))?$").unwrap());
    let mut entries: Vec<ConsoleEntry> = Vec::new();
    let mut open = false;
    for raw in stdout.lines() {
        let line = jest::strip_ansi(raw);
        if let Some(c) = head.captures(line.trim_end()) {
            entries.push(ConsoleEntry {
                file: c[2].to_string(),
                test: c.get(3).map(|m| m.as_str().to_string()),
                line: None,
                lines: Vec::new(),
            });
            open = true;
            continue;
        }
        if line.trim().is_empty() {
            open = false;
            continue;
        }
        if open {
            if let Some(e) = entries.last_mut() {
                e.lines.push(format!("console: {}", line.trim()));
            }
        }
    }
    entries
}

const RULE: char = '\u{23af}'; // ⎯

/// Lines of a `Serialized Error:` object kept, at most.
const MAX_SERIALIZED_LINES: usize = 5;

/// One ` FAIL ` block of the default reporter. Identical errors share a
/// block with several headers.
struct FailBlock {
    headers: Vec<String>,
    body: Vec<String>,
}

fn fail_blocks(stderr: &str) -> Vec<FailBlock> {
    let mut out: Vec<FailBlock> = Vec::new();
    let mut current: Option<FailBlock> = None;
    for raw in stderr.lines() {
        let line = jest::strip_ansi(raw);
        let line = line.trim_end();
        if let Some(header) = line.strip_prefix(" FAIL ") {
            match current.as_mut() {
                Some(b) if b.body.is_empty() => b.headers.push(header.into()),
                _ => out.extend(current.replace(FailBlock {
                    headers: vec![header.into()],
                    body: Vec::new(),
                })),
            }
        } else if line.starts_with(RULE) {
            // `⎯⎯[2/9]⎯` and titled banners end a block; a bare rule only
            // precedes `Serialized Error:`.
            if !line.trim_matches(RULE).is_empty() {
                out.extend(current.take());
            }
        } else if let Some(b) = current.as_mut() {
            if !line.is_empty() {
                b.body.push(line.into());
            }
        }
    }
    out.extend(current);
    out
}

/// Split a block into message and diff, its frames, and its causes. The
/// source code frames are dropped.
fn error_detail(header: &str, body: &[String]) -> ErrorDetail {
    static FRAME: OnceLock<Regex> = OnceLock::new();
    let frame = FRAME.get_or_init(|| Regex::new(r"^\s*\u{276f} (.*:\d+:\d+)$").unwrap());
    // `file > describe > name`, or `file [ file ]` for the file itself.
    let (file, test) = header.split_once(" > ").unwrap_or((header, ""));
    let file = file.split(" [ ").next().unwrap_or(file).trim();
    // Drop a project badge (`|name| `, or `name  ` once colors are gone).
    let file = file.rsplit("| ").next().unwrap_or(file);
    let mut file = file.rsplit("  ").next().unwrap_or(file);
    while let Some(rest) = file.strip_prefix("../") {
        file = rest;
    }
    let (mut head, mut frames, mut causes) = (Vec::new(), Vec::new(), Vec::new());
    let (mut framed, mut caused) = (false, false);
    let mut lines = body.iter();
    while let Some(line) = lines.next() {
        if line.starts_with("Serialized Error:") {
            causes.push(line.clone());
            causes.extend(lines.by_ref().take(MAX_SERIALIZED_LINES - 1).cloned());
            let extra = lines.by_ref().count();
            if extra > 0 {
                causes.push(format!("\u{2026} +{extra} lines omitted (see raw_log)"));
            }
        } else if line.starts_with("Caused by:") {
            (framed, caused) = (false, true);
            causes.push(line.clone());
        } else if let Some(c) = frame.captures(line) {
            framed = true;
            let at = format!("at {}", &c[1]);
            if !is_noise_frame(&at) {
                if caused {
                    causes.push(at);
                } else {
                    frames.push(at);
                }
            }
        } else if !framed {
            if caused {
                causes.push(line.clone());
            } else {
                head.push(line.clone());
            }
        }
    }
    ErrorDetail {
        file: file.into(),
        test: test.trim().into(),
        head,
        frames,
        causes,
        claimed: Default::default(),
    }
}

fn error_details(stderr: &str) -> Vec<ErrorDetail> {
    fail_blocks(stderr)
        .iter()
        .flat_map(|b| b.headers.iter().map(|h| error_detail(h, &b.body)))
        .collect()
}

/// Blocks no test of the JSON report claimed: a file's own block adds to its
/// suite failure, anything else (a throwing `beforeAll`) is a new failure.
fn unclaimed_errors(report: &mut TestReport, details: &[ErrorDetail]) -> Vec<Failure> {
    let mut out = Vec::new();
    for d in details.iter().filter(|d| !d.claimed.get()) {
        let first = d.head.first().map_or("", |h| h.trim());
        if d.test.is_empty() {
            let suite = report
                .failures
                .iter_mut()
                .find(|f| f.loc.is_empty() && jest::same_file(&f.id, &d.file));
            if let Some(f) = suite {
                let extra: Vec<String> = if first.contains(&f.msg) {
                    d.causes.clone()
                } else {
                    d.lines().collect()
                };
                let new: Vec<String> = extra.into_iter().filter(|l| !f.trace.contains(l)).collect();
                f.trace.extend(new);
                continue;
            }
        } else {
            // A test already reported under a path we could not match.
            let test = d.test.replace(" > ", " ");
            if report
                .failures
                .iter()
                .any(|f| f.id == test && f.msg == first)
            {
                continue;
            }
        }
        out.push(Failure {
            id: if d.test.is_empty() {
                d.file.clone()
            } else {
                format!("{} > {}", d.file, d.test)
            },
            loc: d.file.clone(),
            msg: first.into(),
            trace: d.lines().skip(1).collect(),
        });
    }
    out
}

/// One failure per error in vitest's `Unhandled Errors` section (stderr).
fn unhandled_errors(stderr: &str) -> Vec<Failure> {
    let mut out: Vec<Failure> = Vec::new();
    let mut in_section = false;
    let mut current: Option<Failure> = None;
    // Lines up to the first frame belong to the message (and its diff).
    let mut framed = false;
    for raw in stderr.lines() {
        let line = jest::strip_ansi(raw);
        let t = line.trim();
        let is_rule_line = t.starts_with(RULE);
        if is_rule_line {
            let title = t.trim_matches(|c: char| c == RULE || c.is_whitespace());
            if title.starts_with("Unhandled Error") {
                in_section = true;
                continue;
            }
            out.extend(current.take());
            if in_section && !title.is_empty() && !title.starts_with('[') {
                // `⎯⎯ Uncaught Exception ⎯⎯` / `⎯⎯ Unhandled Rejection ⎯⎯`
                framed = false;
                current = Some(Failure {
                    id: "(unhandled error)".into(),
                    loc: String::new(),
                    msg: String::new(),
                    trace: vec![title.to_string()],
                });
            } else if title.is_empty() {
                in_section = false;
            }
            continue;
        }
        let Some(f) = current.as_mut() else {
            continue;
        };
        if t.is_empty() {
            continue;
        }
        if f.msg.is_empty() {
            f.msg = t.to_string();
        } else if t.starts_with('\u{276f}') {
            framed = true;
            if !is_noise_frame(t) {
                f.trace.push(t.to_string());
            }
        } else if !framed
            || t.starts_with("Caused by:")
            || t.starts_with("This error originated in")
            || t.starts_with("The latest test that might")
        {
            f.trace.push(t.to_string());
        }
    }
    out.extend(current);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn captured(stdout: &str) -> Captured {
        use std::process::Command;
        let status = Command::new("true").status().unwrap();
        Captured {
            stdout: stdout.into(),
            stderr: String::new(),
            status,
        }
    }

    #[test]
    fn detects_vitest_run() {
        assert!(Vitest.detect(&argv(&["vitest", "run"])));
        assert!(Vitest.detect(&argv(&["npx", "vitest", "run", "src/"])));
        assert!(Vitest.detect(&argv(&["bunx", "vitest", "run"])));
        assert!(Vitest.detect(&argv(&["./node_modules/.bin/vitest", "run"])));
    }

    #[test]
    fn bare_vitest_is_watch_mode_not_detected() {
        assert!(!Vitest.detect(&argv(&["vitest"])));
        assert!(!Vitest.detect(&argv(&["npx", "vitest", "--coverage"])));
    }

    #[test]
    fn other_tools_not_detected() {
        assert!(!Vitest.detect(&argv(&["vite", "run"])));
        assert!(!Vitest.detect(&argv(&["jest", "run"])));
        assert!(!Vitest.detect(&argv(&[])));
    }

    #[test]
    fn prepare_writes_json_to_a_temp_file_and_keeps_the_default_reporter() {
        let p = Vitest.prepare(argv(&["vitest", "run", "src/"]));
        let path = p.artifact_path().expect("temp json artifact");
        assert_eq!(
            p.argv,
            vec![
                "vitest".to_string(),
                "run".into(),
                "src/".into(),
                "--reporter=default".into(),
                "--reporter=json".into(),
                format!("--outputFile.json={}", path.display()),
            ]
        );
        assert!(path.starts_with(std::env::temp_dir()));
    }

    #[test]
    fn prepare_respects_user_reporter_and_output_file() {
        for a in [
            argv(&["vitest", "run", "--reporter=json"]),
            argv(&["vitest", "run", "--reporter", "verbose"]),
            argv(&["vitest", "run", "--outputFile=out.json"]),
            argv(&["vitest", "run", "--outputFile.json", "r.json"]),
        ] {
            let p = Vitest.prepare(a.clone());
            assert_eq!(p.argv, a);
            assert!(p.artifact.is_none());
        }
        assert_eq!(
            user_json_output(&argv(&["vitest", "run", "--outputFile.json", "r.json"])),
            Some(PathBuf::from("r.json"))
        );
        assert_eq!(
            user_json_output(&argv(&["vitest", "--outputFile=o.json"])),
            Some(PathBuf::from("o.json"))
        );
    }

    #[test]
    fn watch_flag_is_not_detected() {
        assert!(!Vitest.detect(&argv(&["vitest", "run", "--watch"])));
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/vitest/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    /// Parse a real vitest run as if our injected reporter had written
    /// `<v>-report.json`, with the run's human stdout/stderr.
    fn parse_real(v: &str) -> crate::adapters::report::TestReport {
        let prepared = Vitest.prepare(argv(&["vitest", "run"]));
        std::fs::write(
            prepared.artifact_path().unwrap(),
            fixture(&format!("{v}-report.json")),
        )
        .unwrap();
        let status = std::process::Command::new("false").status().unwrap();
        let cap = Captured {
            stdout: fixture(&format!("{v}-stdout.txt")),
            stderr: fixture(&format!("{v}-stderr.txt")),
            status,
        };
        match Vitest.parse(&cap, &prepared).unwrap().report {
            super::super::AdapterReport::Tests(r) => r,
            _ => panic!("expected test report"),
        }
    }

    #[test]
    fn real_vitest_3_and_5_runs_report_every_failure() {
        for v in ["v3", "v5"] {
            let r = parse_real(v);
            // 1 failed test + 2 suites that failed to load + 1 unhandled error.
            assert_eq!((r.total, r.passed, r.failed), (4, 3, 4), "{v}");
            let ids: Vec<&str> = r.failures.iter().map(|f| f.id.as_str()).collect();
            assert!(ids.contains(&"fails"), "{v}: {ids:?}");
            assert!(
                ids.iter().any(|i| i.ends_with("src/missing.test.js")),
                "{v}: {ids:?}"
            );
            assert!(
                ids.iter().any(|i| i.ends_with("src/syntax.test.js")),
                "{v}: {ids:?}"
            );
            let missing = r
                .failures
                .iter()
                .find(|f| f.id.ends_with("src/missing.test.js"))
                .unwrap();
            assert!(
                missing
                    .msg
                    .starts_with("Cannot find module './does-not-exist'"),
                "{v}: {}",
                missing.msg
            );
            let unhandled = r
                .failures
                .iter()
                .find(|f| f.id == "(unhandled error)")
                .expect("unhandled error reported");
            assert_eq!(unhandled.msg, "Error: late boom", "{v}");
            assert!(
                unhandled
                    .trace
                    .iter()
                    .any(|l| l.contains("src/unhandled.test.js:2:48")),
                "{v}: {:?}",
                unhandled.trace
            );
            let fails = r.failures.iter().find(|f| f.id == "fails").unwrap();
            assert!(
                fails.trace.contains(&"console: debug value 42".to_string()),
                "{v}: {:?}",
                fails.trace
            );
        }
    }

    fn parse_run(json: &str, stderr: &str) -> crate::adapters::report::TestReport {
        let prepared = Vitest.prepare(argv(&["vitest", "run"]));
        std::fs::write(prepared.artifact_path().unwrap(), json).unwrap();
        let mut cap = captured("");
        cap.stderr = stderr.into();
        match Vitest.parse(&cap, &prepared).unwrap().report {
            super::super::AdapterReport::Tests(r) => r,
            _ => panic!("expected test report"),
        }
    }

    /// Real vitest 5: assertion diffs, an afterEach error, two `expect.soft`
    /// failures, `Error.cause`, merged identical errors, a throwing
    /// `beforeAll` and an unhandled error with a cause.
    fn errors_run() -> crate::adapters::report::TestReport {
        parse_run(
            &fixture("errors-report.json"),
            &fixture("errors-stderr.txt"),
        )
    }

    fn trace_of(r: &crate::adapters::report::TestReport, id: &str) -> Vec<String> {
        r.failures
            .iter()
            .find(|f| f.id == id)
            .unwrap_or_else(|| panic!("no failure {id}: {:?}", r.failures))
            .trace
            .clone()
    }

    #[test]
    fn assertion_diffs_reach_the_rendered_report() {
        let out = crate::adapters::report::render(&errors_run(), 20);
        for want in [
            r#"-     \"tz\": \"UTC\","#,
            r#"+     \"tz\": \"PST\","#,
            "- bar",
            "+ foo",
        ] {
            assert!(out.contains(want), "missing {want}; got:\n{out}");
        }
    }

    #[test]
    fn every_error_message_reaches_the_rendered_report() {
        let out = crate::adapters::report::render(&errors_run(), 20);
        for want in [
            "cleanup failed: temp dir locked",
            "softB: expected 'x' to be 'y'",
            "Caused by: Error: ECONNREFUSED db",
            "Caused by: AssertionError: expected 'left' to be 'right'",
            r#"Received: \"left\""#,
            "setup exploded",
            "Caused by: Error: late root",
            "errors.test.js:37:60",
        ] {
            assert!(out.contains(want), "missing {want}; got:\n{out}");
        }
        assert!(!out.contains("node:internal"), "got:\n{out}");
    }

    #[test]
    fn each_diff_stays_with_its_own_error() {
        let soft = trace_of(&errors_run(), "d soft").join("\n");
        let second = soft.find("softB").expect("second soft failure");
        assert!(soft.find(r#"Expected: "b""#).unwrap() < second, "{soft}");
        assert!(soft.find(r#"Expected: "y""#).unwrap() > second, "{soft}");
        // Vitest prints one body under both headers of identical errors.
        for id in ["grouped first", "grouped second"] {
            let t = trace_of(&errors_run(), id);
            assert!(t.contains(&r#"-   "k": 2,"#.to_string()), "{id}: {t:?}");
        }
    }

    #[test]
    fn a_throwing_suite_hook_is_a_failure_of_its_own() {
        let r = errors_run();
        let hooked = r
            .failures
            .iter()
            .find(|f| f.id == "errors.test.js > hooked")
            .expect("suite hook error");
        assert_eq!(hooked.msg, "Error: setup exploded");
        assert_eq!(hooked.trace, vec!["at errors.test.js:32:27"]);
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (11, 2, 10, 1));
        assert_eq!(r.failures.len(), 10);
    }

    #[test]
    fn serialized_error_is_kept_and_bounded() {
        let json = r#"{"numTotalTests":1,"numPassedTests":0,"numFailedTests":1,"startTime":0,"testResults":[{"name":"/p/a.test.js","status":"failed","message":"","assertionResults":[{"fullName":"t","status":"failed","failureMessages":["Error: boom\n    at /p/a.test.js:1:1"]}]}]}"#;
        let props: String = (0..9).map(|i| format!("  k{i}: {i},\n")).collect();
        let stderr = format!(
            " FAIL  a.test.js > t\nError: boom\n \u{276f} a.test.js:1:1\n\n\u{23af}\u{23af}\u{23af}\u{23af}\nSerialized Error: {{\n{props}}}\n\u{23af}\u{23af}\u{23af}\u{23af}[1/1]\u{23af}\n"
        );
        let t = parse_run(json, &stderr).failures[0].trace.join("\n");
        assert!(t.contains("Serialized Error: {"), "{t}");
        assert!(t.contains("+6 lines omitted"), "{t}");
    }

    #[test]
    fn file_level_suite_blocks_add_their_cause_without_a_second_row() {
        let r = parse_real("v3");
        assert_eq!(r.failed, 4);
        let t = r
            .failures
            .iter()
            .find(|f| f.id.ends_with("src/missing.test.js"))
            .unwrap()
            .trace
            .join("\n");
        assert!(t.contains("Caused by: Error: Failed to load url"), "{t}");
    }

    #[test]
    fn missing_json_file_is_a_parse_error() {
        // vitest died before writing its report: fall back generically.
        let prepared = Vitest.prepare(argv(&["vitest", "run"]));
        assert!(Vitest.parse(&captured("boom"), &prepared).is_err());
    }

    #[test]
    fn parses_jest_shaped_fixture_with_vitest_runner() {
        let path = format!(
            "{}/tests/fixtures/jest/mixed.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let stdout = std::fs::read_to_string(path).unwrap();
        // A user-chosen `--reporter=json` still reports on stdout (vitest 3).
        let prepared = Vitest.prepare(argv(&["vitest", "run", "--reporter=json"]));
        let outcome = Vitest.parse(&captured(&stdout), &prepared).unwrap();
        match outcome.report {
            super::super::AdapterReport::Tests(r) => {
                assert_eq!(r.runner, "vitest");
                assert_eq!((r.total, r.passed, r.failed, r.skipped), (3, 1, 1, 1));
            }
            _ => panic!("expected test report"),
        }
        assert!(outcome.passthrough_stdout.is_none());
        assert!(outcome.passthrough_stderr.is_none());
    }
}
