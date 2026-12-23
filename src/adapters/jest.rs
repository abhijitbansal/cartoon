use super::report::{trim_trace, Failure, TestReport};
use super::{basename, Adapter, ParseOutcome, Prepared};
use crate::runner::Captured;
use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

pub struct Jest;

/// Id of the synthetic failure for a run the runner itself marks
/// unsuccessful (`success: false`) with no failed test or suite to show.
pub const RUN_FAILED_ID: &str = "(run)";

/// Console lines attached to one failing test, at most.
const MAX_CONSOLE_LINES: usize = 10;

impl Adapter for Jest {
    fn name(&self) -> &'static str {
        "jest"
    }
    fn matches(&self) -> &'static str {
        "jest | npx jest | bunx jest (not --watch/--watchAll)"
    }
    fn detect(&self, argv: &[String]) -> bool {
        // Watch runs are long-lived and interactive; never capture them.
        if argv.iter().any(|a| is_watch_flag(a)) {
            return false;
        }
        match argv {
            [first, ..] if basename(first) == "jest" => true,
            [first, second, ..]
                if matches!(basename(first), "npx" | "bunx")
                    && super::basename(second) == "jest" =>
            {
                true
            }
            _ => false,
        }
    }
    fn prepare(&self, mut argv: Vec<String>) -> Prepared {
        argv.push("--json".into());
        argv.push("--testLocationInResults".into());
        Prepared {
            argv,
            artifact: None,
        }
    }
    fn parse(&self, captured: &Captured, _prepared: &Prepared) -> Result<ParseOutcome> {
        let consoles = jest_console_entries(&captured.stderr);
        let mut report = parse_json_with(&captured.stdout, "jest", &consoles)?;
        // `success: false` with nothing failed (coverage threshold, open
        // handles under --detectOpenHandles, obsolete snapshots under --ci):
        // name jest's own reason and keep its human report.
        let unexplained = explain_run_failure(&mut report, &captured.stderr, "Jest: ");
        Ok(ParseOutcome {
            report: super::AdapterReport::Tests(report),
            // stdout was the JSON payload; stderr was jest's human report,
            // consumed unless the failure is otherwise unexplained. Console
            // output of failing tests is attached to their traces.
            passthrough_stdout: None,
            passthrough_stderr: (unexplained && !captured.stderr.is_empty())
                .then(|| captured.stderr.clone()),
        })
    }
}

fn is_watch_flag(a: &str) -> bool {
    let name = a.split('=').next().unwrap_or(a);
    matches!(name, "--watch" | "--watchAll")
}

/// Refine the synthetic `RUN_FAILED_ID` failure's message with the first
/// stderr line starting with `prefix` (jest: `Jest: "global" coverage
/// threshold … not met`). True when that synthetic failure is present.
pub fn explain_run_failure(report: &mut TestReport, stderr: &str, prefix: &str) -> bool {
    let Some(f) = report.failures.iter_mut().find(|f| f.id == RUN_FAILED_ID) else {
        return false;
    };
    if let Some(line) = stderr
        .lines()
        .map(|l| strip_ansi(l.trim()))
        .find(|l| l.starts_with(prefix))
    {
        f.msg = line;
    }
    true
}

#[derive(Deserialize)]
struct JestRoot {
    #[serde(rename = "numTotalTests")]
    total: u64,
    #[serde(rename = "numPassedTests")]
    passed: u64,
    #[serde(rename = "numFailedTests")]
    failed: u64,
    #[serde(rename = "numPendingTests", default)]
    pending: u64,
    #[serde(rename = "numTodoTests", default)]
    todo: u64,
    /// Suites that crashed before or outside any test (jest only).
    #[serde(rename = "numRuntimeErrorTestSuites", default)]
    runtime_error_suites: u64,
    #[serde(default)]
    success: Option<bool>,
    #[serde(rename = "startTime")]
    start_time: f64,
    #[serde(rename = "testResults")]
    files: Vec<JestFile>,
}

#[derive(Deserialize)]
struct JestFile {
    name: String,
    #[serde(rename = "endTime", default)]
    end_time: f64,
    #[serde(default)]
    status: String,
    /// The suite-level failure text (missing module, syntax error, a
    /// throwing hook): the only place a suite that failed to run says why.
    #[serde(default)]
    message: String,
    #[serde(rename = "assertionResults")]
    asserts: Vec<JestAssert>,
}

#[derive(Deserialize)]
struct JestAssert {
    #[serde(rename = "fullName")]
    full_name: String,
    #[serde(rename = "ancestorTitles", default)]
    ancestors: Vec<String>,
    status: String,
    #[serde(rename = "failureMessages", default)]
    failure_messages: Vec<String>,
    #[serde(default)]
    location: Option<JestLoc>,
}

#[derive(Deserialize)]
struct JestLoc {
    line: u64,
}

/// Console output captured from a test file's human report, to attach to
/// the failing test that printed it. `file` is as the runner printed it
/// (usually cwd-relative); the owning test is found by `test` name path
/// (vitest: `describe > name`) or by the source `line` of the call (jest).
pub struct ConsoleEntry {
    pub file: String,
    pub test: Option<String>,
    pub line: Option<u64>,
    pub lines: Vec<String>,
}

pub fn parse_json(stdout: &str) -> Result<TestReport> {
    parse_json_named(stdout, "jest")
}

pub fn parse_json_named(stdout: &str, runner: &'static str) -> Result<TestReport> {
    parse_json_with(stdout, runner, &[])
}

pub fn parse_json_with(
    stdout: &str,
    runner: &'static str,
    consoles: &[ConsoleEntry],
) -> Result<TestReport> {
    parse_json_detailed(stdout, runner, consoles, &[])
}

/// One error as the runner's human report shows it, for what the JSON
/// `failureMessages` leave out (vitest: the assertion diff and the causes).
pub struct ErrorDetail {
    /// File as the runner printed it (usually cwd-relative).
    pub file: String,
    /// `describe > name` path; empty for an error of the file itself.
    pub test: String,
    /// Message lines then the diff, blank lines dropped.
    pub head: Vec<String>,
    /// `at` frames of the error itself.
    pub frames: Vec<String>,
    /// `Caused by:` chains and serialized error properties.
    pub causes: Vec<String>,
    /// Listed among the failed suites: a hook's error, or the file's own.
    pub suite: bool,
    /// The block had several headers: identical errors the runner merged, so
    /// blocks are no longer in test order.
    pub merged: bool,
    /// Set once the report shows it.
    pub claimed: Cell<bool>,
}

impl ErrorDetail {
    /// Everything it says, for an error the JSON report has no message for.
    pub fn lines(&self) -> impl Iterator<Item = String> + '_ {
        self.head
            .iter()
            .chain(&self.frames)
            .chain(&self.causes)
            .cloned()
    }
}

pub fn parse_json_detailed(
    stdout: &str,
    runner: &'static str,
    consoles: &[ConsoleEntry],
    details: &[ErrorDetail],
) -> Result<TestReport> {
    let json_value =
        crate::fallback::detect_json(stdout).context("no JSON document in jest output")?;
    let root: JestRoot = serde_json::from_value(json_value).context("jest JSON shape mismatch")?;

    let end_max = root
        .files
        .iter()
        .map(|f| f.end_time)
        .fold(0.0_f64, f64::max);
    let duration_s = ((end_max - root.start_time) / 1000.0).max(0.0);

    let mut attribution = attribute(&root.files, details);
    let consoles = console_index(&root.files, consoles);
    let mut failures = Vec::new();
    let mut suite_failures = 0u64;
    let mut suites = Vec::new();
    for (file_at, file) in root.files.iter().enumerate() {
        let mut any_failed = false;
        for (assert_at, a) in file.asserts.iter().enumerate() {
            if a.status != "failed" {
                continue;
            }
            any_failed = true;
            let first = a.failure_messages.first().map_or("", String::as_str);
            let msg = strip_ansi(first).lines().next().unwrap_or("").to_string();
            let loc = match &a.location {
                Some(l) => format!("{}:{}", file.name, l.line),
                None => file.name.clone(),
            };
            let at = (file_at, assert_at);
            let mut trace = error_trace(at, a, &attribution);
            trace.extend(attribution.extra.remove(&at).unwrap_or_default());
            // The first line is `msg`: don't print it twice.
            if trace.first() == Some(&msg) {
                trace.remove(0);
            }
            trace.extend(console_for(consoles.get(&at)));
            failures.push(Failure {
                id: a.full_name.clone(),
                loc,
                msg,
                trace,
            });
        }
        // A suite that failed with no failed test never ran its tests
        // (missing module, syntax error, a throwing hook): its `message` is
        // the only record of why, and it counts as a failure. Beside failed
        // tests, that record is its `Test suite failed to run` section (a
        // throwing `afterAll`).
        if file.status == "failed" {
            let message = strip_ansi(&file.message);
            let section = if any_failed {
                suite_section(&message)
            } else {
                Some(message.as_str())
            };
            if let Some(section) = section {
                suite_failures += 1;
                suites.push((file_at, failures.len()));
                failures.push(suite_failure(&file.name, section));
            }
        }
    }
    let (added, replaced) = add_suite_blocks(&root.files, details, &suites, &mut failures);
    suite_failures = suite_failures + added - replaced;
    let mut failed = root.failed + suite_failures;
    // jest counts suites that crashed at runtime separately; never report
    // fewer than it did, even when their testResults entry is missing.
    if root.runtime_error_suites > suite_failures {
        let missing = root.runtime_error_suites - suite_failures;
        failed += missing;
        failures.push(Failure {
            id: "(suites)".into(),
            loc: String::new(),
            msg: format!("{missing} test suite(s) failed to run (see raw_log)"),
            trace: Vec::new(),
        });
    }
    // The runner says the run failed but nothing above shows why: never
    // let that look like a clean pass.
    if root.success == Some(false) && failures.is_empty() {
        failed += 1;
        failures.push(Failure {
            id: RUN_FAILED_ID.into(),
            loc: String::new(),
            msg: format!("{runner} reported success: false with no failed test (see raw_log)"),
            trace: Vec::new(),
        });
    }

    Ok(TestReport {
        runner,
        total: root.total,
        passed: root.passed,
        failed,
        skipped: root.pending + root.todo,
        duration_s,
        failures,
    })
}

/// One error of one failed test: its place in the report, and what tells
/// its block apart from a namesake's.
struct Entry {
    /// File, assertion and `failureMessages` index.
    at: (usize, usize, usize),
    first: String,
    /// `file:line:col` of each frame.
    locations: Vec<String>,
}

/// What the failed tests' traces take from the runner's blocks.
#[derive(Default)]
struct Attribution<'d> {
    /// The block that is certainly one entry's.
    entries: HashMap<(usize, usize, usize), &'d ErrorDetail>,
    /// Lines appended to an assertion's trace.
    extra: HashMap<(usize, usize), Vec<String>>,
}

/// `describe > name` and the JSON's `describe name`, comparable.
fn name_key(name: &str) -> String {
    name.replace(" > ", " ").trim().to_string()
}

/// The report's paths under every suffix a runner could print for them. Many
/// files share a base name and a run can have thousands, so looking one up
/// must not try them all.
struct Paths<'f> {
    paths: Vec<&'f str>,
    by_suffix: HashMap<&'f str, Vec<usize>>,
}

impl<'f> Paths<'f> {
    fn new(paths: Vec<&'f str>) -> Self {
        let mut by_suffix: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, &path) in paths.iter().enumerate() {
            let tails = path.match_indices('/').map(|(at, _)| &path[at + 1..]);
            for suffix in std::iter::once(path).chain(tails) {
                by_suffix.entry(suffix).or_default().push(i);
            }
        }
        Self { paths, by_suffix }
    }

    /// Indexes of the paths that `printed` names, in order.
    fn named<'a>(&'a self, printed: &'a str) -> impl Iterator<Item = usize> + 'a {
        self.by_suffix
            .get(printed.trim_start_matches("./"))
            .into_iter()
            .flatten()
            .copied()
            .filter(move |&i| same_file(self.paths[i], printed))
    }
}

/// `at fn (/dir/file.js:1:2)` → `file.js:1:2`.
fn location(frame: &str) -> Option<&str> {
    let at = frame.strip_prefix("at ")?;
    let at = at
        .strip_suffix(')')
        .map_or(at, |inner| inner.rsplit('(').next().unwrap_or(inner));
    // A printed frame puts the function name before a bare file name.
    Some(at.rsplit(['/', '\\', ' ']).next().unwrap_or(at))
}

fn entry(at: (usize, usize, usize), message: &str) -> Entry {
    let clean = strip_ansi(message);
    Entry {
        at,
        first: clean.lines().next().unwrap_or("").trim().to_string(),
        locations: trim_trace(&clean)
            .iter()
            .filter_map(|l| location(l).map(str::to_string))
            .collect(),
    }
}

fn first_line(d: &ErrorDetail) -> &str {
    d.head.first().map_or("", |h| h.trim())
}

fn same_content(a: &ErrorDetail, b: &ErrorDetail) -> bool {
    a.head == b.head && a.causes == b.causes
}

/// Match test blocks to failed assertions by name and file. A block goes to
/// a test only when it is certainly that test's; tests are indexed once, as
/// a run can have thousands.
fn attribute<'d>(files: &[JestFile], details: &'d [ErrorDetail]) -> Attribution<'d> {
    let mut out = Attribution::default();
    let mut names: Vec<String> = Vec::new();
    let mut blocks: HashMap<String, Vec<&ErrorDetail>> = HashMap::new();
    for d in details.iter().filter(|d| !d.suite && !d.test.is_empty()) {
        let name = name_key(&d.test);
        let named = blocks.entry(name.clone()).or_default();
        if named.is_empty() {
            names.push(name);
        }
        named.push(d);
    }
    let mut tests: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    for (file_at, file) in files.iter().enumerate() {
        for (assert_at, a) in file.asserts.iter().enumerate() {
            if a.status == "failed" && !blocks.is_empty() {
                let name = name_key(&a.full_name);
                if blocks.contains_key(&name) {
                    tests.entry(name).or_default().push((file_at, assert_at));
                }
            }
        }
    }
    for name in &names {
        let Some(asserts) = tests.get(name) else {
            continue;
        };
        for (asserts, blocks) in by_file(files, asserts, &blocks[name]) {
            match_namesakes(files, &asserts, &blocks, &mut out);
        }
    }
    out
}

type Group<'d> = (Vec<(usize, usize)>, Vec<&'d ErrorDetail>);

/// Split same-named tests by file, unless a printed path could mean several.
fn by_file<'d>(
    files: &[JestFile],
    asserts: &[(usize, usize)],
    blocks: &[&'d ErrorDetail],
) -> Vec<Group<'d>> {
    let mut paths: Vec<&str> = Vec::new();
    let mut at_path: HashMap<&str, usize> = HashMap::new();
    let mut groups: Vec<Group<'d>> = Vec::new();
    for &(file_at, assert_at) in asserts {
        let path = files[file_at].name.as_str();
        let group = *at_path.entry(path).or_insert_with(|| {
            paths.push(path);
            groups.push(Default::default());
            groups.len() - 1
        });
        groups[group].0.push((file_at, assert_at));
    }
    // Thousands of blocks share a few printed paths.
    let known = Paths::new(paths);
    let mut meant: HashMap<&str, Vec<usize>> = HashMap::new();
    for &d in blocks {
        let matching = meant
            .entry(d.file.as_str())
            .or_insert_with(|| known.named(&d.file).collect());
        match matching[..] {
            [] => {}
            [group] => groups[group].1.push(d),
            _ => return vec![(asserts.to_vec(), blocks.to_vec())],
        }
    }
    groups
}

/// Attribute the blocks of the failed tests sharing one name and file.
fn match_namesakes<'d>(
    files: &[JestFile],
    asserts: &[(usize, usize)],
    blocks: &[&'d ErrorDetail],
    out: &mut Attribution<'d>,
) {
    for d in blocks {
        d.claimed.set(true);
    }
    let entries: Vec<Entry> = asserts
        .iter()
        .flat_map(|&(f, a)| {
            let messages = &files[f].asserts[a].failure_messages;
            messages
                .iter()
                .enumerate()
                .map(move |(i, m)| entry((f, a, i), m))
        })
        .collect();
    if let [only] = asserts {
        return match_only_test(*only, &entries, blocks, out);
    }
    let mut firsts: Vec<&str> = Vec::new();
    let mut buckets: HashMap<&str, (Vec<&Entry>, Vec<&'d ErrorDetail>)> = HashMap::new();
    for e in &entries {
        buckets.entry(&e.first).or_default().0.push(e);
    }
    for &d in blocks {
        let bucket = buckets.entry(first_line(d)).or_default();
        if bucket.1.is_empty() {
            firsts.push(first_line(d));
        }
        bucket.1.push(d);
    }
    let mut unmatched = Vec::new();
    for first in firsts {
        let (entries, blocks) = &buckets[first];
        for (entries, blocks) in by_location(entries, blocks) {
            let certain = entries.len() == blocks.len()
                && (blocks.iter().all(|d| same_content(d, blocks[0]))
                    || (blocks.iter().all(|d| !d.merged)
                        && entries
                            .iter()
                            .zip(&blocks)
                            .all(|(e, d)| same_file(&files[e.at.0].name, &d.file))));
            if certain {
                out.entries.extend(entries.iter().map(|e| e.at).zip(blocks));
            } else {
                unmatched.extend(blocks);
            }
        }
    }
    show_unmatched(asserts, &entries, &unmatched, out);
}

/// The only test of its name: every block is its own. Errors opening with
/// the same line are taken in order; the rest follow the trace.
fn match_only_test<'d>(
    assert: (usize, usize),
    entries: &[Entry],
    blocks: &[&'d ErrorDetail],
    out: &mut Attribution<'d>,
) {
    let mut waiting: HashMap<&str, std::collections::VecDeque<usize>> = HashMap::new();
    for (i, d) in blocks.iter().enumerate() {
        waiting.entry(first_line(d)).or_default().push_back(i);
    }
    let mut used = vec![false; blocks.len()];
    let mut shown: Vec<&ErrorDetail> = Vec::new();
    for e in entries {
        let next = waiting
            .get_mut(e.first.as_str())
            .and_then(|q| q.pop_front());
        if let Some(i) = next {
            used[i] = true;
            shown.push(blocks[i]);
            out.entries.insert(e.at, blocks[i]);
        }
    }
    for (&d, used) in blocks.iter().zip(used) {
        if !used && !shown.iter().any(|s| same_content(s, d)) {
            shown.push(d);
            out.extra.entry(assert).or_default().extend(d.lines());
        }
    }
}

/// Split one first line's tests and blocks by where the error was thrown.
/// A block without a frame could be anywhere, so then there is one group.
fn by_location<'e, 'd>(
    entries: &[&'e Entry],
    blocks: &[&'d ErrorDetail],
) -> Vec<(Vec<&'e Entry>, Vec<&'d ErrorDetail>)> {
    let tops: Vec<Option<&str>> = blocks
        .iter()
        .map(|d| d.frames.first().and_then(|f| location(f)))
        .collect();
    if tops.iter().any(Option::is_none) {
        return vec![(entries.to_vec(), blocks.to_vec())];
    }
    let mut groups: Vec<(Vec<&Entry>, Vec<&ErrorDetail>)> = Vec::new();
    let mut at_top: HashMap<&str, usize> = HashMap::new();
    for (&d, top) in blocks.iter().zip(tops.iter().flatten()) {
        let group = *at_top.entry(top).or_insert_with(|| {
            groups.push(Default::default());
            groups.len() - 1
        });
        groups[group].1.push(d);
    }
    for &e in entries {
        let group = e.locations.iter().find_map(|l| at_top.get(l.as_str()));
        if let Some(&group) = group {
            groups[group].0.push(e);
        }
    }
    groups
}

/// Blocks no one test can claim: spread over the namesakes that got none, so
/// each stays within a trace budget, and say they may be another's.
fn show_unmatched(
    asserts: &[(usize, usize)],
    entries: &[Entry],
    blocks: &[&ErrorDetail],
    out: &mut Attribution,
) {
    let mut seen = HashSet::new();
    let distinct: Vec<&&ErrorDetail> = blocks
        .iter()
        .filter(|d| seen.insert((&d.head, &d.causes)))
        .collect();
    if distinct.is_empty() {
        return;
    }
    let matched: HashSet<(usize, usize)> = entries
        .iter()
        .filter(|e| out.entries.contains_key(&e.at))
        .map(|e| (e.at.0, e.at.1))
        .collect();
    let mut rows: Vec<(usize, usize)> = asserts
        .iter()
        .copied()
        .filter(|a| !matched.contains(a))
        .collect();
    if rows.is_empty() {
        rows = asserts.to_vec();
    }
    let label = same_named_label(asserts.len());
    for (i, d) in distinct.into_iter().enumerate() {
        let lines = out.extra.entry(rows[i % rows.len()]).or_default();
        lines.push(label.clone());
        lines.extend(d.head.iter().chain(&d.causes).cloned());
    }
}

/// Trace of one failed test. Each `failureMessages` entry is one error (the
/// test's, a hook's, a later `expect.soft`): trimmed on its own, with the
/// diff and causes of its block.
fn error_trace(
    (file_at, assert_at): (usize, usize),
    a: &JestAssert,
    attribution: &Attribution,
) -> Vec<String> {
    let mut out = Vec::new();
    for (i, entry) in a.failure_messages.iter().enumerate() {
        let clean = strip_ansi(entry);
        let mut trace = trim_trace(&clean);
        if let Some(d) = attribution.entries.get(&(file_at, assert_at, i)) {
            let shared = d
                .head
                .iter()
                .zip(
                    clean
                        .lines()
                        .map(str::trim)
                        .take_while(|l| !l.starts_with("at "))
                        .filter(|l| !l.is_empty()),
                )
                .take_while(|(h, m)| h.trim() == *m)
                .count();
            // The diff goes between the message and its frames.
            let at = trace
                .iter()
                .position(|l| l.starts_with("at "))
                .unwrap_or(trace.len());
            trace.splice(at..at, d.head[shared..].iter().cloned());
            trace.extend(d.causes.iter().cloned());
        }
        out.extend(trace);
    }
    out
}

/// Jest's own heading for a suite error, printed beside failed tests. An
/// assertion message quoting it is indented further.
fn suite_section(message: &str) -> Option<&str> {
    let mut at = 0;
    for line in message.split_inclusive('\n') {
        if line.trim_end() == "  \u{25cf} Test suite failed to run" {
            return Some(&message[at..]);
        }
        at += line.len();
    }
    None
}

/// The label of a detail that could belong to any of `n` rows.
fn same_named_label(n: usize) -> String {
    format!("One of {n} same-named failures (not necessarily this one):")
}

/// The suite rows one printed path could mean. Projects load one file each,
/// so there can be thousands: built once per path, each row handed out once.
struct SuiteRows {
    /// Candidate files.
    files: Vec<usize>,
    rows: Vec<usize>,
    /// Rows by their error message, and how many were handed out.
    by_message: HashMap<String, (Vec<usize>, usize)>,
    next: usize,
}

impl SuiteRows {
    /// A file whose cwd-relative path is the printed one is meant; otherwise
    /// every file the printed path ends.
    fn new(
        printed: &str,
        known: &Paths,
        failed: &[usize],
        row_of: &HashMap<usize, usize>,
        cwd: &str,
        failures: &[Failure],
    ) -> Self {
        let exact = format!("{cwd}/{}", printed.trim_start_matches("./"));
        let mut files: Vec<usize> = known.named(printed).collect();
        if files.iter().any(|&k| known.paths[k] == exact) {
            files.retain(|&k| known.paths[k] == exact);
        }
        let files: Vec<usize> = files.into_iter().map(|k| failed[k]).collect();
        let rows: Vec<usize> = files
            .iter()
            .filter_map(|i| row_of.get(i).copied())
            .collect();
        let mut by_message: HashMap<String, (Vec<usize>, usize)> = HashMap::new();
        for &row in &rows {
            let same = by_message.entry(failures[row].msg.clone()).or_default();
            same.0.push(row);
        }
        Self {
            files,
            rows,
            by_message,
            next: 0,
        }
    }

    /// The row for a block headed `first`, and whether it is certainly that
    /// block's: the only candidate, or the only one with that message.
    fn take(&mut self, first: &str, used: &mut HashSet<usize>) -> Option<(usize, bool)> {
        let bare = first.split_once(": ").map(|(_, message)| message);
        for key in [Some(first), bare].into_iter().flatten() {
            let Some((same, next)) = self.by_message.get_mut(key) else {
                continue;
            };
            while let Some(&row) = same.get(*next) {
                *next += 1;
                if used.insert(row) {
                    return Some((row, same.len() == 1));
                }
            }
        }
        while let Some(&row) = self.rows.get(self.next) {
            self.next += 1;
            if used.insert(row) {
                return Some((row, self.rows.len() == 1));
            }
        }
        // More errors than rows: the extra ones join the first.
        self.rows.first().map(|&row| (row, self.rows.len() == 1))
    }
}

/// The files the printed path names among those `holding` a suite. Walks the
/// shorter of the two lists: a run can have thousands of either.
fn holders(
    holding: Option<&BTreeSet<usize>>,
    files: &[JestFile],
    known: &Paths,
    failed: &[usize],
    printed: &str,
) -> Vec<usize> {
    let Some(holding) = holding else {
        return Vec::new();
    };
    let named = known.by_suffix.get(printed.trim_start_matches("./"));
    if named.map_or(0, Vec::len) <= holding.len() {
        known
            .named(printed)
            .map(|k| failed[k])
            .filter(|i| holding.contains(i))
            .collect()
    } else {
        holding
            .iter()
            .copied()
            .filter(|&i| same_file(&files[i].name, printed))
            .collect()
    }
}

/// Failures from the blocks listed under failed suites. Only the JSON report
/// says what failed: a block needs a failed file, and for a hook a suite of
/// that file. `suites` are the (file, failure) rows the files gave already.
/// Returns the rows added and the placeholders they replaced.
fn add_suite_blocks(
    files: &[JestFile],
    details: &[ErrorDetail],
    suites: &[(usize, usize)],
    failures: &mut Vec<Failure>,
) -> (u64, u64) {
    let blocks: Vec<&ErrorDetail> = details.iter().filter(|d| d.suite).collect();
    if blocks.is_empty() {
        return (0, 0);
    }
    let failed: Vec<usize> = (0..files.len())
        .filter(|&i| files[i].status == "failed")
        .collect();
    // The files holding each `describe`.
    let mut describes: HashMap<String, BTreeSet<usize>> = HashMap::new();
    for &i in &failed {
        for a in &files[i].asserts {
            for depth in 1..=a.ancestors.len() {
                let name = name_key(&a.ancestors[..depth].join(" > "));
                describes.entry(name).or_default().insert(i);
            }
        }
    }
    let known = Paths::new(failed.iter().map(|&i| files[i].name.as_str()).collect());
    let row_of: HashMap<usize, usize> = suites.iter().copied().collect();
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd = cwd.to_string_lossy();
    let mut meant: HashMap<&str, SuiteRows> = HashMap::new();
    for d in blocks.iter().filter(|d| d.test.is_empty()) {
        meant
            .entry(d.file.as_str())
            .or_insert_with(|| SuiteRows::new(&d.file, &known, &failed, &row_of, &cwd, failures));
    }
    // Hook blocks: files holding the suite, and the next one whose
    // placeholder row may still be replaced.
    let mut hooks: HashMap<(&str, String), (Vec<usize>, usize)> = HashMap::new();
    let mut used: HashSet<usize> = HashSet::new();
    let mut replaced: HashSet<usize> = HashSet::new();
    let mut added = 0;
    // Blocks only one file can have printed first, so a longer path's block
    // does not lose its row to a shorter one that also matches it.
    let certain = |d: &&&ErrorDetail| {
        d.test.is_empty()
            && meant
                .get(d.file.as_str())
                .is_some_and(|m| m.files.len() == 1)
    };
    let (first, rest): (Vec<&ErrorDetail>, Vec<&ErrorDetail>) =
        blocks.iter().partition(|d| certain(d));
    for d in first.into_iter().chain(rest) {
        if d.test.is_empty() {
            let Some(pool) = meant.get_mut(d.file.as_str()) else {
                continue;
            };
            if pool.files.is_empty() {
                continue;
            }
            d.claimed.set(true);
            if let Some((row, is_certain)) = pool.take(first_line(d), &mut used) {
                let f = &mut failures[row];
                let extra: Vec<String> = if first_line(d).contains(&f.msg) {
                    d.causes.clone()
                } else {
                    d.lines().collect()
                };
                let new: Vec<String> = extra.into_iter().filter(|l| !f.trace.contains(l)).collect();
                if !new.is_empty() && !is_certain {
                    f.trace.push(same_named_label(pool.rows.len()));
                }
                f.trace.extend(new);
                continue;
            }
        } else {
            let name = name_key(&d.test);
            let (holders, next) =
                hooks
                    .entry((d.file.as_str(), name.clone()))
                    .or_insert_with(|| {
                        let holding = describes.get(&name);
                        (holders(holding, files, &known, &failed, &d.file), 0)
                    });
            if holders.is_empty() {
                continue;
            }
            d.claimed.set(true);
            // A file whose only error is a hook's has a row saying nothing
            // but that it failed to run: this block is that error.
            while let Some(&i) = holders.get(*next) {
                *next += 1;
                let empty = row_of
                    .get(&i)
                    .is_some_and(|&row| files[i].message.is_empty() && replaced.insert(row));
                if empty {
                    break;
                }
            }
        }
        added += 1;
        failures.push(Failure {
            id: if d.test.is_empty() {
                d.file.clone()
            } else {
                format!("{} > {}", d.file, d.test)
            },
            loc: d.file.clone(),
            msg: first_line(d).into(),
            trace: d.lines().skip(1).collect(),
        });
    }
    let mut at = 0;
    failures.retain(|_| {
        at += 1;
        !replaced.contains(&(at - 1))
    });
    (added, replaced.len() as u64)
}

fn suite_failure(name: &str, clean: &str) -> Failure {
    // jest leads with `● Test suite failed to run`; the first line after
    // it is the actual error.
    let msg = clean
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('\u{25cf}'))
        .unwrap_or("test suite failed to run")
        .to_string();
    let trace: Vec<String> = trim_trace(clean)
        .into_iter()
        .filter(|l| !l.starts_with('\u{25cf}') && *l != msg)
        .collect();
    Failure {
        id: name.into(),
        loc: String::new(),
        msg,
        trace,
    }
}

/// True when the runner-printed `printed` path names the JSON `name`
/// (absolute) file.
pub fn same_file(name: &str, printed: &str) -> bool {
    name == printed || name.ends_with(&format!("/{}", printed.trim_start_matches("./")))
}

/// Console entries of each test, by (file, assertion). Built once: finding
/// an owner per failure would be quadratic.
fn console_index<'c>(
    files: &[JestFile],
    consoles: &'c [ConsoleEntry],
) -> HashMap<(usize, usize), Vec<&'c ConsoleEntry>> {
    let mut out: HashMap<(usize, usize), Vec<&ConsoleEntry>> = HashMap::new();
    if consoles.is_empty() {
        return out;
    }
    let mut printed: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, c) in consoles.iter().enumerate() {
        printed.entry(c.file.as_str()).or_default().push(i);
    }
    let known = Paths::new(files.iter().map(|f| f.name.as_str()).collect());
    let mut of_file: Vec<Vec<usize>> = vec![Vec::new(); files.len()];
    for (path, entries) in &printed {
        for file_at in known.named(path) {
            of_file[file_at].extend(entries);
        }
    }
    for (file_at, (file, mut mine)) in files.iter().zip(of_file).enumerate() {
        if mine.is_empty() {
            continue;
        }
        // The order they were printed in.
        mine.sort_unstable();
        let mut by_name: HashMap<&str, usize> = HashMap::new();
        let mut by_line: Vec<(u64, usize)> = Vec::new();
        for (i, a) in file.asserts.iter().enumerate() {
            by_name.entry(a.full_name.as_str()).or_insert(i);
            by_line.extend(a.location.as_ref().map(|l| (l.line, i)));
        }
        by_line.sort_unstable();
        for c in mine.into_iter().map(|i| &consoles[i]) {
            let owner = if let Some(t) = &c.test {
                let joined = t.replace(" > ", " ");
                [by_name.get(t.as_str()), by_name.get(joined.as_str())]
                    .into_iter()
                    .flatten()
                    .min()
                    .copied()
            } else {
                // The test whose declaration is the closest one above the
                // console call.
                c.line.and_then(|line| {
                    let above = by_line.partition_point(|&(l, _)| l <= line);
                    by_line[..above].last().map(|&(_, i)| i)
                })
            };
            if let Some(i) = owner {
                out.entry((file_at, i)).or_default().push(c);
            }
        }
    }
    out
}

/// Console lines printed by one test, bounded.
fn console_for(entries: Option<&Vec<&ConsoleEntry>>) -> Vec<String> {
    let mut out: Vec<String> = entries
        .into_iter()
        .flatten()
        .flat_map(|c| c.lines.iter().cloned())
        .collect();
    if out.len() > MAX_CONSOLE_LINES {
        let extra = out.len() - MAX_CONSOLE_LINES;
        out.truncate(MAX_CONSOLE_LINES);
        out.push(format!(
            "\u{2026} +{extra} console lines omitted (see raw_log)"
        ));
    }
    out
}

/// Console blocks from jest's human report on stderr:
///
/// ```text
/// FAIL src/ok.test.js
///   ● Console
///
///     console.log
///       debug value 42
///
///       at Object.log (src/ok.test.js:2:31)
/// ```
pub fn jest_console_entries(stderr: &str) -> Vec<ConsoleEntry> {
    static FILE: OnceLock<Regex> = OnceLock::new();
    static AT: OnceLock<Regex> = OnceLock::new();
    let file_re = FILE.get_or_init(|| Regex::new(r"^(?:PASS|FAIL) +(\S+)").unwrap());
    let at_re = AT.get_or_init(|| Regex::new(r"^at .*?\(?([^\s()]+):(\d+):\d+\)?$").unwrap());
    let mut entries: Vec<ConsoleEntry> = Vec::new();
    let mut file = String::new();
    let mut in_console = false;
    for raw in stderr.lines() {
        let line = strip_ansi(raw);
        if let Some(c) = file_re.captures(&line) {
            file = c[1].to_string();
            in_console = false;
            continue;
        }
        let t = line.trim();
        if t.starts_with('\u{25cf}') {
            in_console = t == "\u{25cf} Console";
            continue;
        }
        // A single-file run prints its console blocks bare, before the
        // file's FAIL/PASS line; the `at` line names the file then.
        let before_any_file = file.is_empty();
        if !(in_console || before_any_file) || t.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent <= 4 && t.starts_with("console.") {
            entries.push(ConsoleEntry {
                file: file.clone(),
                test: None,
                line: None,
                lines: Vec::new(),
            });
            continue;
        }
        let Some(e) = entries.last_mut() else {
            continue;
        };
        if let Some(c) = at_re.captures(t) {
            if e.file.is_empty() {
                e.file = c[1].to_string();
            }
            if e.line.is_none() && (c[1] == e.file || same_file(&c[1], &e.file)) {
                e.line = c[2].parse().ok();
            }
        } else {
            e.lines.push(format!("console: {t}"));
        }
    }
    entries
}

pub fn strip_ansi(s: &str) -> String {
    static ANSI: OnceLock<Regex> = OnceLock::new();
    ANSI.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap())
        .replace_all(s, "")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_fixture() -> crate::adapters::report::TestReport {
        let path = format!(
            "{}/tests/fixtures/jest/mixed.json",
            env!("CARGO_MANIFEST_DIR")
        );
        parse_json(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn prepare_appends_json_flags() {
        let p = Jest.prepare(vec!["jest".into(), "src/".into()]);
        assert_eq!(
            p.argv,
            vec!["jest", "src/", "--json", "--testLocationInResults"]
        );
    }

    #[test]
    fn parses_mixed_results() {
        let r = parse_fixture();
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (3, 1, 1, 1));
        assert!((r.duration_s - 1.3).abs() < 0.01, "got {}", r.duration_s);
        let f = &r.failures[0];
        assert_eq!(f.id, "auth refreshes expired token");
        assert_eq!(f.loc, "/home/user/proj/src/auth.test.js:42");
        assert_eq!(f.msg, "Error: expect(received).toBe(expected)");
        assert!(f.trace.iter().any(|l| l.contains("Expected: true")));
        // node internals dropped by trim_trace
        assert!(!f.trace.iter().any(|l| l.contains("task_queues")));
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/jest/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn captured(stdout: String, stderr: String, ok: bool) -> Captured {
        let status = std::process::Command::new(if ok { "true" } else { "false" })
            .status()
            .unwrap();
        Captured {
            stdout,
            stderr,
            status,
        }
    }

    fn report_of(out: ParseOutcome) -> TestReport {
        match out.report {
            super::super::AdapterReport::Tests(r) => r,
            _ => panic!("expected a test report"),
        }
    }

    /// Real jest 30: an afterEach error and an `Error.cause` behind jest's
    /// own frames, in a project directory named `jest-app`.
    #[test]
    fn every_error_message_and_user_frame_survives() {
        let r = parse_json(&fixture("multi-error.json")).unwrap();
        let out = crate::adapters::report::render(&r, 20);
        for want in [
            "cleanup failed: temp dir locked",
            "ECONNREFUSED 127.0.0.1:5432",
            "a.test.js:3:57",
            "a.test.js:2:65",
            "a.test.js:4:68",
        ] {
            assert!(out.contains(want), "missing {want}; got:\n{out}");
        }
        assert!(!out.contains("node_modules"), "got:\n{out}");
    }

    #[test]
    fn a_suite_error_beside_failed_tests_is_reported() {
        // Real jest 30: a throwing `afterAll` in a file with a failing test
        // is only in the file's `message`.
        let r = parse_json(&fixture("after-all.json")).unwrap();
        assert_eq!((r.total, r.passed, r.failed), (2, 1, 2));
        let hook = r
            .failures
            .iter()
            .find(|f| f.id.ends_with("h.test.js"))
            .expect("afterAll error reported");
        assert_eq!(hook.msg, "afterAll exploded");
        assert!(
            hook.trace.iter().any(|l| l.contains("h.test.js:1:24")),
            "{:?}",
            hook.trace
        );
        assert!(
            !hook.trace.iter().any(|l| l.contains("Expected: 2")),
            "{:?}",
            hook.trace
        );
    }

    #[test]
    fn an_assertion_mentioning_the_suite_heading_adds_no_suite_row() {
        // Jest indents a message four spaces; only the heading sits at two.
        let json = r#"{"numTotalTests":1,"numPassedTests":0,"numFailedTests":1,"startTime":0,"testResults":[{"name":"/p/a.test.js","status":"failed","message":"  \u25cf t\n\n    Expected: \"\u25cf Test suite failed to run\"\n    \u25cf Test suite failed to run\n","assertionResults":[{"fullName":"t","status":"failed","failureMessages":["Error: Expected: \"\u25cf Test suite failed to run\"\n    at /p/a.test.js:1:1"]}]}]}"#;
        let r = parse_json(json).unwrap();
        assert_eq!((r.failed, r.failures.len()), (1, 1), "{:?}", r.failures);
    }

    #[test]
    fn a_printed_frame_and_a_stack_frame_give_one_location() {
        // Vitest prints `❯ helper util.js:3:9`, the JSON stack keeps parens.
        assert_eq!(location("at helper util.js:3:9"), Some("util.js:3:9"));
        assert_eq!(location("at helper (/p/util.js:3:9)"), Some("util.js:3:9"));
        assert_eq!(location("at /p/util.js:3:9"), Some("util.js:3:9"));
    }

    #[test]
    fn suites_that_failed_to_run_are_failures() {
        // Real jest 30: one failed assertion, a missing module and a syntax
        // error (the last two never ran a test).
        let r = parse_json(&fixture("suite-errors.json")).unwrap();
        assert_eq!((r.total, r.passed, r.failed), (2, 1, 3));
        let missing = r
            .failures
            .iter()
            .find(|f| f.id.ends_with("src/missing.test.js"))
            .expect("missing-module suite reported");
        assert_eq!(
            missing.msg,
            "Cannot find module './does-not-exist' from 'src/missing.test.js'"
        );
        assert!(
            missing.trace.iter().any(|l| l.contains("> 1 | const x")),
            "{:?}",
            missing.trace
        );
        assert!(!missing
            .trace
            .iter()
            .any(|l| l.contains("Test suite failed")));
        let syntax = r
            .failures
            .iter()
            .find(|f| f.id.ends_with("src/syntax.test.js"))
            .expect("syntax-error suite reported");
        assert!(syntax.msg.starts_with("SyntaxError: "), "{}", syntax.msg);
    }

    #[test]
    fn failing_test_gets_its_console_output() {
        let out = Jest
            .parse(
                &captured(
                    fixture("suite-errors.json"),
                    fixture("suite-errors.stderr.txt"),
                    false,
                ),
                &Jest.prepare(vec!["jest".into()]),
            )
            .unwrap();
        let r = report_of(out);
        let f = r.failures.iter().find(|f| f.id == "fails").unwrap();
        assert!(
            f.trace.contains(&"console: debug value 42".to_string()),
            "{:?}",
            f.trace
        );
    }

    #[test]
    fn console_of_a_passing_test_is_not_attached() {
        let stderr = "FAIL src/a.test.js\n  \u{25cf} Console\n\n    console.log\n      from the passing test\n\n      at Object.log (src/a.test.js:1:30)\n\n  \u{25cf} b\n";
        let entries = jest_console_entries(stderr);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].line, Some(1));
        let json = r#"{"numTotalTests":2,"numPassedTests":1,"numFailedTests":1,"startTime":0,"testResults":[{"name":"/p/src/a.test.js","status":"failed","message":"","assertionResults":[{"fullName":"a","status":"passed","location":{"line":1}},{"fullName":"b","status":"failed","location":{"line":5},"failureMessages":["Error: boom"]}]}]}"#;
        let r = parse_json_with(json, "jest", &entries).unwrap();
        assert!(
            !r.failures[0].trace.iter().any(|l| l.contains("passing")),
            "{:?}",
            r.failures[0].trace
        );
    }

    #[test]
    fn single_file_console_block_names_its_file_from_the_at_line() {
        let stderr = "  console.log\n    debug value 42\n\n      at Object.log (src/ok.test.js:2:31)\n\nFAIL src/ok.test.js\n";
        let e = jest_console_entries(stderr);
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].file.as_str(), e[0].line), ("src/ok.test.js", Some(2)));
        assert_eq!(e[0].lines, vec!["console: debug value 42"]);
    }

    #[test]
    fn success_false_with_nothing_failed_is_not_clean() {
        // Real jest 30 with an unmet coverageThreshold: every test passed.
        let out = Jest
            .parse(
                &captured(
                    fixture("coverage-threshold.json"),
                    fixture("coverage-threshold.stderr.txt"),
                    false,
                ),
                &Jest.prepare(vec!["jest".into()]),
            )
            .unwrap();
        assert!(out.passthrough_stderr.is_some());
        let r = report_of(out);
        assert_eq!(r.failed, 1);
        assert_eq!(r.failures[0].id, RUN_FAILED_ID);
        assert!(
            r.failures[0].msg.starts_with("Jest: Coverage for lines"),
            "{}",
            r.failures[0].msg
        );
    }

    #[test]
    fn runtime_error_suites_are_never_undercounted() {
        let json = r#"{"numTotalTests":0,"numPassedTests":0,"numFailedTests":0,"numRuntimeErrorTestSuites":2,"startTime":0,"testResults":[]}"#;
        let r = parse_json(json).unwrap();
        assert_eq!(r.failed, 2);
        assert!(r.failures[0].msg.starts_with("2 test suite(s) failed"));
    }

    #[test]
    fn watch_modes_are_not_detected() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!Jest.detect(&a(&["jest", "--watch"])));
        assert!(!Jest.detect(&a(&["npx", "jest", "--watchAll"])));
        assert!(!Jest.detect(&a(&["jest", "--watchAll=true"])));
        assert!(Jest.detect(&a(&["jest", "--ci"])));
    }

    #[test]
    fn non_json_is_error() {
        assert!(parse_json("Tests: 1 failed").is_err());
    }
}
