use super::jest::{self, ConsoleEntry, ErrorDetail};
use super::report::{is_noise_frame, Failure};
use super::{basename, jvm_reports, Adapter, ParseOutcome, Prepared};
use crate::runner::Captured;
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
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
        let summary = read_summary(&stderr, failed_tests(&json));
        let details: Vec<ErrorDetail> = summary
            .blocks
            .iter()
            .flat_map(|b| b.headers.iter().map(|h| error_detail(h, b)))
            .collect();
        let mut report = jest::parse_json_detailed(&json, "vitest", &consoles, &details)?;
        // Errors thrown outside any test (a leaked timer, an unhandled
        // rejection) fail the run but are absent from the JSON report. A run
        // that passed has none, whatever its tests printed.
        let failed_run = !captured.status.success();
        let (outside, partly_read) = if failed_run {
            unhandled_errors(&stderr[summary.end..])
        } else {
            (Vec::new(), false)
        };
        let unclear = failed_run && (summary.unclear || partly_read);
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
            passthrough_stderr: ((unexplained || unshown || unclear)
                && !captured.stderr.is_empty())
            .then(|| {
                let note = if unclear { UNCLEAR_NOTE } else { "" };
                format!("{note}{}", captured.stderr)
            }),
        })
    }
}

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
/// Name prefix of the JSON file we ask for, to tell it from the snapshot
/// taken of a user's file.
const OWN_REPORT: &str = "cartoon-vitest-";

/// Heads the stderr kept because it could not be read with certainty.
const UNCLEAR_NOTE: &str =
    "cartoon: could not read vitest's summary with certainty; its stderr follows\n";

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

/// A summary banner: `⎯⎯ Failed Suites 2 ⎯⎯` → (suites, 2).
fn summary_banner(line: &str) -> Option<(bool, usize)> {
    // Vitest's own banners start the line.
    let title = banner_title(line).filter(|_| line.starts_with(RULE))?;
    let (suites, count) = match title.strip_prefix("Failed Suites ") {
        Some(count) => (true, count),
        None => (false, title.strip_prefix("Failed Tests ")?),
    };
    Some((suites, count.parse().ok()?))
}

/// `⎯⎯[2/9]⎯`, the divider closing a block → (2, 9).
fn divider(line: &str) -> Option<(usize, usize)> {
    let inner = line.trim_end().strip_prefix(RULE)?;
    let inner = inner.trim_matches(RULE);
    let (k, n) = inner
        .strip_prefix('[')?
        .strip_suffix(']')?
        .split_once('/')?;
    Some((k.parse().ok()?, n.parse().ok()?))
}

fn fail_header(line: &str) -> Option<&str> {
    line.trim_end().strip_prefix(" FAIL ")
}

/// True when the next thing from `at` is the start of a block: its headers,
/// with or without a summary banner above them.
fn opens_block(lines: &[String], at: usize) -> bool {
    lines[at.min(lines.len())..]
        .iter()
        .find(|l| !l.trim().is_empty() && summary_banner(l).is_none())
        .is_some_and(|l| fail_header(l).is_some())
}

/// The `[k/total]` dividers of one `k`, as (line, total) in order: all of
/// them, and those another block follows. Kept apart so that thousands of
/// quoted summaries never rescan each other's.
#[derive(Default)]
struct Closers {
    all: Vec<(usize, usize)>,
    followed: Vec<(usize, usize)>,
}

impl Closers {
    /// The divider closing a block that starts at `from`: the first one
    /// another block follows, else the last one before `bound`.
    fn close(
        &self,
        from: usize,
        bound: usize,
        fits: impl Fn(usize) -> bool,
    ) -> Option<(usize, usize)> {
        let after = |list: &[(usize, usize)]| list.partition_point(|&(line, _)| line < from);
        let fitting = |&&(_, n): &&(usize, usize)| fits(n);
        let later = &self.all[after(&self.all)..];
        self.followed[after(&self.followed)..]
            .iter()
            .find(fitting)
            .or_else(|| {
                let before = later.partition_point(|&(line, _)| line < bound);
                later[..before].iter().rev().find(fitting)
            })
            .or_else(|| later.iter().rev().find(fitting))
            .copied()
    }
}

type Dividers = HashMap<usize, Closers>;

/// One banner of a summary and the headers listed under it.
struct Section {
    at: usize,
    suites: bool,
    count: usize,
    headers: usize,
}

/// A summary read from one banner on: every block headed and closed.
struct Chain {
    /// Each block with the lines of its body, read only once chosen: many
    /// readings are tried and dropped.
    blocks: Vec<(FailBlock, Range<usize>)>,
    sections: Vec<Section>,
    /// The line after its last divider.
    end: usize,
}

impl Chain {
    /// Each banner's failures are all listed under it.
    fn is_complete(&self) -> bool {
        self.sections.iter().all(|s| s.headers >= s.count)
    }

    /// Its `Failed Tests` count is the JSON report's.
    fn agrees(&self, failed: usize) -> bool {
        let tests = self.sections.iter().find(|s| !s.suites);
        tests.map_or(0, |s| s.count) == failed
    }
}

/// Read blocks from the banner at `start`. A message can quote any line of a
/// summary, so only the divider that is next in sequence closes a block, and
/// the first such one that another block follows; the last block takes the
/// last one before `bound`.
fn walk(lines: &[String], dividers: &Dividers, start: usize, bound: usize) -> Option<Chain> {
    let (mut blocks, mut sections) = (Vec::new(), Vec::<Section>::new());
    let (mut at, mut total) = (start, None);
    loop {
        while let Some(line) = lines.get(at) {
            if let Some((suites, count)) = summary_banner(line) {
                sections.push(Section {
                    at,
                    suites,
                    count,
                    headers: 0,
                });
            } else if !line.trim().is_empty() {
                break;
            }
            at += 1;
        }
        let section = sections.last_mut()?;
        let mut block = FailBlock {
            suite: section.suites,
            ..Default::default()
        };
        while let Some(line) = lines.get(at) {
            match fail_header(line) {
                Some(header) => block.headers.push(header.into()),
                None if !block.headers.is_empty() && line.trim().is_empty() => {}
                None => break,
            }
            at += 1;
        }
        if block.headers.is_empty() {
            return None;
        }
        section.headers += block.headers.len();
        let closers = dividers.get(&(blocks.len() + 1))?;
        // Each error has a place in the total; merged ones share a block.
        let least = sections[0].count;
        let (end, n) = closers.close(at, bound, |n| total.map_or(n >= least, |t| n == t))?;
        total = Some(n);
        blocks.push((block, at..end));
        at = end + 1;
        if !opens_block(lines, at) {
            return Some(Chain {
                blocks,
                sections,
                end: at,
            });
        }
    }
}

/// The run's failure summary.
#[derive(Default)]
struct Summary {
    blocks: Vec<FailBlock>,
    /// The line after its last block.
    end: usize,
    /// Printed text could be taken for it, or it could not be read.
    unclear: bool,
}

/// Find the summary among whatever the tests printed. It is the last
/// complete one whose count is the JSON report's `failed`.
fn read_summary(lines: &[String], failed: usize) -> Summary {
    let mut dividers = Dividers::new();
    for (at, line) in lines.iter().enumerate() {
        if let Some((k, n)) = divider(line) {
            let closers = dividers.entry(k).or_default();
            closers.all.push((at, n));
            if opens_block(lines, at + 1) {
                closers.followed.push((at, n));
            }
        }
    }
    let banners: Vec<(usize, bool, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(at, l)| summary_banner(l).map(|(suites, n)| (at, suites, n)))
        .filter(|&(at, ..)| opens_block(lines, at + 1))
        .collect();
    let bound = unhandled_heading(lines).0.map_or(lines.len(), |(at, _)| at);
    let mut chosen: Option<Chain> = None;
    let mut read_to = 0;
    for &(at, ..) in &banners {
        let Some(chain) = walk(lines, &dividers, at, bound).filter(Chain::is_complete) else {
            continue;
        };
        // A banner inside a summary already read is quoted in it, unless it
        // reads to the same end: then the earlier text was printed by a test
        // and only looked like the start.
        if at < read_to && !(chain.end == read_to && chain.agrees(failed)) {
            continue;
        }
        read_to = chain.end;
        if chain.agrees(failed) || !chosen.as_ref().is_some_and(|c| c.agrees(failed)) {
            chosen = Some(chain);
        }
    }
    let Some(chain) = chosen else {
        let structured = !dividers.is_empty() || lines.iter().any(|l| fail_header(l).is_some());
        return Summary {
            unclear: structured || !banners.is_empty(),
            ..Default::default()
        };
    };
    let own: HashSet<usize> = chain.sections.iter().map(|s| s.at).collect();
    let rival = banners.iter().any(|&(at, suites, n)| {
        !own.contains(&at)
            && (if failed == 0 {
                suites
            } else {
                !suites && n == failed
            })
    });
    Summary {
        unclear: rival || !chain.agrees(failed),
        end: chain.end,
        blocks: chain
            .blocks
            .into_iter()
            .map(|(mut block, body)| {
                block.body = lines[body]
                    .iter()
                    .map(|l| l.trim_end())
                    // A bare rule only precedes `Serialized Error:`.
                    .filter(|l| !l.is_empty() && !l.trim_matches(RULE).is_empty())
                    .map(String::from)
                    .collect();
                block
            })
            .collect(),
    }
}

/// `numFailedTests` of the JSON report.
fn failed_tests(json: &str) -> usize {
    crate::fallback::detect_json(json)
        .and_then(|v| v.get("numFailedTests")?.as_u64())
        .map_or(0, |n| n as usize)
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

/// Vitest's own `Unhandled Errors` heading, as (line, errors it says it
/// caught): the last one followed by that count and outside a console block.
/// Also true when such a heading sits inside one.
fn unhandled_heading(lines: &[String]) -> (Option<(usize, usize)>, bool) {
    let (mut found, mut printed, mut in_console) = (None, false, false);
    for (at, line) in lines.iter().enumerate() {
        if line.starts_with("stdout | ") || line.starts_with("stderr | ") {
            in_console = true;
        } else if line.trim().is_empty() {
            in_console = false;
        } else if banner_title(line) == Some("Unhandled Errors") {
            let next = lines[at + 1..].iter().find(|l| !l.trim().is_empty());
            let caught = next
                .and_then(|l| l.strip_prefix("Vitest caught "))
                .and_then(|l| l.split_once(" unhandled error")?.0.parse().ok());
            match caught {
                Some(count) if !in_console => found = Some((at, count)),
                Some(_) => printed = true,
                None => {}
            }
        }
    }
    (found, printed)
}

/// One failure per error in vitest's `Unhandled Errors` section (stderr).
/// Also true when the section could not be read with certainty.
fn unhandled_errors(lines: &[String]) -> (Vec<Failure>, bool) {
    let (heading, printed) = unhandled_heading(lines);
    let Some((section, caught)) = heading else {
        return (Vec::new(), printed);
    };
    let mut out: Vec<Failure> = Vec::new();
    let mut current: Option<Failure> = None;
    // Lines up to the first frame belong to the message (and its diff).
    let mut framed = false;
    // Lines of a `Serialized Error:` object seen so far.
    let mut serialized: Option<usize> = None;
    let close_object = |object: &mut Option<usize>, f: &mut Failure| {
        if let Some(extra) = object
            .take()
            .and_then(|n| n.checked_sub(MAX_SERIALIZED_LINES))
        {
            if extra > 0 {
                f.trace
                    .push(format!("\u{2026} +{extra} lines omitted (see raw_log)"));
            }
        }
    };
    for (at, line) in lines.iter().enumerate().skip(section + 1) {
        let t = line.trim();
        if t.starts_with(RULE) {
            let title = t.trim_matches(|c: char| c == RULE || c.is_whitespace());
            if title.is_empty() {
                // One precedes `Serialized Error:`; the other ends it all.
                let next = lines[at + 1..].iter().find(|l| !l.trim().is_empty());
                let object = next.is_some_and(|l| l.starts_with("Serialized Error:"));
                if !object && out.len() + usize::from(current.is_some()) >= caught {
                    break;
                }
            } else if !title.starts_with('[') && !title.starts_with("Unhandled Errors") {
                // `⎯⎯ Uncaught Exception ⎯⎯` / `⎯⎯ Unhandled Rejection ⎯⎯`
                if let Some(mut f) = current.take() {
                    close_object(&mut serialized, &mut f);
                    out.push(f);
                }
                framed = false;
                current = Some(Failure {
                    id: "(unhandled error)".into(),
                    loc: String::new(),
                    msg: String::new(),
                    trace: vec![title.to_string()],
                });
            }
            continue;
        }
        let Some(f) = current.as_mut() else {
            continue;
        };
        if t.is_empty() {
            continue;
        }
        let after_object = t.starts_with("Caused by:")
            || t.starts_with("This error originated in")
            || t.starts_with("The latest test that might");
        if after_object {
            close_object(&mut serialized, f);
        }
        if let Some(seen) = serialized.as_mut() {
            *seen += 1;
            if *seen <= MAX_SERIALIZED_LINES {
                f.trace.push(t.to_string());
            }
        } else if f.msg.is_empty() {
            f.msg = t.to_string();
        } else if t.starts_with("Serialized Error:") {
            serialized = Some(1);
            f.trace.push(t.to_string());
        } else if t.starts_with('\u{276f}') {
            framed = true;
            if !is_noise_frame(t) {
                f.trace.push(t.to_string());
            }
        } else if !framed || after_object {
            f.trace.push(t.to_string());
        }
    }
    if let Some(mut f) = current {
        close_object(&mut serialized, &mut f);
        out.push(f);
    }
    let unsure = out.len() != caught;
    (out, unsure)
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

    /// Parse a failed run; the report and what is kept of stderr.
    fn failed_outcome(
        json: &str,
        stderr: &str,
    ) -> (crate::adapters::report::TestReport, Option<String>) {
        let prepared = Vitest.prepare(argv(&["vitest", "run"]));
        std::fs::write(prepared.artifact_path().unwrap(), json).unwrap();
        let mut cap = captured("");
        cap.status = std::process::Command::new("false").status().unwrap();
        cap.stderr = stderr.into();
        let out = Vitest.parse(&cap, &prepared).unwrap();
        match out.report {
            super::super::AdapterReport::Tests(r) => (r, out.passthrough_stderr),
            _ => panic!("expected test report"),
        }
    }

    /// JSON of one file whose tests all failed with `Error: boom`, or all
    /// passed.
    fn one_file(names: &[&str], failed: bool) -> String {
        let status = if failed { "failed" } else { "passed" };
        let asserts: Vec<serde_json::Value> = names
            .iter()
            .map(|n| {
                let messages: &[&str] = if failed { &["Error: boom"] } else { &[] };
                serde_json::json!({"fullName": n, "status": status, "failureMessages": messages})
            })
            .collect();
        let (bad, good) = if failed {
            (names.len(), 0)
        } else {
            (0, names.len())
        };
        serde_json::json!({"numTotalTests": names.len(), "numPassedTests": good, "numFailedTests": bad, "startTime": 0, "success": false,
            "testResults": [{"name": "/p/a.test.js", "status": status, "message": "", "assertionResults": asserts}]})
        .to_string()
    }

    const R: &str = "\u{23af}\u{23af}\u{23af}";

    /// A summary of the tests in order, each with its message and the lines
    /// after its frame.
    fn summary(blocks: &[(&str, &str, &str)]) -> String {
        let n = blocks.len();
        let mut out = format!("{R} Failed Tests {n} {R}\n\n");
        for (k, (name, message, after)) in blocks.iter().enumerate() {
            out.push_str(&format!(
                " FAIL  a.test.js > {name}\nError: {message}\n \u{276f} a.test.js:1:1\n\n{after}{R}[{}/{n}]{R}\n\n",
                k + 1
            ));
        }
        out
    }

    fn quotes_run() -> (crate::adapters::report::TestReport, Option<String>) {
        failed_outcome(
            &fixture("quotes-report.json"),
            &fixture("quotes-stderr.txt"),
        )
    }

    /// Real vitest 5: messages quoting a banner, a whole summary and a
    /// divider add no row and cost no other failure its details.
    #[test]
    fn a_summary_quoted_in_a_message_stays_part_of_it() {
        let (r, kept) = quotes_run();
        assert_eq!(kept, None);
        let tests: Vec<&str> = r
            .failures
            .iter()
            .filter(|f| f.id != "(unhandled error)")
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(
            tests,
            [
                "first quotes a banner",
                "second quotes a whole summary",
                "third quotes a divider",
                "fourth"
            ]
        );
        let first = trace_of(&r, "first quotes a banner").join("\n");
        assert!(first.contains("Caused by: Error: ROOTCAUSE"), "{first}");
        let fourth = trace_of(&r, "fourth").join("\n");
        assert!(fourth.contains(r#"-   "w": "GOT4","#), "{fourth}");
    }

    /// Real vitest 5: two unhandled errors, the first with properties and a
    /// cause printed after a bare rule.
    #[test]
    fn every_unhandled_error_is_reported_with_its_object_and_cause() {
        let (r, _) = quotes_run();
        assert_eq!(r.failed, 6);
        let unhandled: Vec<&crate::adapters::report::Failure> = r
            .failures
            .iter()
            .filter(|f| f.id == "(unhandled error)")
            .collect();
        let msgs: Vec<&str> = unhandled.iter().map(|f| f.msg.as_str()).collect();
        assert_eq!(
            msgs,
            [
                "Error: connect ECONNREFUSED 127.0.0.1:5432",
                "Error: SECOND_UNHANDLED"
            ]
        );
        let first = unhandled[0].trace.join("\n");
        assert!(first.contains("Serialized Error: { errno: -61"), "{first}");
        assert!(first.contains("Caused by: Error: DEEP_CAUSE"), "{first}");
    }

    #[test]
    fn a_divider_in_a_message_does_not_cut_the_summary_short() {
        let quoted = format!("before\n{R}[1/2]{R}\nafter");
        let stderr = summary(&[
            ("one", &quoted, ""),
            ("two", "boom", "Caused by: Error: LATER\n"),
        ]);
        let (r, kept) = failed_outcome(&one_file(&["one", "two"], true), &stderr);
        let two = trace_of(&r, "two").join("\n");
        assert!(two.contains("Caused by: Error: LATER"), "{two}");
        assert_eq!(kept, None);
    }

    #[test]
    fn a_banner_in_a_message_does_not_drop_its_block() {
        let quoted = format!("cli output\n{R} Failed Tests 1 {R}\nend");
        let stderr = summary(&[("one", &quoted, "Caused by: Error: ROOTCAUSE\n")]);
        let (r, _) = failed_outcome(&one_file(&["one"], true), &stderr);
        let one = trace_of(&r, "one").join("\n");
        assert!(one.contains("Caused by: Error: ROOTCAUSE"), "{one}");
    }

    #[test]
    fn a_summary_cut_off_keeps_stderr_and_says_so() {
        let stderr = summary(&[
            ("one", "boom", ""),
            ("two", "boom", "Caused by: Error: LOST\n"),
        ]);
        let cut = stderr[..stderr.rfind("[2/2]").unwrap()].trim_end_matches('\u{23af}');
        let (r, kept) = failed_outcome(&one_file(&["one", "two"], true), cut);
        assert_eq!(r.failures.len(), 2);
        let kept = kept.expect("stderr kept");
        assert!(kept.starts_with("cartoon: "), "{kept}");
        assert!(kept.contains("Caused by: Error: LOST"), "{kept}");
    }

    /// A test printed a summary of its own before the run's: two readings.
    #[test]
    fn a_printed_summary_before_the_real_one_is_not_read_as_it() {
        let fake = summary(&[("one", "boom", "Caused by: Error: FAKE\n")]);
        let real = summary(&[("one", "boom", "Caused by: Error: REAL\n")]);
        let stderr = format!("stderr | a.test.js > one\n{fake}done\n\n{real}");
        let (r, kept) = failed_outcome(&one_file(&["one"], true), &stderr);
        let one = trace_of(&r, "one").join("\n");
        assert!(one.contains("REAL") && !one.contains("FAKE"), "{one}");
        assert!(kept.expect("stderr kept").starts_with("cartoon: "));
    }

    /// Tests passed and something else failed the run: what they printed
    /// is not vitest's section.
    #[test]
    fn a_printed_unhandled_section_adds_no_row() {
        let banner = format!("{R} Unhandled Errors {R}\n");
        let error = format!("{R} Uncaught Exception {R}\nError: FAKE\n");
        let caught = "Vitest caught 1 unhandled error during the test run.\n";
        let coverage = "ERROR: Coverage for lines (10%) does not meet global threshold (90%)\n";
        for printed in [
            format!("{banner}{error}"),
            format!("stderr | a.test.js > t\n{banner}{caught}{error}"),
        ] {
            let stderr = format!("{printed}\n{coverage}");
            let (r, _) = failed_outcome(&one_file(&["t"], false), &stderr);
            assert!(
                !r.failures.iter().any(|f| f.msg.contains("FAKE")),
                "{:?}",
                r.failures
            );
        }
    }

    #[test]
    fn fewer_unhandled_errors_than_vitest_caught_keeps_stderr() {
        let stderr = format!(
            "\n{R} Unhandled Errors {R}\n\nVitest caught 2 unhandled errors during the test run.\n\n{R} Uncaught Exception {R}\nError: ONLY\n{R}{R}\n"
        );
        let (r, kept) = failed_outcome(&one_file(&["t"], false), &stderr);
        assert!(r.failures.iter().any(|f| f.msg == "Error: ONLY"));
        assert!(kept.expect("stderr kept").starts_with("cartoon: "));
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
