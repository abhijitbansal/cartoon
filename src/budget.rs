//! `--max-tokens`: a hard ceiling on what reaches the agent. Keeps the lines
//! around errors first, then the head and tail of the output, in whole
//! lines; every cut is replaced by ONE disclosed marker that is itself a
//! ready-to-run `cartoon logs grep` command. Opt-in only — with a ceiling
//! set, even passthrough output may be cut, which is exactly what the flag
//! is for ("no Bash result ever exceeds N tokens"). The ceiling covers
//! everything emitted (stdout and stderr together, see `cap_streams`). The
//! raw log is archived either way.

/// Share of the budget spent on the head; the rest goes to the tail (the
/// first failure usually sits early, the summary sits at the end).
const HEAD_SHARE_PERCENT: usize = 60;

/// Share of the budget that lines around errors may claim before the
/// head/tail split (a log of nothing but errors must still keep its tail).
const ERROR_SHARE_PERCENT: usize = 50;

/// Lines of context kept on each side of an error line.
const ERROR_CONTEXT: usize = 1;

/// Lines that must survive a cut. Deliberately local and broad: it decides
/// what an agent loses under a ceiling, so a false positive only costs a
/// little budget while a miss hides the reason a run failed.
pub fn is_error_line(line: &str) -> bool {
    if line.starts_with("E   ") || line.trim_start().starts_with("npm ERR!") {
        return true; // pytest assertion detail, npm failure block
    }
    let l = line.to_ascii_lowercase();
    [
        "error",
        "fail",
        "panic",
        "exception",
        "traceback",
        "fatal",
        "segfault",
        "segmentation fault",
        "killed",
        "denied",
        "abort",
    ]
    .iter()
    .any(|k| l.contains(k))
}

/// Cap stdout and stderr TOGETHER at `max` tokens. Each may use half of the
/// ceiling; one that needs less leaves the rest to the other. A share by
/// size would round a short stderr down to nothing beside a huge stdout, and
/// that is often the reason a run failed. Identity when both fit.
pub fn cap_streams(
    out: &str,
    err: &str,
    max: usize,
    tokenizer: &str,
    run_id: Option<&str>,
) -> (String, String) {
    let t_out = crate::stats::estimate_tokens(out, tokenizer);
    let t_err = crate::stats::estimate_tokens(err, tokenizer);
    if t_out + t_err <= max {
        return (out.to_string(), err.to_string());
    }
    if t_err == 0 {
        return (cap_tokens(out, max, tokenizer, run_id), err.to_string());
    }
    if t_out == 0 {
        return (out.to_string(), cap_tokens(err, max, tokenizer, run_id));
    }
    let err_budget = if t_err <= max / 2 {
        t_err
    } else if t_out <= max / 2 {
        max - t_out
    } else {
        max / 2
    };
    let out_budget = max - err_budget;
    (
        cap_tokens(out, out_budget, tokenizer, run_id),
        cap_tokens(err, err_budget, tokenizer, run_id),
    )
}

pub fn cap_tokens(text: &str, max: usize, tokenizer: &str, run_id: Option<&str>) -> String {
    if crate::stats::estimate_tokens(text, tokenizer) <= max {
        return text.to_string();
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let n = lines.len();
    // Per-line estimates plus a one-token margin each: splitting text into
    // lines can only round token counts up, so the sum bounds the whole.
    let cost = |l: &str| crate::stats::estimate_tokens(l, tokenizer).max(1) + 1;
    let sel = run_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "--last".into());
    // Markers from most to least helpful; the first that fits the ceiling
    // with room to spare is used for every cut, so a marker can never be
    // what breaks the ceiling. Sized with `n` (the widest possible count).
    let full = |k: usize| {
        format!(
            "  (omitted {k} lines to stay under --max-tokens {max}; cartoon logs grep <pattern> {sel} -C 2)\n"
        )
    };
    let short = |k: usize| format!("  (omitted {k} lines; cartoon logs grep <pattern> {sel})\n");
    let tiny = |k: usize| format!("(+{k} lines)\n");
    let styles: [&dyn Fn(usize) -> String; 3] = [&full, &short, &tiny];
    let Some((marker_for, mcost)) = styles
        .iter()
        .map(|f| (*f, cost(&f(n))))
        .find(|(_, c)| c * 2 <= max)
        .or_else(|| {
            styles
                .iter()
                .map(|f| (*f, cost(&f(n))))
                .find(|(_, c)| *c <= max)
        })
    else {
        return String::new(); // not even a marker fits: emit nothing
    };

    let mut keep = vec![false; n];
    // The cut between head and tail always needs one marker.
    let mut budget = max - mcost;

    // 1. Error lines with a little context, each new island paying for the
    //    extra marker it may create.
    let err_budget = budget * ERROR_SHARE_PERCENT / 100;
    let mut used = 0;
    for i in (0..n).filter(|&i| is_error_line(lines[i])) {
        let lo = i.saturating_sub(ERROR_CONTEXT);
        let hi = (i + ERROR_CONTEXT).min(n - 1);
        let try_window = |lo: usize, hi: usize, keep: &[bool]| {
            let new_island = !((lo..=hi).any(|j| keep[j])
                || (lo > 0 && keep[lo - 1])
                || (hi + 1 < n && keep[hi + 1]));
            let lines_cost: usize = (lo..=hi)
                .filter(|&j| !keep[j])
                .map(|j| cost(lines[j]))
                .sum();
            lines_cost + if new_island { mcost } else { 0 }
        };
        let (lo, hi, c) = match try_window(lo, hi, &keep) {
            c if used + c <= err_budget => (lo, hi, c),
            _ => match try_window(i, i, &keep) {
                c if used + c <= err_budget => (i, i, c),
                _ => continue,
            },
        };
        used += c;
        keep[lo..=hi].iter_mut().for_each(|k| *k = true);
    }
    budget -= used;

    // 2. Head and tail from what is left; lines already kept cost nothing.
    let head_budget = budget * HEAD_SHARE_PERCENT / 100;
    let tail_budget = budget - head_budget;
    let mut head_end = 0;
    used = 0;
    while head_end < n {
        let c = if keep[head_end] {
            0
        } else {
            cost(lines[head_end])
        };
        if used + c > head_budget {
            break;
        }
        used += c;
        keep[head_end] = true;
        head_end += 1;
    }
    let mut tail_start = n;
    used = 0;
    while tail_start > head_end {
        let i = tail_start - 1;
        let c = if keep[i] { 0 } else { cost(lines[i]) };
        if used + c > tail_budget {
            break;
        }
        used += c;
        keep[i] = true;
        tail_start -= 1;
    }
    if keep.iter().all(|&k| k) {
        return text.to_string();
    }

    // 3. Emit kept lines; each run of dropped lines becomes one marker.
    let mut out = String::with_capacity(text.len().min(max * 8));
    let mut i = 0;
    while i < n {
        if keep[i] {
            out.push_str(lines[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < n && !keep[i] {
            i += 1;
        }
        out.push_str(&marker_for(i - start));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::estimate_tokens;

    #[test]
    fn cap_keeps_head_and_tail_and_discloses() {
        let text: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        let out = cap_tokens(&text, 200, "approx", Some("20260905-1200-abcd"));
        let n = estimate_tokens(&out, "approx");
        assert!(n <= 200, "{n} tokens over the 200 ceiling");
        assert!(out.starts_with("line 0\n"));
        assert!(out.trim_end().ends_with("line 999"));
        assert!(out.contains("omitted") && out.contains("cartoon logs grep"));
        assert!(out.contains("20260905-1200-abcd"));
    }

    #[test]
    fn cap_is_identity_under_budget() {
        assert_eq!(cap_tokens("small\n", 50, "approx", None), "small\n");
    }

    #[test]
    fn cap_without_run_id_points_at_last() {
        let text: String = (0..400).map(|i| format!("row {i}\n")).collect();
        let out = cap_tokens(&text, 100, "approx", None);
        assert!(out.contains("--last"), "{out}");
    }

    #[test]
    fn cap_keeps_a_mid_log_error() {
        let text: String = (0..300)
            .map(|i| {
                if i == 150 {
                    "ERROR: database migration 0042 failed\n".to_string()
                } else {
                    format!("step {i} compiled\n")
                }
            })
            .collect();
        for tok in ["approx", "o200k"] {
            let out = cap_tokens(&text, 300, tok, None);
            assert!(out.contains("migration 0042 failed"), "{tok}: {out}");
            assert!(estimate_tokens(&out, tok) <= 300, "{tok}");
            assert!(out.starts_with("step 0 compiled"));
            assert!(out.trim_end().ends_with("step 299 compiled"));
        }
    }

    #[test]
    fn marker_never_exceeds_a_tiny_ceiling() {
        let text: String = (0..500).map(|i| format!("line number {i}\n")).collect();
        for max in [0, 1, 2, 3, 5, 8, 12, 20, 40] {
            for tok in ["approx", "o200k"] {
                let out = cap_tokens(&text, max, tok, Some("20260905-1200-abcd"));
                let n = estimate_tokens(&out, tok);
                assert!(n <= max, "{tok} max={max}: {n} tokens: {out:?}");
            }
        }
    }

    #[test]
    fn cap_streams_bounds_the_total() {
        let out: String = (0..400).map(|i| format!("out {i}\n")).collect();
        let err: String = (0..2000).map(|i| format!("err {i}\n")).collect();
        let (o, e) = cap_streams(&out, &err, 150, "approx", None);
        let n = estimate_tokens(&o, "approx") + estimate_tokens(&e, "approx");
        assert!(n <= 150, "{n}");
        assert!(o.contains("out 0") && e.contains("err 0"));
        // A small stream that fits its share is kept whole.
        let (o, e) = cap_streams("tiny\n", &err, 150, "approx", None);
        assert_eq!(o, "tiny\n");
        assert!(estimate_tokens(&e, "approx") <= 149);
    }

    #[test]
    fn error_heuristic() {
        for l in [
            "E   assert 1 == 2",
            "npm ERR! code ELIFECYCLE",
            "thread 'main' panicked at src/x.rs:1:1",
            "Segmentation fault (core dumped)",
            "Killed",
            "bash: ./x: Permission denied",
            "Traceback (most recent call last):",
            "FAILED tests/test_x.py::test_y",
            "error[E0425]: cannot find value",
            "java.lang.NullPointerException",
            "  npm ERR! errno 1",
            "fatal: not a git repository",
            "segfault at 0 ip 0000",
            "Aborted (core dumped)",
        ] {
            assert!(is_error_line(l), "{l}");
        }
        for l in ["step 3 compiled", "Downloading crates", "test result: ok"] {
            assert!(!is_error_line(l), "{l}");
        }
    }

    /// `n` lines of 20 bytes (5 approx tokens each); `errors` picks which.
    fn rows(n: usize, errors: impl Fn(usize) -> bool) -> Vec<String> {
        (0..n)
            .map(|i| {
                let kind = if errors(i) { "error" } else { "plain" };
                format!("row {i:03} {kind} ......\n")
            })
            .collect()
    }

    /// The expected cut: the kept ranges, one full marker in every gap.
    fn kept(lines: &[String], max: usize, ranges: &[std::ops::Range<usize>]) -> String {
        let mut out = String::new();
        let mut at = 0;
        for r in ranges {
            if r.start > at {
                out += &format!(
                    "  (omitted {} lines to stay under --max-tokens {max}; cartoon logs grep <pattern> --last -C 2)\n",
                    r.start - at
                );
            }
            out += &lines[r.clone()].concat();
            at = r.end;
        }
        out
    }

    #[test]
    fn cap_spends_the_ceiling_on_errors_then_head_and_tail() {
        let one = rows(40, |i| i == 20);
        let late = rows(40, |i| i == 38);
        let all = rows(100, |_| true);
        for (lines, max, ranges) in [
            // the error with a line of context
            (&one, 150, vec![0..8, 19..22, 35..40]),
            // an error the tail walks through costs the tail nothing
            (&late, 150, vec![0..8, 32..40]),
            // context does not fit the error share: the line alone
            (&one, 100, vec![0..4, 20..21, 37..40]),
            // nothing but errors: they take half, the tail survives
            (&all, 150, vec![0..12, 96..100]),
        ] {
            let out = cap_tokens(&lines.concat(), max, "approx", None);
            assert_eq!(out, kept(lines, max, &ranges), "max={max}");
        }
    }

    #[test]
    fn cap_keeps_a_later_error_after_one_too_big_to_keep() {
        let mut lines = rows(40, |i| i == 30);
        lines[10] = format!("error {}\n", "x".repeat(2000));
        let out = cap_tokens(&lines.concat(), 150, "approx", None);
        assert!(out.contains("row 030 error"), "{out}");
    }

    #[test]
    fn cap_cuts_only_past_the_ceiling() {
        let text = "0123456789abcde\n".repeat(10); // 40 approx tokens
        assert_eq!(cap_tokens(&text, 40, "approx", None), text);
        assert_ne!(cap_tokens(&text, 39, "approx", None), text);
    }

    #[test]
    fn marker_is_the_most_helpful_that_leaves_room() {
        let text = rows(100, |_| false).concat();
        // (ceiling, what the marker in the output says)
        for (max, says) in [
            (4, "(+100 lines)\n"), // fits only without room to spare
            (29, "(+"),
            (30, "lines; cartoon logs grep <pattern> --last)"),
            (47, "lines; cartoon logs grep <pattern> --last)"),
            (48, "to stay under --max-tokens 48;"),
        ] {
            let out = cap_tokens(&text, max, "approx", None);
            assert!(out.contains(says), "max={max}: {out:?}");
        }
    }

    #[test]
    fn cap_streams_gives_a_lone_stream_the_whole_ceiling() {
        let text = rows(400, |_| false).concat();
        let id = Some("20260905-1200-abcd");
        let alone = cap_tokens(&text, 150, "o200k", id);
        assert_eq!(
            cap_streams(&text, "", 150, "o200k", id),
            (alone.clone(), String::new())
        );
        assert_eq!(
            cap_streams("", &text, 150, "o200k", id),
            (String::new(), alone)
        );
    }

    #[test]
    fn cap_streams_halves_the_ceiling_and_passes_its_settings_on() {
        let out: String = (0..400).map(|i| format!("out {i}\n")).collect();
        let err: String = (0..2000).map(|i| format!("err {i}\n")).collect();
        let id = "20260905-1200-abcd";
        let (o, e) = cap_streams(&out, &err, 600, "o200k", Some(id));
        let (n_out, n_err) = (estimate_tokens(&o, "o200k"), estimate_tokens(&e, "o200k"));
        assert!(n_out + n_err <= 600, "{n_out} + {n_err}");
        assert!(n_out > 200 && n_err > 200, "{n_out} vs {n_err}");
        assert!(o.contains(id) && e.contains(id), "{o}{e}");
        // each fits the ceiling alone, not the two together
        let half = rows(100, |_| false).concat(); // 500 approx tokens
        let (o, e) = cap_streams(&half, &half, 600, "approx", None);
        let total = estimate_tokens(&o, "approx") + estimate_tokens(&e, "approx");
        assert!(total <= 600, "{total}");
    }

    #[test]
    fn cap_streams_keeps_a_small_stream_whole() {
        let big = rows(2000, |_| false).concat();
        let small = "error: build failed, see the log above\n";
        let (_, e) = cap_streams(&big, small, 150, "approx", None);
        assert_eq!(e, small, "small stderr");
        let (o, _) = cap_streams(small, &big, 150, "approx", None);
        assert_eq!(o, small, "small stdout");
        // half of the ceiling is still whole; one line more is cut, not halved again
        let half = rows(57, |_| false).concat(); // 300 approx tokens
        assert_eq!(cap_streams(&big, &half, 600, "approx", None).1, half);
        let over = rows(58, |_| false).concat();
        let (_, e) = cap_streams(&big, &over, 600, "approx", None);
        assert!(
            e.contains("omitted") && estimate_tokens(&e, "approx") > 200,
            "{e}"
        );
        // an error in the middle of a stream that is cut
        let mut lines = rows(80, |_| false); // 400 approx tokens
        lines[40] = "error: disk full\n".into();
        let medium = lines.concat();
        for (o, e) in [
            cap_streams(&big, &medium, 600, "approx", None),
            cap_streams(&medium, &big, 600, "approx", None),
        ] {
            assert!(o.contains("disk full") || e.contains("disk full"), "{o}{e}");
            let total = estimate_tokens(&o, "approx") + estimate_tokens(&e, "approx");
            assert!(total <= 600, "{total}");
        }
    }

    #[test]
    fn short_marker_command_greps_the_run() {
        use crate::cli::{parse_mode, Cli, LogsQuery, Mode, RunSel};
        use clap::Parser;
        let text = rows(100, |_| false).concat();
        let id = "20260905-1200-abcd";
        for (run_id, want) in [(None, RunSel::Last), (Some(id), RunSel::Id(id.to_string()))] {
            let out = cap_tokens(&text, 40, "approx", run_id);
            let cmd = out.split("; ").nth(1).and_then(|s| s.split(')').next());
            let cmd = cmd.unwrap_or_else(|| panic!("no short marker: {out}"));
            match parse_mode(Cli::parse_from(cmd.split_whitespace())) {
                Ok(Mode::Logs(LogsQuery::Grep { sel, .. })) => assert_eq!(sel, want, "{cmd}"),
                other => panic!("`{cmd}` is not a grep of the run: {other:?}"),
            }
        }
    }
}
