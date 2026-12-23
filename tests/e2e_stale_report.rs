//! A report file the user named, left over from an earlier run, is never
//! shown as this run's result.

#![cfg(unix)]

use assert_cmd::Command;

/// Run `tool args` through cartoon with `tool` replaced by a shell script.
/// Returns (exit code, stdout and stderr).
fn run_stub(dir: &std::path::Path, tool: &str, script: &str, args: &[&str]) -> (i32, String) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join(tool);
    std::fs::write(&fake, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let out = Command::cargo_bin("cartoon")
        .unwrap()
        .current_dir(dir)
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("PATH", path)
        .arg(tool)
        .args(args)
        .output()
        .unwrap();
    let mut all = String::from_utf8_lossy(&out.stdout).into_owned();
    all.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap(), all)
}

#[test]
fn a_stale_user_junit_file_is_not_this_runs_result() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("o.xml"),
        r#"<testsuite><testcase classname="t" name="test_OLDFAIL" file="t.py"><failure message="OLDFAIL">E OLDFAIL</failure></testcase></testsuite>"#,
    )
    .unwrap();
    let script = "i=1; while [ $i -le 60 ]; do echo \"collect line $i\"; i=$((i+1)); done; echo 'INTERNALERROR conftest exploded'; exit 3";
    let (code, out) = run_stub(dir.path(), "pytest", script, &["--junitxml=o.xml"]);
    assert_eq!(code, 3, "{out}");
    assert!(!out.contains("OLDFAIL"), "{out}");
    assert!(out.contains("conftest exploded"), "{out}");
}

#[test]
fn a_stale_user_vitest_report_is_not_this_runs_result() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("o.json"),
        r#"{"numTotalTests":1,"numPassedTests":0,"numFailedTests":1,"numPendingTests":0,"startTime":0,"success":false,"testResults":[{"name":"/p/a.test.js","status":"failed","message":"","endTime":1,"assertionResults":[{"fullName":"OLDFAIL","status":"failed","ancestorTitles":[],"failureMessages":["Error: OLDFAIL"]}]}]}"#,
    )
    .unwrap();
    let script = "i=1; while [ $i -le 60 ]; do echo \"transform line $i\"; i=$((i+1)); done; echo 'failed to load config'; exit 1";
    let args = ["run", "--reporter=json", "--outputFile=o.json"];
    let (code, out) = run_stub(dir.path(), "vitest", script, &args);
    assert_eq!(code, 1, "{out}");
    assert!(!out.contains("OLDFAIL"), "{out}");
    assert!(out.contains("failed to load config"), "{out}");
}
