use crate::archive::{self, RunMeta};
use crate::cli::{LogsQuery, RunSel, StreamSel};
use anyhow::Result;
use serde_json::json;

/// Entry point for `cartoon logs ...`. Returns the process exit code.
pub fn run(query: LogsQuery) -> Result<i32> {
    match query {
        LogsQuery::List => {
            println!("{}", render_list(&archive::list()));
            Ok(0)
        }
        LogsQuery::Show { sel, stream } => {
            let id = resolve_sel(sel)?;
            let run = archive::load(&id)?;
            println!(
                "{}",
                render_show(&run.meta, &run.stdout, &run.stderr, &stream)
            );
            // Only the logs that were asked for matter.
            let other = match stream {
                StreamSel::Stdout => "stderr.log",
                StreamSel::Stderr => "stdout.log",
                _ => "",
            };
            fail_on_unreadable(
                run.unreadable
                    .iter()
                    .filter(|u| other.is_empty() || !u.contains(other)),
            )
        }
        LogsQuery::Grep {
            sel,
            pattern,
            context,
        } => {
            let id = resolve_sel(sel)?;
            let run = archive::load(&id)?;
            let re =
                regex::Regex::new(&pattern).map_err(|e| anyhow::anyhow!("invalid pattern: {e}"))?;
            print!("{}", grep_run(&id, &run, &re, context)?);
            fail_on_unreadable(run.unreadable.iter())
        }
    }
}

/// Exit code 0, or an error naming the logs that could not be read.
fn fail_on_unreadable<'a>(unreadable: impl Iterator<Item = &'a String>) -> Result<i32> {
    let all: Vec<&str> = unreadable.map(String::as_str).collect();
    if all.is_empty() {
        return Ok(0);
    }
    anyhow::bail!(all.join("; "))
}

/// The matches in a run. "No matches" is an answer only when both logs could
/// be read, so an unreadable one is an error unless the other has matches.
pub fn grep_run(
    id: &str,
    run: &archive::LoadedRun,
    re: &regex::Regex,
    context: usize,
) -> Result<String> {
    let has_match = |text: &str| text.lines().any(|l| re.is_match(l));
    if !run.unreadable.is_empty() && !has_match(&run.stdout) && !has_match(&run.stderr) {
        anyhow::bail!(run.unreadable.join("; "));
    }
    Ok(render_grep(id, &run.stdout, &run.stderr, re, context))
}

fn resolve_sel(sel: RunSel) -> Result<String> {
    match sel {
        RunSel::Id(id) => Ok(id),
        RunSel::Last => archive::last_id().ok_or_else(|| anyhow::anyhow!("no archived runs yet")),
    }
}

/// Cap on emitted match blocks: grep exists to AVOID re-reading a huge log.
const MAX_MATCHES: usize = 50;

pub fn render_grep(
    id: &str,
    stdout: &str,
    stderr: &str,
    re: &regex::Regex,
    context: usize,
) -> String {
    let mut out = String::new();
    let mut total = 0usize;
    for (stream, text) in [("stdout", stdout), ("stderr", stderr)] {
        let lines: Vec<&str> = text.lines().collect();
        let hits: Vec<usize> = (0..lines.len())
            .filter(|&i| re.is_match(lines[i]))
            .collect();
        if hits.is_empty() {
            continue;
        }
        let quota = MAX_MATCHES.saturating_sub(total);
        let emitted = hits.len().min(quota);
        out.push_str(&format!("--- {stream} ({} matches) ---\n", hits.len()));
        let mut last_end: Option<usize> = None;
        for &i in hits.iter().take(quota) {
            let lo = i.saturating_sub(context);
            let hi = (i + context).min(lines.len() - 1);
            if let Some(le) = last_end {
                if lo > le + 1 {
                    out.push_str("...\n");
                }
            }
            let start = last_end.map_or(lo, |le| lo.max(le + 1));
            for (j, line) in lines.iter().enumerate().take(hi + 1).skip(start) {
                out.push_str(&format!("{}:{}\n", j + 1, line));
            }
            last_end = Some(hi);
        }
        total += emitted;
        // Never truncate silently: disclose whenever the quota cut matches.
        if emitted < hits.len() {
            out.push_str(&format!(
                "  (showing {emitted} of {} matches; cartoon logs {id} for the full log)\n",
                hits.len()
            ));
        }
    }
    if out.is_empty() {
        out = format!("no matches in run {id}\n");
    }
    out
}

/// `sh -c xcodebuild` instead of a bare `sh` for shell-string runs.
fn display_cmd(argv: &[String]) -> String {
    let head = argv.first().cloned().unwrap_or_default();
    match crate::cli::inner_command(argv) {
        Some(inner) => format!("{head} -c {inner}"),
        None => head,
    }
}

pub fn render_list(metas: &[RunMeta]) -> String {
    let rows: Vec<serde_json::Value> = metas
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "ts": m.ts,
                "cmd": display_cmd(&m.argv),
                "mode": m.mode,
                "exit": m.exit,
            })
        })
        .collect();
    crate::toon::encode(&json!({ "runs": rows }))
}

pub fn render_show(meta: &RunMeta, stdout: &str, stderr: &str, stream: &StreamSel) -> String {
    match stream {
        StreamSel::Stdout => stdout.to_string(),
        StreamSel::Stderr => stderr.to_string(),
        StreamSel::Both => {
            let head = crate::toon::encode(&json!({
                "id": meta.id,
                "ts": meta.ts,
                "cmd": meta.argv.join(" "),
                "mode": meta.mode,
                "exit": meta.exit,
            }));
            format!("{head}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::RunMeta;

    fn meta(id: &str, cmd: &str) -> RunMeta {
        RunMeta {
            id: id.into(),
            ts: "2026-06-10T05:12:03Z".into(),
            argv: vec![cmd.into(), "-q".into()],
            mode: "pytest".into(),
            exit: 1,
            cwd: "/proj".into(),
            stdout_bytes: 10,
            stderr_bytes: 0,
        }
    }

    #[test]
    fn list_renders_tabular_toon() {
        let out = render_list(&[meta("20260610-051203-ab12", "pytest")]);
        assert!(out.contains("runs[1]{id,ts,cmd,mode,exit}:"), "got:\n{out}");
        assert!(out.contains("20260610-051203-ab12"));
    }

    #[test]
    fn list_shows_inner_command_for_shell_strings() {
        let mut m = meta("id2", "sh");
        m.argv = vec!["sh".into(), "-c".into(), "xcodebuild test -scheme A".into()];
        let out = render_list(&[m]);
        assert!(out.contains("sh -c xcodebuild"), "got:\n{out}");
    }

    #[test]
    fn empty_list_renders_zero() {
        assert_eq!(render_list(&[]), "runs: []");
    }

    #[test]
    fn show_both_streams_has_sections() {
        let out = render_show(
            &meta("id1", "pytest"),
            "RAW OUT",
            "RAW ERR",
            &crate::cli::StreamSel::Both,
        );
        assert!(out.contains("id: id1"));
        assert!(out.contains("--- stdout ---\nRAW OUT"));
        assert!(out.contains("--- stderr ---\nRAW ERR"));
    }

    #[test]
    fn show_single_stream_is_raw_only() {
        let out = render_show(
            &meta("id1", "pytest"),
            "RAW OUT",
            "RAW ERR",
            &crate::cli::StreamSel::Stdout,
        );
        assert_eq!(out, "RAW OUT");
    }

    #[test]
    fn grep_finds_matches_with_context() {
        let re = regex::Regex::new("ERROR").unwrap();
        let out = render_grep("id1", "a\nb\nERROR boom\nd\ne", "", &re, 1);
        assert!(out.contains("--- stdout (1 matches) ---"));
        assert!(out.contains("2:b\n3:ERROR boom\n4:d"));
        assert!(!out.contains("1:a"), "context capped: {out}");
    }

    #[test]
    fn grep_no_matches_says_so() {
        let re = regex::Regex::new("nope").unwrap();
        assert!(render_grep("id1", "a\nb", "c", &re, 2).contains("no matches in run id1"));
    }

    #[test]
    fn grep_cap_spans_streams_and_discloses_truncation() {
        let re = regex::Regex::new("hit").unwrap();
        let stdout: String = (0..60)
            .map(|i| format!("hit {i}\n"))
            .collect::<Vec<_>>()
            .join("");
        let stderr = "hit err one\nhit err two\n";
        let out = render_grep("id1", &stdout, stderr, &re, 0);
        assert!(out.contains("--- stdout (60 matches) ---"));
        assert!(out.contains("(showing 50 of 60 matches"), "got:\n{out}");
        // stderr quota exhausted: header + disclosure, no silent truncation
        assert!(out.contains("--- stderr (2 matches) ---"));
        assert!(out.contains("(showing 0 of 2 matches"), "got:\n{out}");
        assert!(!out.contains("hit err one"));
    }
}
