//! End-to-end CLI integration tests: run the real binary against temp homes
//! and data dirs, exercising the full capture → aggregate → report pipeline.

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;

/// Run `zusage <args>` with an isolated home + data dir.
fn zusage(home: &Path, data: &Path) -> Command {
    let mut cmd = Command::cargo_bin("zusage").unwrap();
    cmd.env("HOME", home)
        .env("ZUSAGE_DATA_DIR", data)
        .env("ZUSAGE_HOST_ID", "h-test")
        .env("ZUSAGE_HOSTNAME", "testhost")
        .env("ZUSAGE_CARGO_BIN", "/nonexistent-cargo-bin")
        .env("ZUSAGE_BREW_BIN", "/nonexistent-brew-bin")
        .env("ZUSAGE_GO_BIN", "/nonexistent-go-bin")
        .env("PATH", "/usr/bin:/bin");
    cmd
}

struct Sandbox {
    home: PathBuf,
    data: PathBuf,
    _tmp: tempfile::TempDir,
}

fn sandbox() -> Sandbox {
    let t = tempfile::TempDir::new().unwrap();
    let home = t.path().join("home");
    let data = t.path().join("data");
    fs::create_dir_all(&home).unwrap();
    Sandbox {
        home,
        data,
        _tmp: t,
    }
}

fn write_history(home: &Path, kind: &str, content: &str) {
    let path = match kind {
        "zsh" => home.join(".zsh_history"),
        "bash" => home.join(".bash_history"),
        "fish" => home.join(".local/share/fish/fish_history"),
        _ => panic!("unknown kind"),
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn write_rc(home: &Path, shell: &str, content: &str) {
    let path = match shell {
        "zsh" => home.join(".zshrc"),
        "bash" => home.join(".bashrc"),
        _ => panic!("unknown shell"),
    };
    fs::write(path, content).unwrap();
}

#[test]
fn cli_help_and_version() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("usage"));
    zusage(&s.home, &s.data)
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
    // subcommand help works
    zusage(&s.home, &s.data)
        .arg("doctor")
        .arg("--help")
        .assert()
        .success();
}

#[test]
fn cli_scan_discovers_and_captures() {
    let s = sandbox();
    // Fake cargo bin with an executable
    let cargo_bin = s._tmp.path().join("cb");
    fs::create_dir_all(&cargo_bin).unwrap();
    fs::write(cargo_bin.join("mytool"), "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(cargo_bin.join("mytool"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_history(&s.home, "zsh", ": 1:1;mytool do\n: 2:1;git status\n");
    let mut cmd = zusage(&s.home, &s.data);
    cmd.env("ZUSAGE_CARGO_BIN", &cargo_bin)
        .arg("scan")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("tools: 1")
                .and(predicate::str::contains("cargo: 1"))
                .and(predicate::str::contains("1 matched")),
        );
    // events retained (both history lines become events; one matched)
    zusage(&s.home, &s.data)
        .arg("scan")
        .assert()
        .success()
        .stdout(predicate::str::contains("events.log: 2 events retained"));
    // data dir populated
    assert!(s.data.join("tools.json").exists());
    assert!(s.data.join("stats.json").exists());
    assert!(s.data.join("events.log").exists());
}

#[test]
fn cli_add_remove_list_flow() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "rg", "--path", "/bin/rg"])
        .assert()
        .success()
        .stdout(predicate::str::contains("added rg"));
    // duplicate add warns
    zusage(&s.home, &s.data)
        .args(["add", "rg", "--path", "/bin/rg"])
        .assert()
        .success()
        .stdout(predicate::str::contains("already tracked"));
    // alias add
    zusage(&s.home, &s.data)
        .args(["add", "ll", "--alias-of", "ls"])
        .assert()
        .success();
    // list shows tools
    zusage(&s.home, &s.data)
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("rg"));
    // list with source filter
    zusage(&s.home, &s.data)
        .args(["list", "--source", "manual"])
        .assert()
        .success()
        .stdout(predicate::str::contains("rg"));
    zusage(&s.home, &s.data)
        .args(["list", "--source", "brew"])
        .assert()
        .success()
        .stdout(predicate::str::contains("total: 0"));
    // remove
    zusage(&s.home, &s.data)
        .args(["remove", "rg"])
        .assert()
        .success()
        .stdout(predicate::str::contains("removed rg"));
    zusage(&s.home, &s.data)
        .args(["remove", "rg"])
        .assert()
        .failure();
    // invalid add
    zusage(&s.home, &s.data).arg("add").assert().failure();
}

#[test]
fn cli_stats_reports_counts_and_charts() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    write_history(
        &s.home,
        "zsh",
        ": 100:1;git status\n: 200:1;git log\n: 300:1;ls\n",
    );
    zusage(&s.home, &s.data).arg("scan").assert().success();
    let out = zusage(&s.home, &s.data)
        .args(["stats", "git", "--days", "30"])
        .assert()
        .success()
        .stdout(predicate::str::contains("2 uses").and(predicate::str::contains("last 30 days")));
    let _ = out;
    // unknown tool errors
    zusage(&s.home, &s.data)
        .args(["stats", "nope"])
        .assert()
        .failure();
}

#[test]
fn cli_capture_foreign_history_with_host() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    let foreign = s.data.join("foreign.zsh_history");
    fs::write(&foreign, ": 10:1;git status\n").unwrap();
    zusage(&s.home, &s.data)
        .args(["capture", foreign.to_str().unwrap(), "--host", "h-machine2"])
        .assert()
        .success()
        .stdout(predicate::str::contains("imported 1 events"));
    // stats with host filter
    zusage(&s.home, &s.data)
        .args(["stats", "git", "--host", "h-machine2"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 uses"));
    // unknown host in stats still reports via resolve
    zusage(&s.home, &s.data)
        .args(["stats", "git", "--host", "nope"])
        .assert()
        .failure();
}

#[test]
fn cli_import_cross_machine_events_and_stats() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    // foreign events.log
    let events = s.data.join("foreign-events.log");
    fs::write(
        &events,
        "{\"ts\":5,\"src\":\"hook\",\"host\":\"h-other\",\"cmd\":\"git status\"}\n",
    )
    .unwrap();
    zusage(&s.home, &s.data)
        .args(["import", events.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
    zusage(&s.home, &s.data)
        .args(["stats", "git"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 uses"));
    // importing again adds nothing
    zusage(&s.home, &s.data)
        .args(["import", events.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("0 matched"));
    // foreign stats.json
    let stats = s.data.join("foreign-stats.json");
    fs::write(
        &stats,
        r#"{"version":1,"hosts":{"h-snap":{"hostname":"snap","tools":{"git":{"days":{"2025-07-01":7},"hours":[0,0,0,0,0,0,0,0,0,7,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"weekdays":[1,2,0,0,0,0,4],"raw_count":0,"raw_cmds":{},"watermark":10}}}}}"#,
    )
    .unwrap();
    zusage(&s.home, &s.data)
        .args(["import", stats.to_str().unwrap()])
        .assert()
        .success();
    zusage(&s.home, &s.data)
        .args(["stats", "git"])
        .assert()
        .success()
        .stdout(predicate::str::contains("8 uses"));
}

#[test]
fn cli_hook_install_uninstall() {
    let s = sandbox();
    write_rc(&s.home, "zsh", "export FOO=1\n");
    zusage(&s.home, &s.data)
        .args(["hook", "install", "--shell", "zsh"])
        .assert()
        .success()
        .stdout(predicate::str::contains("installed zsh hook"));
    let rc = fs::read_to_string(s.home.join(".zshrc")).unwrap();
    assert!(rc.contains("zusage hook"));
    assert!(rc.contains("EPOCHSECONDS"));
    // idempotent
    zusage(&s.home, &s.data)
        .args(["hook", "install", "--shell", "zsh"])
        .assert()
        .success();
    let rc2 = fs::read_to_string(s.home.join(".zshrc")).unwrap();
    assert_eq!(rc, rc2);
    // uninstall
    zusage(&s.home, &s.data)
        .args(["hook", "uninstall", "--shell", "zsh"])
        .assert()
        .success()
        .stdout(predicate::str::contains("removed zsh hook"));
    let rc3 = fs::read_to_string(s.home.join(".zshrc")).unwrap();
    assert!(!rc3.contains("zusage hook"));
    assert!(rc3.contains("export FOO=1"));
    // uninstall again: nothing to remove
    zusage(&s.home, &s.data)
        .args(["hook", "uninstall", "--shell", "zsh"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no zsh hook found"));
    // unsupported shell fails
    zusage(&s.home, &s.data)
        .args(["hook", "install", "--shell", "tcsh"])
        .assert()
        .failure();
}

#[test]
fn cli_hook_install_sets_hook_install_ts() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["hook", "install", "--shell", "bash"])
        .assert()
        .success();
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(s.data.join("local/state.json")).unwrap())
            .unwrap();
    assert!(state["hook_installed_ts"].is_number());
    assert!(state["host_id"].as_str().unwrap() == "h-test");
}

#[test]
fn cli_doctor_reports_and_applies() {
    let s = sandbox();
    // good zsh config
    write_rc(
        &s.home,
        "zsh",
        "setopt EXTENDED_HISTORY\nsetopt INC_APPEND_HISTORY\nexport SAVEHIST=100000\n",
    );
    write_history(&s.home, "zsh", ": 1:1;ls\n");
    zusage(&s.home, &s.data)
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicate::str::contains("all clear").or(predicate::str::contains("issue")));
    // bad config + apply
    let s2 = sandbox();
    write_rc(&s2.home, "zsh", "setopt HIST_IGNORE_ALL_DUPS\n");
    zusage(&s2.home, &s2.data)
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicate::str::contains("EXTENDED_HISTORY not enabled"));
    zusage(&s2.home, &s2.data)
        .arg("doctor")
        .arg("--apply")
        .assert()
        .success()
        .stdout(predicate::str::contains("applied"));
    let rc = fs::read_to_string(s2.home.join(".zshrc")).unwrap();
    assert!(rc.contains("setopt EXTENDED_HISTORY"));
    // all applied fixes live inside one ####-delimited block
    assert!(rc.contains("##### zusage doctor (managed by zusage) #####"));
    assert!(rc.contains("##### end zusage doctor #####"));
    // command suggestions are never written as executable lines into the rc
    assert!(
        !rc.lines().any(|l| l.trim_start().starts_with("zusage ")),
        "rc: {rc}"
    );
    // bash with HISTTIMEFORMAT
    let s3 = sandbox();
    write_rc(
        &s3.home,
        "bash",
        "export HISTTIMEFORMAT='%F %T '\nshopt -s histappend\nexport HISTSIZE=100000\n",
    );
    zusage(&s3.home, &s3.data).arg("doctor").assert().success();
}

#[test]
fn cli_agent_status_and_files() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["agent", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("agent:"));
}

#[test]
fn cli_capture_local_history_and_hook_inbox() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "rg", "--path", "/bin/rg"])
        .assert()
        .success();
    write_history(&s.home, "zsh", ": 1:1;rg a\n");
    zusage(&s.home, &s.data)
        .arg("capture")
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
    // capture again: nothing new
    zusage(&s.home, &s.data)
        .arg("capture")
        .assert()
        .success()
        .stdout(predicate::str::contains("0 matched"));
    // force re-read: dedup keeps it at 0 matched
    zusage(&s.home, &s.data)
        .arg("capture")
        .arg("--force")
        .assert()
        .success()
        .stdout(predicate::str::contains("0 matched"));
    // hook inbox ingestion
    let log = s.home.join(".local/share/zusage/usage.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(&log, "500\trg x\n").unwrap();
    zusage(&s.home, &s.data)
        .arg("capture")
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
}

#[test]
fn cli_bash_history_without_timestamps_counts() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "ls", "--path", "/bin/ls"])
        .assert()
        .success();
    write_history(&s.home, "bash", "ls -la\nls /\n");
    zusage(&s.home, &s.data)
        .arg("capture")
        .assert()
        .success()
        .stdout(predicate::str::contains("2 matched"));
    zusage(&s.home, &s.data)
        .args(["stats", "ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("2 uses"));
}

#[test]
fn cli_fish_history_parses() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    write_history(
        &s.home,
        "fish",
        "- cmd: git status\n  when: 10\n- cmd: ls\n  when: 20\n",
    );
    zusage(&s.home, &s.data)
        .arg("capture")
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
}

#[test]
fn cli_agent_install_uninstall() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["agent", "install", "--interval", "300"])
        .assert()
        .success()
        .stdout(predicate::str::contains("agent installed"));
    zusage(&s.home, &s.data)
        .args(["agent", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("installed"));
    zusage(&s.home, &s.data)
        .args(["agent", "uninstall"])
        .assert()
        .success()
        .stdout(predicate::str::contains("agent uninstalled"));
    zusage(&s.home, &s.data)
        .args(["agent", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("not installed"));
}

#[test]
fn cli_hook_install_detects_shell_from_env() {
    let s = sandbox();
    // SHELL=/usr/bin/fish -> installs into fish config
    zusage(&s.home, &s.data)
        .env("SHELL", "/usr/bin/fish")
        .args(["hook", "install"])
        .assert()
        .success()
        .stdout(predicate::str::contains("installed fish hook"));
    assert!(s.home.join(".config/fish/config.fish").exists());
    // SHELL=/bin/bash -> bash hook
    zusage(&s.home, &s.data)
        .env("SHELL", "/bin/bash")
        .args(["hook", "install"])
        .assert()
        .success()
        .stdout(predicate::str::contains("installed bash hook"));
    assert!(s.home.join(".bashrc").exists());
}

#[test]
fn cli_capture_detects_foreign_history_kind() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    // fish by name
    let f1 = s.data.join("server.fish_history");
    fs::write(&f1, "- cmd: git status\n  when: 5\n").unwrap();
    zusage(&s.home, &s.data)
        .args(["capture", f1.to_str().unwrap(), "--host", "h-f"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
    // zsh by name
    let f2 = s.data.join("backup.zsh_history");
    fs::write(&f2, ": 6:1;git add .\n").unwrap();
    zusage(&s.home, &s.data)
        .args(["capture", f2.to_str().unwrap(), "--host", "h-z"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
    // unknown name, sniffed as fish
    let f3 = s.data.join("history.backup");
    fs::write(&f3, "- cmd: git log\n  when: 7\n").unwrap();
    zusage(&s.home, &s.data)
        .args(["capture", f3.to_str().unwrap(), "--host", "h-x"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
    // unknown name, sniffed as zsh
    let f4 = s.data.join("history.old");
    fs::write(&f4, ": 8:1;git pull\n").unwrap();
    zusage(&s.home, &s.data)
        .args(["capture", f4.to_str().unwrap(), "--host", "h-y"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
    // unknown name, default bash
    let f5 = s.data.join("history.txt");
    fs::write(&f5, "git push\n").unwrap();
    zusage(&s.home, &s.data)
        .args(["capture", f5.to_str().unwrap(), "--host", "h-w"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 matched"));
}

#[test]
fn cli_stats_host_resolves_by_hostname() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    write_history(&s.home, "zsh", ": 1:1;git status\n");
    zusage(&s.home, &s.data).arg("capture").assert().success();
    // --host matches the hostname testhost
    zusage(&s.home, &s.data)
        .args(["stats", "git", "--host", "testhost"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 uses"));
    // and the id h-test
    zusage(&s.home, &s.data)
        .args(["stats", "git", "--host", "h-test"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 uses"));
}

#[test]
fn cli_scan_discovers_go_bin() {
    let s = sandbox();
    let go_bin = s._tmp.path().join("gobin");
    fs::create_dir_all(&go_bin).unwrap();
    fs::write(go_bin.join("gotool"), "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(go_bin.join("gotool"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut cmd = zusage(&s.home, &s.data);
    cmd.env("ZUSAGE_GO_BIN", &go_bin)
        .arg("scan")
        .assert()
        .success()
        .stdout(predicate::str::contains("go: 1"));
}

#[test]
fn cli_error_paths() {
    let s = sandbox();
    // empty registry: list explains how to get started instead of failing
    zusage(&s.home, &s.data)
        .args(["list", "--source", "bogus"])
        .assert()
        .success()
        .stderr(predicate::str::contains("no tools tracked yet"));
    // invalid source filter on a non-empty registry fails
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    zusage(&s.home, &s.data)
        .args(["list", "--source", "bogus"])
        .assert()
        .failure();
    // stats with days=0 renders avg 0.0
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    write_history(&s.home, "zsh", ": 1:1;git status\n");
    zusage(&s.home, &s.data).arg("capture").assert().success();
    zusage(&s.home, &s.data)
        .args(["stats", "git", "--days", "0"])
        .assert()
        .success()
        .stdout(predicate::str::contains("avg/day (0d): 0.0"));
    // stats for a tool with no data errors
    zusage(&s.home, &s.data)
        .args(["add", "empty", "--path", "/bin/empty"])
        .assert()
        .success();
    zusage(&s.home, &s.data)
        .args(["stats", "empty"])
        .assert()
        .failure();
}

#[test]
fn cli_hook_shell_detection_zsh_and_unknown() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .env("SHELL", "/bin/zsh")
        .args(["hook", "install"])
        .assert()
        .success()
        .stdout(predicate::str::contains("installed zsh hook"));
    // unknown shell name falls through to an unsupported-shell error
    zusage(&s.home, &s.data)
        .env("SHELL", "/bin/weird")
        .args(["hook", "install"])
        .assert()
        .failure();
}

#[test]
fn cli_aliases_auto_discovered_and_counted() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "git", "--path", "/usr/bin/git"])
        .assert()
        .success();
    write_rc(
        &s.home,
        "zsh",
        "alias gs='git status'\nalias gco='git checkout'\n",
    );
    write_history(&s.home, "zsh", ": 1:1;gs\n: 2:1;gco\n: 3:1;git log\n");
    zusage(&s.home, &s.data)
        .arg("capture")
        .assert()
        .success()
        .stdout(predicate::str::contains("3 matched"));
    // alias usage counts toward the real tool
    zusage(&s.home, &s.data)
        .args(["stats", "git"])
        .assert()
        .success()
        .stdout(predicate::str::contains("3 uses"));
    // aliases are stored but never listed as rows
    zusage(&s.home, &s.data)
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("git").and(predicate::str::contains("gs").not()));
}

#[test]
fn cli_list_sorts_and_hosts() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "alpha", "--path", "/bin/alpha"])
        .assert()
        .success();
    zusage(&s.home, &s.data)
        .args(["add", "beta", "--path", "/bin/beta"])
        .assert()
        .success();
    write_history(
        &s.home,
        "zsh",
        ": 1:1;beta x\n: 2:1;beta y\n: 3:1;alpha z\n",
    );
    zusage(&s.home, &s.data).arg("capture").assert().success();
    // sort by uses -> beta first
    zusage(&s.home, &s.data)
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("beta").and(predicate::str::contains("alpha")));
    zusage(&s.home, &s.data)
        .args(["list", "--sort", "name"])
        .assert()
        .success()
        .stdout(predicate::str::contains("alpha"));
    // host filter
    zusage(&s.home, &s.data)
        .args(["list", "--host", "h-test"])
        .assert()
        .success()
        .stdout(predicate::str::contains("beta"));
}

#[test]
fn cli_capture_missing_home_is_graceful() {
    let s = sandbox();
    // no history, no tools — everything is a no-op success
    zusage(&s.home, &s.data)
        .arg("capture")
        .assert()
        .success()
        .stdout(predicate::str::contains("captured"));
    zusage(&s.home, &s.data).arg("list").assert().success();
    zusage(&s.home, &s.data).arg("stats").assert().failure();
}

#[test]
fn cli_tools_file_is_valid_json_after_operations() {
    let s = sandbox();
    zusage(&s.home, &s.data)
        .args(["add", "one", "--path", "/bin/one"])
        .assert()
        .success();
    zusage(&s.home, &s.data)
        .args(["add", "two", "--alias-of", "one"])
        .assert()
        .success();
    let v: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(s.data.join("tools.json")).unwrap()).unwrap();
    assert_eq!(v["tools"].as_array().unwrap().len(), 2);
}
