use super::pytest::parse_junit_named;
use super::report::{Failure, TestReport};
use super::xctest_log::{Case, Issue, Outcome, TestIndex};
use super::{basename, Adapter, ParseOutcome, Prepared};
use crate::runner::Captured;
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::{HashMap, HashSet};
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
/// Most candidate lines shown for an issue that could be several tests'.
const MAX_LOCS: usize = 10;
/// The same for a group so large that every one of its rows repeats them.
const MAX_WIDE_LOCS: usize = 3;
/// Above this many candidates a group's lines are cut harder.
const MAX_CANDIDATES: usize = 10;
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
    let xml_cases = evidence.swift_testing.as_deref();
    add_issues(report, &issues, xml_cases, &failed_names(&streams));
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
    let mut rows = TestIndex::new(report.failures.iter().map(|f| f.id.as_str()));
    for case in cases {
        if case.outcome == Some(Outcome::Failed) && rows.find(&case.test).is_empty() {
            let at = add_row(report, &case.test);
            rows.add(at, &case.test);
        }
    }
}

/// A message as both the log and the xunit file can spell it: the xunit
/// attribute turns a tab into a space, so runs of either count as one.
fn squash(line: &str) -> String {
    line.split([' ', '\t'])
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn first_line(text: &str) -> String {
    squash(text.lines().next().unwrap_or(""))
}

/// A message and its comment's first line.
type MessageKey = (String, Option<String>);

/// How an xunit message, `<msg> (error)[: comment]`, can read as the message
/// of a log line. Without the `(error)` marker a `: ` may end the message.
fn message_keys(xml: &str) -> Vec<MessageKey> {
    const MARKER: &str = " (error)";
    if let Some(at) = xml.find(MARKER) {
        let comment = xml[at + MARKER.len()..].strip_prefix(": ").map(first_line);
        return vec![(first_line(&xml[..at]), comment)];
    }
    let line = first_line(xml);
    let mut keys = Vec::new();
    if let Some((head, _)) = line.split_once(": ") {
        keys.push((head.to_string(), None));
    }
    keys.push((line, None));
    keys
}

/// The failing xunit cases, indexed so that no issue is compared with every
/// case.
struct CaseIndex<'a> {
    cases: &'a [XmlCase],
    by_name: HashMap<&'a str, Vec<usize>>,
    /// Cases holding a message, and how many times each holds it.
    by_message: HashMap<MessageKey, Vec<(usize, usize)>>,
    by_name_message: HashMap<(&'a str, MessageKey), Vec<usize>>,
}

impl<'a> CaseIndex<'a> {
    fn new(cases: &'a [XmlCase]) -> Self {
        let mut index = CaseIndex {
            cases,
            by_name: HashMap::new(),
            by_message: HashMap::new(),
            by_name_message: HashMap::new(),
        };
        for (c, case) in cases.iter().enumerate() {
            if case.msgs.is_empty() {
                continue;
            }
            index.by_name.entry(&case.name).or_default().push(c);
            for key in case.msgs.iter().flat_map(|m| message_keys(m)) {
                let holders = index.by_message.entry(key.clone()).or_default();
                match holders.last_mut() {
                    Some((last, times)) if *last == c => *times += 1,
                    _ => {
                        holders.push((c, 1));
                        index
                            .by_name_message
                            .entry((&case.name, key))
                            .or_default()
                            .push(c);
                    }
                }
            }
        }
        index
    }

    /// The key the xunit file would use for `issue`.
    fn key_of(&self, issue: &Issue) -> MessageKey {
        let message = squash(&issue.msg);
        let commented = (message.clone(), issue.details.first().map(|d| squash(d)));
        if commented.1.is_some() && self.by_message.contains_key(&commented) {
            commented
        } else {
            (message, None)
        }
    }
}

/// Which cases each issue may belong to. The log names a test by function or
/// display name, never by suite, so more than one can qualify.
struct Owners<'a> {
    /// Each distinct candidate list, once.
    sets: Vec<Vec<usize>>,
    /// Per issue, its list in `sets`; `None` when no case fits.
    of: Vec<Option<usize>>,
    /// Sets from here on hold issues whose text no case has.
    unfamiliar_from: usize,
    index: CaseIndex<'a>,
}

/// Whether the log prints this name for a display name.
fn is_display_name(name: &str) -> bool {
    name.starts_with('"')
}

impl<'a> Owners<'a> {
    fn new(issues: &[Issue], cases: &'a [XmlCase], failed: &HashSet<String>) -> Self {
        let mut owners = Owners {
            sets: Vec::new(),
            of: vec![None; issues.len()],
            unfamiliar_from: 0,
            index: CaseIndex::new(cases),
        };
        let matched = owners.match_messages(issues);
        owners.unfamiliar_from = owners.sets.len();
        owners.match_names(issues, matched, failed);
        owners
    }

    fn push(&mut self, set: Vec<usize>) -> Option<usize> {
        if set.is_empty() {
            return None;
        }
        self.sets.push(set);
        Some(self.sets.len() - 1)
    }

    /// Give each issue the cases that hold its message. Returns which cases
    /// some issue matched.
    fn match_messages(&mut self, issues: &[Issue]) -> Vec<bool> {
        // How many issues name a function and carry a message: a display
        // name cannot take what these already account for.
        let mut named: HashMap<(&str, String), usize> = HashMap::new();
        for issue in issues.iter().filter(|i| !is_display_name(&i.name)) {
            *named.entry((&issue.name, squash(&issue.msg))).or_default() += 1;
        }
        let mut known: HashMap<(Option<&str>, MessageKey), Option<usize>> = HashMap::new();
        let mut matched = vec![false; self.index.cases.len()];
        for (i, issue) in issues.iter().enumerate() {
            let name = (!is_display_name(&issue.name)).then_some(issue.name.as_str());
            let key = self.index.key_of(issue);
            let set = match known.get(&(name, key.clone())) {
                Some(set) => *set,
                None => {
                    let cases = match name {
                        Some(name) => self
                            .index
                            .by_name_message
                            .get(&(name, key.clone()))
                            .cloned()
                            .unwrap_or_default(),
                        None => self.untaken(&key, &named),
                    };
                    cases.iter().for_each(|&c| matched[c] = true);
                    let set = self.push(cases);
                    known.insert((name, key), set);
                    set
                }
            };
            self.of[i] = set;
        }
        matched
    }

    /// Cases with this message that the issues naming a function leave over.
    fn untaken(&self, key: &MessageKey, named: &HashMap<(&str, String), usize>) -> Vec<usize> {
        let taken = |c: usize| {
            let name = self.index.cases[c].name.as_str();
            named.get(&(name, key.0.clone())).copied().unwrap_or(0)
        };
        self.index
            .by_message
            .get(key)
            .into_iter()
            .flatten()
            .filter(|&&(c, times)| times > taken(c))
            .map(|&(c, _)| c)
            .collect()
    }

    /// An issue whose text no case holds goes to the cases it can still mean:
    /// those of its name, or for a display name those no issue matched. Only
    /// for a name the log says failed, as a test can print an issue line.
    fn match_names(&mut self, issues: &[Issue], matched: Vec<bool>, failed: &HashSet<String>) {
        let mut known: HashMap<Option<&str>, Option<usize>> = HashMap::new();
        for (i, issue) in issues.iter().enumerate() {
            if self.of[i].is_some() || !failed.contains(&issue.name) {
                continue;
            }
            let name = (!is_display_name(&issue.name)).then_some(issue.name.as_str());
            let set = match known.get(&name) {
                Some(set) => *set,
                None => {
                    let cases: Vec<usize> = match name {
                        Some(name) => self.index.by_name.get(name).cloned().unwrap_or_default(),
                        None => (0..matched.len())
                            .filter(|&c| !matched[c] && !self.index.cases[c].msgs.is_empty())
                            .collect(),
                    };
                    let set = self.push(cases);
                    known.insert(name, set);
                    set
                }
            };
            self.of[i] = set;
        }
    }
}

/// One issue as it appears in a failure row.
#[derive(Clone, PartialEq, Eq, Hash)]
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

/// `expr → false` under `Expectation failed: expr` says nothing new, nor does
/// the value of a `true` or `false` literal. An operand's value does.
fn restates(line: &str, message: &str) -> bool {
    let condition = message.strip_prefix("Expectation failed: ");
    line.rsplit_once(" \u{2192} ")
        .is_some_and(|(expression, value)| {
            matches!(value, "false" | "()")
                && (Some(expression) == condition || matches!(expression, "false" | "true"))
        })
}

fn value_lines(issue: &Issue) -> impl Iterator<Item = String> + '_ {
    issue.details[comment_lines(issue)..]
        .iter()
        .filter(|d| !restates(d, &issue.msg))
        .map(|d| format!("{}: {d}", issue.loc))
}

/// The first `max` of `items` joined, with a marker counting the rest.
fn capped_join(items: &[&str], max: usize, separator: &str) -> String {
    let mut out = items[..items.len().min(max)].join(separator);
    if items.len() > max {
        out.push_str(&format!(
            "{separator}\u{2026} +{} more (see raw_log)",
            items.len() - max
        ));
    }
    out
}

/// Most lines listed for a group shared by this many cases.
fn entry_cap(candidates: usize) -> usize {
    if candidates > MAX_CANDIDATES {
        MAX_WIDE_LOCS
    } else {
        MAX_LOCS
    }
}

/// The one entry every candidate of an ambiguous group gets: all the lines
/// it may be, none claimed.
fn group_entry(issues: &[&Issue], candidates: usize) -> Entry {
    let mut locs: Vec<&str> = issues.iter().map(|i| i.loc.as_str()).collect();
    locs.sort_unstable();
    locs.dedup();
    let texts: Vec<String> = issues.iter().map(|i| issue_text(i)).collect();
    let mut seen = HashSet::new();
    let texts: Vec<&str> = texts
        .iter()
        .map(String::as_str)
        .filter(|t| seen.insert(*t))
        .collect();
    let mut loc = capped_join(&locs, entry_cap(candidates), " | ");
    if locs.len() > 1 {
        loc.insert_str(0, "one of ");
    }
    Entry {
        loc,
        text: capped_join(&texts, MAX_ISSUES, " / "),
    }
}

/// Set a row's `loc` and `msg` from its entries; identical repeats collapse.
fn write_entries(row: &mut Failure, entries: Vec<Entry>) {
    let mut unique: Vec<(Entry, usize)> = Vec::new();
    let mut at: HashMap<Entry, usize> = HashMap::new();
    for entry in entries {
        match at.get(&entry) {
            Some(&i) => unique[i].1 += 1,
            None => {
                at.insert(entry.clone(), unique.len());
                unique.push((entry, 1));
            }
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

/// What one case's row gets from the log.
#[derive(Default)]
struct CaseIssues {
    /// Entries, each with the log position of its first issue.
    entries: Vec<(usize, Entry)>,
    trace: Vec<String>,
    /// Issues per message, to tell which xunit failures the log covers.
    covered: HashMap<String, usize>,
}

impl CaseIssues {
    fn cover(&mut self, issue: &Issue) {
        *self.covered.entry(squash(&issue.msg)).or_default() += 1;
    }

    /// The entries in log order, then the xunit failures no log line covers.
    fn into_row(mut self, case: &XmlCase, row: &mut Failure) {
        let mut extra = Vec::new();
        for msg in &case.msgs {
            let key = message_keys(msg)
                .into_iter()
                .map(|(message, _)| message)
                .find(|m| self.covered.get(m).is_some_and(|&n| n > 0));
            match key.and_then(|k| self.covered.get_mut(&k)) {
                Some(n) => *n -= 1,
                None => extra.push(msg),
            }
        }
        let unmatched: usize = self.covered.values().sum();
        let missing = extra.len().saturating_sub(unmatched);
        self.entries.sort_by_key(|(at, _)| *at);
        let mut entries: Vec<Entry> = self.entries.into_iter().map(|(_, e)| e).collect();
        entries.extend(extra.into_iter().take(missing).map(|msg| Entry {
            loc: String::new(),
            text: msg.clone(),
        }));
        write_entries(row, entries);
        row.trace.extend(self.trace);
    }
}

/// Sort the owned issues into their cases: an issue with one candidate is its
/// own entry, and those sharing several candidates become one entry.
fn issues_by_case(issues: &[Issue], owners: &Owners) -> Vec<CaseIssues> {
    let mut by_case: Vec<CaseIssues> = Vec::new();
    by_case.resize_with(owners.index.cases.len(), CaseIssues::default);
    let mut groups: Vec<Vec<usize>> = vec![Vec::new(); owners.sets.len()];
    for (i, issue) in issues.iter().enumerate() {
        let Some(set) = owners.of[i] else {
            continue;
        };
        match owners.sets[set].as_slice() {
            &[c] => {
                let entry = Entry {
                    loc: issue.loc.clone(),
                    text: issue_text(issue),
                };
                by_case[c].entries.push((i, entry));
                by_case[c].trace.extend(value_lines(issue));
                by_case[c].cover(issue);
            }
            _ => groups[set].push(i),
        }
    }
    for (set, members) in groups.iter().enumerate() {
        let Some(&first) = members.first() else {
            continue;
        };
        let mine: Vec<&Issue> = members.iter().map(|&i| &issues[i]).collect();
        let candidates = owners.sets[set].len();
        let mut entry = group_entry(&mine, candidates);
        // Text no case holds: the line may be any candidate's, so say so and
        // keep each case's own xunit message beside it.
        let unsure = set >= owners.unfamiliar_from;
        if unsure {
            entry.text = format!("(one of {candidates} candidate tests) {}", entry.text);
        }
        let shown = entry_cap(candidates);
        let mut trace: Vec<String> = mine
            .iter()
            .take(shown)
            .flat_map(|i| value_lines(i))
            .collect();
        let cut = mine
            .iter()
            .skip(shown)
            .filter(|i| value_lines(i).next().is_some())
            .count();
        if cut > 0 {
            trace.push(format!(
                "\u{2026} values of {cut} more issues omitted (see raw_log)"
            ));
        }
        for &c in &owners.sets[set] {
            by_case[c].entries.push((first, entry.clone()));
            by_case[c].trace.extend_from_slice(&trace);
            if !unsure {
                by_case[c].cover(mine[0]);
            }
        }
    }
    by_case
}

/// Give each Swift Testing failure every issue the log recorded for it, and
/// list issues the xunit file does not know as rows of their own.
///
/// `cases` is `None` without a usable xunit file. With one, a test it does
/// not list is added only if the log also says it failed: a test can print
/// the text of an issue line.
fn add_issues(
    report: &mut TestReport,
    issues: &[Issue],
    cases: Option<&[XmlCase]>,
    failed: &HashSet<String>,
) {
    let owners = Owners::new(issues, cases.unwrap_or_default(), failed);
    let mut rows: HashMap<String, usize> = HashMap::new();
    for (at, row) in report.failures.iter().enumerate() {
        rows.entry(row.id.clone()).or_insert(at);
    }
    for (case, mine) in owners
        .index
        .cases
        .iter()
        .zip(issues_by_case(issues, &owners))
    {
        let Some(&at) = rows.get(&case.id) else {
            continue;
        };
        // Nothing in the log: still list each xunit failure.
        if !mine.entries.is_empty() || case.msgs.len() > 1 {
            mine.into_row(case, &mut report.failures[at]);
        }
    }
    let unowned = issues
        .iter()
        .zip(&owners.of)
        .filter(|(issue, set)| set.is_none() && (cases.is_none() || failed.contains(&issue.name)))
        .map(|(issue, _)| issue);
    add_unowned_issues(report, unowned);
}

fn add_unowned_issues<'a>(report: &mut TestReport, issues: impl Iterator<Item = &'a Issue>) {
    let mut names: Vec<Vec<&Issue>> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    for issue in issues {
        let i = *at.entry(&issue.name).or_insert_with(|| {
            names.push(Vec::new());
            names.len() - 1
        });
        names[i].push(issue);
    }
    for mine in names {
        let row = add_row(report, &mine[0].name);
        let row = &mut report.failures[row];
        write_entries(
            row,
            mine.iter()
                .map(|i| Entry {
                    loc: i.loc.clone(),
                    text: issue_text(i),
                })
                .collect(),
        );
        row.trace = mine.iter().flat_map(|i| value_lines(i)).collect();
    }
}

/// Names the log reports as failed, tests and suites.
fn failed_names(streams: &[&str]) -> HashSet<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?m)^\S+ +(?:Test|Suite) (?P<name>.+?)(?: with \d+ test cases)? failed after ")
            .unwrap()
    });
    streams
        .iter()
        .flat_map(|s| {
            re.captures_iter(&crate::ladder::strip_ansi(s))
                .map(|c| c["name"].to_string())
                .collect::<Vec<_>>()
        })
        .collect()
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
    let unfinished: Vec<&Case> = cases.iter().filter(|c| c.outcome.is_none()).collect();
    // (test, signal code, the process held other tests too)
    let mut crashed: Vec<(String, Option<&str>, bool)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |test: &str, code, shared| {
        if seen.insert(test.to_string()) {
            crashed.push((test.to_string(), code, shared));
        }
    };
    let mut whole_process = false;
    for signal in signals.iter().filter(|s| !s.is_swift_testing()) {
        let code = Some(signal.code.as_str());
        match signal.xctest_case() {
            Some(test) => add(&test, code, false),
            None if unfinished.is_empty() => add("(crash)", code, true),
            None if !whole_process => {
                whole_process = true;
                unfinished.iter().for_each(|c| add(&c.test, code, true));
            }
            None => {}
        }
    }
    unfinished.iter().for_each(|c| add(&c.test, None, false));
    let mut outputs: HashMap<&str, &[String]> = HashMap::new();
    // The start that never finished holds the crash text.
    for case in unfinished.iter().copied().chain(cases) {
        outputs.entry(&case.test).or_insert(&case.output);
    }
    let mut rows = TestIndex::new(report.failures.iter().map(|f| f.id.as_str()));
    for (test, code, shared) in crashed {
        let output = outputs.get(test.as_str()).copied().unwrap_or_default();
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
        let at = rows.find(&test).first().copied().unwrap_or_else(|| {
            let at = add_row(report, &test);
            rows.add(at, &test);
            at
        });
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
            // The name whole, so a word like "failed" in it is not a result.
            r#"(?m)^\S+ +Test (?P<name>".+?"|`.+?`\(\S*\)|[^\s"`(]+\([^()\s]*\))(?: with \d+ test cases?)? (?:(?P<ran>passed|failed) after |(?P<what>started|skipped)\b)"#,
        )
        .unwrap()
    });
    re.captures_iter(&crate::ladder::strip_ansi(text))
        // An issue line whose message ends like a result line.
        .filter(|c| {
            let name = &c["name"];
            !name.contains("\" recorded a") && !name.contains(") recorded a")
        })
        .filter_map(|c| {
            let what = c.name("ran").or_else(|| c.name("what"))?;
            Some((c["name"].to_string(), what.as_str().to_string()))
        })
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
    let mut started: Vec<Option<&str>> = Vec::new();
    let mut running: HashMap<&str, Vec<usize>> = HashMap::new();
    for (name, what) in &events {
        if what == "started" {
            running.entry(name).or_default().push(started.len());
            started.push(Some(name));
        } else if let Some(at) = running.get_mut(name.as_str()).and_then(Vec::pop) {
            started[at] = None;
        }
    }
    let mut open: Vec<&str> = started.into_iter().flatten().collect();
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
            assert!(f.loc.starts_with("one of "), "{}", f.loc);
            assert!(f.loc.contains("More.swift:10:5"), "{}", f.loc);
            assert!(f.loc.contains("More.swift:14:5"), "{}", f.loc);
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

    /// A failed run with the given Swift Testing xunit cases and log.
    fn swift_testing_run(cases: &[(&str, &str, &str)], log: &str) -> TestReport {
        use std::os::unix::process::ExitStatusExt;
        let prepared = SwiftTest.prepare(argv(&["swift", "test"]));
        let path = prepared.artifact_path().unwrap();
        std::fs::remove_file(&path).unwrap();
        let xml: String = cases
            .iter()
            .map(|(class, name, msg)| {
                let msg = msg.replace('&', "&amp;").replace('"', "&quot;");
                format!(r#"<testcase classname="{class}" name="{name}" time="0.001"><failure message="{msg}"/></testcase>"#)
            })
            .collect();
        std::fs::write(
            swift_testing_sibling(&path),
            format!(r#"<testsuites><testsuite name="T" time="0.1">{xml}</testsuite></testsuites>"#),
        )
        .unwrap();
        let cap = Captured {
            stdout: log.into(),
            stderr: String::new(),
            status: std::process::ExitStatus::from_raw(1 << 8),
        };
        tests_of(SwiftTest.parse(&cap, &prepared).unwrap())
    }

    /// The log lines of one failing test with one issue.
    fn issue_log(name: &str, loc: &str, msg: &str) -> String {
        format!("✘ Test {name} recorded an issue at {loc}: {msg}\n✘ Test {name} failed after 0.001 seconds with 1 issue.\n")
    }

    #[test]
    fn a_tab_in_the_message_invents_no_row() {
        let r = tests_of(recorded("multiline"));
        assert_counts_match_rows(&r);
        assert!(
            !r.failures.iter().any(|f| f.id == "q()"),
            "{:#?}",
            r.failures
        );
        for id in ["LibTests.A.q()", "LibTests.B.q()"] {
            let loc = &row(&r, id).loc;
            assert!(loc.starts_with("one of "), "{loc}");
            assert!(loc.contains("Review.swift:10:6"), "{loc}");
            assert!(loc.contains("Review.swift:16:6"), "{loc}");
        }
    }

    #[test]
    fn swift_text_after_a_blank_line_is_listed() {
        let r = tests_of(recorded("multiline"));
        let has = |id: &str, want: &str| {
            let text = text_of(row(&r, id));
            assert!(text.contains(want), "{id} lacks {want}: {text}");
        };
        has("LibTests.blankRecord()", "AM4");
        has("LibTests.blankThrow()", "ERRLINE3");
        // The second value of the comparison follows a blank line.
        has("LibTests.blankValues()", "\"a\\nb\\n\\nd\" → \"a");
        has("LibTests.Z.testBlankFail", "XB4");
        has("LibTests.Z.testBlankThrow", "ERRLINE3");
    }

    #[test]
    fn an_unknown_name_with_different_text_adds_no_row() {
        // Same name in two suites, text the xunit file words differently.
        let log = issue_log("q()", "T.swift:4:1", "Caught error: LOG");
        let r = swift_testing_run(
            &[
                ("M.A", "q()", "Caught error: XML (error)"),
                ("M.B", "q()", "Caught error: XML (error)"),
            ],
            &log,
        );
        assert_eq!(r.failures.len(), 2, "{:#?}", r.failures);
        for id in ["M.A.q()", "M.B.q()"] {
            let f = row(&r, id);
            assert_eq!(f.loc, "T.swift:4:1");
            assert!(f.msg.contains("one of 2 candidate tests"), "{}", f.msg);
            assert!(f.msg.contains("Caught error: XML"), "{}", f.msg);
        }
    }

    #[test]
    fn a_display_name_with_different_text_adds_no_row() {
        let log = issue_log("\"shown\"", "T.swift:4:1", "Caught error: LOG");
        let r = swift_testing_run(&[("M", "a()", "Caught error: XML (error)")], &log);
        assert_eq!(r.failures.len(), 1, "{:#?}", r.failures);
        let f = row(&r, "M.a()");
        assert_eq!(f.loc, "T.swift:4:1");
        assert!(f.msg.contains("Caught error: LOG"), "{}", f.msg);
    }

    #[test]
    fn printed_issue_text_is_not_a_failure() {
        // A passing test printing an issue line: no result line says it failed.
        let log = format!(
            "✘ Test fake() recorded an issue at Fake.swift:1:1: spoof\n{}",
            issue_log("real()", "T.swift:4:1", "Expectation failed: x")
        );
        let r = swift_testing_run(&[("M", "real()", "Expectation failed: x (error)")], &log);
        assert_eq!(r.failures.len(), 1, "{:#?}", r.failures);
    }

    #[test]
    fn a_suite_issue_the_xunit_file_does_not_list_is_kept() {
        let log = "✘ Suite S recorded an issue at T.swift:2:1: Caught error: setup\n✘ Suite S failed after 0.001 seconds with 1 issue.\n";
        let r = swift_testing_run(&[("M", "real()", "Expectation failed: x (error)")], log);
        assert!(r.failures.iter().any(|f| f.id == "S"), "{:#?}", r.failures);
    }

    #[test]
    fn the_value_of_each_operand_is_kept() {
        let log =
            "✘ Test a() recorded an issue at T.swift:4:1: Expectation failed: ready && armed\n\
                   ↳ ready && armed → false\n\
                   ↳   ready → true\n\
                   ↳   armed → false\n\
                   ✘ Test a() failed after 0.001 seconds with 1 issue.\n";
        let r = swift_testing_run(
            &[("M", "a()", "Expectation failed: ready && armed (error)")],
            log,
        );
        let trace = &row(&r, "M.a()").trace;
        assert_eq!(
            trace,
            &["T.swift:4:1: ready → true", "T.swift:4:1: armed → false"]
        );
    }

    #[test]
    fn many_display_names_with_different_text_add_no_rows() {
        let names: Vec<String> = (0..11).map(|i| format!("a{i}()")).collect();
        let cases: Vec<(&str, &str, &str)> = names
            .iter()
            .map(|n| ("M", n.as_str(), "Caught error: XML (error)"))
            .collect();
        let log: String = (0..11)
            .map(|i| {
                issue_log(
                    &format!("\"shown {i}\""),
                    "T.swift:4:1",
                    "Caught error: LOG",
                )
            })
            .collect();
        let r = swift_testing_run(&cases, &log);
        assert_eq!((r.failed, r.failures.len()), (11, 11), "{:#?}", r.failures);
        assert!(r.failures[0].msg.contains("Caught error: LOG"));
        assert!(r.failures[0].msg.contains("Caught error: XML"));
    }

    #[test]
    fn a_thrown_error_followed_by_output_is_cut_with_a_marker() {
        let mut log = "✘ Test a() recorded an issue at T.swift:4:1: Caught error: E1\n".to_string();
        (0..50).for_each(|i| log.push_str(&format!("printed {i}\n")));
        log.push_str("✘ Test a() failed after 0.001 seconds with 1 issue.\n");
        let r = swift_testing_run(&[("M", "a()", "Caught error: E1 (error)")], &log);
        let f = row(&r, "M.a()");
        assert!(f.msg.contains("+42 lines omitted"), "{}", f.msg);
        assert!(!f.msg.contains("printed 20"), "{}", f.msg);
    }

    #[test]
    fn value_lines_that_only_restate_the_message_are_dropped() {
        let r = tests_of(recorded("issues"));
        let all: Vec<&String> = r.failures.iter().flat_map(|f| &f.trace).collect();
        for restated in ["i == 1 → false", "n == 1 → false", "false → ()"] {
            assert!(!all.iter().any(|l| l.ends_with(restated)), "{all:?}");
        }
        assert!(all.iter().any(|l| l.ends_with("i → 2")), "{all:?}");
    }

    #[test]
    fn many_equal_messages_give_each_case_one_capped_entry() {
        let names: Vec<String> = (0..300).map(|i| format!("f{i}()")).collect();
        let cases: Vec<(&str, &str, &str)> = names
            .iter()
            .map(|n| ("M", n.as_str(), "Expectation failed: x (error)"))
            .collect();
        let log: String = (0..300)
            .map(|i| {
                issue_log(
                    &format!("\"case {i}\""),
                    &format!("T.swift:{i}:5"),
                    "Expectation failed: x",
                )
            })
            .collect();
        let r = swift_testing_run(&cases, &log);
        assert_eq!(r.failures.len(), 300);
        let f = &r.failures[0];
        assert!(f.loc.contains("+297 more"), "{}", f.loc);
        assert!(f.loc.len() + f.msg.len() < 150, "{f:?}");
        // No issue printed a value, so there is nothing to mark as cut.
        assert!(f.trace.is_empty(), "{f:?}");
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
