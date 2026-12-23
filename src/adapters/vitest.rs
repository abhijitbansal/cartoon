use super::jest::{self, ConsoleEntry, ErrorDetail};
use super::report::{is_noise_frame, Failure};
use super::{basename, jvm_reports, Adapter, ParseOutcome, Prepared};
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
            // Their report file may be an earlier run's: note its state.
            let artifact = user_json_output(&argv).and_then(|f| jvm_reports::snapshot(&[f]));
            return Prepared { argv, artifact };
        }
        // vitest >= 4 writes `--reporter=json` output to a file under the
        // project (.vitest/json/output.json) instead of stdout, so always
        // name the file: a temp file, never one in the user's repo. The
        // default reporter keeps vitest's human report (and console output)
        // on stdout/stderr. Works on vitest 3 and 5.
        let artifact = tempfile::Builder::new()
            .prefix(OWN_REPORT)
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
        let file = report_path(prepared)?;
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
        // Assertion diffs, `Caused by` chains and suite hook errors are only
        // in the default reporter's failure summary on stderr.
        let stderr: Vec<String> = captured.stderr.lines().map(jest::strip_ansi).collect();
        let (details, summary_end) = summary_errors(&stderr);
        let mut report = jest::parse_json_detailed(&json, "vitest", &consoles, &details)?;
        // Errors thrown outside any test (a leaked timer, an unhandled
        // rejection) fail the run but are absent from the JSON report. A run
        // that passed has none, whatever its tests printed.
        let failed_run = !captured.status.success();
        let outside = if failed_run {
            unhandled_errors(&stderr[summary_end..])
        } else {
            Vec::new()
        };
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
        // A block the report could not place stays readable.
        let unshown = failed_run && details.iter().any(|d| !d.claimed.get());
        Ok(ParseOutcome {
            report: super::AdapterReport::Tests(report),
            // stdout was the JSON payload (or, with our injected file
            // reporter, vitest's human summary); stderr was its failure
            // detail. Both consumed unless the failure is otherwise
            // unexplained.
            passthrough_stdout: (unexplained && file.is_some() && !captured.stdout.is_empty())
                .then(|| captured.stdout.clone()),
            passthrough_stderr: ((unexplained || unshown) && !captured.stderr.is_empty())
                .then(|| captured.stderr.clone()),
        })
    }
}

/// A user-supplied `--reporter` or `--outputFile` (any form).
/// The JSON file to read, if there is one: the temp file we named, or the
/// user's own when this run wrote it. A run that dies first leaves the
/// previous run's file.
fn report_path(prepared: &Prepared) -> Result<Option<PathBuf>> {
    let ours = prepared.artifact_path().filter(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(OWN_REPORT))
    });
    if ours.is_some() {
        return Ok(ours);
    }
    let Some(user) = user_json_output(&prepared.argv) else {
        return Ok(None);
    };
    let written = jvm_reports::written_this_run(prepared, std::slice::from_ref(&user))?;
    anyhow::ensure!(
        !written.is_empty(),
        "vitest JSON report not written by this run"
    );
    Ok(Some(user))
}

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
/// Name prefix of the JSON file we ask for, to tell it from the snapshot
/// taken of a user's file.
const OWN_REPORT: &str = "cartoon-vitest-";

/// Lines of a `Serialized Error:` object kept, at most.
const MAX_SERIALIZED_LINES: usize = 5;

/// One ` FAIL ` block of the failure summary. Identical errors share a
/// block with several headers.
#[derive(Default)]
struct FailBlock {
    headers: Vec<String>,
    body: Vec<String>,
    /// Listed under `Failed Suites`, not `Failed Tests`.
    suite: bool,
}

/// The title of a `⎯⎯ … ⎯⎯` line.
fn banner_title(line: &str) -> Option<&str> {
    let title = line.trim().strip_prefix(RULE)?;
    Some(title.trim_matches(|c: char| c == RULE || c.is_whitespace()))
}

/// The kind of summary banner `line` is: `⎯⎯ Failed Suites 2 ⎯⎯` → suites.
fn summary_banner(line: &str) -> Option<bool> {
    // Vitest's own banners start the line.
    let title = banner_title(line).filter(|_| line.starts_with(RULE))?;
    if title.starts_with("Failed Suites ") {
        Some(true)
    } else {
        title.starts_with("Failed Tests ").then_some(false)
    }
}

/// `⎯⎯[2/9]⎯`, the divider closing a block → (2, 9).
fn divider(line: &str) -> Option<(usize, usize)> {
    let inner = line.strip_prefix(RULE)?;
    let inner = inner.trim_matches(RULE);
    let (k, n) = inner
        .strip_prefix('[')?
        .strip_suffix(']')?
        .split_once('/')?;
    Some((k.parse().ok()?, n.parse().ok()?))
}

/// The blocks of the run's failure summary and the line after its last one.
/// Tests can print anything while they run, so only the last chain of
/// `[1/n]`, `[2/n]`, … dividers and the banner above it count.
fn fail_blocks(lines: &[String]) -> (Vec<FailBlock>, usize) {
    let dividers: Vec<(usize, usize, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(at, l)| divider(l.trim_end()).map(|(k, n)| (at, k, n)))
        .collect();
    let Some(head) = dividers.iter().rposition(|&(_, k, _)| k == 1) else {
        return (Vec::new(), 0);
    };
    let (first_end, _, total) = dividers[head];
    let Some(banner) = lines[..first_end]
        .iter()
        .rposition(|l| summary_banner(l.trim_end()).is_some())
    else {
        return (Vec::new(), 0);
    };
    let chain = dividers[head..]
        .iter()
        .enumerate()
        .take_while(|&(i, &(_, k, n))| k == i + 1 && n == total)
        .map(|(_, &(at, _, _))| at);
    let mut out = Vec::new();
    let (mut start, mut suite) = (banner, false);
    for end in chain {
        let mut block = FailBlock::default();
        for line in &lines[start..end] {
            let line = line.trim_end();
            let header = line.strip_prefix(" FAIL ");
            if block.headers.is_empty() {
                // Banners and blank lines lead up to the headers.
                match (summary_banner(line), header) {
                    (Some(kind), _) => suite = kind,
                    (None, Some(h)) => block.headers.push(h.into()),
                    (None, None) if line.is_empty() => {}
                    (None, None) => break,
                }
            } else if let (true, Some(h)) = (block.body.is_empty(), header) {
                block.headers.push(h.into());
            } else if !line.is_empty() && !line.trim_matches(RULE).is_empty() {
                // A bare rule only precedes `Serialized Error:`.
                block.body.push(line.into());
            }
        }
        if !block.headers.is_empty() {
            block.suite = suite;
            out.push(block);
        }
        start = end + 1;
    }
    (out, start)
}

/// Split a block into message and diff, its frames, and its causes. The
/// source code frames are dropped.
fn error_detail(header: &str, block: &FailBlock) -> ErrorDetail {
    let body = &block.body;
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
    let mut lines = body.iter().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with("Serialized Error:") {
            // The object ends where the error's cause begins.
            let mut shown = 1;
            let mut extra = 0;
            causes.push(line.clone());
            while let Some(line) = lines.next_if(|l| !l.starts_with("Caused by:")) {
                if shown < MAX_SERIALIZED_LINES {
                    causes.push(line.clone());
                    shown += 1;
                } else {
                    extra += 1;
                }
            }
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
        suite: block.suite,
        merged: block.headers.len() > 1,
        claimed: Default::default(),
    }
}

fn summary_errors(lines: &[String]) -> (Vec<ErrorDetail>, usize) {
    let (blocks, end) = fail_blocks(lines);
    let details = blocks
        .iter()
        .flat_map(|b| b.headers.iter().map(|h| error_detail(h, b)))
        .collect();
    (details, end)
}

/// One failure per error in vitest's `Unhandled Errors` section (stderr):
/// from its last heading, after whatever the tests printed.
fn unhandled_errors(lines: &[String]) -> Vec<Failure> {
    let section = lines
        .iter()
        .rposition(|l| banner_title(l) == Some("Unhandled Errors"))
        .or_else(|| {
            lines
                .iter()
                .position(|l| banner_title(l).is_some_and(|t| t.starts_with("Unhandled Error")))
        });
    let Some(section) = section else {
        return Vec::new();
    };
    let mut out: Vec<Failure> = Vec::new();
    let mut in_section = false;
    let mut current: Option<Failure> = None;
    // Lines up to the first frame belong to the message (and its diff).
    let mut framed = false;
    for line in &lines[section..] {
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
            let ours = |f: PathBuf| f.to_string_lossy().contains(OWN_REPORT);
            assert!(!p.artifact_path().is_some_and(ours));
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
        cap.status = std::process::Command::new("false").status().unwrap();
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
            "\u{23af}\u{23af} Failed Tests 1 \u{23af}\u{23af}\n\n FAIL  a.test.js > t\nError: boom\n \u{276f} a.test.js:1:1\n\n\u{23af}\u{23af}\u{23af}\u{23af}\nSerialized Error: {{\n{props}}}\n\u{23af}\u{23af}\u{23af}\u{23af}[1/1]\u{23af}\n"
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

    /// Real vitest 5: two projects over one file, `test.each` rows sharing a
    /// name and a first message line, a hook-only describe, and test output
    /// and messages that look like parts of the failure summary.
    fn namesakes_run() -> crate::adapters::report::TestReport {
        parse_run(
            &fixture("namesakes-report.json"),
            &fixture("namesakes-stderr.txt"),
        )
    }

    fn traces_named(r: &crate::adapters::report::TestReport, id: &str) -> Vec<String> {
        r.failures
            .iter()
            .filter(|f| f.id == id)
            .map(|f| f.trace.join("\n"))
            .collect()
    }

    #[test]
    fn namesakes_with_one_first_line_keep_their_own_diffs() {
        let r = namesakes_run();
        let who = traces_named(&r, "who");
        assert_eq!(who.len(), 2);
        assert!(who[0].contains(r#""who": "ONE""#), "{}", who[0]);
        assert!(!who[0].contains("TWO"), "{}", who[0]);
        assert!(who[1].contains(r#""who": "TWO""#), "{}", who[1]);
        assert!(!who[1].contains("ONE"), "{}", who[1]);
        let only = traces_named(&r, "only");
        assert!(!only[0].contains("ONLY_TWO"), "{}", only[0]);
        assert!(!only[1].contains("ONLY_ONE"), "{}", only[1]);
    }

    #[test]
    fn blocks_that_cannot_be_matched_are_shown_as_unmatched() {
        // Vitest merged rows 1 and 3, so block order is not test order.
        let r = namesakes_run();
        let rows = traces_named(&r, "row");
        assert_eq!(rows.len(), 6);
        for t in &rows {
            if t.contains(r#""got": "a""#) || t.contains(r#""got": "b""#) {
                assert!(t.contains("One of 6 same-named failures"), "{t}");
            }
        }
        let out = crate::adapters::report::render(&r, 20);
        assert!(out.contains(r#"+   \"got\": \"a\","#), "got:\n{out}");
        assert!(out.contains(r#"+   \"got\": \"b\","#), "got:\n{out}");
    }

    #[test]
    fn rows_come_only_from_the_json_report() {
        let r = namesakes_run();
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (18, 1, 17, 1));
        let ids: Vec<&str> = r.failures.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids.len(), 17, "{ids:?}");
        assert!(ids.contains(&"hook.test.js > only hook"), "{ids:?}");
        // The hook error replaces the suite's "failed to run" placeholder.
        assert!(!ids.iter().any(|i| i.ends_with("/hook.test.js")), "{ids:?}");
        for fake in ["printed by a test", "invented.js", "some/other.js"] {
            assert!(!ids.iter().any(|i| i.contains(fake)), "{ids:?}");
        }
    }

    #[test]
    fn a_cause_after_serialized_properties_keeps_its_frame() {
        let t = traces_named(&namesakes_run(), "nested props").remove(0);
        assert!(t.contains("Serialized Error: {"), "{t}");
        assert!(t.contains("Caused by: Error: ROOTDB"), "{t}");
        assert!(t.contains("at same.test.js:22:16"), "{t}");
        assert!(!t.contains('\u{276f}'), "{t}");
    }

    #[test]
    fn a_fully_placed_failing_run_keeps_stderr_consumed() {
        for v in ["v3", "v5", "errors", "namesakes"] {
            let prepared = Vitest.prepare(argv(&["vitest", "run"]));
            std::fs::write(
                prepared.artifact_path().unwrap(),
                fixture(&format!("{v}-report.json")),
            )
            .unwrap();
            let mut cap = captured("");
            cap.status = std::process::Command::new("false").status().unwrap();
            cap.stderr = fixture(&format!("{v}-stderr.txt"));
            let out = Vitest.parse(&cap, &prepared).unwrap();
            assert!(out.passthrough_stderr.is_none(), "{v}");
        }
    }

    #[test]
    fn a_leading_space_name_is_one_row_with_its_diff() {
        let rows = traces_named(&namesakes_run(), " lead space");
        assert_eq!(rows.len(), 2);
        for t in rows {
            assert!(t.contains("- 2\n+ 1"), "{t}");
        }
    }

    #[test]
    fn test_output_never_fails_a_passing_run() {
        let json = r#"{"numTotalTests":1,"numPassedTests":1,"numFailedTests":0,"startTime":0,"success":true,"testResults":[{"name":"/p/a.test.js","status":"passed","message":"","assertionResults":[{"fullName":"t","status":"passed","failureMessages":[]}]}]}"#;
        let r = "\u{23af}\u{23af}\u{23af}";
        let prepared = Vitest.prepare(argv(&["vitest", "run"]));
        std::fs::write(prepared.artifact_path().unwrap(), json).unwrap();
        let mut cap = captured("");
        cap.stderr = format!(
            "stderr | a.test.js > t\n{r} Failed Tests 1 {r}\n\n FAIL  some/other.js > x\nError: no\n\n{r}[1/1]{r}\n\n{r} Unhandled Errors {r}\n\n{r} Uncaught Exception {r}\nError: nor this\n"
        );
        let out = Vitest.parse(&cap, &prepared).unwrap();
        assert!(out.passthrough_stderr.is_none());
        match out.report {
            super::super::AdapterReport::Tests(t) => {
                assert_eq!((t.failed, t.failures.len()), (0, 0), "{:?}", t.failures)
            }
            _ => panic!("expected test report"),
        }
    }

    #[test]
    fn a_block_for_no_failed_test_adds_no_row_and_keeps_stderr() {
        let json = r#"{"numTotalTests":1,"numPassedTests":0,"numFailedTests":1,"startTime":0,"success":false,"testResults":[{"name":"/p/a.test.js","status":"failed","message":"","assertionResults":[{"fullName":"t","status":"failed","failureMessages":["Error: boom\n    at /p/a.test.js:1:1"]}]}]}"#;
        let r = "\u{23af}\u{23af}\u{23af}";
        let prepared = Vitest.prepare(argv(&["vitest", "run"]));
        std::fs::write(prepared.artifact_path().unwrap(), json).unwrap();
        let mut cap = captured("");
        cap.status = std::process::Command::new("false").status().unwrap();
        cap.stderr = format!(
            "{r} Failed Tests 2 {r}\n\n FAIL  a.test.js > t\nError: boom\n \u{276f} a.test.js:1:1\n\n{r}[1/2]{r}\n\n FAIL  a.test.js > unknown\nError: stray\n\n{r}[2/2]{r}\n"
        );
        let out = Vitest.parse(&cap, &prepared).unwrap();
        assert!(out.passthrough_stderr.is_some());
        match out.report {
            super::super::AdapterReport::Tests(t) => {
                assert_eq!((t.failed, t.failures.len()), (1, 1), "{:?}", t.failures)
            }
            _ => panic!("expected test report"),
        }
    }

    /// Files that failed to load: (JSON path, message) rows, and printed
    /// (path, message, cause) blocks. Returns each row's trace.
    fn load_errors(files: &[(&str, &str)], blocks: &[(&str, &str, &str)]) -> Vec<String> {
        let rows: Vec<serde_json::Value> = files
            .iter()
            .map(|(name, message)| {
                serde_json::json!({"name": name, "status": "failed", "message": message, "assertionResults": []})
            })
            .collect();
        let json = serde_json::json!({"numTotalTests": 0, "numPassedTests": 0, "numFailedTests": 0, "startTime": 0, "success": false, "testResults": rows});
        let (r, n) = ("\u{23af}\u{23af}\u{23af}", blocks.len());
        let mut stderr = format!("{r} Failed Suites {n} {r}\n\n");
        for (k, (path, message, cause)) in blocks.iter().enumerate() {
            stderr.push_str(&format!(
                " FAIL  {path} [ {path} ]\nError: {message}\n \u{276f} {path}:1:7\n\nCaused by: Error: {cause}\n \u{276f} {path}:1:42\n\n{r}[{}/{n}]{r}\n\n",
                k + 1
            ));
        }
        let report = parse_run(&json.to_string(), &stderr);
        assert_eq!(report.failures.len(), files.len(), "{:?}", report.failures);
        report.failures.iter().map(|f| f.trace.join("\n")).collect()
    }

    const UNCERTAIN: &str = "not necessarily this one";

    #[test]
    fn projects_loading_one_file_each_get_one_cause_labelled_uncertain() {
        let row = ("/p/x.test.js", "SETUP failed");
        let t = load_errors(
            &[row, row],
            &[
                ("x.test.js", "SETUP failed", "ROOT_P2"),
                ("x.test.js", "SETUP failed", "ROOT_P1"),
            ],
        );
        assert!(
            t[0].contains("ROOT_P2") && !t[0].contains("ROOT_P1"),
            "{t:?}"
        );
        assert!(
            t[1].contains("ROOT_P1") && !t[1].contains("ROOT_P2"),
            "{t:?}"
        );
        assert!(t.iter().all(|t| t.contains(UNCERTAIN)), "{t:?}");
    }

    #[test]
    fn a_distinct_message_picks_its_row_without_a_label() {
        let t = load_errors(
            &[("/p/x.test.js", "first"), ("/p/x.test.js", "second")],
            &[
                ("x.test.js", "second", "OF_SECOND"),
                ("x.test.js", "first", "OF_FIRST"),
            ],
        );
        assert!(
            t[0].contains("OF_FIRST") && !t[0].contains("OF_SECOND"),
            "{t:?}"
        );
        assert!(t[1].contains("OF_SECOND"), "{t:?}");
        assert!(t.iter().all(|t| !t.contains(UNCERTAIN)), "{t:?}");
    }

    #[test]
    fn a_cause_stays_with_the_path_it_was_printed_for() {
        let cwd = std::env::current_dir().unwrap();
        let cwd = cwd.to_str().unwrap();
        for (root, certain) in [(cwd, true), ("/elsewhere", false)] {
            let (pkg, top) = (format!("{root}/pkg/x.test.js"), format!("{root}/x.test.js"));
            let t = load_errors(
                &[(pkg.as_str(), "boom"), (top.as_str(), "boom")],
                &[
                    ("x.test.js", "boom", "CAUSE_ROOT"),
                    ("pkg/x.test.js", "boom", "CAUSE_PKG"),
                ],
            );
            assert!(
                t[0].contains("CAUSE_PKG") && !t[0].contains("CAUSE_ROOT"),
                "{t:?}"
            );
            assert!(
                t[1].contains("CAUSE_ROOT") && !t[1].contains("CAUSE_PKG"),
                "{t:?}"
            );
            assert_eq!(!t[1].contains(UNCERTAIN), certain, "{t:?}");
        }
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
