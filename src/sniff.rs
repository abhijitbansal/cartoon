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
use std::sync::OnceLock;

const FAILED_BANNERS: &[&str] = &[
    "** BUILD FAILED **",
    "** ARCHIVE FAILED **",
    "** TEST FAILED **",
];

/// Rendered TOON plus a mode label for stats, or None when nothing matched.
pub fn sniff(stdout: &str, stderr: &str, exit: i32) -> Option<(String, &'static str)> {
    // A pipe (`xcodebuild … | tee`) or `ingest` loses the exit code; the
    // tool's own verdict stands in for it.
    let says_failed = |t: &str| FAILED_BANNERS.iter().any(|b| t.contains(b));
    let exit = match exit {
        0 if says_failed(stdout) || says_failed(stderr) => 1,
        code => code,
    };
    if let Some(r) = sniff_xctest(stdout, stderr).filter(|r| explains_exit(r, exit)) {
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
/// read: the two frameworks need not share one.
fn sniff_xctest(stdout: &str, stderr: &str) -> Option<TestReport> {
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
    let mut summary = None;
    // Nested suites and several bundles print a line each; the widest one
    // covers the most tests.
    let mut total = 0u64;
    let mut assertions_failed = 0u64;
    for c in executed.captures_iter(&text) {
        total = total.max(c["total"].parse().ok()?);
        assertions_failed = assertions_failed.max(c["failed"].parse().ok()?);
        summary = c["secs"].parse::<f64>().ok();
    }
    let duration_s = summary?;

    let (mut passed, mut failed, mut skipped) = (0u64, 0u64, 0u64);
    let mut failures: Vec<Failure> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for c in case.captures_iter(&text) {
        match &c["what"] {
            "passed" => passed += 1,
            "skipped" => skipped += 1,
            _ => {
                failed += 1;
                let id = match c.name("name") {
                    Some(n) => n.as_str().to_string(),
                    None => format!("{}/{}", &c["suite"], &c["test"]),
                };
                if seen.insert(id.clone()) {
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
    add_crash_rows(&mut report, &[stdout, stderr], passed);
    add_swift_testing(&mut report, &text);
    Some(report)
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
fn add_swift_testing(report: &mut TestReport, text: &str) {
    static RUN: OnceLock<Regex> = OnceLock::new();
    let run = re(
        &RUN,
        r"Test run with (\d+) tests?\b.* (?:passed|failed) after",
    );
    let mut names = std::collections::HashSet::new();
    for issue in crate::adapters::xctest_log::issues(text) {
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
    let events = crate::adapters::swift_test::swift_testing_events(text);
    let count = |what: &str| events.iter().filter(|(_, w)| w == what).count() as u64;
    // Tests in different suites can share a name, so result lines count.
    let failed = count("failed").max(names.len() as u64);
    let in_summary: u64 = run
        .captures_iter(text)
        .filter_map(|c| c[1].parse::<u64>().ok())
        .sum();
    let total = in_summary.max(count("passed") + failed);
    report.total += total;
    report.failed += failed;
    report.passed += total - failed;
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
}
