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
use std::sync::OnceLock;

/// Most assertions listed in one failure's `msg`.
const MAX_ASSERTIONS: usize = 10;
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
        if out
            .iter()
            .any(|f| f.test == test && f.loc == loc && f.msg == msg)
        {
            continue;
        }
        let more = capped(
            lines[i + 1..]
                .iter()
                .copied()
                .take_while(|l| !l.is_empty() && !is_runner_line(l)),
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

/// The same test, allowing one side to carry a module prefix the other
/// lacks (`Class.method` vs `Module.Class.method`).
fn same_test(a: &str, b: &str) -> bool {
    a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}"))
}

/// Whether `id` (xunit or xcresult form) names the log's `test`.
pub fn names_test(id: &str, test: &str) -> bool {
    same_test(&normalise_id(id), test)
}

/// A message SwiftPM writes when it has none (`message="failed"`).
pub fn is_placeholder(msg: &str) -> bool {
    matches!(msg.trim(), "" | "failed" | "failure")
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
    let mut used = vec![false; lines.len()];
    for f in failures.iter_mut() {
        let id = normalise_id(&f.id);
        let hits: Vec<usize> = (0..lines.len())
            .filter(|&i| same_test(&id, &lines[i].test))
            .collect();
        let Some(&first) = hits.first() else {
            continue;
        };
        if is_placeholder(&f.msg) {
            if f.loc.is_empty() {
                f.loc = lines[first].loc.clone();
            }
            f.msg = joined_assertions(hits.iter().map(|&i| &lines[i]));
            f.trace
                .extend(hits.iter().flat_map(|&i| lines[i].more.clone()));
        } else if f.loc.is_empty() {
            let same = |i: &&usize| !used[**i] && f.msg.contains(lines[**i].msg.as_str());
            let best = hits
                .iter()
                .filter(same)
                .max_by_key(|&&i| lines[i].msg.len())
                .copied()
                .unwrap_or(first);
            used[best] = true;
            f.loc = lines[best].loc.clone();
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

/// Every XCTest case in one stream, in the order first seen.
pub fn cases(text: &str) -> Vec<Case> {
    let text = crate::ladder::strip_ansi(text);
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let mut out: Vec<Case> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(c) = case_regex().captures(line) else {
            continue;
        };
        let test = match (c.name("class"), c.name("method"), c.name("test")) {
            (Some(class), Some(method), _) => format!("{}.{}", class.as_str(), method.as_str()),
            (_, _, Some(t)) => t.as_str().to_string(),
            _ => continue,
        };
        let at = out.iter().position(|k| k.test == test).unwrap_or_else(|| {
            out.push(Case {
                test,
                outcome: None,
                output: Vec::new(),
            });
            out.len() - 1
        });
        match &c["what"] {
            "passed" => out[at].outcome = Some(Outcome::Passed),
            "failed" => out[at].outcome = Some(Outcome::Failed),
            "skipped" => out[at].outcome = Some(Outcome::Skipped),
            _ => {
                out[at].outcome = None;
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
        let details = lines[i + 1..]
            .iter()
            .take_while(|l| l.starts_with('↳') || l.starts_with(char::is_whitespace))
            .map(|l| l.trim_start_matches('↳').trim())
            .filter(|l| !l.is_empty());
        let get = |name: &str| c.name(name).map(|m| m.as_str().to_string());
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
            .take_while(|l| !l.is_empty() && !is_runner_line(l)),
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
