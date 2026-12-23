//! What a `swift test` / `xcodebuild test` log says that the result files
//! drop.
//!
//! XCTest failure lines:
//! `/path/FooTests.swift:6: error: -[Module.FooTests testBar] : XCTAssertEqual failed: ...`
//! (macOS) or `/path/FooTests.swift:6: error: FooTests.testBar : ...`
//! (swift-corelibs-xctest). SwiftPM's xunit file and the xcresult summary
//! drop the location (and the xunit file the message), so the report fills
//! them from here.
//!
//! Also read here: `Test Case` start/result lines, Swift Testing
//! `recorded an issue` lines, and the lines a crashing process leaves.
use super::report::Failure;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// Most assertions listed in one failure's `msg`.
const MAX_ASSERTIONS: usize = 10;
/// Most distinct messages of one test searched for a partial match.
const MAX_PARTIAL_MATCHES: usize = 100;
/// Most lines kept from a multi-line message, issue detail or crash output.
const MAX_BLOCK_LINES: usize = 8;

/// One failure line: the test it names (`Module.Class.method`), its
/// `file:line`, its message and the message's continuation lines.
struct LogFailure {
    test: String,
    loc: String,
    msg: String,
    more: Vec<String>,
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

fn failure_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(
        &RE,
        r"^(?P<file>[^\s:][^:]*):(?P<line>\d+): error: (?:-\[(?P<class>\S+) (?P<method>[^\]\s]+)\]|(?P<test>[\w.]+\.\w+)) : (?P<msg>.*)$",
    )
}

/// A line the test runner writes itself: it ends whatever a test or an
/// assertion was printing.
fn is_runner_line(line: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "Test Case ",
        "Test Suite ",
        "\t Executed ",
        "◇ ",
        "✘ ",
        "✔ ",
        "━ ",
        "➜ ",
        "⚠︎ ",
        "Note: Some test targets",
        "Building for ",
        "error: ",
    ];
    PREFIXES.iter().any(|p| line.starts_with(p)) || failure_regex().is_match(line)
}

/// The first `MAX_BLOCK_LINES` of `lines`, with a marker for the rest.
fn capped<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    let all: Vec<&str> = lines.collect();
    let mut out: Vec<String> = all
        .iter()
        .take(MAX_BLOCK_LINES)
        .map(|l| l.to_string())
        .collect();
    if all.len() > MAX_BLOCK_LINES {
        out.push(format!(
            "\u{2026} +{} lines omitted (see raw_log)",
            all.len() - MAX_BLOCK_LINES
        ));
    }
    out
}

fn log_failures(text: &str) -> Vec<LogFailure> {
    let text = crate::ladder::strip_ansi(text);
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let mut out: Vec<LogFailure> = Vec::new();
    let mut seen = HashSet::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(c) = failure_regex().captures(line) else {
            continue;
        };
        let test = match (c.name("class"), c.name("method"), c.name("test")) {
            (Some(class), Some(method), _) => format!("{}.{}", class.as_str(), method.as_str()),
            (_, _, Some(t)) => t.as_str().to_string(),
            _ => continue,
        };
        let loc = format!("{}:{}", &c["file"], &c["line"]);
        let msg = c["msg"].trim().to_string();
        // A retried test or a second destination repeats the same line.
        if !seen.insert((test.clone(), loc.clone(), msg.clone())) {
            continue;
        }
        let more = capped(
            lines[i + 1..]
                .iter()
                .copied()
                .take_while(|l| !is_runner_line(l))
                .filter(|l| !l.is_empty()),
        );
        out.push(LogFailure {
            test,
            loc,
            msg,
            more,
        });
    }
    out
}

/// `Module.Class/method()` (xcresult) and `Module.Class.method` (xunit, log)
/// in one comparable form.
fn normalise_id(id: &str) -> String {
    id.replace('/', ".").trim_end_matches("()").to_string()
}

/// Test names, found by either form without comparing every pair: one side
/// may carry a module prefix the other lacks (`Class.method` vs
/// `Module.Class.method`).
#[derive(Default)]
pub struct TestIndex {
    names: HashMap<String, Vec<usize>>,
    /// Every name under each of its shorter dot suffixes.
    suffixes: HashMap<String, Vec<usize>>,
}

/// `a.b.c` gives `b.c` and `c`.
fn dot_suffixes(name: &str) -> impl Iterator<Item = &str> {
    name.match_indices('.').map(|(at, _)| &name[at + 1..])
}

impl TestIndex {
    pub fn new<'a>(names: impl Iterator<Item = &'a str>) -> Self {
        let mut index = TestIndex::default();
        names.enumerate().for_each(|(at, name)| index.add(at, name));
        index
    }

    pub fn add(&mut self, at: usize, name: &str) {
        let name = normalise_id(name);
        for suffix in dot_suffixes(&name) {
            self.suffixes
                .entry(suffix.to_string())
                .or_default()
                .push(at);
        }
        self.names.entry(name).or_default().push(at);
    }

    /// The positions naming the same test as `name`, in order.
    pub fn find(&self, name: &str) -> Vec<usize> {
        let name = normalise_id(name);
        let exact = std::iter::once(name.as_str()).chain(dot_suffixes(&name));
        let mut found: Vec<usize> = exact
            .filter_map(|n| self.names.get(n))
            .chain(self.suffixes.get(&name))
            .flatten()
            .copied()
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }
}

/// The log lines of one test.
struct Hits<'a> {
    all: Vec<usize>,
    /// The lines of each message, and how many rows have taken one.
    by_msg: HashMap<&'a str, (Vec<usize>, usize)>,
    /// The messages in log order.
    msgs: Vec<&'a str>,
    /// The `msg` and trace of a placeholder row, built once.
    joined: Option<(String, Vec<String>)>,
}

impl<'a> Hits<'a> {
    fn new(all: Vec<usize>, lines: &'a [LogFailure]) -> Self {
        let mut by_msg: HashMap<&str, (Vec<usize>, usize)> = HashMap::new();
        let mut msgs = Vec::new();
        for &i in &all {
            let msg = lines[i].msg.as_str();
            let entry = by_msg.entry(msg).or_default();
            if entry.0.is_empty() {
                msgs.push(msg);
            }
            entry.0.push(i);
        }
        Hits {
            all,
            by_msg,
            msgs,
            joined: None,
        }
    }

    /// The line saying what `msg` says: the same message, else the longest
    /// part of it, unused lines first. A line already used beats a line with
    /// another message.
    fn take(&mut self, msg: &str) -> Option<usize> {
        let key = match self.by_msg.get_key_value(msg) {
            Some((key, _)) => *key,
            None => self
                .msgs
                .iter()
                .take(MAX_PARTIAL_MATCHES)
                .copied()
                .filter(|m| !m.is_empty() && msg.contains(m))
                .max_by_key(|m| {
                    let (lines, used) = &self.by_msg[m];
                    (*used < lines.len(), m.len())
                })?,
        };
        let (lines, used) = self.by_msg.get_mut(key)?;
        let line = lines.get(*used).or(lines.last()).copied();
        *used += 1;
        line
    }
}

/// A message SwiftPM writes when it has none (`message="failed"`).
pub fn is_placeholder(msg: &str) -> bool {
    matches!(msg.trim(), "" | "failed" | "failure")
}

/// What the log lines `all` of one test give a row with no message.
fn placeholder_text(all: &[usize], lines: &[LogFailure]) -> (String, Vec<String>) {
    let shown = &all[..all.len().min(MAX_ASSERTIONS)];
    let mut trace: Vec<String> = shown.iter().flat_map(|&i| lines[i].more.clone()).collect();
    let cut = all[shown.len()..]
        .iter()
        .filter(|&&i| !lines[i].more.is_empty())
        .count();
    if cut > 0 {
        trace.push(format!(
            "\u{2026} text of {cut} more assertions omitted (see raw_log)"
        ));
    }
    (joined_assertions(all.iter().map(|&i| &lines[i])), trace)
}

/// Fill each failure's empty `loc` and empty or placeholder `msg` from the
/// XCTest failure lines in `text`.
///
/// A placeholder `msg` becomes every assertion of that test. A real `msg`
/// stays as it is and only gets the location of the line that says the same.
pub fn fill_from_log(failures: &mut [Failure], text: &str) {
    if !failures
        .iter()
        .any(|f| f.loc.is_empty() || is_placeholder(&f.msg))
    {
        return;
    }
    let lines = log_failures(text);
    let index = TestIndex::new(lines.iter().map(|l| l.test.as_str()));
    let mut tests: HashMap<String, Hits> = HashMap::new();
    for f in failures.iter_mut() {
        let hits = tests
            .entry(normalise_id(&f.id))
            .or_insert_with_key(|id| Hits::new(index.find(id), &lines));
        let Some(&first) = hits.all.first() else {
            continue;
        };
        if is_placeholder(&f.msg) {
            if f.loc.is_empty() {
                f.loc = lines[first].loc.clone();
            }
            let (msg, trace) = hits
                .joined
                .get_or_insert_with(|| placeholder_text(&hits.all, &lines));
            f.msg = msg.clone();
            f.trace.extend_from_slice(trace);
        } else if f.loc.is_empty() {
            let line = hits.take(&f.msg).unwrap_or(first);
            f.loc = lines[line].loc.clone();
        }
    }
}

/// The first message, then `loc: message` for each later assertion.
fn joined_assertions<'a>(hits: impl Iterator<Item = &'a LogFailure>) -> String {
    let hits: Vec<&LogFailure> = hits.collect();
    let mut parts: Vec<String> = hits
        .iter()
        .take(MAX_ASSERTIONS)
        .enumerate()
        .map(|(n, h)| match n {
            0 => h.msg.clone(),
            _ => format!("{}: {}", h.loc, h.msg),
        })
        .collect();
    if hits.len() > MAX_ASSERTIONS {
        parts.push(format!(
            "\u{2026} +{} more (see raw_log)",
            hits.len() - MAX_ASSERTIONS
        ));
    }
    parts.join("; ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    Skipped,
}

/// One XCTest case seen in the log.
pub struct Case {
    pub test: String,
    /// `None`: it started and never reported a result.
    pub outcome: Option<Outcome>,
    /// What was printed between its start and the next runner line.
    pub output: Vec<String>,
}

fn case_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(
        &RE,
        // Unanchored: a `print` without a newline can precede the line.
        r"Test Case '(?:-\[(?P<class>\S+) (?P<method>[^\]\s]+)\]|(?P<test>[\w.]+\.\w+))' (?P<what>started|passed|failed|skipped)\b",
    )
}

/// Every XCTest case in one stream, in the order first seen. A test that
/// starts again while its last start has no result gets a second entry: that
/// start crashed, or two destinations run it at once.
pub fn cases(text: &str) -> Vec<Case> {
    let text = crate::ladder::strip_ansi(text);
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let mut out: Vec<Case> = Vec::new();
    let mut latest: HashMap<String, usize> = HashMap::new();
    let mut open: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(c) = case_regex().captures(line) else {
            continue;
        };
        let test = match (c.name("class"), c.name("method"), c.name("test")) {
            (Some(class), Some(method), _) => format!("{}.{}", class.as_str(), method.as_str()),
            (_, _, Some(t)) => t.as_str().to_string(),
            _ => continue,
        };
        let running = open.entry(test.clone()).or_default();
        let outcome = match &c["what"] {
            "passed" => Some(Outcome::Passed),
            "failed" => Some(Outcome::Failed),
            "skipped" => Some(Outcome::Skipped),
            _ => None,
        };
        // A result closes the oldest start that did not print a fatal error.
        let closes = outcome.filter(|_| !running.is_empty()).map(|_| {
            let crashed = |&k: &usize| out[k].output.iter().any(|l| is_fatal_line(l));
            running.remove(running.iter().position(|k| !crashed(k)).unwrap_or(0))
        });
        let known = latest.get(&test).copied().filter(|_| running.is_empty());
        let at = closes.or(known).unwrap_or_else(|| {
            out.push(Case {
                test: test.clone(),
                outcome: None,
                output: Vec::new(),
            });
            out.len() - 1
        });
        latest.insert(test, at);
        out[at].outcome = outcome;
        match outcome {
            Some(_) => {}
            None => {
                running.push(at);
                out[at].output = lines[i + 1..]
                    .iter()
                    .take_while(|l| !is_runner_line(l) || failure_regex().is_match(l))
                    .filter(|l| !l.is_empty())
                    .map(|l| l.to_string())
                    .collect();
            }
        }
    }
    out
}

/// One Swift Testing `recorded an issue` line. Known issues and warnings are
/// worded differently and are not failures.
pub struct Issue {
    /// The function (`st()`) or the quoted display name, as the log prints it.
    pub name: String,
    /// The failing arguments of a parameterised test (`i → 2`).
    pub args: Option<String>,
    /// `File.swift:line:column`, empty when the line has none.
    pub loc: String,
    pub msg: String,
    /// The `↳` lines below it: the comment, then evaluated values.
    pub details: Vec<String>,
}

fn located_issue_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(
        &RE,
        r#"^\S+ +(?:Test|Suite) (?P<name>.+?) recorded an issue(?: with \d+ arguments? (?P<args>.+?))? at (?P<loc>[^:"]+?\.swift:\d+(?::\d+)?): (?P<msg>.*)$"#,
    )
}

fn unlocated_issue_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(
        &RE,
        r"^\S+ +(?:Test|Suite) (?P<name>.+?) recorded an issue(?: with \d+ arguments? (?P<args>.+))?: (?P<msg>.*)$",
    )
}

pub fn issues(text: &str) -> Vec<Issue> {
    let text = crate::ladder::strip_ansi(text);
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(c) = located_issue_regex()
            .captures(line)
            .or_else(|| unlocated_issue_regex().captures(line))
        else {
            continue;
        };
        let get = |name: &str| c.name(name).map(|m| m.as_str().to_string());
        // A thrown error's later lines are printed unindented.
        let thrown = get("msg").is_some_and(|m| m.starts_with("Caught error"));
        let details = lines[i + 1..]
            .iter()
            .take_while(|l| {
                !is_runner_line(l)
                    && (thrown
                        || l.is_empty()
                        || l.starts_with('↳')
                        || l.starts_with(char::is_whitespace))
            })
            .map(|l| l.trim_start_matches('↳').trim())
            .filter(|l| !l.is_empty());
        out.push(Issue {
            name: get("name").unwrap_or_default(),
            args: get("args"),
            loc: get("loc").unwrap_or_default(),
            msg: get("msg").unwrap_or_default(),
            details: capped(details),
        });
    }
    out
}

/// Start of the text a dying process prints about itself.
fn is_fatal_line(line: &str) -> bool {
    const MARKERS: &[&str] = &[
        "Fatal error",
        "Precondition failed",
        "Assertion failed",
        "*** Terminating app",
        "libc++abi:",
    ];
    MARKERS.iter().any(|m| line.contains(m))
}

/// The fatal message among `lines`: from the first fatal line to the next
/// runner line, capped.
pub fn fatal_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    capped(
        lines
            .skip_while(|l| !is_fatal_line(l))
            .take_while(|l| !is_runner_line(l))
            .filter(|l| !l.is_empty()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(id: &str, loc: &str, msg: &str) -> Failure {
        Failure {
            id: id.into(),
            loc: loc.into(),
            msg: msg.into(),
            trace: Vec::new(),
        }
    }

    const LOG: &str = "\
Test Case '-[DemoTests.GreeterXCTests testGreetingExact]' started.
/Users/dev/Demo/Tests/DemoTests/DemoTests.swift:6: error: -[DemoTests.GreeterXCTests testGreetingExact] : XCTAssertEqual failed: (\"Hello\") is not equal to (\"Hi\")
Test Case '-[DemoTests.GreeterXCTests testGreetingExact]' failed (0.001 seconds).
/Users/dev/Demo/Tests/DemoTests/DemoTests.swift:9: error: GreeterXCTests.testLinux : XCTAssertTrue failed
";

    #[test]
    fn fills_a_swiftpm_xunit_failure_from_the_log() {
        let mut fs = vec![failure(
            "DemoTests.GreeterXCTests.testGreetingExact",
            "",
            "failed",
        )];
        fill_from_log(&mut fs, LOG);
        assert_eq!(
            fs[0].loc,
            "/Users/dev/Demo/Tests/DemoTests/DemoTests.swift:6"
        );
        assert_eq!(
            fs[0].msg,
            "XCTAssertEqual failed: (\"Hello\") is not equal to (\"Hi\")"
        );
    }

    #[test]
    fn fills_only_the_location_of_an_xcresult_failure() {
        let mut fs = vec![failure(
            "DemoTests.GreeterXCTests/testGreetingExact()",
            "",
            "XCTAssertEqual failed: (\"Hello\") is not equal to (\"Hi\")",
        )];
        fill_from_log(&mut fs, LOG);
        assert_eq!(
            fs[0].loc,
            "/Users/dev/Demo/Tests/DemoTests/DemoTests.swift:6"
        );
        assert!(fs[0].msg.starts_with("XCTAssertEqual failed"));
    }

    #[test]
    fn corelibs_form_and_coloured_lines_match() {
        let mut fs = vec![failure("DemoTests.GreeterXCTests.testLinux", "", "")];
        fill_from_log(&mut fs, LOG);
        assert_eq!(fs[0].msg, "XCTAssertTrue failed");
        let coloured = "/p/T.swift:3: \x1b[1;31merror: \x1b[0m-[M.C testX] : boom\x1b[0m\n";
        let mut fs = vec![failure("M.C.testX", "", "failed")];
        fill_from_log(&mut fs, coloured);
        assert_eq!(
            (fs[0].loc.as_str(), fs[0].msg.as_str()),
            ("/p/T.swift:3", "boom")
        );
    }

    const THREE: &str = "\
Test Case '-[M.C testMulti]' started.
/p/T.swift:1: error: -[M.C testMulti] : XCTAssertEqual failed: first
/p/T.swift:2: error: -[M.C testMulti] : XCTAssertEqual failed: second
/p/T.swift:3: error: -[M.C testMulti] : failed - third
and its second line
Test Case '-[M.C testMulti]' failed (0.001 seconds).
";

    #[test]
    fn a_placeholder_failure_lists_every_assertion_once() {
        let mut fs = vec![failure("M.C.testMulti", "", "failure")];
        // Both streams are searched, and a repeated line adds nothing.
        fill_from_log(&mut fs, THREE);
        fill_from_log(&mut fs, THREE);
        assert_eq!(fs[0].loc, "/p/T.swift:1");
        assert_eq!(
            fs[0].msg,
            "XCTAssertEqual failed: first; /p/T.swift:2: XCTAssertEqual failed: second; \
             /p/T.swift:3: failed - third"
        );
        assert_eq!(fs[0].trace, vec!["and its second line"]);
    }

    #[test]
    fn many_assertions_are_capped_with_a_marker() {
        let log: String = (1..=14)
            .map(|i| format!("/p/T.swift:{i}: error: -[M.C testMany] : boom {i}\n"))
            .collect();
        let mut fs = vec![failure("M.C.testMany", "", "failed")];
        fill_from_log(&mut fs, &log);
        assert!(fs[0].msg.contains("boom 10"), "{}", fs[0].msg);
        assert!(!fs[0].msg.contains("boom 11"), "{}", fs[0].msg);
        assert!(
            fs[0].msg.ends_with("+4 more (see raw_log)"),
            "{}",
            fs[0].msg
        );
    }

    #[test]
    fn xcresult_rows_take_the_location_of_their_own_message() {
        // xcodebuild: the summary's message is real, so only `loc` is filled,
        // from the line that says the same thing.
        let mut fs = vec![
            failure("M.C/testMulti()", "", "XCTAssertEqual failed: second"),
            failure("M.C/testMulti()", "", "XCTAssertEqual failed: first"),
        ];
        fill_from_log(&mut fs, THREE);
        assert_eq!(fs[0].loc, "/p/T.swift:2");
        assert_eq!(fs[1].loc, "/p/T.swift:1");
        assert_eq!(fs[0].msg, "XCTAssertEqual failed: second");
        assert_eq!(fs[1].msg, "XCTAssertEqual failed: first");
        assert!(fs.iter().all(|f| f.trace.is_empty()));
    }

    #[test]
    fn a_repeated_message_reuses_its_own_line() {
        // Two destinations: both rows say the same, the log line is one.
        let mut fs = vec![
            failure("M.C/testMulti()", "", "XCTAssertEqual failed: second"),
            failure("M.C/testMulti()", "", "XCTAssertEqual failed: second"),
        ];
        fill_from_log(&mut fs, THREE);
        assert_eq!(fs[0].loc, "/p/T.swift:2");
        assert_eq!(fs[1].loc, "/p/T.swift:2");
    }

    #[test]
    fn every_placeholder_row_of_one_test_gets_the_same_text() {
        let log = "/p/T.swift:1: error: -[M.C testA] : failed - one\ntwo\n";
        let row = || failure("M.C.testA", "", "failed");
        let mut fs = vec![row(), row()];
        fill_from_log(&mut fs, log);
        for f in &fs {
            assert_eq!(f.msg, "failed - one");
            assert_eq!(f.trace, vec!["two"]);
        }
    }

    #[test]
    fn text_after_a_blank_line_is_kept() {
        let log = "/p/T.swift:1: error: -[M.C testA] : failed - one\n\nthree\nTest Case '-[M.C testA]' failed (0.1 seconds).\n";
        let mut fs = vec![failure("M.C.testA", "", "failed")];
        fill_from_log(&mut fs, log);
        assert_eq!(fs[0].trace, vec!["three"]);
        let fatal = fatal_lines("x.swift:1: Fatal error: SC1\n\nSC3 detail\n".lines());
        assert_eq!(fatal, vec!["x.swift:1: Fatal error: SC1", "SC3 detail"]);
    }

    #[test]
    fn unmatched_or_complete_failures_are_left_alone() {
        let mut fs = vec![
            failure("Other.Tests.testY", "", "failed"),
            failure(
                "DemoTests.GreeterXCTests.testGreetingExact",
                "a.swift:1",
                "real message",
            ),
        ];
        fill_from_log(&mut fs, LOG);
        assert_eq!((fs[0].loc.as_str(), fs[0].msg.as_str()), ("", "failed"));
        assert_eq!(
            (fs[1].loc.as_str(), fs[1].msg.as_str()),
            ("a.swift:1", "real message")
        );
    }
}
