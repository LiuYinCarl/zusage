//! Shell hook management: generate zero-fork hook snippets for zsh / bash /
//! fish that append every command to the zusage inbox log, and install /
//! uninstall them in the user's rc files.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Markers used to delimit the zusage-managed block in rc files. The whole
/// block sits between two `#####` comment lines so it is easy to spot.
pub const HOOK_MARKER: &str = "##### zusage hook (managed by zusage) #####";
pub const HOOK_MARKER_END: &str = "##### end zusage hook #####";

/// Generate the zsh hook snippet. Zero subprocess forks: uses the built-in
/// `$EPOCHSECONDS` (zsh/datetime module) and `print`, and only writes when
/// `$HISTCMD` advanced (guards against prompt redraws and empty entries).
pub fn zsh_hook_script(log_path: &Path) -> String {
    let log = log_path.display().to_string();
    const T: &str = r#"##### zusage hook (managed by zusage) #####
zmodload -s zsh/datetime
_zusage_log() {
  if [[ $HISTCMD -eq ${_zusage_last_histcmd:-0} ]]; then return; fi
  _zusage_last_histcmd=$HISTCMD
  local _zu_cmd=${history[$((HISTCMD-1))]}
  [[ -z $_zu_cmd ]] && return
  print -r -- "$EPOCHSECONDS"$'\t'"$_zu_cmd" >> '{{LOG}}' 2>/dev/null
}
autoload -Uz add-zsh-hook
add-zsh-hook precmd _zusage_log
##### end zusage hook #####
"#;
    T.replace("{{LOG}}", &log)
}

/// Generate the bash hook snippet. Uses PROMPT_COMMAND + `history 1`; the
/// `date +%s` fork is the unavoidable cost on bash (no built-in epoch).
pub fn bash_hook_script(log_path: &Path) -> String {
    let log = log_path.display().to_string();
    const T: &str = r#"##### zusage hook (managed by zusage) #####
_zusage_log() {
  local _zu_cmd
  _zu_cmd=$(history 1 | sed 's/^ *[0-9]* *//')
  [[ -z $_zu_cmd ]] && return
  printf '%s\t%s\n' "$(date +%s)" "$_zu_cmd" >> '{{LOG}}' 2>/dev/null
}
if [[ -n $PROMPT_COMMAND ]]; then
  PROMPT_COMMAND="_zusage_log; $PROMPT_COMMAND"
else
  PROMPT_COMMAND=_zusage_log
fi
##### end zusage hook #####
"#;
    T.replace("{{LOG}}", &log)
}

/// Generate the fish hook snippet (fish_prompt event).
pub fn fish_hook_script(log_path: &Path) -> String {
    let log = log_path.display().to_string();
    const T: &str = r#"##### zusage hook (managed by zusage) #####
function _zusage_log --on-event fish_prompt
  set -l _zu_cmd (history --function -n 1)
  if test -z "$_zu_cmd"; return; end
  printf '%s\t%s\n' (date +%s) "$_zu_cmd" >> '{{LOG}}' 2>/dev/null
end
##### end zusage hook #####
"#;
    T.replace("{{LOG}}", &log)
}

/// The rc file to modify for a shell.
pub fn rc_file_for(shell: &str, home: &Path) -> Option<PathBuf> {
    match shell {
        "zsh" => Some(home.join(".zshrc")),
        "bash" => Some(home.join(".bashrc")),
        "fish" => Some(home.join(".config").join("fish").join("config.fish")),
        _ => None,
    }
}

/// Install the hook for `shell`, appending (or replacing) the managed block in
/// the rc file. Idempotent. Returns the rc file path.
pub fn install_hook(shell: &str, home: &Path, log_path: &Path) -> Result<PathBuf> {
    let script = match shell {
        "zsh" => zsh_hook_script(log_path),
        "bash" => bash_hook_script(log_path),
        "fish" => fish_hook_script(log_path),
        other => anyhow::bail!("unsupported shell: {other} (expected zsh, bash or fish)"),
    };
    let rc = rc_file_for(shell, home).context("no rc file for shell")?;
    if let Some(parent) = rc.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = fs::read_to_string(&rc).unwrap_or_default();
    let updated = replace_block(&existing, HOOK_MARKER, HOOK_MARKER_END, &script);
    if updated != existing {
        fs::write(&rc, updated).with_context(|| format!("write {}", rc.display()))?;
    }
    Ok(rc)
}

/// Remove the managed hook block from the rc file. Returns true if something
/// was removed.
pub fn uninstall_hook(shell: &str, home: &Path) -> Result<(PathBuf, bool)> {
    let rc = rc_file_for(shell, home).context("no rc file for shell")?;
    if !rc.exists() {
        return Ok((rc, false));
    }
    let existing = fs::read_to_string(&rc)?;
    let cleaned = remove_block(&existing, HOOK_MARKER, HOOK_MARKER_END);
    if cleaned != existing {
        fs::write(&rc, cleaned)?;
        Ok((rc, true))
    } else {
        Ok((rc, false))
    }
}

/// Replace the block between `marker` and `end_marker` with `new`, preserving
/// the rest of the file. If no block exists, the new block is appended after
/// the existing content (ensuring a trailing newline).
pub fn replace_block(existing: &str, marker: &str, end_marker: &str, new: &str) -> String {
    match (existing.find(marker), existing.find(end_marker)) {
        (Some(s), Some(e)) => {
            let mut end = e + end_marker.len();
            if existing[end..].starts_with('\n') {
                end += 1;
            }
            let mut out = String::with_capacity(existing.len() + new.len());
            out.push_str(&existing[..s]);
            out.push_str(new);
            out.push_str(&existing[end..]);
            out
        }
        _ => {
            let mut out = String::with_capacity(existing.len() + new.len() + 1);
            out.push_str(existing);
            if !existing.is_empty() && !existing.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(new);
            out
        }
    }
}

/// Remove the block between `marker` and `end_marker` from `content`, cleaning
/// up one blank line before the block and the newline after it.
pub fn remove_block(content: &str, marker: &str, end_marker: &str) -> String {
    let (start, end) = match (content.find(marker), content.find(end_marker)) {
        (Some(s), Some(e)) => (s, e + end_marker.len()),
        _ => return content.to_string(),
    };
    let mut end = end;
    // Drop the newline that closes the marker line plus any following blanks.
    while content[end..].starts_with('\n') {
        end += 1;
    }
    // Drop one blank line that precedes the block.
    let mut start = start;
    if content[..start].ends_with("\n\n") {
        start -= 1;
    }
    let mut out = String::with_capacity(content.len());
    out.push_str(&content[..start]);
    out.push_str(&content[end..]);
    out
}

/// True when the rc file already contains a managed block.
pub fn has_hook(shell: &str, home: &Path) -> bool {
    rc_file_for(shell, home)
        .and_then(|rc| fs::read_to_string(rc).ok())
        .map(|s| s.contains(HOOK_MARKER))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> tempfile::TempDir {
        tempfile::TempDir::new().unwrap()
    }

    #[test]
    fn zsh_script_contains_zero_fork_primitives() {
        let s = zsh_hook_script(Path::new("/tmp/usage.log"));
        assert!(s.contains("zmodload -s zsh/datetime"));
        assert!(s.contains("EPOCHSECONDS"));
        assert!(s.contains("HISTCMD"));
        assert!(s.contains("print -r --"));
        assert!(s.contains("add-zsh-hook precmd"));
        assert!(s.contains("'/tmp/usage.log'"));
        assert!(s.contains(HOOK_MARKER));
        assert!(s.contains(HOOK_MARKER_END));
        // must NOT fork `date`
        assert!(!s.contains("date +%s"));
        // must not call echo with fork
        assert!(!s.contains("$(echo"));
    }

    #[test]
    fn bash_script_has_prompt_command() {
        let s = bash_hook_script(Path::new("/tmp/usage.log"));
        assert!(s.contains("PROMPT_COMMAND"));
        assert!(s.contains("history 1"));
        assert!(s.contains("/tmp/usage.log"));
    }

    #[test]
    fn fish_script_has_event() {
        let s = fish_hook_script(Path::new("/tmp/usage.log"));
        assert!(s.contains("--on-event fish_prompt"));
        assert!(s.contains("/tmp/usage.log"));
    }

    #[test]
    fn rc_file_selection() {
        let home = Path::new("/home/x");
        assert_eq!(rc_file_for("zsh", home).unwrap(), home.join(".zshrc"));
        assert_eq!(rc_file_for("bash", home).unwrap(), home.join(".bashrc"));
        assert_eq!(
            rc_file_for("fish", home).unwrap(),
            home.join(".config/fish/config.fish")
        );
        assert!(rc_file_for("tcsh", home).is_none());
    }

    #[test]
    fn install_creates_and_appends() {
        let t = temp();
        let home = t.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join(".zshrc"), "export FOO=1\n").unwrap();
        let rc = install_hook("zsh", &home, Path::new("/tmp/u.log")).unwrap();
        let content = fs::read_to_string(&rc).unwrap();
        assert!(content.starts_with("export FOO=1\n"));
        assert!(content.contains(HOOK_MARKER));
        // idempotent: install again produces the same single block
        install_hook("zsh", &home, Path::new("/tmp/u.log")).unwrap();
        let content2 = fs::read_to_string(&rc).unwrap();
        assert_eq!(content, content2);
        assert_eq!(content2.matches(HOOK_MARKER).count(), 1);
    }

    #[test]
    fn install_replaces_existing_block() {
        let t = temp();
        let home = t.path().join("home");
        fs::create_dir_all(&home).unwrap();
        install_hook("zsh", &home, Path::new("/old/path")).unwrap();
        let rc = install_hook("zsh", &home, Path::new("/new/path")).unwrap();
        let content = fs::read_to_string(&rc).unwrap();
        assert!(content.contains("'/new/path'"));
        assert!(!content.contains("'/old/path'"));
    }

    #[test]
    fn uninstall_removes_block() {
        let t = temp();
        let home = t.path().join("home");
        fs::create_dir_all(&home).unwrap();
        install_hook("zsh", &home, Path::new("/tmp/u.log")).unwrap();
        let (rc, removed) = uninstall_hook("zsh", &home).unwrap();
        assert!(removed);
        let content = fs::read_to_string(&rc).unwrap();
        assert!(!content.contains(HOOK_MARKER));
        // second uninstall: nothing to remove
        let (_, removed2) = uninstall_hook("zsh", &home).unwrap();
        assert!(!removed2);
        // missing rc file
        let (_, removed3) = uninstall_hook("bash", &home).unwrap();
        assert!(!removed3);
    }

    #[test]
    fn replace_block_preserves_surroundings() {
        let existing =
            "a\n##### zusage hook (managed by zusage) #####\nOLD\n##### end zusage hook #####\nb\n";
        let out = replace_block(
            existing,
            HOOK_MARKER,
            HOOK_MARKER_END,
            "##### zusage hook (managed by zusage) #####\nNEW\n##### end zusage hook #####\n",
        );
        assert_eq!(
            out,
            "a\n##### zusage hook (managed by zusage) #####\nNEW\n##### end zusage hook #####\nb\n"
        );
        // no existing block -> append after content with a separating newline
        let out2 = replace_block("x\n", HOOK_MARKER, HOOK_MARKER_END, "BLOCK");
        assert_eq!(out2, "x\nBLOCK");
        let out3 = replace_block("", HOOK_MARKER, HOOK_MARKER_END, "BLOCK");
        assert_eq!(out3, "BLOCK");
        let out4 = replace_block("x", HOOK_MARKER, HOOK_MARKER_END, "BLOCK"); // no trailing newline
        assert_eq!(out4, "x\nBLOCK");
    }

    #[test]
    fn remove_block_handles_variants() {
        let with_block = "a\n\n##### zusage hook (managed by zusage) #####\nX\n##### end zusage hook #####\n\nb\n";
        let out = remove_block(with_block, HOOK_MARKER, HOOK_MARKER_END);
        assert_eq!(out, "a\nb\n");
        let no_block = "plain";
        assert_eq!(
            remove_block(no_block, HOOK_MARKER, HOOK_MARKER_END),
            "plain"
        );
        // block not followed by blank line
        let tight =
            "a\n\n##### zusage hook (managed by zusage) #####\nX\n##### end zusage hook #####\nb\n";
        assert_eq!(remove_block(tight, HOOK_MARKER, HOOK_MARKER_END), "a\nb\n");
    }

    #[test]
    fn has_hook_detection() {
        let t = temp();
        let home = t.path().join("home");
        fs::create_dir_all(&home).unwrap();
        assert!(!has_hook("zsh", &home));
        install_hook("zsh", &home, Path::new("/tmp/u.log")).unwrap();
        assert!(has_hook("zsh", &home));
        assert!(!has_hook("bash", &home));
    }

    #[test]
    fn install_unsupported_shell_fails() {
        let t = temp();
        let home = t.path().join("home");
        assert!(install_hook("tcsh", &home, Path::new("/tmp/u.log")).is_err());
    }

    #[test]
    fn fish_install_creates_config_dir() {
        let t = temp();
        let home = t.path().join("home");
        let rc = install_hook("fish", &home, Path::new("/tmp/u.log")).unwrap();
        assert!(rc.exists());
        assert!(rc.parent().unwrap().exists());
    }
}
