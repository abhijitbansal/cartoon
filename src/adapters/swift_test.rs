use super::pytest::parse_junit_named;
use super::report::{Failure, TestReport};
use super::xctest_log::{Case, Issue, Outcome};
use super::{basename, Adapter, ParseOutcome, Prepared};
use crate::runner::Captured;
use anyhow::{Context, Result};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub struct SwiftTest;

/// Flags that run no tests, so SwiftPM never writes xunit xml.
/// (`swift test list` is gated positionally in detect.)
const NON_TEST_ARGS: &[&str] = &["--version", "--help", "-h", "--list-tests", "-l"];

impl Adapter for SwiftTest {
    fn name(&self) -> &'static str {
        "swift-test"
    }
    fn matches(&self) -> &'static str {
        "swift test (injects --parallel: SwiftPM only writes XCTest xunit in parallel mode)"
    }
    fn detect(&self, argv: &[String]) -> bool {
        let argv = super::strip_xcrun(argv);
        let is_swift_test = matches!(argv, [first, second, ..]
            if basename(first) == "swift" && second == "test");
        // `list` is only a subcommand in position 2 — a filter value like
        // `--filter list` must not disable the adapter.
        let is_list = argv.get(2).map(String::as_str) == Some("list");
        // A user-supplied --xunit-output means they want the file themselves;
        // injecting a second one would silently steal it.
        is_swift_test
            && !is_list
            && !argv
                .iter()
                .any(|a| NON_TEST_ARGS.contains(&a.as_str()) || a.starts_with("--xunit-output"))
    }
    fn prepare(&self, mut argv: Vec<String>) -> Prepared {
        let artifact = tempfile::Builder::new()
            .prefix("cartoon-xunit-")
            .suffix(".xml")
            .tempfile()
            .ok();
        if let Some(f) = &artifact {
            argv.push("--xunit-output".into());
            argv.push(f.path().display().to_string());
            // SwiftPM (verified on 6.3.2) only writes the XCTest xunit file
            // under --parallel; without it XCTest results silently vanish.
            // Respect an explicit user choice either way.
            if !argv
                .iter()
                .any(|a| a == "--parallel" || a == "--no-parallel")
            {
                argv.push("--parallel".into());
            }
        }
        Prepared {
            argv,
            artifact: artifact.map(super::Artifact::File),
        }
    }
    fn parse(&self, captured: &Captured, prepared: &Prepared) -> Result<ParseOutcome> {
        let path = prepared
            .artifact_path()
            .context("swift-test adapter has no xunit artifact")?;
        // Read before `parse_xunit_pair`, which removes the sibling.
        let evidence = Evidence::read(&path);
        let parsed = parse_xunit_pair(&path);
        let report = if captured.status.success() {
            parsed?
        } else {
            let (mut report, error) = match parsed {
                Ok(report) => (report, None),
                Err(e) => (empty_report(), Some(e)),
            };
            add_from_log(&mut report, captured, &evidence);
            // No usable xunit and no test in the log: the package most likely
            // did not compile. Report its diagnostics if the log has any.
            match error {
                Some(e) if report.failures.is_empty() => {
                    return build_fallback("swift-test", captured).map_err(|_| e);
                }
                _ => report,
            }
        };
        // A failure nothing explains: the report alone would hide the reason,
        // so the raw streams follow it.
        let unexplained = report
            .failures
            .iter()
            .any(|f| super::xctest_log::is_placeholder(&f.msg));
        let raw = |s: &str| (unexplained && !s.is_empty()).then(|| s.to_string());
        Ok(ParseOutcome {
            report: super::AdapterReport::Tests(report),
            // stdout was build progress + test log, stderr the XCTest run
            // narration — both are the human report the TOON output replaces.
            // (Build failures take the `build_fallback` path above; a failure
            // with no diagnostics falls to the app's raw passthrough.)
            passthrough_stdout: raw(&captured.stdout),
            passthrough_stderr: raw(&captured.stderr),
        })
    }
}

/// Most issues or assertions listed in one failure's `msg`.
const MAX_ISSUES: usize = 10;
/// Most characters of a parameterised test's arguments.
const MAX_ARG_CHARS: usize = 200;
/// Most unfinished test names listed for a crash.
const MAX_NAMES: usize = 10;
/// Last lines of a crashed XCTest case's output kept in its trace.
const CRASH_TAIL_LINES: usize = 5;

/// A Swift Testing testcase of the sibling xunit file, with every failure
/// (`parse_junit_named` keeps only the first).
struct XmlCase {
    id: String,
    name: String,
    msgs: Vec<String>,
}

/// Which result files SwiftPM left usable.
struct Evidence {
    /// The XCTest file parsed. It is not written under `--no-parallel`.
    xctest_ok: bool,
    /// `None`: no usable Swift Testing file.
    swift_testing: Option<Vec<XmlCase>>,
    /// The Swift Testing file exists but is cut off: its process died.
    truncated: bool,
}

impl Evidence {
    fn read(path: &Path) -> Self {
        let xctest_ok = std::fs::read_to_string(path)
            .is_ok_and(|xml| parse_junit_named(&xml, "swift-test").is_ok());
        let sibling = std::fs::read_to_string(swift_testing_sibling(path)).ok();
        let swift_testing = sibling.as_deref().and_then(swift_testing_cases);
        Evidence {
            xctest_ok,
            truncated: sibling.is_some() && swift_testing.is_none(),
            swift_testing,
        }
    }
}

fn swift_testing_cases(xml: &str) -> Option<Vec<XmlCase>> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let cases = doc
        .descendants()
        .filter(|n| n.has_tag_name("testcase"))
        .filter_map(|case| {
            let name = case.attribute("name")?;
            let class = case.attribute("classname").unwrap_or("");
            let msgs = case
                .children()
                .filter(|c| c.has_tag_name("failure") || c.has_tag_name("error"))
                .map(|c| c.attribute("message").unwrap_or("").to_string())
                .collect();
            Some(XmlCase {
                id: format!("{class}.{name}"),
                name: name.to_string(),
                msgs,
            })
        })
        .collect();
    Some(cases)
}

fn empty_report() -> TestReport {
    TestReport {
        runner: "swift-test",
        total: 0,
        passed: 0,
        failed: 0,
        skipped: 0,
        duration_s: 0.0,
        failures: Vec::new(),
    }
}

/// Add what a failed run's log says and the xunit files do not.
fn add_from_log(report: &mut TestReport, captured: &Captured, evidence: &Evidence) {
    let streams = [captured.stdout.as_str(), captured.stderr.as_str()];
    let cases: Vec<Case> = streams
        .iter()
        .flat_map(|s| super::xctest_log::cases(s))
        .collect();
    count_from_log(report, &streams, &cases, evidence);
    add_missing_xctest(report, &cases);
    // SwiftPM's xunit drops an XCTest failure's location and message; the
    // log's `path:line: error: -[...]` lines have them.
    super::xctest_log::fill_from_log(&mut report.failures, &streams.join("\n"));
    let issues: Vec<Issue> = streams
        .iter()
        .flat_map(|s| super::xctest_log::issues(s))
        .collect();
    let xml_cases = evidence.swift_testing.as_deref().unwrap_or_default();
    add_issues(report, &issues, xml_cases);
    let signals: Vec<Signal> = streams.iter().flat_map(|s| signals(s)).collect();
    add_xctest_crashes(report, &cases, &signals);
    add_swift_testing_crash(report, &streams, &signals, evidence.truncated);
}

/// Crash rows from a log alone (no result files): tests that started and
/// never finished, and a Swift Testing process that died.
pub fn add_crashes(report: &mut TestReport, streams: &[&str]) {
    let cases: Vec<Case> = streams
        .iter()
        .flat_map(|s| super::xctest_log::cases(s))
        .collect();
    let signals: Vec<Signal> = streams.iter().flat_map(|s| signals(s)).collect();
    add_xctest_crashes(report, &cases, &signals);
    add_swift_testing_crash(report, streams, &signals, false);
}

fn add_row(report: &mut TestReport, id: &str) -> usize {
    report.failed += 1;
    report.total += 1;
    report.failures.push(Failure {
        id: id.to_string(),
        loc: String::new(),
        msg: String::new(),
        trace: Vec::new(),
    });
    report.failures.len() - 1
}

/// Passes and skips of a framework whose xunit file is missing or broken.
fn count_from_log(report: &mut TestReport, streams: &[&str], cases: &[Case], evidence: &Evidence) {
    let (mut passed, mut skipped) = (0, 0);
    if !evidence.xctest_ok {
        let count = |o| cases.iter().filter(|c| c.outcome == Some(o)).count() as u64;
        passed += count(Outcome::Passed);
        skipped += count(Outcome::Skipped);
    }
    if evidence.swift_testing.is_none() {
        for (_, what) in streams.iter().flat_map(|s| swift_testing_events(s)) {
            match what.as_str() {
                "passed" => passed += 1,
                "skipped" => skipped += 1,
                _ => {}
            }
        }
    }
    report.passed += passed;
    report.skipped += skipped;
    report.total += passed + skipped;
}

/// XCTest cases the log shows as failed and no xunit file lists.
fn add_missing_xctest(report: &mut TestReport, cases: &[Case]) {
    for case in cases {
        let listed = report
            .failures
            .iter()
            .any(|f| super::xctest_log::names_test(&f.id, &case.test));
        if case.outcome == Some(Outcome::Failed) && !listed {
            add_row(report, &case.test);
        }
    }
}

/// Whether the xunit message is the one of this log issue:
/// `<msg> (error)[: comment]`.
fn same_message(xml: &str, issue: &Issue) -> bool {
    let Some(rest) = xml.strip_prefix(issue.msg.as_str()) else {
        return false;
    };
    match rest.strip_prefix(" (error)") {
        Some(tail) => tail.strip_prefix(": ").is_none_or(|comment| {
            let first = comment.lines().next().unwrap_or("").trim();
            issue.details.first().is_some_and(|d| d == first)
        }),
        None => rest.is_empty() || rest.starts_with([':', '\n']),
    }
}

/// The cases that may own `issue`. The log names a test by function or
/// display name, never by suite, so more than one can qualify.
fn claimers(issue: &Issue, issues: &[Issue], cases: &[XmlCase]) -> Vec<usize> {
    let having = |keep: &dyn Fn(&XmlCase) -> bool| -> Vec<usize> {
        (0..cases.len()).filter(|&c| keep(&cases[c])).collect()
    };
    let matching = |c: &XmlCase| c.msgs.iter().filter(|m| same_message(m, issue)).count();
    let exact = having(&|c| c.name == issue.name && matching(c) > 0);
    if !exact.is_empty() {
        return exact;
    }
    if issue.name.starts_with('"') {
        // A display name hides the function: any case with this message not
        // already taken by an issue that names the function.
        return having(&|c| {
            let taken = issues
                .iter()
                .filter(|i| i.name == c.name && same_message_of(c, i))
                .count();
            matching(c) > taken
        });
    }
    let named = having(&|c| c.name == issue.name);
    if named.len() == 1 {
        named
    } else {
        Vec::new()
    }
}

fn same_message_of(case: &XmlCase, issue: &Issue) -> bool {
    case.msgs.iter().any(|m| same_message(m, issue))
}

/// One issue as it appears in a failure row.
#[derive(PartialEq)]
struct Entry {
    loc: String,
    text: String,
}

fn issue_text(issue: &Issue) -> String {
    let mut text = String::new();
    if let Some(args) = &issue.args {
        let mut shown: String = args.chars().take(MAX_ARG_CHARS).collect();
        if shown.len() < args.len() {
            shown.push('\u{2026}');
        }
        text = format!("({shown}) ");
    }
    text.push_str(&issue.msg);
    let comment = comment_lines(issue);
    if comment > 0 {
        text.push_str(": ");
        text.push_str(&issue.details[..comment].join(" "));
    }
    text
}

/// Leading `↳` lines that are the comment rather than evaluated values.
fn comment_lines(issue: &Issue) -> usize {
    issue
        .details
        .iter()
        .take_while(|l| !l.contains(" → "))
        .count()
}

fn value_lines(issue: &Issue) -> impl Iterator<Item = String> + '_ {
    issue.details[comment_lines(issue)..]
        .iter()
        .map(|d| format!("{}: {d}", issue.loc))
}

/// Set a row's `loc` and `msg` from its issues; identical repeats collapse.
fn write_entries(row: &mut Failure, entries: Vec<Entry>) {
    let mut unique: Vec<(Entry, usize)> = Vec::new();
    for entry in entries {
        match unique.iter_mut().find(|(e, _)| *e == entry) {
            Some((_, n)) => *n += 1,
            None => unique.push((entry, 1)),
        }
    }
    let Some((first, _)) = unique.first() else {
        return;
    };
    row.loc = first.loc.clone();
    let mut parts: Vec<String> = unique
        .iter()
        .take(MAX_ISSUES)
        .enumerate()
        .map(|(i, (e, n))| {
            let times = if *n > 1 {
                format!(" (x{n})")
            } else {
                String::new()
            };
            if i == 0 || e.loc.is_empty() {
                format!("{}{times}", e.text)
            } else {
                format!("{}: {}{times}", e.loc, e.text)
            }
        })
        .collect();
    if unique.len() > MAX_ISSUES {
        parts.push(format!(
            "\u{2026} +{} more issues (see raw_log)",
            unique.len() - MAX_ISSUES
        ));
    }
    row.msg = parts.join("; ");
}

/// Give each Swift Testing failure every issue the log recorded for it, and
/// list issues the xunit file does not know as rows of their own.
fn add_issues(report: &mut TestReport, issues: &[Issue], cases: &[XmlCase]) {
    let owners: Vec<Vec<usize>> = issues.iter().map(|i| claimers(i, issues, cases)).collect();
    // Equal messages under equal or hidden names: every candidate line is
    // shown, none is claimed.
    let entry = |i: usize| {
        let issue = &issues[i];
        if owners[i].len() < 2 {
            return Entry {
                loc: issue.loc.clone(),
                text: issue_text(issue),
            };
        }
        let mut locs: Vec<&str> = (0..issues.len())
            .filter(|&j| owners[j] == owners[i] && issues[j].msg == issue.msg)
            .map(|j| issues[j].loc.as_str())
            .collect();
        locs.sort_unstable();
        locs.dedup();
        let locs = locs.join(" | ");
        Entry {
            text: format!("(one of {locs}) {}", issue_text(issue)),
            loc: locs,
        }
    };
    for (c, case) in cases.iter().enumerate() {
        let Some(row) = report.failures.iter_mut().find(|f| f.id == case.id) else {
            continue;
        };
        let mine: Vec<usize> = (0..issues.len())
            .filter(|&i| owners[i].contains(&c))
            .collect();
        if mine.is_empty() {
            // Nothing in the log: still list each xunit failure.
            if case.msgs.len() > 1 {
                row.msg = case.msgs.join("; ");
            }
            continue;
        }
        let mut entries: Vec<Entry> = mine.iter().map(|&i| entry(i)).collect();
        entries.dedup_by(|a, b| a.loc.contains(" | ") && a == b);
        let mut unused = mine.clone();
        for msg in &case.msgs {
            match unused.iter().position(|&i| same_message(msg, &issues[i])) {
                Some(at) => {
                    unused.remove(at);
                }
                None if unused.is_empty() => entries.push(Entry {
                    loc: String::new(),
                    text: msg.clone(),
                }),
                None => {}
            }
        }
        write_entries(row, entries);
        row.trace
            .extend(mine.iter().flat_map(|&i| value_lines(&issues[i])));
    }
    add_unowned_issues(report, issues, &owners);
}

fn add_unowned_issues(report: &mut TestReport, issues: &[Issue], owners: &[Vec<usize>]) {
    let unowned: Vec<&Issue> = issues
        .iter()
        .zip(owners)
        .filter_map(|(i, o)| o.is_empty().then_some(i))
        .collect();
    let mut names: Vec<&str> = Vec::new();
    for issue in &unowned {
        if !names.contains(&issue.name.as_str()) {
            names.push(&issue.name);
        }
    }
    for name in names {
        let mine = || unowned.iter().filter(|i| i.name == name);
        let at = add_row(report, name);
        let row = &mut report.failures[at];
        write_entries(
            row,
            mine()
                .map(|i| Entry {
                    loc: i.loc.clone(),
                    text: issue_text(i),
                })
                .collect(),
        );
        row.trace = mine().flat_map(|i| value_lines(i)).collect();
    }
}

/// SwiftPM's line for a test process that died.
struct Signal {
    command: String,
    code: String,
}

impl Signal {
    fn is_swift_testing(&self) -> bool {
        self.command.contains("swiftpm-testing-helper")
            || self.command.contains("--testing-library swift-testing")
    }

    /// The one XCTest case the process ran (`--parallel`).
    fn xctest_case(&self) -> Option<String> {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| Regex::new(r" -XCTest ([\w.]+)/(\w+) ").unwrap());
        let c = re.captures(&self.command)?;
        Some(format!("{}.{}", &c[1], &c[2]))
    }
}

fn signals(text: &str) -> Vec<Signal> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?m)^error: Process '(.*)' exited with unexpected signal code (\d+)").unwrap()
    });
    re.captures_iter(&crate::ladder::strip_ansi(text))
        .map(|c| Signal {
            command: c[1].to_string(),
            code: c[2].to_string(),
        })
        .collect()
}

/// `file:line` a fatal line names, unless it points into the standard library.
fn fatal_loc(fatal: &[String]) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(.+?\.swift:\d+): ").unwrap());
    let loc = re.captures(fatal.first()?)?.get(1)?.as_str();
    (!loc.starts_with("Swift/")).then(|| loc.to_string())
}

fn add_xctest_crashes(report: &mut TestReport, cases: &[Case], signals: &[Signal]) {
    let unfinished = || cases.iter().filter(|c| c.outcome.is_none());
    // (test, signal code, the process held other tests too)
    let mut crashed: Vec<(String, Option<&str>, bool)> = Vec::new();
    for signal in signals.iter().filter(|s| !s.is_swift_testing()) {
        let code = Some(signal.code.as_str());
        match signal.xctest_case() {
            Some(test) => crashed.push((test, code, false)),
            None if unfinished().next().is_none() => {
                crashed.push(("(crash)".into(), code, true));
            }
            None => crashed.extend(unfinished().map(|c| (c.test.clone(), code, true))),
        }
    }
    for case in unfinished() {
        if !crashed.iter().any(|(test, ..)| *test == case.test) {
            crashed.push((case.test.clone(), None, false));
        }
    }
    for (test, code, shared) in crashed {
        let output = cases
            .iter()
            .find(|c| c.test == test)
            .map(|c| c.output.as_slice())
            .unwrap_or_default();
        let fatal = super::xctest_log::fatal_lines(output.iter().map(String::as_str));
        let mut parts = Vec::new();
        if !fatal.is_empty() {
            parts.push(fatal.join(" "));
        }
        parts.push(match code {
            Some(code) => format!("crashed: unexpected signal code {code}"),
            None => "did not finish".to_string(),
        });
        if shared {
            parts.push("later XCTest tests did not run".to_string());
        }
        let at = report
            .failures
            .iter()
            .position(|f| super::xctest_log::names_test(&f.id, &test))
            .unwrap_or_else(|| add_row(report, &test));
        let row = &mut report.failures[at];
        if super::xctest_log::is_placeholder(&row.msg) {
            row.msg = parts.join("; ");
        } else {
            row.msg = format!("{}; {}", row.msg, parts.join("; "));
        }
        if let Some(loc) = fatal_loc(&fatal).filter(|_| row.loc.is_empty()) {
            row.loc = loc;
        }
        if output.len() > fatal.len() {
            let skip = output.len().saturating_sub(CRASH_TAIL_LINES);
            if skip > 0 {
                row.trace
                    .push(format!("\u{2026} +{skip} lines omitted (see raw_log)"));
            }
            row.trace.extend_from_slice(&output[skip..]);
        }
    }
}

/// `(test, started|passed|failed|skipped)` of each Swift Testing test line.
pub fn swift_testing_events(text: &str) -> Vec<(String, String)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?m)^\S+ +Test (?P<name>.+?)(?: with \d+ test cases)? (?P<what>started|passed|failed|skipped)\b",
        )
        .unwrap()
    });
    re.captures_iter(&crate::ladder::strip_ansi(text))
        .filter(|c| {
            let name = &c["name"];
            // Issue lines (`… recorded an issue …: Expectation failed`) and
            // the run's own lines are not a test's result.
            !name.starts_with("case passing")
                && name != "run"
                && !name.starts_with("run with ")
                && !name.contains(" recorded an issue")
        })
        .map(|c| (c["name"].to_string(), c["what"].to_string()))
        .collect()
}

/// A dead Swift Testing process takes its xunit file with it: say so, with
/// the fatal text, the signal and the tests that never finished.
fn add_swift_testing_crash(
    report: &mut TestReport,
    streams: &[&str],
    signals: &[Signal],
    truncated: bool,
) {
    let signal = signals.iter().find(|s| s.is_swift_testing());
    if signal.is_none() && !truncated {
        return;
    }
    let mut parts = Vec::new();
    // Only lines after Swift Testing began: XCTest's own crash is its row.
    let fatal = streams
        .iter()
        .map(|s| {
            super::xctest_log::fatal_lines(
                s.lines().skip_while(|l| !l.ends_with("Test run started.")),
            )
        })
        .find(|f| !f.is_empty())
        .unwrap_or_default();
    if !fatal.is_empty() {
        parts.push(fatal.join(" "));
    }
    if let Some(signal) = signal {
        parts.push(format!("crashed: unexpected signal code {}", signal.code));
    }
    parts.push("Swift Testing did not finish, results incomplete".to_string());
    let events: Vec<(String, String)> = streams
        .iter()
        .flat_map(|s| swift_testing_events(s))
        .collect();
    let mut open: Vec<&str> = Vec::new();
    for (name, what) in &events {
        if what == "started" {
            open.push(name);
        } else if let Some(at) = open.iter().position(|n| n == name) {
            open.remove(at);
        }
    }
    if !open.is_empty() {
        let more = open.len().saturating_sub(MAX_NAMES);
        open.truncate(MAX_NAMES);
        let mut names = format!("unfinished: {}", open.join(", "));
        if more > 0 {
            names.push_str(&format!(", \u{2026} +{more} more (see raw_log)"));
        }
        parts.push(names);
    }
    let at = add_row(report, "(swift-testing crash)");
    let row = &mut report.failures[at];
    row.loc = fatal_loc(&fatal).unwrap_or_default();
    row.msg = parts.join("; ");
}

/// Build-diagnostics report for a `swift test` run that failed before any
/// test ran. `Err` when the streams hold no located error, so the run passes
/// through raw.
fn build_fallback(runner: &str, captured: &Captured) -> Result<ParseOutcome> {
    let text = format!("{}\n{}", captured.stdout, captured.stderr);
    let (mut value, _) = super::swift_build::parse_text(&text);
    anyhow::ensure!(
        value["summary"]["errors"].as_u64().unwrap_or(0) > 0,
        "no build errors found in the swift test log"
    );
    value["runner"] = runner.into();
    Ok(ParseOutcome {
        report: super::AdapterReport::Value(value),
        passthrough_stdout: None,
        passthrough_stderr: None,
    })
}

/// Swift 6 writes XCTest results to the given path and Swift Testing results
/// to a sibling `<stem>-swift-testing.xml`. Either file may be absent or hold
/// zero testcases; merge whatever parsed.
fn parse_xunit_pair(path: &Path) -> Result<TestReport> {
    let mut merged: Option<TestReport> = None;
    let mut last_err: Option<anyhow::Error> = None;
    let sibling = swift_testing_sibling(path);
    for p in [path.to_path_buf(), sibling.clone()] {
        let Ok(xml) = std::fs::read_to_string(&p) else {
            continue;
        };
        match parse_junit_named(&xml, "swift-test") {
            Ok(r) => {
                merged = Some(match merged {
                    None => r,
                    Some(acc) => merge(acc, r),
                })
            }
            // One file may legitimately be empty (single-framework project);
            // keep the error so a fully unusable pair reports the real cause.
            Err(e) => last_err = Some(e),
        }
    }
    // The main artifact is a NamedTempFile, but the sibling SwiftPM created
    // next to it is ours to clean up.
    let _ = std::fs::remove_file(&sibling);
    match (merged, last_err) {
        (Some(r), _) => Ok(r),
        (None, Some(e)) => Err(e.context("swift xunit output unusable")),
        (None, None) => anyhow::bail!("no test cases in swift xunit output"),
    }
}

fn swift_testing_sibling(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    path.with_file_name(format!("{stem}-swift-testing.xml"))
}

fn merge(a: TestReport, b: TestReport) -> TestReport {
    TestReport {
        runner: a.runner,
        total: a.total + b.total,
        passed: a.passed + b.passed,
        failed: a.failed + b.failed,
        skipped: a.skipped + b.skipped,
        duration_s: a.duration_s + b.duration_s,
        failures: a.failures.into_iter().chain(b.failures).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn fixture(name: &str) -> String {
        let path = format!(
            "{}/tests/fixtures/swift-test/{}",
            env!("CARGO_MANIFEST_DIR"),
            name
        );
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn detects_swift_test_invocations() {
        assert!(SwiftTest.detect(&argv(&["swift", "test"])));
        assert!(SwiftTest.detect(&argv(&["/usr/bin/swift", "test", "--filter", "Auth"])));
        assert!(SwiftTest.detect(&argv(&["xcrun", "swift", "test"])));
        assert!(!SwiftTest.detect(&argv(&["swift", "build"])));
        assert!(!SwiftTest.detect(&argv(&["swift", "run"])));
        assert!(!SwiftTest.detect(&argv(&["swiftc", "test"])));
    }

    #[test]
    fn skips_non_test_invocations() {
        assert!(!SwiftTest.detect(&argv(&["swift", "test", "list"])));
        assert!(!SwiftTest.detect(&argv(&["swift", "test", "--list-tests"])));
        assert!(!SwiftTest.detect(&argv(&["swift", "test", "-l"])));
        assert!(!SwiftTest.detect(&argv(&["swift", "test", "--help"])));
        assert!(!SwiftTest.detect(&argv(&["swift", "test", "--version"])));
    }

    #[test]
    fn list_gated_positionally_not_as_filter_value() {
        assert!(SwiftTest.detect(&argv(&["swift", "test", "--filter", "list"])));
    }

    #[test]
    fn malformed_xml_error_is_propagated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.xml");
        std::fs::write(&path, "<testsuites><unclosed").unwrap();
        let err = format!("{:#}", parse_xunit_pair(&path).unwrap_err());
        assert!(err.contains("swift xunit output unusable"), "got: {err}");
    }

    #[test]
    fn respects_user_xunit_output() {
        assert!(!SwiftTest.detect(&argv(&["swift", "test", "--xunit-output", "out.xml"])));
        assert!(!SwiftTest.detect(&argv(&["swift", "test", "--xunit-output=out.xml"])));
    }

    #[test]
    fn prepare_appends_xunit_and_parallel_flags() {
        let p = SwiftTest.prepare(argv(&["swift", "test", "--filter", "Auth"]));
        assert_eq!(
            &p.argv[..4],
            &argv(&["swift", "test", "--filter", "Auth"])[..]
        );
        assert_eq!(p.argv[4], "--xunit-output");
        assert!(p.argv[5].ends_with(".xml"));
        assert_eq!(p.argv[6], "--parallel");
        assert!(p.artifact.is_some());
    }

    #[test]
    fn prepare_respects_user_parallel_choice() {
        let p = SwiftTest.prepare(argv(&["swift", "test", "--parallel"]));
        assert_eq!(p.argv.iter().filter(|a| *a == "--parallel").count(), 1);
        let p = SwiftTest.prepare(argv(&["swift", "test", "--no-parallel"]));
        assert!(!p.argv.iter().any(|a| a == "--parallel"));
    }

    #[test]
    fn parses_xctest_mixed_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.xml");
        std::fs::write(&path, fixture("mixed.xml")).unwrap();
        let r = parse_xunit_pair(&path).unwrap();
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (3, 2, 1, 0));
        assert_eq!(r.runner, "swift-test");
        assert!((r.duration_s - 0.245).abs() < 1e-9);
        let f = &r.failures[0];
        assert_eq!(f.id, "CartoonKitTests.AuthTests.testTokenExpiry");
        assert!(f.msg.starts_with("XCTAssertLessThan failed"));
    }

    #[test]
    fn merges_xctest_and_swift_testing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.xml");
        std::fs::write(&path, fixture("mixed.xml")).unwrap();
        std::fs::write(
            dir.path().join("out-swift-testing.xml"),
            fixture("swift-testing.xml"),
        )
        .unwrap();
        let r = parse_xunit_pair(&path).unwrap();
        assert_eq!((r.total, r.failed), (5, 2));
        assert!(r
            .failures
            .iter()
            .any(|f| f.id == "CartoonKitTests.greetingMatches()"));
        // sibling cleaned up after parse
        assert!(!dir.path().join("out-swift-testing.xml").exists());
    }

    #[test]
    fn swift_testing_file_alone_is_enough() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.xml");
        std::fs::write(
            dir.path().join("out-swift-testing.xml"),
            fixture("swift-testing.xml"),
        )
        .unwrap();
        let r = parse_xunit_pair(&path).unwrap();
        assert_eq!((r.total, r.passed, r.failed), (2, 1, 1));
    }

    #[test]
    fn parses_all_pass() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.xml");
        std::fs::write(&path, fixture("all-pass.xml")).unwrap();
        let r = parse_xunit_pair(&path).unwrap();
        assert_eq!((r.total, r.passed, r.failed), (2, 2, 0));
        assert!(r.failures.is_empty());
    }

    #[test]
    fn missing_files_are_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(parse_xunit_pair(&dir.path().join("out.xml")).is_err());
    }

    #[test]
    fn swift_test_compile_failure_reports_diagnostics() {
        use std::os::unix::process::ExitStatusExt;
        let cap = Captured {
            stdout: String::new(),
            stderr: fixture("compile-failure.log"),
            status: std::process::ExitStatus::from_raw(1 << 8),
        };
        let prepared = SwiftTest.prepare(argv(&["swift", "test"]));
        let out = SwiftTest.parse(&cap, &prepared).unwrap();
        let rendered = out.report.render(5);
        assert!(rendered.contains("Sources/Lib/A.swift"), "got: {rendered}");
        assert!(
            rendered.contains("cannot find 'bar' in scope"),
            "got: {rendered}"
        );
    }

    #[test]
    fn xctest_failure_gets_its_message_and_location_from_the_log() {
        // Final review I12, measured: a failing XCTAssertEqual under
        // `swift test` rendered with no location and no message.
        use std::os::unix::process::ExitStatusExt;
        let prepared = SwiftTest.prepare(argv(&["swift", "test"]));
        let xml = r#"<testsuites><testsuite name="T" tests="1" failures="1" time="0.1"><testcase classname="DemoTests.GreeterXCTests" name="testGreetingExact" time="0.001"><failure message="failed"></failure></testcase></testsuite></testsuites>"#;
        std::fs::write(prepared.artifact_path().unwrap(), xml).unwrap();
        let cap = Captured {
            stdout: String::new(),
            stderr: "/Users/dev/Demo/Tests/DemoTests/DemoTests.swift:6: error: -[DemoTests.GreeterXCTests testGreetingExact] : XCTAssertEqual failed: (\"Hello\") is not equal to (\"Hi\")\n".into(),
            status: std::process::ExitStatus::from_raw(1 << 8),
        };
        let out = SwiftTest.parse(&cap, &prepared).unwrap();
        let rendered = out.report.render(5);
        assert!(rendered.contains("DemoTests.swift:6"), "got: {rendered}");
        assert!(
            rendered.contains("XCTAssertEqual failed"),
            "got: {rendered}"
        );
    }

    #[test]
    fn coloured_compile_failure_still_reports_diagnostics() {
        // Final review I7: Swift 6.4.2 colours diagnostics on a pipe.
        use std::os::unix::process::ExitStatusExt;
        let cap = Captured {
            stdout: fixture("compile-failure-color.log"),
            stderr: String::new(),
            status: std::process::ExitStatus::from_raw(1 << 8),
        };
        let prepared = SwiftTest.prepare(argv(&["swift", "test"]));
        let out = SwiftTest.parse(&cap, &prepared).unwrap();
        let rendered = out.report.render(5);
        assert!(rendered.contains("errors: 2"), "got: {rendered}");
        assert!(
            rendered.contains("Sources/Lib/A.swift:2:18"),
            "got: {rendered}"
        );
        assert!(
            rendered.contains("Sources/Lib/B.swift:9:3"),
            "got: {rendered}"
        );
        assert!(!rendered.contains('\x1b'), "escapes stripped: {rendered}");
    }

    /// Parse a recorded run (`<name>.{stdout,stderr,xml,-swift-testing.xml}`,
    /// real Swift 6.4.4 output with paths rewritten).
    fn recorded(name: &str) -> ParseOutcome {
        use std::os::unix::process::ExitStatusExt;
        let read = |suffix: &str| {
            std::fs::read_to_string(format!(
                "{}/tests/fixtures/swift-test/{name}{suffix}",
                env!("CARGO_MANIFEST_DIR"),
            ))
            .ok()
        };
        let prepared = SwiftTest.prepare(argv(&["swift", "test"]));
        let path = prepared.artifact_path().unwrap();
        match read(".xml") {
            Some(xml) => std::fs::write(&path, xml).unwrap(),
            // `--no-parallel`: SwiftPM writes no XCTest xunit file.
            None => std::fs::remove_file(&path).unwrap(),
        }
        if let Some(xml) = read("-swift-testing.xml") {
            std::fs::write(swift_testing_sibling(&path), xml).unwrap();
        }
        let cap = Captured {
            stdout: read(".stdout").unwrap(),
            stderr: read(".stderr").unwrap_or_default(),
            status: std::process::ExitStatus::from_raw(1 << 8),
        };
        SwiftTest.parse(&cap, &prepared).unwrap()
    }

    fn tests_of(outcome: ParseOutcome) -> TestReport {
        let super::super::AdapterReport::Tests(r) = outcome.report else {
            panic!("expected a test report");
        };
        r
    }

    fn row<'a>(r: &'a TestReport, id: &str) -> &'a Failure {
        r.failures
            .iter()
            .find(|f| f.id == id)
            .unwrap_or_else(|| panic!("no failure {id}: {:#?}", r.failures))
    }

    /// Everything the report says about one failure.
    fn text_of(f: &Failure) -> String {
        format!("{} | {} | {}", f.loc, f.msg, f.trace.join(" / "))
    }

    fn assert_counts_match_rows(r: &TestReport) {
        assert_eq!(r.failed as usize, r.failures.len(), "{:#?}", r.failures);
        assert_eq!(r.total, r.passed + r.failed + r.skipped, "{r:#?}");
    }

    #[test]
    fn every_swift_testing_issue_shows_its_location() {
        let r = tests_of(recorded("issues"));
        assert_counts_match_rows(&r);
        // One XCTest test and seven Swift Testing tests failed.
        assert_eq!(r.failed, 8, "{:#?}", r.failures);
        let st = row(&r, "LibTests.st()");
        assert_eq!(st.loc, "T.swift:9:17");
        assert!(st.msg.contains("issue one"), "{}", st.msg);
        assert!(
            st.msg
                .contains("T.swift:10:5: Expectation failed: add(2, 1) == 9"),
            "{}",
            st.msg
        );
        assert!(text_of(st).contains("add(2, 1) → 3"), "{}", text_of(st));
        let two = row(&r, "LibTests.two(n:s:)");
        assert_eq!(two.loc, "T.swift:18:5");
        assert!(two.msg.contains("n → 2, s → \"c, d\""), "{}", two.msg);
        assert!(two.msg.contains("bad c, d"), "{}", two.msg);
        assert_eq!(row(&r, "LibTests.par(_:)").loc, "T.swift:14:5");
        assert!(row(&r, "LibTests.par(_:)").msg.contains("i → 2"));
        assert_eq!(row(&r, "LibTests.named()").loc, "T.swift:22:5");
        assert!(row(&r, "LibTests.named()").msg.contains("line comment"));
        assert_eq!(row(&r, "LibTests.thrower()").loc, "T.swift:25:2");
        // Two tests named `inner()`: the message tells them apart.
        assert_eq!(row(&r, "LibTests.Outer.inner()").loc, "T.swift:39:9");
        assert_eq!(row(&r, "LibTests.Other.inner()").loc, "T.swift:45:9");
        // A known issue and a warning are not failures.
        let all: String = r.failures.iter().map(text_of).collect();
        assert!(!all.contains("T.swift:30"), "{all}");
        assert!(!all.contains("T.swift:34"), "{all}");
    }

    #[test]
    fn later_xctest_assertions_in_one_test_are_listed() {
        let r = tests_of(recorded("issues"));
        let f = row(&r, "LibTests.X.testMulti");
        assert!(f.loc.ends_with("T.swift:51"), "{}", f.loc);
        for want in ["first", "T.swift:52:", "second", "T.swift:53:", "third"] {
            assert!(f.msg.contains(want), "missing {want}: {}", f.msg);
        }
    }

    #[test]
    fn every_failing_argument_and_multiline_message_is_listed() {
        let r = tests_of(recorded("arguments"));
        assert_counts_match_rows(&r);
        let many = row(&r, "LibTests.many(_:)");
        assert!(many.msg.contains("i → 2"), "{}", many.msg);
        assert!(many.msg.contains("i → 3"), "{}", many.msg);
        // Display names hide which function is which when the messages are
        // equal: both candidate lines are shown, neither is claimed.
        for id in ["LibTests.shownA()", "LibTests.shownB()"] {
            let f = row(&r, id);
            assert!(f.msg.contains("More.swift:10:5"), "{}", f.msg);
            assert!(f.msg.contains("More.swift:14:5"), "{}", f.msg);
        }
        let multi = row(&r, "LibTests.Y.testMultiline");
        assert!(text_of(multi).contains("line one"), "{}", text_of(multi));
        assert!(text_of(multi).contains("line two"), "{}", text_of(multi));
    }

    #[test]
    fn a_crashing_xctest_shows_the_fatal_error_and_signal() {
        let r = tests_of(recorded("crash-index"));
        assert_counts_match_rows(&r);
        let f = row(&r, "LibTests.X.testCrash");
        assert!(f.msg.contains("Fatal error: Index out of range"), "{f:?}");
        assert!(f.msg.contains("signal code 5"), "{f:?}");
    }

    #[test]
    fn a_crash_without_a_fatal_line_still_shows_the_signal() {
        let r = tests_of(recorded("crash-abort"));
        assert_counts_match_rows(&r);
        let f = row(&r, "LibTests.X.testAbort");
        assert!(f.msg.contains("signal code 6"), "{f:?}");
    }

    #[test]
    fn a_swift_testing_crash_keeps_its_issues_and_names_the_crash() {
        // The crash truncates the Swift Testing xunit file.
        let r = tests_of(recorded("crash-swift-testing"));
        assert_counts_match_rows(&r);
        let crash = row(&r, "(swift-testing crash)");
        assert!(
            crash.msg.contains("swift testing precondition"),
            "{crash:?}"
        );
        assert!(crash.msg.contains("signal code 5"), "{crash:?}");
        assert!(crash.msg.contains("incomplete"), "{crash:?}");
        let all: String = r.failures.iter().map(text_of).collect();
        for want in [
            "T.swift:9:17",
            "T.swift:10:5",
            "T.swift:14:5",
            "T.swift:22:5",
            "T.swift:25:2",
            "T.swift:39:9",
            "T.swift:45:9",
            "T.swift:51",
        ] {
            assert!(all.contains(want), "missing {want}: {all}");
        }
    }

    #[test]
    fn a_swift_testing_only_crash_is_not_a_clean_report() {
        let r = tests_of(recorded("crash-swift-testing-only"));
        assert_counts_match_rows(&r);
        let crash = row(&r, "(swift-testing crash)");
        assert!(
            crash.msg.contains("swift testing precondition"),
            "{crash:?}"
        );
        assert!(crash.msg.contains("stCrash()"), "{crash:?}");
    }

    #[test]
    fn a_no_parallel_xctest_crash_is_listed_without_an_xctest_xml() {
        let r = tests_of(recorded("no-parallel-crash"));
        assert_counts_match_rows(&r);
        let f = row(&r, "LibTests.X.testCrash");
        assert!(f.msg.contains("Fatal error: Index out of range"), "{f:?}");
        assert!(f.msg.contains("signal code 5"), "{f:?}");
        assert!(r.failures.iter().any(|f| f.id == "LibTests.st()"));
    }

    #[test]
    fn a_failure_with_no_message_anywhere_passes_the_raw_streams_through() {
        use std::os::unix::process::ExitStatusExt;
        let prepared = SwiftTest.prepare(argv(&["swift", "test"]));
        let xml = r#"<testsuites><testsuite name="T" tests="1" failures="1" time="0.1"><testcase classname="M.C" name="testExit" time="0.001"><failure message="failure"></failure></testcase></testsuite></testsuites>"#;
        std::fs::write(prepared.artifact_path().unwrap(), xml).unwrap();
        let cap = Captured {
            stdout: "something the test printed before exit(3)\n".into(),
            stderr: String::new(),
            status: std::process::ExitStatus::from_raw(1 << 8),
        };
        let out = SwiftTest.parse(&cap, &prepared).unwrap();
        assert_eq!(
            out.passthrough_stdout.as_deref(),
            Some("something the test printed before exit(3)\n")
        );
    }

    #[test]
    fn swift_test_failure_without_diagnostics_passes_through() {
        use std::os::unix::process::ExitStatusExt;
        let cap = Captured {
            stdout: String::new(),
            stderr: "error: no tests found\n".into(),
            status: std::process::ExitStatus::from_raw(1 << 8),
        };
        let prepared = SwiftTest.prepare(argv(&["swift", "test"]));
        assert!(SwiftTest.parse(&cap, &prepared).is_err());
    }
}
