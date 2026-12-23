//! `cargo test` / `cargo nextest run` adapter.
//!
//! Both are stable TEXT-parsing targets — libtest's JSON output
//! (`-Z unstable-options --format json`) is nightly-only and must never be
//! injected or relied on here.
use super::report::{trim_trace, Failure, TestReport};
use super::{basename, Adapter, AdapterReport, ParseOutcome, Prepared};
use crate::runner::Captured;
use anyhow::{Context, Result};
use regex::{Match, Regex};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

pub struct CargoTest;

impl Adapter for CargoTest {
    fn name(&self) -> &'static str {
        "cargo-test"
    }
    fn matches(&self) -> &'static str {
        "cargo test | cargo nextest run"
    }
    fn detect(&self, argv: &[String]) -> bool {
        cargo_subcommand(argv).is_some()
    }
    fn prepare(&self, argv: Vec<String>) -> Prepared {
        // Neither runner needs an injected flag: cargo test's own stdout
        // report and nextest's own stderr report are both stable text.
        Prepared {
            argv,
            artifact: None,
        }
    }
    fn parse(&self, captured: &Captured, prepared: &Prepared) -> Result<ParseOutcome> {
        // The invoked subcommand is the primary signal for which format to
        // expect — trusting stream content alone is spoofable by a test
        // that happens to print "test result:" or "Summary [" itself.
        // Content is only a tiebreak for the (should-be-unreachable, since
        // `detect` already gated on this) case where argv shape is neither.
        let kind = cargo_subcommand(&prepared.argv).unwrap_or_else(|| {
            if captured.stderr.contains("Summary [") {
                Kind::Nextest
            } else {
                Kind::Test
            }
        });
        match kind {
            Kind::Test => {
                let report = parse_cargo_test(&captured.stdout, &captured.stderr)?;
                // stdout WAS the report; stderr held `Compiling`/`Finished`
                // noise plus, sometimes, compiler diagnostics the agent
                // should still see. Anchored to a line start so a crate
                // merely named `my-error-utils` in printed test output
                // can't trip this on the bare substring.
                // cargo's own `error: test failed, to rerun …` /
                // `error: N targets failed:` trailer is on every failing run
                // and is not a diagnostic; it must not force the raw stream.
                let passthrough_stderr =
                    has_real_diagnostic(&captured.stderr).then(|| captured.stderr.clone());
                Ok(ParseOutcome {
                    report: AdapterReport::Tests(report),
                    passthrough_stdout: None,
                    passthrough_stderr,
                })
            }
            Kind::Nextest => {
                let report = parse_nextest(&captured.stderr)?;
                // stderr WAS the report; stdout is whatever the tests
                // themselves printed (nextest captures it separately from
                // its own report).
                Ok(ParseOutcome {
                    report: AdapterReport::Tests(report),
                    passthrough_stdout: (!captured.stdout.is_empty())
                        .then(|| captured.stdout.clone()),
                    passthrough_stderr: None,
                })
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Kind {
    Test,
    Nextest,
}

/// Which cargo test runner `argv` invokes, skipping an optional leading
/// `+toolchain` token (`cargo +nightly test`, `cargo +1.75.0 test`).
fn cargo_subcommand(argv: &[String]) -> Option<Kind> {
    let first = argv.first()?;
    if basename(first) != "cargo" {
        return None;
    }
    let mut rest = &argv[1..];
    if rest.first().is_some_and(|a| a.starts_with('+')) {
        rest = &rest[1..];
    }
    match (
        rest.first().map(String::as_str),
        rest.get(1).map(String::as_str),
    ) {
        (Some("test"), _) => Some(Kind::Test),
        (Some("nextest"), Some("run")) => Some(Kind::Nextest),
        _ => None,
    }
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

/// `warning:`/`error:`/`error[E...]:` at the start of a line — narrower than
/// a bare substring match, which a crate named e.g. `my-error-utils` could
/// trip via its own printed test output.
fn diag_re() -> &'static Regex {
    static DIAG: OnceLock<Regex> = OnceLock::new();
    re(&DIAG, r"(?m)^(warning|error)(\[|:)")
}

/// True when stderr carries a compiler `warning:`/`error:` line other than
/// cargo's failing-run trailer (`error: test failed, to rerun pass …`,
/// `error: N targets failed:`), which the report already conveys.
fn has_real_diagnostic(stderr: &str) -> bool {
    stderr.lines().any(|l| {
        diag_re().is_match(l)
            && !l.starts_with("error: test failed, to rerun")
            && !(l.starts_with("error: ") && l.ends_with(" targets failed:"))
    })
}

/// An optional capture group as `u64`, defaulting to 0 when absent. Unlike
/// `unwrap_or(0)` on a parse failure, a malformed present value still
/// propagates as an error rather than silently reporting zero.
fn opt_u64(m: Option<Match<'_>>) -> Result<u64> {
    Ok(match m {
        Some(m) => m.as_str().parse()?,
        None => 0,
    })
}

/// Byte offset right after `panicked at ` on the genuine
/// `thread '<name>' panicked at ...` line (Rust >=1.86-ish adds the thread
/// id: `thread '<name>' (12345) panicked at ...`). Anchoring here — rather
/// than a bare substring search for `panicked at ` — keeps a test's own
/// printed output (which may itself contain that text, or an unrelated
/// `.rs:N` reference) from being mistaken for the real panic location.
fn panic_at(block: &str) -> Option<usize> {
    static THREAD: OnceLock<Regex> = OnceLock::new();
    re(&THREAD, r"(?m)^thread '.*'(?: \(\d+\))? panicked at ")
        .find(block)
        .map(|m| m.end())
}

/// First `path.rs:line[:col]` mentioned from the panic line onward.
fn find_loc(block: &str) -> String {
    static LOC: OnceLock<Regex> = OnceLock::new();
    let Some(start) = panic_at(block) else {
        return String::new();
    };
    re(&LOC, r"\S+\.rs:\d+(?::\d+)?")
        .find(&block[start..])
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

/// Most panic-message lines kept in `msg` (an `assert_eq!` on a large
/// pretty-printed value can run long; the trace keeps the rest).
const MSG_LINES: usize = 5;

/// The panic message: the lines after `panicked at path:line:col:` (current
/// format) up to the backtrace / note / a blank line, joined with `; ` (so
/// `assert_eq!`'s `left:` / `right:` survive), or the text between quotes in
/// `panicked at 'msg', path:line` (pre-2021 format).
fn panic_msg(block: &str) -> String {
    let Some(start) = panic_at(block) else {
        return String::new();
    };
    let after = &block[start..];
    let line_end = after.find('\n').unwrap_or(after.len());
    let head = after[..line_end].trim_end();
    if head.ends_with(':') {
        let rest = after[line_end..].strip_prefix('\n').unwrap_or("");
        return rest
            .lines()
            .map(str::trim)
            .take_while(|l| {
                !l.is_empty()
                    && *l != "stack backtrace:"
                    && !l.starts_with("note: ")
                    && !l.starts_with("thread '")
            })
            .take(MSG_LINES)
            .collect::<Vec<_>>()
            .join("; ");
    }
    if let Some(quoted) = head.strip_prefix('\'') {
        if let Some(close) = quoted.find('\'') {
            return quoted[..close].trim().to_string();
        }
    }
    String::new()
}

/// Panic reports printed straight to a stream (`--nocapture` leaves them out
/// of stdout's report), by thread name and in order. libtest names each test's
/// thread after the test.
struct Panics(HashMap<String, VecDeque<String>>);

impl Panics {
    /// Panics on stderr. libtest's report never goes there, so a message may
    /// hold lines that look like one.
    fn on_stderr(stream: &str) -> Self {
        static BOUNDARY: OnceLock<Regex> = OnceLock::new();
        let boundary = re(
            &BOUNDARY,
            r"(?m)^(?:thread '|error: (?:doc)?test failed|\s+Running |\s+Doc-tests )",
        );
        Self::between(stream, boundary)
    }

    /// Panics mixed into stdout (`2>&1`), where the report follows them.
    fn on_stdout(stream: &str) -> Self {
        static BOUNDARY: OnceLock<Regex> = OnceLock::new();
        let boundary = re(
            &BOUNDARY,
            r"(?m)^(?:thread '|error: test failed|\s+Running |---- |failures:|test result:|running \d+ tests?)",
        );
        Self::between(stream, boundary)
    }

    /// Each block runs from its `thread` line to the next `boundary`.
    fn between(stream: &str, boundary: &Regex) -> Self {
        static HEAD: OnceLock<Regex> = OnceLock::new();
        let head = re(&HEAD, r"(?m)^thread '(.*)'(?: \(\d+\))? panicked at ");
        let ends: Vec<usize> = boundary.find_iter(stream).map(|b| b.start()).collect();
        let mut panics: HashMap<String, VecDeque<String>> = HashMap::new();
        for c in head.captures_iter(stream) {
            let (Some(found), Some(name)) = (c.get(0), c.get(1)) else {
                continue;
            };
            let line_end = stream[found.end()..]
                .find('\n')
                .map_or(stream.len(), |i| found.end() + i);
            let next = ends.partition_point(|&end| end < line_end);
            let end = ends.get(next).copied().unwrap_or(stream.len());
            panics
                .entry(name.as_str().to_string())
                .or_default()
                .push_back(stream[found.start()..end].trim().to_string());
        }
        Panics(panics)
    }

    fn take(&mut self, name: &str) -> Option<String> {
        self.0.get_mut(name)?.pop_front()
    }
}

/// Drop Rust backtrace frames that point into std/core/alloc/libtest (and
/// their `at /rustc/...` lines), plus the `RUST_BACKTRACE` hint notes, so a
/// 20-line trace of `core::panicking` frames doesn't crowd out the user's.
fn strip_std_frames(block: &str) -> String {
    static FRAME: OnceLock<Regex> = OnceLock::new();
    let frame_re = re(&FRAME, r"^\s*\d+: (.*)$");
    const STD_SYMBOLS: &[&str] = &[
        "std::", "core::", "alloc::", "test::", "__rustc", "<std::", "<core::", "<alloc::",
    ];
    let is_std_path = |at: &str| {
        at.starts_with("/rustc/")
            || [
                "/library/std/",
                "/library/core/",
                "/library/alloc/",
                "/library/test/",
            ]
            .iter()
            .any(|p| at.contains(p))
    };
    let lines: Vec<&str> = block.lines().collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(cap) = frame_re.captures(line) {
            let symbol = cap.get(1).map_or("", |m| m.as_str());
            let at = lines
                .get(i + 1)
                .and_then(|l| l.trim_start().strip_prefix("at "));
            let drop = match at {
                Some(path) => is_std_path(path),
                None => STD_SYMBOLS.iter().any(|p| symbol.starts_with(p)),
            };
            if !drop {
                out.push(line);
                if at.is_some() {
                    out.push(lines[i + 1]);
                }
            }
            i += if at.is_some() { 2 } else { 1 };
            continue;
        }
        let t = line.trim_start();
        let hint = t.starts_with("note: ")
            && (t.contains("RUST_BACKTRACE") || t.starts_with("note: Some details are omitted"));
        if !hint {
            out.push(line);
        }
        i += 1;
    }
    out.join("\n")
}

fn failure_from_block(id: String, block: &str) -> Failure {
    let block = strip_std_frames(block);
    Failure {
        loc: find_loc(&block),
        msg: panic_msg(&block),
        trace: trim_trace(&block),
        id,
    }
}

/// The test named by a `---- name stdout ----` line.
fn block_name(line: &str) -> Option<&str> {
    line.strip_prefix("---- ")?.strip_suffix(" stdout ----")
}

/// The failures one binary reported: a row per name in its summary, with its
/// `---- name stdout ----` block, or else the panic `panic_of` finds.
/// `--show-output` prints the same header for passing tests; their names are
/// not in the summary.
fn reported_failures(
    segment: &Segment,
    panic_of: &mut impl FnMut(&str) -> Option<String>,
) -> Vec<Failure> {
    let listed: HashSet<&str> = segment.summary.iter().copied().collect();
    let mut seen = HashSet::new();
    let body = &segment.lines[..segment.summary_at];
    let starts: Vec<(usize, &str)> = body
        .iter()
        .enumerate()
        .filter_map(|(at, line)| {
            let name = block_name(line).filter(|n| listed.contains(n))?;
            seen.insert(name).then_some((at, name))
        })
        .collect();
    let mut out: Vec<Failure> = starts
        .iter()
        .enumerate()
        .map(|(n, &(at, name))| {
            let end = starts.get(n + 1).map_or(body.len(), |next| next.0);
            let block = body[at + 1..end].join("\n");
            failure_from_block(name.to_string(), block.trim())
        })
        .collect();
    for &name in &segment.summary {
        if seen.insert(name) {
            let block = panic_of(name).unwrap_or_default();
            out.push(failure_from_block(name.to_string(), &block));
        }
    }
    out
}

fn parse_cargo_test(stdout: &str, stderr: &str) -> Result<TestReport> {
    static RESULT: OnceLock<Regex> = OnceLock::new();
    // Several `test result:` lines appear (unit / integration / doc-tests
    // each get their own binary run) — sum across all of them.
    let result_re = re(
        &RESULT,
        r"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; \d+ measured; \d+ filtered out; finished in ([0-9.]+)s",
    );
    let (mut passed, mut failed, mut ignored) = (0u64, 0u64, 0u64);
    let mut duration_s = 0.0f64;
    let mut found = false;
    for c in result_re.captures_iter(stdout) {
        found = true;
        passed += c[1].parse::<u64>()?;
        failed += c[2].parse::<u64>()?;
        ignored += c[3].parse::<u64>()?;
        duration_s += c[4].parse::<f64>()?;
    }
    if !found {
        anyhow::bail!("no 'test result:' line — not cargo test output");
    }

    let (failures, dead) = failure_rows(stdout, stderr);
    failed += dead;
    Ok(TestReport {
        runner: "cargo-test",
        total: passed + failed + ignored,
        passed,
        failed,
        skipped: ignored,
        duration_s,
        failures,
    })
}

/// Last lines of a dead test binary's own stderr kept in its trace.
const DEAD_TRACE_LINES: usize = 10;

/// One test binary cargo started, as stderr tells it.
#[derive(Default)]
struct TestRun<'a> {
    /// `--lib`, `--test crash`, `--doc`, ... when cargo says it failed.
    spec: Option<&'a str>,
    /// The status in cargo's `Caused by:` block. libtest's own exit after
    /// failing tests (101) has none.
    status: Option<&'a str>,
    /// What stderr held after the run's `Running` line.
    output: Vec<&'a str>,
}

impl<'a> TestRun<'a> {
    /// Its stderr lines, without the blank ones.
    fn said(&self) -> Vec<&'a str> {
        let said = self.output.iter().copied();
        said.filter(|l| !l.is_empty()).collect()
    }

    /// Stderr text that libtest's own panic reports do not explain.
    fn printed_its_own(&self) -> bool {
        self.output.iter().any(|l| !l.is_empty())
            && !self
                .output
                .iter()
                .any(|l| l.starts_with("thread '") && !l.starts_with("thread 'main'"))
    }
}

fn test_runs(stderr: &str) -> Vec<TestRun<'_>> {
    static RERUN: OnceLock<Regex> = OnceLock::new();
    static STATUS: OnceLock<Regex> = OnceLock::new();
    let rerun = re(
        &RERUN,
        r"^error: (?:doc)?test failed, to rerun pass `(.+)`$",
    );
    let status = re(
        &STATUS,
        r"^\s+process didn't exit successfully: .*` \((.+)\)$",
    );
    let lines: Vec<&str> = stderr.lines().map(str::trim_end).collect();
    let mut runs = Vec::new();
    let (mut start, mut running) = (0, false);
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        // cargo indents its own status words.
        let indented = t.len() < line.len();
        if indented && (t.starts_with("Running ") || t.starts_with("Doc-tests ")) {
            if running {
                runs.push(TestRun {
                    output: lines[start..i].to_vec(),
                    ..TestRun::default()
                });
            }
            (start, running) = (i + 1, true);
        } else if let Some(c) = rerun.captures(line) {
            let cause = (i + 1..lines.len())
                .find(|&j| !lines[j].is_empty())
                .filter(|&j| lines[j] == "Caused by:")
                .and_then(|j| status.captures(lines.get(j + 1)?));
            runs.push(TestRun {
                spec: c.get(1).map(|m| m.as_str()),
                status: cause.and_then(|c| c.get(1)).map(|m| m.as_str()),
                output: lines[start.min(i)..i].to_vec(),
            });
            (start, running) = (i + 1, false);
        }
    }
    if running {
        runs.push(TestRun {
            output: lines[start..].to_vec(),
            ..TestRun::default()
        });
    }
    runs
}

/// One libtest run in stdout, from `running N tests` to `test result:`.
#[derive(Default)]
struct Segment<'a> {
    /// Whether the result line says `FAILED`; `None` when the binary died
    /// before printing one.
    result: Option<bool>,
    /// What it printed, without its `running` and `test result:` lines.
    lines: Vec<&'a str>,
    /// Tests marked `FAILED` as they ran.
    failed: Vec<&'a str>,
    /// The names of the trailing `failures:` list.
    summary: Vec<&'a str>,
    /// Where in `lines` that list starts.
    summary_at: usize,
    /// The report has a `---- name stdout ----` block, which libtest writes.
    libtest: bool,
    /// Nothing ran after it.
    last: bool,
}

/// The list a report ends with: where it starts, its heading and its names.
fn trailing_list<'a>(lines: &[&'a str]) -> Option<(usize, &'a str, Vec<&'a str>)> {
    let end = lines.iter().rposition(|l| !l.trim().is_empty())? + 1;
    let at = lines[..end]
        .iter()
        .rposition(|l| !l.starts_with([' ', '\t']))?;
    matches!(lines[at], "failures:" | "successes:").then(|| {
        let names = lines[at + 1..end].iter().map(|l| l.trim()).collect();
        (at, lines[at], names)
    })
}

/// Where in a segment's report the reading is.
#[derive(Default)]
struct ReportState<'a> {
    /// Past the first `successes:` or `failures:`: test output follows, which
    /// may say anything.
    started: bool,
    in_failures: bool,
    first_block: Option<&'a str>,
}

impl<'a> ReportState<'a> {
    /// The summary of a segment ending at a `test result:` line here; `None`
    /// when the line is only part of a test's output. A test can print a
    /// whole report, but not one that lists the test whose block it is in.
    fn summary(&self, lines: &[&'a str]) -> Option<(usize, Vec<&'a str>)> {
        if !self.started {
            return Some((lines.len(), Vec::new()));
        }
        match trailing_list(lines)? {
            (at, "failures:", names)
                if self.first_block.is_none_or(|first| names.contains(&first)) =>
            {
                Some((at, names))
            }
            (_, "successes:", _) if !self.in_failures => Some((lines.len(), Vec::new())),
            _ => None,
        }
    }

    fn read(&mut self, line: &'a str, segment: &mut Segment<'a>, failed_line: &Regex) {
        if line == "failures:" {
            (self.started, self.in_failures) = (true, true);
        } else if line == "successes:" {
            *self = ReportState {
                started: true,
                ..ReportState::default()
            };
        } else if self.started {
            let block = block_name(line);
            segment.libtest |= block.is_some();
            if self.in_failures {
                self.first_block = self.first_block.or(block);
            }
        } else if let Some(name) = failed_line.captures(line).and_then(|c| c.get(1)) {
            segment.failed.push(name.as_str());
        }
        segment.lines.push(line);
    }
}

/// The segments of `stdout`, and the lines outside all of them.
fn segments(stdout: &str) -> (Vec<Segment<'_>>, Vec<&str>) {
    static HEADER: OnceLock<Regex> = OnceLock::new();
    static FAILED_LINE: OnceLock<Regex> = OnceLock::new();
    // A binary that died mid-line has the next one's header glued to it.
    let header = re(&HEADER, r"^(?:test .+ \.\.\. )?running \d+ tests?$");
    let failed_line = re(&FAILED_LINE, r"^test (.+?) \.\.\. FAILED$");
    let (mut out, mut stray) = (Vec::new(), Vec::new());
    let mut open = Segment::default();
    // Whether `open` began with a `running N tests` line.
    let mut headed = false;
    let mut report = ReportState::default();
    for line in stdout.lines() {
        if !report.started && header.is_match(line) {
            let unfinished = std::mem::take(&mut open);
            if headed {
                out.push(unfinished);
            } else {
                stray.extend(unfinished.lines);
            }
            headed = true;
        } else if let Some((summary_at, summary)) = line
            .starts_with("test result: ")
            .then(|| report.summary(&open.lines))
            .flatten()
        {
            let mut segment = std::mem::take(&mut open);
            segment.result = Some(line.starts_with("test result: FAILED"));
            (segment.summary_at, segment.summary) = (summary_at, summary);
            out.push(segment);
            (headed, report) = (false, ReportState::default());
        } else {
            report.read(line, &mut open, failed_line);
        }
    }
    if headed {
        open.summary_at = open.lines.len();
        out.push(open);
    } else {
        stray.extend(open.lines);
    }
    if let Some(segment) = out.last_mut() {
        segment.last = true;
    }
    (out, stray)
}

/// A status that means the binary crashed, not that it chose to exit.
fn is_crash(status: &str) -> bool {
    status.starts_with("signal") || status.contains("0x")
}

/// Score of giving `run` this segment, `None` when it cannot have printed it.
/// Any pairing outweighs the hints that break ties.
fn pair_score(run: &TestRun, segment: &Segment) -> Option<u64> {
    const PAIR: u64 = 1_000;
    let hint = match (run.spec, run.status, segment.result) {
        (None, _, Some(false)) => false,
        (Some(_), None, Some(true)) => !run.printed_its_own(),
        // libtest exits 101 after its result, which cargo gives no cause for.
        (Some(_), Some(status), Some(true)) if segment.libtest && !is_crash(status) => return None,
        (Some(_), Some(status), result) => result.is_none() && is_crash(status),
        _ => return None,
    };
    // cargo runs doc tests after everything else, so this outweighs the hints.
    let doc_last = segment.last && run.spec.is_some_and(|s| s.ends_with("--doc"));
    Some(PAIR + u64::from(hint) + 4 * u64::from(doc_last))
}

/// Score of `run` having printed no segment at all.
fn lone_score(run: &TestRun) -> u64 {
    u64::from(run.spec.is_some() && run.status.is_none() && run.printed_its_own())
}

/// What a run may have printed, over all the best ways of matching runs to
/// segments.
#[derive(Default, Clone)]
struct Printed {
    nothing: bool,
    failed_result: bool,
    other_segment: bool,
}

struct Alignment {
    runs: Vec<Printed>,
    /// The run owning each segment in one best matching.
    owner: Vec<Option<usize>>,
    /// Whether each run has no segment in that matching.
    lone: Vec<bool>,
}

/// Runs and segments come in the same order, but a `harness = false` binary
/// may print no segment, so they are aligned rather than zipped.
fn align(runs: &[TestRun], segments: &[Segment]) -> Alignment {
    let (n, m) = (runs.len(), segments.len());
    // `rest[i][j]`: best score of runs[i..] against segments[j..];
    // `done[i][j]`: of runs[..i] against segments[..j].
    let mut rest = vec![vec![0u64; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..=m).rev() {
            let mut best = lone_score(&runs[i]) + rest[i + 1][j];
            if j < m {
                best = best.max(rest[i][j + 1]);
                if let Some(score) = pair_score(&runs[i], &segments[j]) {
                    best = best.max(score + rest[i + 1][j + 1]);
                }
            }
            rest[i][j] = best;
        }
    }
    let mut done = vec![vec![0u64; m + 1]; n + 1];
    for i in 1..=n {
        for j in 0..=m {
            let mut best = done[i - 1][j] + lone_score(&runs[i - 1]);
            if j > 0 {
                best = best.max(done[i][j - 1]);
                if let Some(score) = pair_score(&runs[i - 1], &segments[j - 1]) {
                    best = best.max(score + done[i - 1][j - 1]);
                }
            }
            done[i][j] = best;
        }
    }
    let mut printed = vec![Printed::default(); n];
    for (i, run) in runs.iter().enumerate() {
        for j in 0..=m {
            printed[i].nothing |= done[i][j] + lone_score(run) + rest[i + 1][j] == rest[0][0];
            let Some(segment) = segments.get(j) else {
                continue;
            };
            let Some(score) = pair_score(run, segment) else {
                continue;
            };
            if done[i][j] + score + rest[i + 1][j + 1] == rest[0][0] {
                match segment.result {
                    Some(true) => printed[i].failed_result = true,
                    _ => printed[i].other_segment = true,
                }
            }
        }
    }
    let mut owner = vec![None; m];
    let mut lone = vec![true; n];
    let (mut i, mut j) = (0, 0);
    while i < n {
        let pair = segments.get(j).and_then(|s| pair_score(&runs[i], s));
        if pair.is_some_and(|score| score + rest[i + 1][j + 1] == rest[i][j]) {
            (owner[j], lone[i]) = (Some(i), false);
            (i, j) = (i + 1, j + 1);
        } else if lone_score(&runs[i]) + rest[i + 1][j] == rest[i][j] {
            i += 1;
        } else {
            j += 1;
        }
    }
    Alignment {
        runs: printed,
        owner,
        lone,
    }
}

/// The line of a dead binary's output that says why. A panic of a test in
/// `failed` only failed that test.
fn death_reason<'a>(output: &[&'a str], failed: &HashSet<&str>) -> Option<&'a str> {
    const MARKERS: &[&str] = &[
        "overflowed its stack",
        "fatal runtime error",
        "panicked at ",
    ];
    let of_failed_test = |line: &str| {
        line.strip_prefix("thread '")
            .and_then(|rest| rest.rsplit_once("' "))
            .is_some_and(|(name, _)| failed.contains(name))
    };
    output
        .iter()
        .copied()
        .find(|l| MARKERS.iter().any(|m| l.contains(m)) && !of_failed_test(l))
}

/// The name libtest gives a test, from its `test <name> ... FAILED` line.
fn test_name(line: &str) -> &str {
    [" - should panic", " - compile fail", " - compile"]
        .iter()
        .find_map(|suffix| line.strip_suffix(suffix))
        .unwrap_or(line)
}

/// The last `DEAD_TRACE_LINES` of `lines`, with a marker for the rest.
fn tail<S: AsRef<str>>(lines: &[S]) -> Vec<String> {
    let skip = lines.len().saturating_sub(DEAD_TRACE_LINES);
    let mut out = Vec::new();
    if skip > 0 {
        out.push(format!("\u{2026} +{skip} lines omitted (see raw_log)"));
    }
    out.extend(lines[skip..].iter().map(|l| l.as_ref().to_string()));
    out
}

fn unexplained(id: String, msg: String, trace: Vec<String>) -> Failure {
    Failure {
        id,
        loc: String::new(),
        msg,
        trace,
    }
}

fn target_failure(spec: &str, output: &[&str], why: String, failed: &HashSet<&str>) -> Failure {
    let mut msg = why;
    if let Some(reason) = death_reason(output, failed) {
        msg.push_str("; ");
        msg.push_str(reason);
    }
    unexplained(spec.to_string(), msg, tail(output))
}

/// Failed targets whose stdout shows no result of their own. One that must
/// have printed a `FAILED` result is already counted by it.
fn unreported_targets(
    runs: &[TestRun],
    segments: &[Segment],
    alignment: &Alignment,
    loose: &[&str],
) -> Vec<Failure> {
    let mut out = Vec::new();
    // Silent targets that may or may not be the one without a result.
    let mut unsure: Vec<usize> = Vec::new();
    for (i, run) in runs.iter().enumerate() {
        let Some(spec) = run.spec else {
            continue;
        };
        let printed = &alignment.runs[i];
        match run.status {
            Some(status) if printed.nothing || printed.other_segment => {
                let why = if is_crash(status) {
                    "test binary died:"
                } else {
                    "test target exited with"
                };
                // Tests its segment marked `FAILED` before it ended.
                let failed: HashSet<&str> = segments
                    .iter()
                    .zip(&alignment.owner)
                    .filter(|(_, owner)| **owner == Some(i))
                    .flat_map(|(segment, _)| segment.failed.iter().map(|l| test_name(l)))
                    .collect();
                let why = format!("{why} {status}");
                out.push(target_failure(spec, &run.said(), why, &failed));
            }
            None if printed.nothing && printed.failed_result => unsure.push(i),
            None if printed.nothing => {
                let why = "test target failed with no result".to_string();
                let mut failure = target_failure(spec, &run.said(), why, &HashSet::new());
                let printed: Vec<String> = loose.iter().map(|l| format!("stdout: {l}")).collect();
                failure.trace.extend(tail(&printed));
                out.push(failure);
            }
            _ => {}
        }
    }
    let lone = unsure.iter().filter(|&&i| alignment.lone[i]).count();
    if lone > 0 {
        let specs: Vec<&str> = unsure.iter().filter_map(|&i| runs[i].spec).collect();
        let mut lines: Vec<String> = loose.iter().map(|l| format!("stdout: {l}")).collect();
        for &i in &unsure {
            let spec = runs[i].spec.unwrap_or_default();
            lines.extend(runs[i].said().iter().map(|l| format!("{spec}: {l}")));
        }
        let msg = format!(
            "a test target failed with no result, one of: {}",
            specs.join(", ")
        );
        out.extend(
            (1..=lone)
                .map(|n| unexplained(format!("(failed target {n})"), msg.clone(), tail(&lines))),
        );
    }
    out
}

/// Tests a binary marked `FAILED` before it died, so never summarised.
fn lost_tests(
    segment: &Segment,
    run: Option<&TestRun>,
    panic_of: &mut impl FnMut(&str) -> Option<String>,
) -> Vec<Failure> {
    let target = run
        .and_then(|r| r.spec)
        .map(|spec| format!(" (`{spec}`)"))
        .unwrap_or_default();
    let ended = match run.and_then(|r| r.status) {
        Some(status) if !is_crash(status) => format!("its test target exited with {status}"),
        _ => "its test binary died".to_string(),
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in &segment.failed {
        let name = test_name(line);
        if !seen.insert(name) {
            continue;
        }
        out.push(match panic_of(name) {
            Some(block) => {
                let mut failure = failure_from_block(name.to_string(), &block);
                failure.msg = format!("{}; then {ended}{target}", failure.msg);
                failure
            }
            None => unexplained(
                name.to_string(),
                format!("failed before {ended}, so its message was never printed{target}"),
                Vec::new(),
            ),
        });
    }
    out
}

/// Whether libtest wrote `line` to say how one test went.
fn is_test_line(line: &str) -> bool {
    line.starts_with("test ")
        && (line.ends_with(" ... ok")
            || line.ends_with(" ... FAILED")
            || line.contains(" ... ignored"))
}

/// Every failure row, each test binary judged by its own part of stdout and of
/// stderr, and how many of them no `test result:` line counts.
fn failure_rows(stdout: &str, stderr: &str) -> (Vec<Failure>, u64) {
    let runs = test_runs(stderr);
    let (segments, stray) = segments(stdout);
    let alignment = align(&runs, &segments);
    let (mut rows, mut lost) = (Vec::new(), Vec::new());
    // For a segment no run could be tied to: all of stderr, taken in order.
    let mut unowned: Option<Panics> = None;
    for (segment, owner) in segments.iter().zip(&alignment.owner) {
        let run = owner.map(|i| &runs[i]);
        let (mut on_stderr, mut on_stdout) = (None, None);
        let mut panic_of = |name: &str| {
            let printed = match run {
                Some(run) => {
                    on_stderr.get_or_insert_with(|| Panics::on_stderr(&run.output.join("\n")))
                }
                None => unowned.get_or_insert_with(|| Panics::on_stderr(stderr)),
            };
            printed.take(name).or_else(|| {
                on_stdout
                    .get_or_insert_with(|| Panics::on_stdout(&segment.lines.join("\n")))
                    .take(name)
            })
        };
        if segment.result.is_none() {
            lost.extend(lost_tests(segment, run, &mut panic_of));
            continue;
        }
        let mut reported = reported_failures(segment, &mut panic_of);
        // No block and no panic by name (a doctest panics on `main`): show
        // what the binary wrote to stderr.
        if let Some(run) = run {
            // Labelled: the lines are the binary's, maybe not this test's.
            let spec = run.spec.map(|s| format!("{s}: ")).unwrap_or_default();
            let said: Vec<String> = run.said().iter().map(|l| format!("{spec}{l}")).collect();
            let said = tail(&said);
            for failure in reported.iter_mut().filter(|f| f.trace.is_empty()) {
                failure.trace.clone_from(&said);
            }
        }
        rows.append(&mut reported);
    }
    if runs.iter().all(|r| r.spec.is_none()) {
        return (rows, 0);
    }
    // Output outside every report: `harness = false` text ends up here.
    let unfinished = segments.iter().filter(|s| s.result.is_none());
    let loose: Vec<&str> = stray
        .into_iter()
        .chain(unfinished.flat_map(|s| s.lines.iter().copied()))
        .filter(|l| !l.trim().is_empty() && !is_test_line(l))
        .collect();
    let mut dead = unreported_targets(&runs, &segments, &alignment, &loose);
    dead.extend(lost);
    let count = dead.len() as u64;
    rows.extend(dead);
    (rows, count)
}

/// `--- STDOUT: <name> ---` / `--- STDERR: <name> ---` blocks, merged per
/// test name (a failing test can produce both).
fn nextest_blocks(stderr: &str) -> HashMap<String, String> {
    static HEADER: OnceLock<Regex> = OnceLock::new();
    let header_re = re(&HEADER, r"(?m)^--- (?:STDOUT|STDERR): (.+) ---$");
    let caps: Vec<_> = header_re.captures_iter(stderr).collect();
    let mut blocks: HashMap<String, String> = HashMap::new();
    for (i, cap) in caps.iter().enumerate() {
        let name = cap[1].trim().to_string();
        let content_start = cap.get(0).unwrap().end();
        let content_end = caps
            .get(i + 1)
            .map(|c| c.get(0).unwrap().start())
            .unwrap_or(stderr.len());
        let content = stderr[content_start..content_end].trim();
        if content.is_empty() {
            continue;
        }
        let entry = blocks.entry(name).or_default();
        if !entry.is_empty() {
            entry.push('\n');
        }
        entry.push_str(content);
    }
    blocks
}

fn parse_nextest(stderr: &str) -> Result<TestReport> {
    static SUMMARY: OnceLock<Regex> = OnceLock::new();
    // nextest omits the `failed`/`skipped` segments entirely on some runs,
    // adds a `(N slow|leaky|flaky)` annotation after `passed`, and can add
    // `exec failed` / `timed out` segments alongside `failed` — every
    // segment after `passed` is optional, and all three failure-shaped
    // counts fold into `failed`.
    let summary_re = re(
        &SUMMARY,
        r"Summary \[\s*([0-9.]+)s\]\s*\d+ tests? run: (\d+) passed(?: \([^)]*\))?(?:, (\d+) failed)?(?:, (\d+) exec failed)?(?:, (\d+) timed out)?(?:, (\d+) skipped)?",
    );
    let caps = summary_re
        .captures(stderr)
        .context("no 'Summary [' line — not nextest output")?;
    let duration_s: f64 = caps[1].parse()?;
    let passed: u64 = caps[2].parse()?;
    let failed = opt_u64(caps.get(3))? + opt_u64(caps.get(4))? + opt_u64(caps.get(5))?;
    let skipped: u64 = opt_u64(caps.get(6))?;

    static FAIL_LINE: OnceLock<Regex> = OnceLock::new();
    // ABORT / SIGSEGV / SIGABRT / TIMEOUT are terminal statuses that also
    // fold into the summary's `failed` total — give them Failure entries
    // too, not just the plain `FAIL` status.
    let fail_re = re(
        &FAIL_LINE,
        r"(?m)^\s*(?:FAIL|ABORT|SIGSEGV|SIGABRT|TIMEOUT)\s*\[\s*[0-9.]+s\]\s*(\S+ \S+)\s*$",
    );
    let blocks = nextest_blocks(stderr);
    let failures = fail_re
        .captures_iter(stderr)
        .map(|c| {
            let id = c[1].trim().to_string();
            let block = blocks.get(&id).cloned().unwrap_or_default();
            failure_from_block(id, &block)
        })
        .collect();

    Ok(TestReport {
        runner: "cargo-nextest",
        total: passed + failed + skipped,
        passed,
        failed,
        skipped,
        duration_s,
        failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn captured(stdout: &str, stderr: &str, code: i32) -> Captured {
        Captured {
            stdout: stdout.into(),
            stderr: stderr.into(),
            status: std::process::ExitStatus::from_raw(code << 8),
        }
    }

    const ALL_PASS: &str = "\
running 2 tests
test tests::a ... ok
test tests::b ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 1 test
test tests::integration_a ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s

   Doc-tests my_crate

running 1 test
test src/lib.rs - module::fn (line 12) ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s
";

    // Two binaries, each with its own failure — regression fixture for the
    // block-boundary bug (an earlier binary's block must not swallow its
    // own summary and the next binary's `running N tests` banner).
    const TWO_BINARIES_BOTH_FAILING: &str = "\
running 2 tests
test tests::a_ok ... ok
test tests::a_fail ... FAILED

failures:

---- tests::a_fail stdout ----
thread 'tests::a_fail' panicked at src/a.rs:5:9:
first crate failed here

failures:
    tests::a_fail

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 2 tests
test tests::b_ok ... ok
test tests::b_fail ... FAILED

failures:

---- tests::b_fail stdout ----
thread 'tests::b_fail' panicked at src/b.rs:9:5:
second crate failed here

failures:
    tests::b_fail

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";

    // `-- --show-output` prints a `successes:` block with the same
    // `---- name stdout ----` header shape for a PASSING test.
    const SHOW_OUTPUT_WITH_PASS_AND_FAIL: &str = "\
running 2 tests
test tests::t_pass ... ok
test tests::t_fail ... FAILED

successes:

---- tests::t_pass stdout ----
ordinary printed output, not a failure

successes:
    tests::t_pass

failures:

---- tests::t_fail stdout ----
thread 'tests::t_fail' panicked at src/lib.rs:7:1:
boom

failures:
    tests::t_fail

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";

    const WITH_FAILURE: &str = "\
running 3 tests
test tests::t_ok ... ok
test tests::t_fail ... FAILED
test tests::t_skip ... ignored, flaky

failures:

---- tests::t_fail stdout ----
thread 'tests::t_fail' panicked at src/lib.rs:42:9:
assertion `left == right` failed
  left: 2
 right: 3
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

failures:
    tests::t_fail

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s
";

    const NEXTEST_MIXED: &str = "\
        PASS [   0.012s] my-crate tests::a
        FAIL [   0.030s] my-crate tests::b
        SKIP [   0.000s] my-crate tests::c
        PASS [   0.500s] my-crate tests::slow (SLOW)
--- STDOUT: my-crate tests::b ---
thread 'tests::b' panicked at src/lib.rs:10:5:
assertion failed: false
--- STDERR: my-crate tests::b ---
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
     Summary [   0.542s] 4 tests run: 2 passed, 1 failed, 1 skipped
";

    // No `failed`/`skipped` segments at all on an all-green run.
    const NEXTEST_ALL_PASS: &str = "\
        PASS [   0.012s] my-crate tests::a
        PASS [   0.013s] my-crate tests::b
        PASS [   0.014s] my-crate tests::c
     Summary [   0.031s] 3 tests run: 3 passed, 0 skipped
";

    const COMPILE_ERROR: &str = "\
error[E0433]: failed to resolve: use of undeclared crate or module `foo`
 --> src/lib.rs:1:5
  |
1 | use foo::bar;
  |     ^^^ use of undeclared crate or module `foo`

error: could not compile `my_crate` (lib test) due to 1 previous error
";

    #[test]
    fn detects_cargo_test_and_nextest_run() {
        assert!(CargoTest.detect(&argv(&["cargo", "test"])));
        assert!(CargoTest.detect(&argv(&["cargo", "nextest", "run"])));
        assert!(CargoTest.detect(&argv(&["/usr/bin/cargo", "test", "--workspace"])));
        assert!(!CargoTest.detect(&argv(&["cargo", "build"])));
        assert!(!CargoTest.detect(&argv(&["cargo", "nextest", "list"])));
        assert!(!CargoTest.detect(&argv(&["go", "test"])));
    }

    #[test]
    fn detects_through_a_toolchain_override() {
        assert!(CargoTest.detect(&argv(&["cargo", "+nightly", "test"])));
        assert!(CargoTest.detect(&argv(&["cargo", "+1.75.0", "nextest", "run"])));
        assert!(!CargoTest.detect(&argv(&["cargo", "+nightly", "build"])));
    }

    #[test]
    fn prepare_leaves_argv_untouched() {
        let p = CargoTest.prepare(argv(&["cargo", "test", "--workspace", "--", "--nocapture"]));
        assert_eq!(
            p.argv,
            argv(&["cargo", "test", "--workspace", "--", "--nocapture"])
        );
        assert!(p.artifact.is_none());
    }

    #[test]
    fn parse_all_pass_sums_across_binaries() {
        let captured = captured(ALL_PASS, "", 0);
        let out = CargoTest
            .parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])))
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        assert_eq!(r.runner, "cargo-test");
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (4, 4, 0, 0));
        assert!((r.duration_s - 0.08).abs() < 1e-9);
        assert!(out.passthrough_stdout.is_none());
        assert!(out.passthrough_stderr.is_none());
    }

    #[test]
    fn parse_failing_fixture_captures_id_loc_msg_trace() {
        let captured = captured(WITH_FAILURE, "", 101);
        let out = CargoTest
            .parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])))
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (3, 1, 1, 1));
        assert_eq!(r.failures.len(), 1);
        let f = &r.failures[0];
        assert_eq!(f.id, "tests::t_fail");
        assert_eq!(f.loc, "src/lib.rs:42:9");
        assert!(f.msg.contains("assertion"), "got: {}", f.msg);
        assert!(
            !f.trace
                .iter()
                .any(|l| l.contains("---- tests::t_fail stdout ----")),
            "{:?}",
            f.trace
        );
    }

    #[test]
    fn ignored_counts_as_skipped() {
        let captured = captured(WITH_FAILURE, "", 101);
        let out = CargoTest
            .parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])))
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        assert_eq!(r.skipped, 1);
    }

    #[test]
    fn each_binarys_failure_block_stays_bounded_to_its_own_binary() {
        let captured = captured(TWO_BINARIES_BOTH_FAILING, "", 101);
        let out = CargoTest
            .parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])))
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        assert_eq!((r.total, r.passed, r.failed), (4, 2, 2));
        assert_eq!(r.failures.len(), 2);
        assert_eq!(r.failures[0].id, "tests::a_fail");
        assert_eq!(r.failures[0].loc, "src/a.rs:5:9");
        assert!(r.failures[0]
            .trace
            .iter()
            .any(|l| l.contains("first crate")));
        assert!(!r.failures[0]
            .trace
            .iter()
            .any(|l| l.contains("second crate") || l.contains("running 2 tests")));
        assert_eq!(r.failures[1].id, "tests::b_fail");
        assert_eq!(r.failures[1].loc, "src/b.rs:9:5");
    }

    #[test]
    fn show_output_successes_block_is_not_a_failure() {
        let captured = captured(SHOW_OUTPUT_WITH_PASS_AND_FAIL, "", 101);
        let out = CargoTest
            .parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])))
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        assert_eq!(r.failures.len(), 1);
        assert_eq!(r.failures[0].id, "tests::t_fail");
    }

    #[test]
    fn stderr_with_warning_passes_through_stderr_with_warning() {
        let captured = captured(ALL_PASS, "warning: unused import: `foo`\n", 0);
        let out = CargoTest
            .parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])))
            .unwrap();
        assert!(out.passthrough_stderr.unwrap().contains("warning"));
    }

    #[test]
    fn cargo_failing_run_trailer_is_not_passed_through() {
        let stderr = "   Compiling p v0.1.0\n    Finished `test` profile\n     Running unittests src/lib.rs\nerror: test failed, to rerun pass `--lib`\n";
        assert!(!has_real_diagnostic(stderr));
        assert!(!has_real_diagnostic(
            "error: 2 targets failed:\n    `--lib`\n"
        ));
        assert!(has_real_diagnostic("warning: unused variable: `x`\n"));
        assert!(has_real_diagnostic("error[E0308]: mismatched types\n"));
    }

    #[test]
    fn stderr_mentioning_error_word_mid_line_is_not_passed_through() {
        // A crate/test named with "error" in it must not spoof the anchor.
        let captured = captured(ALL_PASS, "   Compiling my-error-utils v0.1.0\n", 0);
        let out = CargoTest
            .parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])))
            .unwrap();
        assert!(out.passthrough_stderr.is_none());
    }

    #[test]
    fn parses_nextest_fixture() {
        let captured = captured("", NEXTEST_MIXED, 1);
        let out = CargoTest
            .parse(
                &captured,
                &CargoTest.prepare(argv(&["cargo", "nextest", "run"])),
            )
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        assert_eq!(r.runner, "cargo-nextest");
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (4, 2, 1, 1));
        assert_eq!(r.failures.len(), 1);
        assert_eq!(r.failures[0].id, "my-crate tests::b");
        assert_eq!(r.failures[0].loc, "src/lib.rs:10:5");
    }

    #[test]
    fn parses_nextest_all_pass_fixture_with_no_failed_segment() {
        let captured = captured("some test printed this", NEXTEST_ALL_PASS, 0);
        let out = CargoTest
            .parse(
                &captured,
                &CargoTest.prepare(argv(&["cargo", "nextest", "run"])),
            )
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (3, 3, 0, 0));
        assert!(r.failures.is_empty());
        assert_eq!(
            out.passthrough_stdout.as_deref(),
            Some("some test printed this")
        );
        assert!(out.passthrough_stderr.is_none());
    }

    // --- real cargo 1.97 fixtures ---

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/cargo-test/{}",
            env!("CARGO_MANIFEST_DIR"),
            name
        ))
        .unwrap()
    }

    fn parse_test(stdout: &str, stderr: &str) -> TestReport {
        let captured = captured(stdout, stderr, 101);
        let out = CargoTest
            .parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])))
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        r
    }

    fn failure<'a>(r: &'a TestReport, id: &str) -> &'a Failure {
        r.failures
            .iter()
            .find(|f| f.id == id)
            .unwrap_or_else(|| panic!("no failure {id}: {:?}", r.failures))
    }

    #[test]
    fn thread_id_panic_line_populates_loc_and_msg() {
        let r = parse_test(&fixture("plain.stdout"), "");
        let f = failure(&r, "tests::bad_eq");
        assert_eq!(f.loc, "src/lib.rs:17:9");
        assert_eq!(
            f.msg,
            "assertion `left == right` failed: custom ctx; left: 2; right: 3"
        );
        let f = failure(&r, "tests::bad_unwrap");
        assert_eq!(f.loc, "src/lib.rs:23:11");
        assert_eq!(f.msg, "value must be present");
    }

    #[test]
    fn backtrace_keeps_user_frames_and_drops_std_core_frames() {
        let r = parse_test(&fixture("backtrace.stdout"), "");
        let f = failure(&r, "tests::bad_eq");
        assert_eq!(f.loc, "src/lib.rs:17:9");
        assert!(f.msg.starts_with("assertion `left == right` failed"));
        let joined = f.trace.join("\n");
        assert!(joined.contains("fx::tests::bad_eq"), "{joined}");
        assert!(joined.contains("at ./src/lib.rs:17:9"), "{joined}");
        assert!(!joined.contains("/rustc/"), "{joined}");
        assert!(!joined.contains("core::panicking"), "{joined}");
        assert!(!joined.contains("__rustc"), "{joined}");
    }

    #[test]
    fn old_panic_format_without_thread_id_still_parses() {
        let r = parse_test(WITH_FAILURE, "");
        assert_eq!(r.failures[0].loc, "src/lib.rs:42:9");
        assert_eq!(
            r.failures[0].msg,
            "assertion `left == right` failed; left: 2; right: 3"
        );
    }

    #[test]
    fn nocapture_failures_get_entries_with_panic_text_from_stderr() {
        let r = parse_test(&fixture("nocapture.stdout"), &fixture("nocapture.stderr"));
        assert_eq!(r.failed, 2);
        assert_eq!(r.failures.len(), 2, "{:?}", r.failures);
        let f = failure(&r, "tests::bad_eq");
        assert_eq!(f.loc, "src/lib.rs:17:9");
        assert!(f.msg.contains("custom ctx"), "{}", f.msg);
        let f = failure(&r, "tests::bad_unwrap");
        assert_eq!(f.loc, "src/lib.rs:23:11");
        assert_eq!(f.msg, "value must be present");
        assert!(!f.trace.join("\n").contains("bad_eq"), "{:?}", f.trace);
    }

    #[test]
    fn nocapture_failure_without_any_panic_text_still_listed() {
        const NOCAPTURE_NO_PANIC: &str = "\
running 1 test
test tests::t_fail ... FAILED

failures:

failures:
    tests::t_fail

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
        let r = parse_test(NOCAPTURE_NO_PANIC, "");
        assert_eq!(r.failures.len(), 1);
        assert_eq!(r.failures[0].id, "tests::t_fail");
    }

    #[test]
    fn a_crashed_binary_beside_ordinary_failures_is_listed() {
        // `cargo test --no-fail-fast`: the lib fails, `--test crash` aborts,
        // `--test exits` calls exit(3).
        let r = parse_test(
            &fixture("crashed-binary.stdout"),
            &fixture("crashed-binary.stderr"),
        );
        assert_eq!((r.total, r.passed, r.failed), (5, 2, 3));
        assert_eq!(r.failures.len(), 3, "{:?}", r.failures);
        let f = failure(&r, "--test crash");
        assert!(f.msg.contains("signal: 6, SIGABRT"), "{}", f.msg);
        let f = failure(&r, "--test exits");
        assert!(f.msg.contains("exit status: 3"), "{}", f.msg);
    }

    const PASSED_ONE: &str = "\
running 1 test
test tests::ok ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";

    #[test]
    fn a_crash_keeps_its_own_output_and_the_failures_seen_before_it() {
        let stdout = format!("{PASSED_ONE}\nrunning 2 tests\ntest bad ... FAILED\ntest deep ... ");
        let stderr = "     Running tests/so.rs (target/debug/deps/so-1)

thread 'deep' (1) has overflowed its stack
fatal runtime error: stack overflow, aborting
error: test failed, to rerun pass `--test so`

Caused by:
  process didn't exit successfully: `/p/so-1` (signal: 6, SIGABRT: process abort signal)
";
        let r = parse_test(&stdout, stderr);
        assert_eq!((r.total, r.passed, r.failed), (3, 1, 2));
        assert!(failure(&r, "bad")
            .msg
            .contains("before its test binary died"));
        let f = failure(&r, "--test so");
        assert!(f.msg.contains("overflowed its stack"), "{}", f.msg);
        assert!(f.trace.iter().any(|l| l.contains("stack overflow")));
    }

    #[test]
    fn a_failed_target_with_no_result_and_no_cause_is_listed() {
        // A `harness = false` target that panics: exit 101, no `Caused by`.
        let stderr = "     Running tests/own.rs (target/debug/deps/own-1)
thread 'main' panicked at tests/own.rs:2:5:
boom
error: test failed, to rerun pass `--test own`
";
        let r = parse_test(PASSED_ONE, stderr);
        assert_eq!((r.total, r.failed), (2, 1));
        let f = failure(&r, "--test own");
        assert!(f.msg.contains("tests/own.rs:2:5"), "{}", f.msg);
    }

    /// Real `cargo test --no-fail-fast` of seven targets: the lib (with two
    /// failing `should_panic` tests), `alpha` and `zfail` fail normally, `c`
    /// aborts, `own` (`harness = false`) exits 101 printing no result, and
    /// `printer` (`harness = false`) prints a `FAILED` result and exits 1.
    fn mixed_targets() -> TestReport {
        parse_test(
            &fixture("mixed-targets.stdout"),
            &fixture("mixed-targets.stderr"),
        )
    }

    fn ids(r: &TestReport) -> Vec<&str> {
        r.failures.iter().map(|f| f.id.as_str()).collect()
    }

    #[test]
    fn should_panic_failures_are_listed_once() {
        let r = mixed_targets();
        let all = ids(&r);
        assert!(
            !all.iter().any(|i| i.contains(" - should panic")),
            "{all:?}"
        );
        assert!(failure(&r, "tests::sp").msg.contains("SPWRONG"));
    }

    #[test]
    fn a_silent_target_is_named_with_its_own_output() {
        let r = mixed_targets();
        let f = failure(&r, "--test own");
        assert!(f.trace.iter().any(|l| l == "OWNFAIL reason"), "{f:?}");
        assert!(!ids(&r).iter().any(|i| i.starts_with("(failed target")));
    }

    #[test]
    fn a_harness_that_printed_its_result_gets_no_second_row() {
        let r = mixed_targets();
        assert!(!ids(&r).contains(&"--test printer"), "{:?}", ids(&r));
        assert_eq!(r.failed, 9, "{:?}", ids(&r));
        assert_eq!(r.failures.len(), 9, "{:?}", ids(&r));
    }

    #[test]
    fn a_dead_binary_keeps_a_failure_named_like_an_earlier_one() {
        let r = mixed_targets();
        let bad: Vec<&Failure> = r.failures.iter().filter(|f| f.id == "bad").collect();
        assert_eq!(bad.len(), 2, "{:?}", ids(&r));
        assert!(bad.iter().any(|f| f.msg.contains("ALPHABAD")));
        assert!(bad.iter().any(|f| f.msg.contains("`--test c`")), "{bad:?}");
    }

    #[test]
    fn an_ordinary_non_zero_exit_is_not_called_died() {
        let r = parse_test(
            &fixture("crashed-binary.stdout"),
            &fixture("crashed-binary.stderr"),
        );
        let f = failure(&r, "--test exits");
        assert!(!f.msg.contains("died"), "{}", f.msg);
        assert!(f.msg.contains("exit status: 3"), "{}", f.msg);
    }

    #[test]
    fn a_silent_target_that_cannot_be_told_apart_names_only_the_candidates() {
        // `own` printed to stdout only, so nothing says whether it or `b` is
        // the target without a result; `a` ran first and passed.
        let stdout = format!(
            "{PASSED_ONE}\nOWNOUT reason\nrunning 1 test\ntest t ... FAILED\n\nfailures:\n    t\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
        );
        let stderr = "     Running tests/a.rs (target/debug/deps/a-1)
     Running tests/own.rs (target/debug/deps/own-1)
error: test failed, to rerun pass `--test own`
     Running tests/b.rs (target/debug/deps/b-1)
error: test failed, to rerun pass `--test b`
";
        let r = parse_test(&stdout, stderr);
        assert_eq!((r.failed, r.failures.len()), (2, 2), "{:?}", ids(&r));
        let f = failure(&r, "(failed target 1)");
        assert!(f.msg.contains("--test own, --test b"), "{}", f.msg);
        assert!(f.trace.iter().any(|l| l.contains("OWNOUT reason")), "{f:?}");
    }

    #[test]
    fn a_test_lost_to_an_ordinary_exit_is_not_blamed_on_a_death() {
        let stdout = format!("{PASSED_ONE}\nrunning 2 tests\ntest t ... FAILED\ntest u ... ");
        let stderr = "     Running tests/a.rs (target/debug/deps/a-1)
     Running tests/b.rs (target/debug/deps/b-1)
error: test failed, to rerun pass `--test b`

Caused by:
  process didn't exit successfully: `/t/b-1` (exit status: 3)
";
        let r = parse_test(&stdout, stderr);
        let f = failure(&r, "t");
        assert!(!f.msg.contains("died"), "{}", f.msg);
        assert!(f.msg.contains("exit status: 3"), "{}", f.msg);
    }

    #[test]
    fn a_noisy_libtest_target_keeps_its_result_beside_a_harness_that_exits() {
        let stdout = "running 1 test\ntest t ... FAILED\n\nfailures:\n\n---- t stdout ----\nboom\n\nfailures:\n    t\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        let stderr = "     Running tests/a.rs (target/debug/deps/a-1)
printed past the capture
error: test failed, to rerun pass `--test a`
     Running tests/h.rs (target/debug/deps/h-1)
2 checks failed
error: test failed, to rerun pass `--test h`

Caused by:
  process didn't exit successfully: `/t/h-1` (exit status: 1)
";
        let r = parse_test(stdout, stderr);
        assert_eq!(ids(&r), ["t", "--test h"]);
    }

    /// One binary's report of failing tests, as libtest prints it.
    fn failing_segment(tests: &[(&str, &str)]) -> String {
        let n = tests.len();
        let mut out = format!("\nrunning {n} tests\n");
        for (name, _) in tests {
            out.push_str(&format!("test {name} ... FAILED\n"));
        }
        out.push_str("\nfailures:\n\n");
        for (name, text) in tests.iter().filter(|(_, text)| !text.is_empty()) {
            out.push_str(&format!("---- {name} stdout ----\n{text}\n\n"));
        }
        out.push_str("\nfailures:\n");
        for (name, _) in tests {
            out.push_str(&format!("    {name}\n"));
        }
        out.push_str(&format!(
            "\ntest result: FAILED. 0 passed; {n} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
        ));
        out
    }

    const CRASHED: &str = "\nCaused by:\n  process didn't exit successfully: `/t/crash` (signal: 6, SIGABRT: process abort signal)\n";

    #[test]
    fn a_silent_target_after_a_crashed_one_keeps_its_output() {
        let stdout = format!(
            "{PASSED_ONE}\nrunning 1 test\ntest boom ... OWNFAIL reason\n{}",
            failing_segment(&[("src/lib.rs - f (line 3)", "DOCFAIL")])
        );
        let stderr = format!(
            "     Running tests/a.rs (target/debug/deps/a-1)
     Running tests/crash.rs (target/debug/deps/crash-1)
error: test failed, to rerun pass `--test crash`
{CRASHED}     Running tests/own.rs (target/debug/deps/own-1)
error: test failed, to rerun pass `--test own`
   Doc-tests demo
error: doctest failed, to rerun pass `--doc`
"
        );
        let r = parse_test(&stdout, &stderr);
        assert_eq!(
            ids(&r),
            ["src/lib.rs - f (line 3)", "--test crash", "--test own"]
        );
        let own = failure(&r, "--test own");
        assert!(
            own.trace.iter().any(|l| l.contains("OWNFAIL reason")),
            "{own:?}"
        );
    }

    #[test]
    fn nocapture_doc_tests_keep_their_result_and_their_output() {
        // Real layout: the doctest's panic is on stderr, under `thread 'main'`.
        let stdout = format!(
            "{PASSED_ONE}\nOWNFAIL reason\n{}",
            failing_segment(&[("src/lib.rs - f (line 1)", "")])
        );
        let stderr = "     Running tests/a.rs (target/debug/deps/a-1)
     Running tests/own.rs (target/debug/deps/own-1)
error: test failed, to rerun pass `--test own`
   Doc-tests demo
Test executable failed (exit status: 101).

stderr:

thread 'main' (1) panicked at src/lib.rs:3:1:
DOCFAIL

error: doctest failed, to rerun pass `--doc`
";
        let r = parse_test(&stdout, stderr);
        assert_eq!(ids(&r), ["src/lib.rs - f (line 1)", "--test own"]);
        let doc = &r.failures[0];
        assert!(doc.trace.iter().any(|l| l == "--doc: DOCFAIL"), "{doc:?}");
    }

    #[test]
    fn show_output_of_a_passing_namesake_adds_no_row() {
        let passing = "\nrunning 1 test\ntest tests::dup ... ok\n\nsuccesses:\n\n---- tests::dup stdout ----\nB passes\n\n\nsuccesses:\n    tests::dup\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        let stdout = format!(
            "{}{passing}",
            failing_segment(&[(
                "tests::dup",
                "thread 'tests::dup' panicked at src/lib.rs:1:1:\nLIBDUP"
            )])
        );
        let r = parse_test(&stdout, "");
        assert_eq!(ids(&r), ["tests::dup"]);
        assert_eq!(r.failures[0].msg, "LIBDUP");
    }

    #[test]
    fn nocapture_lists_a_failure_of_the_same_name_in_each_binary() {
        let stdout = format!(
            "{}{}",
            failing_segment(&[("tests::dup", "")]),
            failing_segment(&[("tests::dup", "")])
        );
        let stderr = "     Running unittests src/lib.rs (target/debug/deps/demo-1)
thread 'tests::dup' (1) panicked at src/lib.rs:1:1:
LIBDUP
error: test failed, to rerun pass `--lib`
     Running tests/a.rs (target/debug/deps/a-1)
thread 'tests::dup' (2) panicked at tests/a.rs:1:32:
ADUP
error: test failed, to rerun pass `--test a`
";
        let r = parse_test(&stdout, stderr);
        let rows: Vec<(&str, &str)> = r
            .failures
            .iter()
            .map(|f| (f.loc.as_str(), f.msg.as_str()))
            .collect();
        assert_eq!(
            rows,
            [("src/lib.rs:1:1", "LIBDUP"), ("tests/a.rs:1:32", "ADUP")]
        );
    }

    #[test]
    fn a_lost_test_shows_the_panic_nocapture_printed() {
        let stdout = format!("{PASSED_ONE}\nrunning 2 tests\ntest a_bad ... FAILED\ntest z ... ");
        let stderr = format!(
            "     Running tests/a.rs (target/debug/deps/a-1)
     Running tests/crash.rs (target/debug/deps/crash-1)
thread 'a_bad' (1) panicked at tests/crash.rs:2:5:
ABAD
error: test failed, to rerun pass `--test crash`
{CRASHED}"
        );
        let r = parse_test(&stdout, &stderr);
        let f = failure(&r, "a_bad");
        assert_eq!(f.loc, "tests/crash.rs:2:5");
        assert!(f.msg.starts_with("ABAD"), "{}", f.msg);
        assert!(!f.msg.contains("never printed"), "{}", f.msg);
        // `a_bad` failed like any test; it is not why the binary died.
        let crash = failure(&r, "--test crash");
        assert!(!crash.msg.contains("a_bad"), "{}", crash.msg);
    }

    #[test]
    fn nocapture_keeps_a_panic_message_that_looks_like_a_report() {
        let stderr = "     Running tests/a.rs (target/debug/deps/a-1)
thread 'real' panicked at src/lib.rs:3:1:
before
failures:
    fake::name
after
error: test failed, to rerun pass `--test a`
";
        let r = parse_test(&failing_segment(&[("real", "")]), stderr);
        assert_eq!(ids(&r), ["real"]);
        assert!(
            r.failures[0].msg.ends_with("after"),
            "{}",
            r.failures[0].msg
        );
    }

    #[test]
    fn a_report_inside_a_panic_message_adds_no_row() {
        let inner = failing_segment(&[("fake::name", "")]);
        let text = format!(
            "thread 'real' panicked at src/lib.rs:3:1:\nbefore\nfailures:\n    fake::name\n{inner}\nafter"
        );
        let r = parse_test(&failing_segment(&[("real", &text)]), "");
        assert_eq!(ids(&r), ["real"]);
        assert!(
            r.failures[0].trace.iter().any(|l| l.trim() == "after"),
            "{:?}",
            r.failures[0]
        );
    }

    #[test]
    fn nextest_thread_id_panic_and_backtrace_filtering() {
        const NEXTEST_BT: &str = "\
        FAIL [   0.030s] my-crate tests::b
--- STDERR: my-crate tests::b ---

thread 'tests::b' (4242) panicked at src/lib.rs:10:5:
assertion failed: false
stack backtrace:
   0: __rustc::rust_begin_unwind
             at /rustc/abc/library/std/src/panicking.rs:689:5
   1: core::panicking::panic
             at /rustc/abc/library/core/src/panicking.rs:145:5
   2: my_crate::tests::b
             at ./src/lib.rs:10:5
   3: core::ops::function::FnOnce::call_once
             at /rustc/abc/library/core/src/ops/function.rs:250:5
     Summary [   0.042s] 1 test run: 0 passed, 1 failed
";
        let captured = captured("", NEXTEST_BT, 100);
        let out = CargoTest
            .parse(
                &captured,
                &CargoTest.prepare(argv(&["cargo", "nextest", "run"])),
            )
            .unwrap();
        let AdapterReport::Tests(r) = out.report else {
            panic!("expected Tests report")
        };
        let f = &r.failures[0];
        assert_eq!(f.loc, "src/lib.rs:10:5");
        assert_eq!(f.msg, "assertion failed: false");
        let joined = f.trace.join("\n");
        assert!(joined.contains("my_crate::tests::b"), "{joined}");
        assert!(!joined.contains("/rustc/"), "{joined}");
    }

    #[test]
    fn compile_error_with_no_summary_is_err() {
        let captured = captured(COMPILE_ERROR, "", 101);
        let result = CargoTest.parse(&captured, &CargoTest.prepare(argv(&["cargo", "test"])));
        assert!(result.is_err());
    }
}
