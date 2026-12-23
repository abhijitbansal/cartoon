//! Content-based fallback for output that arrived without a matching argv0:
//! a `./build.sh` that runs xcodebuild internally, fastlane's gym log, a
//! runner that printed JUnit XML to stdout. Runs only on the no-adapter
//! path, is parse-only (never changes the child's argv), and its rendering
//! goes through the same net-savings guard as everything else.
//!
//! A report replaces the output, so it must explain the exit code: when the
//! run failed and the report would show no failure, nothing is sniffed and
//! the ladder keeps the text that says why.
use crate::adapters::report::{Failure, TestReport};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// The run's own verdict, for when a pipe or `ingest` lost the exit code:
/// a `** … FAILED **` banner, else (unless xcodebuild says the tests
/// succeeded, retries included) a failed suite or Swift Testing run, a dead
/// test process, or a test that printed a fatal error and never finished.
fn says_failed(text: &str) -> bool {
    static BANNER: OnceLock<Regex> = OnceLock::new();
    static SUCCESS: OnceLock<Regex> = OnceLock::new();
    static VERDICT: OnceLock<Regex> = OnceLock::new();
    let text = &crate::ladder::strip_ansi(text);
    if re(&BANNER, r"\*\* [A-Z][A-Z ]* FAILED \*\*").is_match(text) {
        return true;
    }
    if re(&SUCCESS, r"\*\* TEST (?:EXECUTE )?SUCCEEDED \*\*").is_match(text) {
        return false;
    }
    let verdict = re(
        &VERDICT,
        r"(?m)^Test Suite '(?:All|Selected) tests' failed at |^\S+ +Test run with \d+ tests?\b.* failed after |^error: Process '.*' exited with unexpected signal code \d",
    );
    verdict.is_match(text)
        || crate::adapters::xctest_log::cases(text).iter().any(|c| {
            let printed = c.output.iter().map(String::as_str);
            c.outcome.is_none() && !crate::adapters::xctest_log::fatal_lines(printed).is_empty()
        })
}

/// Rendered TOON plus a mode label for stats, or None when nothing matched.
pub fn sniff(stdout: &str, stderr: &str, exit: i32) -> Option<(String, &'static str)> {
    // A pipe (`xcodebuild … | tee`) or `ingest` loses the exit code; the
    // tool's own verdict stands in for it.
    let exit = match exit {
        0 if says_failed(&format!("{stdout}\n{stderr}")) => 1,
        code => code,
    };
    if let Some(r) = sniff_xctest(stdout, stderr, exit).filter(|r| explains_exit(r, exit)) {
        return Some((crate::adapters::report::render(&r, 20), "sniff-xctest"));
    }
    if let Some(v) = sniff_xcodebuild(stdout, stderr, exit) {
        // Same indent and cwd-relative paths as the adapter reports.
        return Some((
            crate::adapters::report::render_value(&v),
            "sniff-xcodebuild",
        ));
    }
    if let Some(r) = sniff_junit(stdout).filter(|r| explains_exit(r, exit)) {
        return Some((crate::adapters::report::render(&r, 20), "sniff-junit"));
    }
    None
}

/// Whether `report` may stand in for the output of a run that exited with
/// `exit`: a failed run needs at least one failure in it.
pub fn explains_exit(report: &TestReport, exit: i32) -> bool {
    exit == 0 || report.failed > 0 || !report.failures.is_empty()
}

fn looks_like_xcodebuild(text: &str) -> bool {
    text.contains("** BUILD FAILED **")
        || text.contains("** BUILD SUCCEEDED **")
        || text.contains("Build settings from command line")
        || text.contains("** ARCHIVE FAILED **")
        || text.contains("** ARCHIVE SUCCEEDED **")
}

/// clang/swift diagnostics inside an xcodebuild-shaped log. A failed build
/// with no located error (signing, linker, missing scheme), warnings or not,
/// is left to the ladder so the real error is not hidden behind the table.
fn sniff_xcodebuild(stdout: &str, stderr: &str, exit: i32) -> Option<serde_json::Value> {
    if !looks_like_xcodebuild(stdout) && !looks_like_xcodebuild(stderr) {
        return None;
    }
    let (mut diags, mut errors, mut warnings) = crate::adapters::diagnostics::collect(stdout);
    let (d2, e2, w2) = crate::adapters::diagnostics::collect(stderr);
    diags.extend(d2);
    errors += e2;
    warnings += w2;
    if exit != 0 && errors == 0 {
        return None;
    }
    Some(crate::adapters::diagnostics::build_value(
        "xcodebuild-build",
        diags,
        errors,
        warnings,
    ))
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

/// XCTest's text protocol: `Test Case '-[Suite test]' passed|failed|skipped
/// (…)` (`'Suite.test'` on Linux), `path:line: error: -[Suite test] : msg`,
/// and `Executed N tests, with M failures … in T seconds` lines. Swift
/// Testing results and crashes in the same log are added. Both streams are
/// read: the two frameworks need not share one. `exit` 0 means the run
/// passed, so nothing in the log is counted as a failed test unless a result
/// line says so.
fn sniff_xctest(stdout: &str, stderr: &str, exit: i32) -> Option<TestReport> {
    static EXECUTED: OnceLock<Regex> = OnceLock::new();
    static CASE: OnceLock<Regex> = OnceLock::new();
    let executed = re(
        &EXECUTED,
        r"Executed (?P<total>\d+) tests?, with (?:\d+ tests? skipped and )?(?P<failed>\d+) failures? \(\d+ unexpected\) in (?P<secs>[0-9.]+) \(",
    );
    let case = re(
        &CASE,
        r"Test Case '(?:-\[(?P<suite>\S+) (?P<test>\S+)\]|(?P<name>[\w.]+\.\w+))' (?P<what>passed|failed|skipped)",
    );
    let text = format!("{stdout}\n{stderr}");
    // A script that copies its log to stderr must not double the counts.
    let is_copy = is_same_log(stdout, stderr);
    let (streams, counted) = match is_copy {
        true => ([stdout, ""], stdout),
        false => ([stdout, stderr], text.as_str()),
    };
    let mut summary = None;
    // Nested suites and several bundles print a line each; the widest one
    // covers the most tests.
    let mut total = 0u64;
    let mut assertions_failed = 0u64;
    for c in executed.captures_iter(counted) {
        total = total.max(c["total"].parse().ok()?);
        assertions_failed = assertions_failed.max(c["failed"].parse().ok()?);
        summary = c["secs"].parse::<f64>().ok();
    }
    let duration_s = summary?;

    let (mut passed, mut failed, mut skipped) = (0u64, 0u64, 0u64);
    let mut failures: Vec<Failure> = Vec::new();
    let mut failed_runs: HashMap<String, u64> = HashMap::new();
    let mut passed_ids: HashSet<String> = HashSet::new();
    for c in case.captures_iter(counted) {
        let id = match c.name("name") {
            Some(n) => n.as_str().to_string(),
            None => format!("{}/{}", &c["suite"], &c["test"]),
        };
        match &c["what"] {
            "passed" => {
                passed += 1;
                passed_ids.insert(id);
            }
            "skipped" => skipped += 1,
            _ => {
                failed += 1;
                let runs = failed_runs.entry(id.clone()).or_insert(0);
                *runs += 1;
                if *runs == 1 {
                    failures.push(Failure {
                        id,
                        loc: String::new(),
                        msg: String::new(),
                        trace: Vec::new(),
                    });
                }
            }
        }
    }
    // The summary counts failed assertions, not failed tests, so the case
    // lines give the number. Without them there is no test to name.
    if assertions_failed > 0 && failures.is_empty() {
        return None;
    }
    crate::adapters::xctest_log::fill_from_log(&mut failures, &text);
    if exit == 0 {
        // The run passed, so a retry made up for these: show, don't count.
        for f in failures.iter_mut().filter(|f| passed_ids.contains(&f.id)) {
            let runs = failed_runs.get(&f.id).copied().unwrap_or(0);
            failed -= runs;
            total = total.saturating_sub(runs);
            f.msg = format!("(passed on retry) {}", f.msg);
        }
    }
    let total = total.max(passed + failed + skipped);
    let mut report = TestReport {
        runner: "xcodebuild-test",
        total,
        passed: total - failed - skipped,
        failed,
        skipped,
        duration_s,
        failures,
    };
    if exit != 0 {
        add_crash_rows(&mut report, &streams, passed);
    }
    add_swift_testing(&mut report, counted, exit);
    Some(report)
}

/// Whether both streams carry the same test results.
fn is_same_log(stdout: &str, stderr: &str) -> bool {
    let results = |t: &str| -> Vec<String> {
        t.lines()
            .filter(|l| {
                l.contains("Test Case '") || l.contains("Executed ") || l.contains(" Test ")
            })
            .map(|l| l.trim().to_string())
            .collect()
    };
    let out = results(stdout);
    !out.is_empty() && out == results(stderr)
}

/// Add a row per crashed test. A test that started and never finished is in
/// the summary's total but has no result line, so it must not be counted as
/// passed as well.
fn add_crash_rows(report: &mut TestReport, streams: &[&str], passed: u64) {
    let (total, failed) = (report.total, report.failed);
    crate::adapters::swift_test::add_crashes(report, streams);
    let added = report.failed - failed;
    let unexplained = report.passed.saturating_sub(passed).min(added);
    report.passed -= unexplained;
    report.total = total + added - unexplained;
}

/// Add Swift Testing's results: one row per `recorded an issue` line, so
/// nothing is lost when a test records several.
fn add_swift_testing(report: &mut TestReport, text: &str, exit: i32) {
    static RUN: OnceLock<Regex> = OnceLock::new();
    let run = re(
        &RUN,
        r"Test run with (\d+) tests?\b.* (?:passed|failed) after",
    );
    let events = crate::adapters::swift_test::swift_testing_events(text);
    let count = |what: &str| events.iter().filter(|(_, w)| w == what).count() as u64;
    // Without a failed test in a passing run, a test printed the issue lines.
    let issues = match exit == 0 && count("failed") == 0 {
        true => Vec::new(),
        false => crate::adapters::xctest_log::issues(text),
    };
    let mut names = HashSet::new();
    for issue in issues {
        report.failures.push(Failure {
            msg: match &issue.args {
                Some(args) => format!("({args}) {}", issue.msg),
                None => issue.msg,
            },
            loc: issue.loc,
            trace: issue.details,
            id: issue.name.clone(),
        });
        names.insert(issue.name);
    }
    // Tests in different suites can share a name, so result lines count.
    let failed = count("failed").max(names.len() as u64);
    let in_summary: u64 = run
        .captures_iter(text)
        .filter_map(|c| c[1].parse::<u64>().ok())
        .sum();
    // The summary's number includes disabled tests.
    let skipped = count("skipped");
    let total = in_summary.max(count("passed") + failed + skipped);
    report.total += total;
    report.failed += failed;
    report.skipped += skipped;
    report.passed += total - failed - skipped;
}

/// JUnit/xUnit XML printed straight to stdout.
fn sniff_junit(stdout: &str) -> Option<TestReport> {
    let t = stdout.trim_start();
    if !(t.starts_with("<?xml") || t.starts_with("<testsuite")) {
        return None;
    }
    if !t.contains("<testsuite") {
        return None;
    }
    crate::adapters::pytest::parse_junit_named(t, "junit").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_xcodebuild_build_diagnostics_from_a_wrapper_script_log() {
        let log = "note: Building targets\n/Users/d/App/A.swift:18:9: error: cannot find 'tokn' in scope\n        tokn = refresh()\n** BUILD FAILED **\n";
        let (out, mode) = sniff(log, "", 65).unwrap();
        assert_eq!(mode, "sniff-xcodebuild");
        assert!(out.contains("A.swift:18:9"), "{out}");
        assert!(out.contains("errors: 1"), "{out}");
    }

    #[test]
    fn sniffs_xctest_summary_lines() {
        let log = "Test Suite 'All tests' started\nTest Case '-[AppTests.T testA]' passed (0.001 seconds).\nTest Case '-[AppTests.T testB]' failed (0.002 seconds).\n/Users/d/App/Tests/T.swift:12: error: -[AppTests.T testB] : XCTAssertEqual failed: (\"1\") is not equal to (\"2\")\nExecuted 2 tests, with 1 failure (0 unexpected) in 0.003 (0.010) seconds\n** TEST FAILED **\n";
        let (out, mode) = sniff(log, "", 65).unwrap();
        assert_eq!(mode, "sniff-xctest");
        assert!(out.contains("failed: 1"), "{out}");
        assert!(out.contains("passed: 1"), "{out}");
        assert!(out.contains("AppTests.T/testB"), "{out}");
        assert!(out.contains("T.swift:12"), "{out}");
        assert!(out.contains("XCTAssertEqual failed"), "{out}");
    }

    #[test]
    fn sniffs_junit_xml_on_stdout() {
        let xml = "<?xml version=\"1.0\"?><testsuite name=\"s\" tests=\"1\" time=\"0.1\"><testcase classname=\"c\" name=\"t\"/></testsuite>";
        let (out, mode) = sniff(xml, "", 0).unwrap();
        assert_eq!(mode, "sniff-junit");
        assert!(
            out.contains("runner: junit") && out.contains("total: 1"),
            "{out}"
        );
    }

    #[test]
    fn does_not_sniff_plain_text_or_unexplained_failures() {
        assert!(sniff("hello\nworld\n", "", 0).is_none());
        assert!(sniff("** BUILD FAILED **\n", "ld: symbol not found", 65).is_none());
        assert!(sniff("<html><body>not junit</body></html>", "", 0).is_none());
    }

    #[test]
    fn xcodebuild_success_without_diagnostics_still_summarizes() {
        let log = "Build settings from command line:\n    SDKROOT = iphoneos\nCompileSwift normal arm64 A.swift\n** BUILD SUCCEEDED **\n";
        let (out, mode) = sniff(log, "", 0).unwrap();
        assert_eq!(mode, "sniff-xcodebuild");
        assert!(out.contains("errors: 0"), "{out}");
    }

    fn xctest_log(cases: u64) -> String {
        let mut s = String::new();
        for i in 0..cases {
            s.push_str(&format!(
                "Test Case '-[A.B t{i}]' passed (0.001 seconds).\n"
            ));
        }
        s.push_str(&format!(
            "Executed {cases} tests, with 0 failures (0 unexpected) in 0.04 (0.05) seconds\n"
        ));
        s
    }

    #[test]
    fn failed_run_with_only_passing_xctests_is_not_reported_as_clean() {
        let log = format!("{}FATAL: signing identity not found\n", xctest_log(40));
        assert!(sniff(&log, "", 1).is_none());
        assert!(sniff(&log, "", 0).is_some());
    }

    #[test]
    fn failed_build_whose_only_diagnostic_is_a_warning_is_left_to_the_ladder() {
        let log = "/d/App/A.swift:3:5: warning: 'NavigationView' was deprecated\nUndefined symbols for architecture arm64:\n  \"_missingSymbol\", referenced from:\nld: symbol(s) not found for architecture arm64\nclang: error: linker command failed with exit code 1\n** BUILD FAILED **\n";
        assert!(sniff(log, "", 65).is_none());
        // Piped through `tee`, or read by `ingest`: the exit code is 0.
        assert!(sniff(log, "", 0).is_none());
    }

    #[test]
    fn failed_run_with_only_passing_junit_is_not_reported_as_clean() {
        let xml = "<?xml version=\"1.0\"?><testsuite name=\"s\" tests=\"1\" time=\"0.1\"><testcase classname=\"c\" name=\"t\"/></testsuite>";
        assert!(sniff(xml, "", 7).is_none());
    }

    #[test]
    fn xctest_counts_cover_every_bundle_not_only_the_last_summary() {
        let log = format!(
            "{}Test Case '-[A.B bad]' failed (0.002 seconds).\n/d/T.swift:9: error: -[A.B bad] : boom\nExecuted 0 tests, with 0 failures (0 unexpected) in 0.000 (0.001) seconds\n",
            xctest_log(30)
        );
        let (out, _) = sniff(&log, "", 65).unwrap();
        assert!(out.contains("total: 31"), "{out}");
        assert!(out.contains("passed: 30"), "{out}");
        assert!(out.contains("failed: 1"), "{out}");
    }

    #[test]
    fn swift_testing_issues_beside_xctest_are_reported() {
        let log = format!(
            "{}\u{2718} Test signsIn() recorded an issue at Login.swift:44:9: Expectation failed: (a == b)\n\u{2718} Test signsIn() recorded an issue at Login.swift:45:9: Expectation failed: (c == d)\n\u{2718} Test signsIn() failed after 0.001 seconds with 2 issues.\n\u{2718} Test run with 3 tests in 1 suite failed after 0.002 seconds with 2 issues.\n",
            xctest_log(5)
        );
        let (out, _) = sniff(&log, "", 65).unwrap();
        assert!(out.contains("Login.swift:44"), "{out}");
        assert!(out.contains("Login.swift:45"), "{out}");
        assert!(out.contains("total: 8"), "{out}");
        assert!(out.contains("failed: 1"), "{out}");
        assert!(out.contains("passed: 7"), "{out}");
    }

    #[test]
    fn swift_testing_and_xctest_failures_on_different_streams_are_both_reported() {
        let out = "\u{2718} Test signsIn() recorded an issue at Login.swift:44:9: Expectation failed: SWIFTMSG\n\u{21b3} the token was STALE\n\u{2718} Test signsIn() failed after 0.001 seconds with 1 issue.\n\u{2718} Test net() recorded an issue: Caught error: NOLOC\n\u{2718} Test net() failed after 0.001 seconds with 1 issue.\n\u{2718} Test run with 9 tests in 1 suite failed after 0.002 seconds with 2 issues.\n";
        let err = "Test Case '-[A.B bad]' started.\n/d/T.swift:9: error: -[A.B bad] : boom\nTest Case '-[A.B bad]' failed (0.002 seconds).\nExecuted 1 test, with 1 failure (0 unexpected) in 0.002 (0.003) seconds\n";
        let (r, _) = sniff(out, err, 1).unwrap();
        for want in [
            "SWIFTMSG",
            "STALE",
            "NOLOC",
            "boom",
            "T.swift:9",
            "total: 10",
            "failed: 3",
        ] {
            assert!(r.contains(want), "{want}: {r}");
        }
    }

    #[test]
    fn a_crash_is_reported_with_its_reason() {
        let out = include_str!("../tests/fixtures/swift-test/crash-index.stdout");
        let err = include_str!("../tests/fixtures/swift-test/crash-index.stderr");
        let (r, _) = sniff(out, err, 1).unwrap();
        assert!(r.contains("Index out of range"), "{r}");
        assert!(r.contains("testCrash"), "{r}");
    }

    #[test]
    fn linux_xctest_failures_keep_name_and_message() {
        let log = "Test Case 'B.good' passed (0.001 seconds)\n/d/T.swift:9: error: B.bad : XCTAssertTrue failed - LINUXMSG\nTest Case 'B.bad' failed (0.002 seconds)\nExecuted 2 tests, with 1 failure (0 unexpected) in 0.003 (0.003) seconds\n";
        let (r, _) = sniff(log, "", 1).unwrap();
        assert!(r.contains("B.bad") && r.contains("LINUXMSG"), "{r}");
    }

    #[test]
    fn several_failed_assertions_count_as_one_failed_test() {
        let mut log = xctest_log(20);
        for n in 1..=3 {
            log.push_str(&format!("/d/T.swift:{n}: error: -[A.B multi] : m{n}\n"));
        }
        log.push_str("Test Case '-[A.B multi]' failed (0.002 seconds).\nExecuted 21 tests, with 1 test skipped and 3 failures (0 unexpected) in 0.04 (0.05) seconds\n");
        let (r, _) = sniff(&log, "", 65).unwrap();
        for want in ["total: 21", "passed: 20", "failed: 1", "m1", "m2", "m3"] {
            assert!(r.contains(want), "{want}: {r}");
        }
    }

    #[test]
    fn same_named_swift_tests_in_two_suites_count_twice() {
        let one = "\u{2718} Test load() recorded an issue at A.swift:4:9: Expectation failed: x\n\u{2718} Test load() failed after 0.001 seconds with 1 issue.\n";
        let log = format!("{}{one}{}\u{2718} Test run with 4 tests in 2 suites failed after 0.002 seconds with 2 issues.\n", xctest_log(3), one.replace("A.swift", "B.swift"));
        let (r, _) = sniff(&log, "", 1).unwrap();
        assert!(r.contains("failed: 2") && r.contains("passed: 5"), "{r}");
    }

    #[test]
    fn a_failure_count_without_failure_details_is_left_to_the_ladder() {
        let log = "Executed 9 tests, with 2 failures (0 unexpected) in 0.04 (0.05) seconds\n";
        assert!(sniff(log, "", 65).is_none());
    }

    #[test]
    fn passing_swift_tests_named_like_a_result_are_not_failures() {
        let log = format!(
            "{}\u{25c7} Test \"retries failed uploads\" started.\n\u{2714} Test \"retries failed uploads\" passed after 0.001 seconds.\n\u{25c7} Test `a failed login`() started.\n\u{2714} Test `a failed login`() passed after 0.001 seconds.\n\u{25c7} Test known() started.\n\u{2501} Test known() recorded a known issue at T.swift:19:39: Expectation failed: x\n\u{2714} Test known() passed after 0.001 seconds with 1 known issue.\n\u{25b6} Test off() skipped.\n\u{2714} Test run with 4 tests in 1 suite passed after 0.002 seconds with 1 known issue.\n",
            xctest_log(2)
        );
        let (r, _) = sniff(&log, "", 0).unwrap();
        for want in ["total: 6", "passed: 5", "failed: 0", "skipped: 1"] {
            assert!(r.contains(want), "{want}: {r}");
        }
    }

    #[test]
    fn a_crash_is_kept_when_the_test_passes_on_another_destination() {
        let log = "Test Case '-[A.B cr]' started.\nT.swift:3: Fatal error: CRASHMSG\nTest Case '-[A.B bad]' started.\n/d/T.swift:9: error: -[A.B bad] : boom\nTest Case '-[A.B bad]' failed (0.002 seconds).\nTest Case '-[A.B cr]' started.\nTest Case '-[A.B cr]' passed (0.001 seconds).\nExecuted 2 tests, with 1 failure (0 unexpected) in 0.002 (0.003) seconds\n** TEST FAILED **\n";
        let (r, _) = sniff(log, "", 65).unwrap();
        assert!(r.contains("CRASHMSG") && r.contains("boom"), "{r}");
        assert!(r.contains("failed: 2") && r.contains("passed: 1"), "{r}");
    }

    #[test]
    fn interleaved_runs_of_one_test_are_not_a_crash() {
        let log = "Test Case '-[A.B t]' started.\nTest Case '-[A.B t]' started.\nTest Case '-[A.B t]' passed (0.001 seconds).\nTest Case '-[A.B t]' passed (0.001 seconds).\nExecuted 1 test, with 0 failures (0 unexpected) in 0.002 (0.003) seconds\n** TEST FAILED **\n";
        assert!(sniff(log, "", 65).is_none());
    }

    #[test]
    fn any_failed_banner_counts_when_the_exit_code_was_lost() {
        let log = format!(
            "{}Testing failed: host died\n** TEST EXECUTE FAILED **\n",
            xctest_log(3)
        );
        assert!(sniff(&log, "", 0).is_none());
    }

    #[test]
    fn a_log_copied_to_both_streams_is_counted_once() {
        let log = "Test Case '-[A.B ok]' passed (0.001 seconds).\n/d/T.swift:9: error: -[A.B bad] : boom\nTest Case '-[A.B bad]' failed (0.002 seconds).\nExecuted 2 tests, with 1 failure (0 unexpected) in 0.002 (0.003) seconds\n\u{2718} Test s() recorded an issue at S.swift:4:9: Expectation failed: x\n\u{2718} Test s() failed after 0.001 seconds with 1 issue.\n";
        let (r, _) = sniff(log, log, 1).unwrap();
        for want in ["total: 3", "passed: 1", "failed: 2", "failures[2]"] {
            assert!(r.contains(want), "{want}: {r}");
        }
    }

    #[test]
    fn a_passing_log_without_its_result_lines_shows_no_failures() {
        let log = "Test Case '-[A.B a]' started.\nTest Case '-[A.B b]' started.\nExecuted 2 tests, with 0 failures (0 unexpected) in 0.002 (0.003) seconds\n** TEST SUCCEEDED **\n";
        let (r, _) = sniff(log, "", 0).unwrap();
        assert!(r.contains("failed: 0") && r.contains("passed: 2"), "{r}");
    }

    #[test]
    fn a_test_that_passed_on_retry_is_shown_but_not_counted_as_failed() {
        let log = "Test Case '-[A.B flaky]' started.\n/d/T.swift:9: error: -[A.B flaky] : boom\nTest Case '-[A.B flaky]' failed (0.002 seconds).\nTest Case '-[A.B flaky]' started.\nTest Case '-[A.B flaky]' passed (0.002 seconds).\nExecuted 2 tests, with 1 failure (0 unexpected) in 0.002 (0.003) seconds\n** TEST SUCCEEDED **\n";
        let (r, _) = sniff(log, "", 0).unwrap();
        for want in [
            "total: 1",
            "passed: 1",
            "failed: 0",
            "boom",
            "passed on retry",
        ] {
            assert!(r.contains(want), "{want}: {r}");
        }
    }

    #[test]
    fn printed_issue_text_in_a_passing_run_is_not_a_failure() {
        let log = format!(
            "{}\u{2718} Test fake() recorded an issue at F.swift:1:1: printed\n",
            xctest_log(2)
        );
        let (r, _) = sniff(&log, "", 0).unwrap();
        assert!(r.contains("failed: 0") && !r.contains("fake()"), "{r}");
    }

    #[test]
    fn a_failed_run_whose_exit_code_was_lost_is_not_clean() {
        let xct = xctest_log(3);
        let crash = "\u{25c7} Test run started.\n\u{25c7} Test cr() started.\nT.swift:3: Fatal error: STCRASH\nerror: Process '/x/swiftpm-testing-helper --testing-library swift-testing' exited with unexpected signal code 5\n";
        let named = "\u{2718} Test \"payment recorded after refund\" recorded an issue at P.swift:4:9: Expectation failed: PAYMSG\n\u{2718} Test \"payment recorded after refund\" failed after 0.001 seconds with 1 issue.\n\u{2718} Test run with 2 tests in 1 suite failed after 0.002 seconds with 1 issue.\n";
        let suite = "\u{2718} Suite S recorded an issue at S.swift:4:9: Caught error: SUITEINIT\n\u{2718} Suite S failed after 0.001 seconds with 1 issue.\n\u{2718} Test run with 2 tests in 1 suite failed after 0.002 seconds with 1 issue.\n";
        let xcrash = "Test Case '-[A.B cr]' started.\nT.swift:3: Fatal error: XCRASH\n";
        for (log, want) in [
            (crash, "STCRASH"),
            (named, "PAYMSG"),
            (suite, "SUITEINIT"),
            (xcrash, "XCRASH"),
        ] {
            let (r, _) = sniff(&format!("{xct}{log}"), "", 0).unwrap();
            assert!(r.contains(want) && r.contains("failed: 1"), "{want}: {r}");
        }
        let (r, _) = sniff(&format!("{xct}{named}"), "", 1).unwrap();
        assert!(r.contains("total: 5") && r.contains("failed: 1"), "{r}");
    }

    #[test]
    fn a_failed_run_followed_by_a_passing_one_is_not_a_retry() {
        let log = "Test Case '-[A.B t]' started.\n/d/T.swift:9: error: -[A.B t] : boom\nTest Case '-[A.B t]' failed (0.002 seconds).\nTest Suite 'All tests' failed at 2026-01-01 10:00:00.000.\nExecuted 1 test, with 1 failure (0 unexpected) in 0.002 (0.003) seconds\nTest Case '-[A.B t]' started.\nTest Case '-[A.B t]' passed (0.002 seconds).\nTest Suite 'All tests' passed at 2026-01-01 10:00:01.000.\nExecuted 1 test, with 0 failures (0 unexpected) in 0.002 (0.003) seconds\n";
        let (r, _) = sniff(log, "", 0).unwrap();
        assert!(r.contains("failed: 1") && !r.contains("retry"), "{r}");
    }

    #[test]
    fn retries_and_restarts_in_a_run_that_succeeded_are_not_failures() {
        let log = "Test Case '-[A.B cr]' started.\nT.swift:3: Fatal error: CR\nTest Case '-[A.B cr]' started.\nTest Case '-[A.B cr]' passed (0.001 seconds).\nTest Case '-[A.B f]' started.\n/d/T.swift:9: error: -[A.B f] : boom\nTest Case '-[A.B f]' failed (0.002 seconds).\nTest Case '-[A.B f]' started.\nTest Case '-[A.B f]' passed (0.002 seconds).\nTest Suite 'All tests' failed at 2026-01-01 10:00:00.000.\nExecuted 3 tests, with 1 failure (0 unexpected) in 0.002 (0.003) seconds\n** TEST SUCCEEDED **\n";
        let without_banner = log.replace("** TEST SUCCEEDED **\n", "");
        for (out, err) in [
            (log, ""),
            ("** TEST SUCCEEDED **\n", without_banner.as_str()),
            (&log.replace("TEST SUCC", "TEST EXECUTE SUCC"), ""),
        ] {
            let (r, _) = sniff(out, err, 0).unwrap();
            assert!(
                r.contains("failed: 0") && r.contains("passed on retry"),
                "{r}"
            );
        }
    }
}
