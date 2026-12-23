use super::report::{Failure, TestReport};
use super::{basename, is_python_module, jvm_reports, Adapter, ParseOutcome, Prepared};
use crate::runner::Captured;
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;

pub struct Pytest;

/// Flags that make pytest informational (no test session, no junit xml).
const NON_TEST_FLAGS: &[&str] = &[
    "--version",
    "-V",
    "--help",
    "-h",
    "--collect-only",
    "--co",
    "--fixtures",
    "--markers",
    "--setup-plan",
    "--setup-only",
    "--fixtures-per-test",
];

/// Captured stdout/stderr/log lines attached to one failure, at most.
const MAX_CAPTURED_LINES: usize = 10;
/// Name prefix of the junit file we ask for, to tell it from the snapshot
/// taken of a user's file.
const OWN_REPORT: &str = "cartoon-junit-";

impl Adapter for Pytest {
    fn name(&self) -> &'static str {
        "pytest"
    }
    fn matches(&self) -> &'static str {
        "pytest | python -m pytest | uv run [-m] pytest | uvx pytest"
    }
    fn detect(&self, full: &[String]) -> bool {
        // Look past a `uv run` / `uvx` wrapper: uv forwards our appended flags
        // straight through to pytest, so detection is the only thing that needs
        // to see the inner command.
        let argv = super::strip_uv_run(full);
        // A shorter slice means a uv wrapper was stripped; only then is a
        // leading `-m pytest` (uv's own module form) a pytest invocation.
        let uv_wrapped = argv.len() != full.len();
        let is_pytest = argv
            .first()
            .map(|a| basename(a) == "pytest")
            .unwrap_or(false)
            || is_python_module(argv, "pytest")
            || (uv_wrapped && super::is_module_run(argv, "pytest"));
        // Informational invocations run no tests, so pytest exits before
        // writing junit xml — injecting it only buys a parse warning.
        is_pytest && !argv.iter().any(|a| NON_TEST_FLAGS.contains(&a.as_str()))
    }
    fn prepare(&self, mut argv: Vec<String>) -> Prepared {
        if let Some(user) = user_junit_path(&argv) {
            // The user wants the junit file themselves: parse() reads their
            // path rather than injecting a second one that would steal it.
            // Note what it looks like now: an earlier run may have left it.
            let artifact = jvm_reports::snapshot(&[user]);
            return Prepared { argv, artifact };
        }
        let artifact = tempfile::Builder::new()
            .prefix(OWN_REPORT)
            .suffix(".xml")
            .tempfile()
            .ok();
        if let Some(f) = &artifact {
            argv.push(format!("--junit-xml={}", f.path().display()));
            argv.push("--override-ini=junit_family=legacy".into());
            // Captured stdout/stderr/logging of each test, so a failing
            // test's prints reach the report (attached to failures only).
            if !argv.iter().any(|a| a.contains("junit_logging")) {
                argv.push("--override-ini=junit_logging=all".into());
            }
        }
        Prepared {
            argv,
            artifact: artifact.map(super::Artifact::File),
        }
    }
    fn native_stdout(&self, user_argv: &[String], captured: &Captured) -> Option<String> {
        // Our injected `--junit-xml` makes pytest print a
        // `generated xml file: …/cartoon-junit-….xml` line the user's own
        // run would not have; the baseline (and any passthrough) omits it.
        if user_junit_path(user_argv).is_some() {
            return None;
        }
        Some(strip_injected_junit_line(&captured.stdout))
    }
    fn parse(&self, captured: &Captured, prepared: &Prepared) -> Result<ParseOutcome> {
        let path = report_path(prepared)?;
        let xml = std::fs::read_to_string(&path).context("junit xml missing")?;
        let mut report = parse_junit_with(&xml, "pytest", &captured.stdout)?;
        // Session-level outcomes the junit xml never records.
        add_session_failures(&mut report, &captured.stdout);
        Ok(ParseOutcome {
            report: super::AdapterReport::Tests(report),
            // stdout was pytest's human report — consumed. stderr may hold
            // user warnings the agent needs.
            passthrough_stdout: None,
            passthrough_stderr: (!captured.stderr.is_empty()).then(|| captured.stderr.clone()),
        })
    }
}

/// The junit file to read: the temp file we named, or the user's own when
/// this run wrote it. A run that dies first leaves the previous run's file.
fn report_path(prepared: &Prepared) -> Result<PathBuf> {
    let ours = prepared.artifact_path().filter(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(OWN_REPORT))
    });
    if let Some(path) = ours {
        return Ok(path);
    }
    let user = user_junit_path(&prepared.argv).context("pytest adapter has no junit artifact")?;
    let written = jvm_reports::written_this_run(prepared, std::slice::from_ref(&user))?;
    anyhow::ensure!(!written.is_empty(), "junit xml not written by this run");
    Ok(user)
}

/// A user-supplied `--junit-xml`/`--junitxml` path (`=` or two-token form).
fn strip_injected_junit_line(stdout: &str) -> String {
    stdout
        .split_inclusive('\n')
        .filter(|l| !(l.contains("generated xml file:") && l.contains("cartoon-junit-")))
        .collect()
}

fn user_junit_path(argv: &[String]) -> Option<PathBuf> {
    for (i, a) in argv.iter().enumerate() {
        for flag in ["--junit-xml", "--junitxml"] {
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

/// Reasons a run failed that live only in pytest's terminal summary:
/// `pytest.exit()` / KeyboardInterrupt banners (`!!!! … !!!!`) and an unmet
/// `--cov-fail-under`. Each becomes a failure, so a run that stopped
/// early or missed coverage never looks like a clean pass.
pub fn add_session_failures(report: &mut TestReport, stdout: &str) {
    static BANG: OnceLock<Regex> = OnceLock::new();
    let bang = BANG.get_or_init(|| Regex::new(r"^!{3,} (.+?) !{3,}$").unwrap());
    let mut extra = Vec::new();
    for line in stdout.lines().map(str::trim_end) {
        if let Some(c) = bang.captures(line) {
            let reason = c[1].to_string();
            // Already explained by the failures in the report.
            let explained = report.failed > 0
                && ((reason.starts_with("Interrupted: ") && reason.contains("during collection"))
                    || reason.starts_with("stopping after "));
            if !explained {
                extra.push(("(session)", reason));
            }
        } else if line.starts_with("FAIL Required test coverage") {
            extra.push(("(coverage)", line.to_string()));
        }
    }
    for (id, msg) in extra {
        report.failed += 1;
        report.failures.push(Failure {
            id: id.into(),
            loc: String::new(),
            msg,
            trace: Vec::new(),
        });
    }
}

/// Captured output (`<system-out>`/`<system-err>`) of a failed testcase as
/// `[stdout] …` lines: pytest's `--- Captured Out ---` headers become the
/// label, blank lines go. Bounded to the last `MAX_CAPTURED_LINES`.
fn captured_output(case: roxmltree::Node) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for node in case
        .children()
        .filter(|c| c.has_tag_name("system-out") || c.has_tag_name("system-err"))
    {
        let mut label = if node.has_tag_name("system-out") {
            "stdout"
        } else {
            "stderr"
        };
        for line in node.text().unwrap_or("").lines() {
            let t = line.trim_end();
            if t.trim().is_empty() {
                continue;
            }
            if let Some(h) = captured_header(t) {
                label = h;
                continue;
            }
            out.push(format!("[{label}] {t}"));
        }
    }
    if out.len() > MAX_CAPTURED_LINES {
        let extra = out.len() - MAX_CAPTURED_LINES;
        out.drain(..extra);
        out.insert(
            0,
            format!("\u{2026} +{extra} captured lines omitted (see raw_log)"),
        );
    }
    out
}

/// `----- Captured Out -----` → "stdout" (also Err → stderr, Log → log).
fn captured_header(line: &str) -> Option<&'static str> {
    let t = line.trim().trim_matches('-').trim();
    match t {
        "Captured Out" => Some("stdout"),
        "Captured Err" => Some("stderr"),
        "Captured Log" => Some("log"),
        _ => None,
    }
}

pub fn parse_junit(xml: &str) -> Result<TestReport> {
    parse_junit_named(xml, "pytest")
}

pub fn parse_junit_named(xml: &str, runner: &'static str) -> Result<TestReport> {
    parse_junit_with(xml, runner, "")
}

/// `stdout` is pytest's terminal report: the only record of which
/// parameters each failed subtest had.
fn parse_junit_with(xml: &str, runner: &'static str, stdout: &str) -> Result<TestReport> {
    let stdout = crate::ladder::strip_ansi(stdout);
    let doc = roxmltree::Document::parse(xml).context("invalid junit xml")?;
    // pytest's junit-xml writes a 0-based `line`; every other producer
    // (phpunit, gradle, swift) follows the spec's 1-based convention.
    let line_offset: i64 = if runner == "pytest" { 1 } else { 0 };
    let mut duration_s = 0.0;
    for suite in doc.descendants().filter(|n| n.has_tag_name("testsuite")) {
        duration_s += suite
            .attribute("time")
            .and_then(|t| t.parse::<f64>().ok())
            .unwrap_or(0.0);
    }
    let (mut total, mut passed, mut failed, mut skipped) = (0u64, 0u64, 0u64, 0u64);
    let mut failures = Vec::new();
    let mut labels_by_case = if runner == "pytest" {
        subtest_labels(&stdout, &doc)
    } else {
        HashMap::new()
    };
    let mut seen = HashSet::new();
    for case in doc.descendants().filter(|n| n.has_tag_name("testcase")) {
        // `pytest.exit()` mid-run leaves a bare `<testcase time="0.000" />`
        // for the interrupted test: not a test that passed.
        let Some(name) = case.attribute("name") else {
            continue;
        };
        let file = case.attribute("file").unwrap_or("");
        let first_of_test = seen.insert((file, case.attribute("classname"), name));
        let line = case
            .attribute("line")
            .and_then(|l| l.parse::<i64>().ok())
            .map(|l| l + line_offset);
        let id = if file.is_empty() {
            format!("{}.{}", case.attribute("classname").unwrap_or(""), name)
        } else {
            format!("{file}::{name}")
        };
        let mut fail_nodes: Vec<_> = case
            .children()
            .filter(|c| c.has_tag_name("failure") || c.has_tag_name("error"))
            .collect();
        // pytest writes one element per failed subtest into the testcase,
        // then a `contains N failed subtests` total; each is its own row.
        // Other producers' testcases stay one row each.
        let mut failed_subtests = None;
        if runner != "pytest" {
            fail_nodes.truncate(1);
        } else if fail_nodes.len() > 1 {
            fail_nodes.retain(|n| {
                let total = subtest_total(n.attribute("message").unwrap_or(""));
                failed_subtests = failed_subtests.or(total);
                total.is_none()
            });
        }
        // `total` counts tests, as pytest does: a subtest is a row, not a
        // test, and a failed test's teardown error arrives as a second
        // testcase. So `passed + failed + skipped` can exceed `total`, while
        // `failed` stays equal to the rows shown.
        if first_of_test || !(runner == "pytest" && is_teardown_error(&fail_nodes)) {
            total += 1;
        }
        if !fail_nodes.is_empty() {
            failed += fail_nodes.len() as u64;
            let loc = match line {
                Some(l) if !file.is_empty() => format!("{file}:{l}"),
                _ => file.to_string(),
            };
            let mut labels = labels_by_case.remove(&case.id()).unwrap_or_default();
            // Subtests report before their test, so labels go to the first
            // `<failure>` elements. More labels than those, or fewer than the
            // failed subtests (a summary line that did not parse): pairing by
            // position would name the wrong rows. With no total, the test
            // itself failed too and takes one element.
            let failure_count = fail_nodes
                .iter()
                .filter(|n| n.has_tag_name("failure"))
                .count();
            let subtests = failed_subtests.unwrap_or(failure_count.saturating_sub(1));
            if labels.len() > failure_count || labels.len() < subtests {
                labels.clear();
            }
            let mut labels = labels.into_iter();
            let mut output = captured_output(case);
            for node in fail_nodes {
                let label = node
                    .has_tag_name("failure")
                    .then(|| labels.next())
                    .flatten();
                let (msg, mut trace) = failure_text(node, name);
                trace.append(&mut output);
                failures.push(Failure {
                    id: match label {
                        Some(label) => format!("{id} {label}"),
                        None => id.clone(),
                    },
                    loc: loc.clone(),
                    msg,
                    trace,
                });
            }
        } else if case.children().any(|c| c.has_tag_name("skipped")) {
            skipped += 1;
        } else {
            passed += 1;
        }
    }
    if total == 0 {
        anyhow::bail!("junit xml contained no testcases");
    }
    Ok(TestReport {
        runner,
        total,
        passed,
        failed,
        skipped,
        duration_s,
        failures,
    })
}

/// Message and trimmed traceback of one `<failure>`/`<error>` element.
fn failure_text(fail: roxmltree::Node, name: &str) -> (String, Vec<String>) {
    let mut msg = fail
        .attribute("message")
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let trace = super::report::trim_trace(fail.text().unwrap_or(""));
    // "collection failure" hides the real error (ImportError etc.);
    // promote pytest's `E ...` exception line to msg — for a
    // SyntaxError that is `E   SyntaxError: …`, not the `E   File
    // "…", line 2` lines before it.
    if msg.is_empty() || msg == "collection failure" {
        let e_lines = || trace.iter().filter(|l| l.starts_with("E "));
        let is_exc = |l: &&String| is_exception_line(l[1..].trim_start());
        if let Some(e) = e_lines().find(is_exc).or_else(|| e_lines().next()) {
            msg = e[1..].trim_start().to_string();
        }
    }
    // Producers without a `message` attribute (phpunit, some JVM
    // runners) put the message in the element text, often after a
    // `Class::method` header line: use the first line that is not it.
    if msg.is_empty() {
        let header_suffix = format!("::{name}");
        if let Some(first) = trace.iter().find(|l| !l.ends_with(&header_suffix)) {
            msg = first.clone();
        }
    }
    (msg, trace)
}

/// The N of pytest's `contains N failed subtests` element.
fn subtest_total(message: &str) -> Option<usize> {
    static TOTAL: OnceLock<Regex> = OnceLock::new();
    TOTAL
        .get_or_init(|| Regex::new(r"^contains (\d+) failed subtests?$").unwrap())
        .captures(message)?[1]
        .parse()
        .ok()
}

/// A testcase's classes (`TestA.TestB`, empty for a module-level test).
fn test_classes<'a>(case: roxmltree::Node<'a, '_>) -> &'a str {
    let file = case.attribute("file").unwrap_or("");
    let module = file.trim_end_matches(".py").replace('/', ".");
    case.attribute("classname")
        .and_then(|c| c.strip_prefix(&module))
        .map_or("", |c| c.trim_start_matches('.'))
}

fn is_teardown_error(fail_nodes: &[roxmltree::Node]) -> bool {
    !fail_nodes.is_empty()
        && fail_nodes.iter().all(|n| {
            n.has_tag_name("error")
                && n.attribute("message")
                    .is_some_and(|m| m.starts_with("failed on teardown"))
        })
}

/// Testcases with a `<failure>`, keyed by the dotted ids pytest's terminal
/// report can name them by. Built once: a run can have thousands of both.
#[derive(Default)]
struct FailedCases {
    /// `classname.name`.
    by_id: HashMap<String, Vec<roxmltree::NodeId>>,
    /// A `classname.name` missing leading parts → the one full id ending so,
    /// `None` when several do.
    by_tail: HashMap<String, Option<String>>,
    /// `Class.name`, as a section header prints it.
    by_domain: HashMap<String, Vec<roxmltree::NodeId>>,
}

impl FailedCases {
    fn index(doc: &roxmltree::Document) -> Self {
        let mut cases = Self::default();
        let failed = doc.descendants().filter(|n| {
            n.has_tag_name("testcase") && n.children().any(|c| c.has_tag_name("failure"))
        });
        for case in failed {
            let (Some(classname), Some(name)) =
                (case.attribute("classname"), case.attribute("name"))
            else {
                continue;
            };
            let id = format!("{classname}.{name}");
            let tails: Vec<String> = classname
                .match_indices('.')
                .map(|(i, _)| format!("{}.{name}", &classname[i + 1..]))
                .collect();
            for tail in &tails {
                cases
                    .by_tail
                    .entry(tail.clone())
                    .and_modify(|full| {
                        if full.as_deref() != Some(id.as_str()) {
                            *full = None;
                        }
                    })
                    .or_insert_with(|| Some(id.clone()));
            }
            // With a `file` the module is known, so the classes are exact.
            // Without one (xunit2) any tail of the classname may be them.
            let domains = if case.attribute("file").is_some() {
                let classes = test_classes(case);
                if classes.is_empty() {
                    vec![name.to_string()]
                } else {
                    vec![format!("{classes}.{name}")]
                }
            } else {
                tails.into_iter().chain([name.to_string()]).collect()
            };
            for domain in domains {
                cases.by_domain.entry(domain).or_default().push(case.id());
            }
            cases.by_id.entry(id).or_default().push(case.id());
        }
        cases
    }

    /// The testcases a `path::Class::name` node id stands for. The path is
    /// relative to the working directory and the classname to pytest's
    /// rootdir, so either may have more leading parts than the other.
    fn find(&self, path: &str, node: &str) -> Option<&[roxmltree::NodeId]> {
        let mut path = path;
        while let Some(rest) = path.strip_prefix("../").or_else(|| path.strip_prefix("./")) {
            path = rest;
        }
        let module = path.strip_suffix(".py")?.replace('/', ".");
        // Parameters are copied as they are: they may hold `::` themselves.
        let (names, params) = node.split_at(node.find('[').unwrap_or(node.len()));
        let id = format!("{module}.{}{params}", names.replace("::", "."));
        let found = self.by_id.get(&id).or_else(|| {
            let full = self.by_tail.get(&id)?.as_ref()?;
            self.by_id.get(full)
        });
        found
            .or_else(|| {
                id[..module.len()]
                    .match_indices('.')
                    .find_map(|(i, _)| self.by_id.get(&id[i + 1..]))
            })
            .map(Vec::as_slice)
    }

    /// Splits `[msg] (k=v) path::Class::name - error` into its label and the
    /// testcases it names. Labels hold spaces, `::` and ` - ` too.
    fn summary_line<'l>(&self, line: &'l str) -> Option<(&'l str, &[roxmltree::NodeId])> {
        line.match_indices("::").find_map(|(i, _)| {
            let start = line[..i].rfind(' ')?;
            let path = &line[start + 1..i];
            let rest = &line[i + 2..];
            rest.match_indices(" - ")
                .map(|(end, _)| end)
                .chain([rest.len()])
                .find_map(|end| self.find(path, &rest[..end]))
                .map(|cases| (line[..start].trim(), cases))
        })
    }
}

/// The `[msg] (k=v)` of each testcase's failed subtests, in run order: from
/// the `SUBFAILED… path::test` summary lines, or, when the run printed none
/// (`-rs`), from the `___ test [msg] (k=v) ___` section headers.
fn subtest_labels(
    stdout: &str,
    doc: &roxmltree::Document,
) -> HashMap<roxmltree::NodeId, Vec<String>> {
    let cases = FailedCases::index(doc);
    let mut labels: HashMap<roxmltree::NodeId, Vec<String>> = HashMap::new();
    let mut has_summary = false;
    for line in stdout.lines() {
        let Some(line) = line.trim_end().strip_prefix("SUBFAILED") else {
            continue;
        };
        has_summary = true;
        // A line naming several testcases labels none: it is only one of them.
        if let Some((label, [id])) = cases.summary_line(line) {
            labels.entry(*id).or_default().push(label.to_string());
        }
    }
    if has_summary {
        return labels;
    }
    for line in stdout.lines() {
        let Some(title) = line.trim_end().strip_prefix('_') else {
            continue;
        };
        let title = title.trim_matches('_').trim();
        // Headers name no file: use one only when one testcase answers to it.
        let named = title.match_indices(' ').find_map(|(i, _)| {
            let label = &title[i + 1..];
            if !label.starts_with(['[', '(']) {
                return None;
            }
            match cases.by_domain.get(&title[..i])?.as_slice() {
                [id] => Some((*id, label)),
                _ => None,
            }
        });
        if let Some((id, label)) = named {
            labels.entry(id).or_default().push(label.to_string());
        }
    }
    labels
}

/// `SyntaxError: …`, `ModuleNotFoundError: …`, `pkg.CustomException: …`.
fn is_exception_line(t: &str) -> bool {
    static EXC: OnceLock<Regex> = OnceLock::new();
    EXC.get_or_init(|| {
        Regex::new(r"^[A-Za-z_][A-Za-z0-9_.]*(Error|Exception|Failure|Exit|Interrupt)\b").unwrap()
    })
    .is_match(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_fixture(name: &str) -> crate::adapters::report::TestReport {
        let path = format!(
            "{}/tests/fixtures/pytest/{}",
            env!("CARGO_MANIFEST_DIR"),
            name
        );
        parse_junit(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn native_view_drops_only_our_generated_xml_line() {
        let out = "1 failed in 0.01s\n- generated xml file: /tmp/cartoon-junit-ab.xml -\n- generated xml file: mine.xml -\n";
        assert_eq!(
            strip_injected_junit_line(out),
            "1 failed in 0.01s\n- generated xml file: mine.xml -\n"
        );
    }

    #[test]
    fn prepare_appends_junit_flag() {
        let p = Pytest.prepare(vec!["pytest".into(), "-q".into()]);
        assert_eq!(p.argv[0], "pytest");
        assert_eq!(p.argv[1], "-q");
        assert!(p.argv[2].starts_with("--junit-xml="));
        assert_eq!(p.argv[3], "--override-ini=junit_family=legacy");
        assert_eq!(p.argv[4], "--override-ini=junit_logging=all");
        assert!(p.artifact.is_some());
    }

    #[test]
    fn prepare_keeps_a_user_junit_logging_choice() {
        let p = Pytest.prepare(argv(&["pytest", "-o", "junit_logging=system-err"]));
        assert_eq!(
            p.argv
                .iter()
                .filter(|a| a.contains("junit_logging"))
                .count(),
            1,
            "{:?}",
            p.argv
        );
    }

    #[test]
    fn user_junit_xml_path_is_reused_not_stolen() {
        for a in [
            argv(&["pytest", "--junit-xml=out/r.xml"]),
            argv(&["pytest", "--junitxml", "out/r.xml", "-q"]),
        ] {
            let p = Pytest.prepare(a.clone());
            assert_eq!(p.argv, a, "nothing injected");
            let user = PathBuf::from("out/r.xml");
            assert_ne!(p.artifact_path(), Some(user.clone()), "not ours to delete");
            assert_eq!(user_junit_path(&p.argv), Some(user));
        }
        assert_eq!(user_junit_path(&argv(&["pytest", "-q"])), None);
    }

    #[test]
    fn parse_reads_the_user_junit_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.xml");
        let prepared = Pytest.prepare(vec![
            "pytest".into(),
            format!("--junitxml={}", path.display()),
        ]);
        // The run writes the file.
        std::fs::write(&path, fixture_text("mixed.xml")).unwrap();
        let out = Pytest.parse(&captured("", false), &prepared).unwrap();
        match out.report {
            crate::adapters::AdapterReport::Tests(r) => assert_eq!(r.failed, 1),
            _ => panic!("expected a test report"),
        }
    }

    fn captured(stdout: &str, ok: bool) -> Captured {
        let status = std::process::Command::new(if ok { "true" } else { "false" })
            .status()
            .unwrap();
        Captured {
            stdout: stdout.into(),
            stderr: String::new(),
            status,
        }
    }

    fn fixture_text(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/pytest/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn pytest_exit_mid_run_is_a_failure_not_a_pass() {
        // Real pytest 9: `pytest.exit()` in the second of three tests.
        let mut r = parse_fixture("session-exit.xml");
        // The bare <testcase/> pytest leaves for the aborted test is skipped.
        assert_eq!((r.total, r.passed, r.failed), (1, 1, 0));
        add_session_failures(&mut r, &fixture_text("session-exit.stdout.txt"));
        assert_eq!(r.failed, 1);
        assert_eq!(
            r.failures[0].msg,
            "_pytest.outcomes.Exit: database not reachable, aborting run"
        );
    }

    #[test]
    fn unmet_cov_fail_under_is_a_failure() {
        let mut r = parse_fixture("cov-fail-under.xml");
        add_session_failures(&mut r, &fixture_text("cov-fail-under.stdout.txt"));
        assert_eq!((r.passed, r.failed), (1, 1));
        assert_eq!(r.failures[0].id, "(coverage)");
        assert_eq!(
            r.failures[0].msg,
            "FAIL Required test coverage of 95% not reached. Total coverage: 50.00%"
        );
    }

    #[test]
    fn collection_interrupt_banner_is_not_repeated() {
        let mut r = parse_fixture("collect-syntax-error.xml");
        add_session_failures(&mut r, &fixture_text("collect-syntax-error.stdout.txt"));
        assert_eq!(r.failed, 1, "{:?}", r.failures);
    }

    #[test]
    fn collection_syntax_error_msg_is_the_syntax_error_line() {
        let r = parse_fixture("collect-syntax-error.xml");
        let f = &r.failures[0];
        assert_eq!(f.msg, "SyntaxError: '(' was never closed");
        assert!(
            !f.trace.iter().any(|l| l.contains("<frozen")),
            "{:?}",
            f.trace
        );
        assert!(!f.trace.iter().any(|l| l == "???"), "{:?}", f.trace);
    }

    #[test]
    fn failing_test_carries_its_captured_output_passing_one_does_not() {
        let r = parse_fixture("captured-output.xml");
        assert_eq!(r.failures.len(), 1);
        let t = &r.failures[0].trace;
        assert!(
            t.contains(&"[stdout] computed total = 41".to_string()),
            "{t:?}"
        );
        assert!(t.contains(&"[stderr] warning text".to_string()), "{t:?}");
        assert!(!t.iter().any(|l| l.contains("Captured")), "{t:?}");
    }

    #[test]
    fn captured_output_is_bounded() {
        let body: String = (0..30).map(|i| format!("line {i}\n")).collect();
        let xml = format!(
            r#"<testsuite><testcase name="t" file="t.py" line="1"><failure message="boom">E boom</failure><system-out>{body}</system-out></testcase></testsuite>"#
        );
        let r = parse_junit(&xml).unwrap();
        let t = &r.failures[0].trace;
        assert!(t.contains(&"[stdout] line 29".to_string()), "{t:?}");
        assert!(!t.contains(&"[stdout] line 0".to_string()), "{t:?}");
        assert!(
            t.iter().any(|l| l.contains("+20 captured lines omitted")),
            "{t:?}"
        );
    }

    /// Real pytest 9: built-in `subtests` (one also with a failure of the
    /// parent test), `unittest` subTests and a teardown error.
    fn subtests_run(stdout: &str) -> crate::adapters::report::TestReport {
        subtests_run_of("subtests.xml", stdout)
    }

    fn subtests_run_of(fixture: &str, stdout: &str) -> crate::adapters::report::TestReport {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.xml");
        let prepared = Pytest.prepare(vec![
            "pytest".into(),
            format!("--junitxml={}", path.display()),
        ]);
        std::fs::write(&path, fixture_text(fixture)).unwrap();
        match Pytest
            .parse(&captured(stdout, false), &prepared)
            .unwrap()
            .report
        {
            crate::adapters::AdapterReport::Tests(r) => r,
            _ => panic!("expected a test report"),
        }
    }

    fn rows(r: &crate::adapters::report::TestReport) -> Vec<(&str, &str)> {
        r.failures
            .iter()
            .map(|f| (f.id.as_str(), f.msg.as_str()))
            .collect()
    }

    const SUBTEST_ROWS: &[(&str, &str)] = &[
        (
            "test_s.py::test_regions [regional check] (region='r1')",
            "AssertionError: odd 1",
        ),
        (
            "test_s.py::test_regions [regional check] (region='r3')",
            "AssertionError: odd 3",
        ),
        (
            "test_s.py::test_regions [regional check] (region='r5')",
            "AssertionError: odd 5",
        ),
        (
            "test_s.py::test_zones (zone='a - b')",
            "AssertionError: zone down",
        ),
        ("test_s.py::test_zones", "RuntimeError: parent broke too"),
        ("test_s.py::test_sub (n=1)", "AssertionError: 1 != 0"),
        ("test_s.py::test_sub (n=2)", "AssertionError: 2 != 0"),
        ("test_s.py::test_teardown", "AssertionError: body failed"),
        (
            "test_s.py::test_teardown",
            "failed on teardown with \"OSError: teardown failed\"",
        ),
    ];

    #[test]
    fn every_failing_subtest_is_a_row_with_its_parameters() {
        let r = subtests_run(&fixture_text("subtests.stdout.txt"));
        assert_eq!(rows(&r), SUBTEST_ROWS);
        assert_eq!(r.failed as usize, r.failures.len());
        // `total` counts tests (5), not rows: with subtests and a teardown
        // error, passed + failed + skipped is larger.
        assert_eq!((r.total, r.passed, r.failed), (5, 1, 9));
        // The testcase's captured output is attached once.
        let out = crate::adapters::report::render(&r, 20);
        assert_eq!(out.matches("[stdout] uu").count(), 1, "got:\n{out}");
    }

    #[test]
    fn subtest_parameters_come_from_section_headers_without_a_summary() {
        // `-rs` and friends drop the `SUBFAILED …` summary lines.
        let stdout: String = fixture_text("subtests.stdout.txt")
            .lines()
            .filter(|l| !l.starts_with("SUBFAILED"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(rows(&subtests_run(&stdout)), SUBTEST_ROWS);
    }

    /// A user's `--junitxml` keeps pytest's default xunit2 family, whose
    /// testcases name no file.
    #[test]
    fn subtest_parameters_are_found_without_a_file_attribute() {
        let stdout = fixture_text("subtests.stdout.txt");
        let labelled: Vec<String> = subtests_run_of("subtests-xunit2.xml", &stdout)
            .failures
            .iter()
            .map(|f| f.id.clone())
            .collect();
        assert_eq!(
            labelled[0],
            "test_s.test_regions [regional check] (region='r1')"
        );
        assert_eq!(labelled[3], "test_s.TestZones.test_zones (zone='a - b')");
        assert_eq!(labelled[6], "test_s.Legacy.test_sub (n=2)");
        let headers_only: String = stdout
            .lines()
            .filter(|l| !l.starts_with("SUBFAILED"))
            .map(|l| format!("{l}\n"))
            .collect();
        let r = subtests_run_of("subtests-xunit2.xml", &headers_only);
        assert_eq!(
            r.failures.iter().map(|f| f.id.clone()).collect::<Vec<_>>(),
            labelled
        );
    }

    #[test]
    fn a_label_naming_two_testcases_goes_to_neither() {
        let case = r#"<testcase classname="t" name="test_x" file="t.py"><failure message="boom">E boom</failure></testcase>"#;
        let xml = format!("<testsuite>{case}{case}</testsuite>");
        let r = parse_junit_with(&xml, "pytest", "SUBFAILED(i=1) t.py::test_x - boom\n").unwrap();
        let ids: Vec<&str> = r.failures.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["t.py::test_x", "t.py::test_x"]);
    }

    /// A subtest message with a newline splits its summary line, so only the
    /// later label parses: it must not slide onto the first row.
    #[test]
    fn fewer_labels_than_failed_subtests_label_none() {
        let xml = r#"<testsuite><testcase classname="t" name="test_x" file="t.py"><failure message="AssertionError: SB_NL">E one</failure><failure message="AssertionError: SB_PATH">E two</failure><failure message="contains 2 failed subtests">E total</failure></testcase></testsuite>"#;
        let stdout = "SUBFAILED[nl\nmsg] t.py::test_x - AssertionError: SB_NL\nSUBFAILED(path='a/b.py') t.py::test_x - AssertionError: SB_PATH\n";
        let r = parse_junit_with(xml, "pytest", stdout).unwrap();
        let ids: Vec<&str> = r.failures.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["t.py::test_x", "t.py::test_x"]);
    }

    #[test]
    fn subtest_rows_stay_without_labels_when_stdout_has_none() {
        let r = parse_fixture("subtests.xml");
        assert_eq!(r.failures.len(), 9);
        assert_eq!(r.failures[1].id, "test_s.py::test_regions");
        assert_eq!(r.failures[1].msg, "AssertionError: odd 3");
    }

    #[test]
    fn other_runners_keep_one_row_per_testcase() {
        let r = parse_junit_named(&fixture_text("subtests.xml"), "junit").unwrap();
        assert_eq!((r.total, r.failed, r.failures.len()), (6, 5, 5));
    }

    #[test]
    fn parses_mixed_results() {
        let r = parse_fixture("mixed.xml");
        assert_eq!((r.total, r.passed, r.failed, r.skipped), (3, 1, 1, 1));
        assert_eq!(r.duration_s, 0.123);
        let f = &r.failures[0];
        assert_eq!(f.id, "tests/test_auth.py::test_expiry");
        assert_eq!(f.loc, "tests/test_auth.py:42"); // 0-based line 41 + 1
        assert_eq!(f.msg, "AssertionError: assert exp < now");
        assert!(f.trace.iter().any(|l| l.contains("assert token.exp")));
    }

    #[test]
    fn parses_all_pass() {
        let r = parse_fixture("all-pass.xml");
        assert_eq!((r.total, r.passed, r.failed), (2, 2, 0));
        assert!(r.failures.is_empty());
    }

    #[test]
    fn empty_xml_is_parse_error() {
        assert!(parse_junit("").is_err());
    }

    fn argv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn detects_test_invocations() {
        assert!(Pytest.detect(&argv(&["pytest"])));
        assert!(Pytest.detect(&argv(&["pytest", "-q", "tests/"])));
        assert!(Pytest.detect(&argv(&["python", "-m", "pytest"])));
    }

    #[test]
    fn detects_uv_run_invocations() {
        assert!(Pytest.detect(&argv(&["uv", "run", "pytest"])));
        assert!(Pytest.detect(&argv(&["uv", "run", "pytest", "-q", "tests/"])));
        assert!(Pytest.detect(&argv(&["uvx", "pytest"])));
        assert!(Pytest.detect(&argv(&["uv", "tool", "run", "pytest"])));
        assert!(Pytest.detect(&argv(&["uv", "run", "python", "-m", "pytest"])));
    }

    #[test]
    fn detects_uv_run_with_options_and_module_form() {
        // uv's own `-m` module form.
        assert!(Pytest.detect(&argv(&["uv", "run", "-m", "pytest", "tests"])));
        // uv-level options between `run` and the command.
        assert!(Pytest.detect(&argv(&["uv", "run", "--no-sync", "pytest"])));
        assert!(Pytest.detect(&argv(&["uv", "run", "--with", "pytest-xdist", "pytest"])));
        assert!(Pytest.detect(&argv(&["uv", "run", "--", "pytest", "-q"])));
        // A bare `-m pytest` with no uv wrapper is not a real command — don't
        // treat it as pytest (nothing to exec).
        assert!(!Pytest.detect(&argv(&["-m", "pytest"])));
        // Unknown uv option: fail open rather than mis-detect.
        assert!(!Pytest.detect(&argv(&["uv", "run", "--brand-new-flag", "pytest"])));
    }

    #[test]
    fn skips_informational_invocations() {
        for flag in super::NON_TEST_FLAGS {
            assert!(
                !Pytest.detect(&argv(&["pytest", flag])),
                "should skip pytest {flag}"
            );
        }
        assert!(!Pytest.detect(&argv(&["python", "-m", "pytest", "--version"])));
        // informational flags are still skipped behind a uv wrapper
        assert!(!Pytest.detect(&argv(&["uv", "run", "pytest", "--version"])));
    }

    #[test]
    fn collection_failure_msg_promotes_real_error() {
        let xml = r#"<testsuites><testsuite name="pytest" tests="1" time="0.04">
<testcase classname="tests.test_dedup" name="tests.test_dedup" file="tests/test_dedup.py">
<error message="collection failure">tests/test_dedup.py:3: in &lt;module&gt;
    from sift.dedup import cluster_items
E   ModuleNotFoundError: No module named 'sift'</error>
</testcase></testsuite></testsuites>"#;
        let r = parse_junit(xml).unwrap();
        assert_eq!(
            r.failures[0].msg,
            "ModuleNotFoundError: No module named 'sift'"
        );
    }
}
