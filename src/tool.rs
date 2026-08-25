//! Tool discovery and registry merge logic.
//!
//! Discovery scans the cargo / brew / go bin directories; manual tools are
//! merged in and always preserved across rescans.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::store::{Source, Tool, ToolsFile};

/// A discovered binary (name, source, absolute path).
pub struct Discovered {
    pub name: String,
    pub source: Source,
    pub path: PathBuf,
}

/// Discover binaries from the cargo / brew / go bin directories.
/// Paths come from `Paths` (env overrides win); missing dirs are skipped.
pub fn discover_all(paths: &crate::store::Paths) -> Vec<Discovered> {
    let mut out = Vec::new();
    if let Some(dir) = paths.cargo_bin() {
        out.extend(scan_bin_dir(&dir, Source::Cargo));
    }
    if let Some(dir) = paths.brew_bin() {
        out.extend(scan_bin_dir(&dir, Source::Brew));
    }
    if let Some(dir) = paths.go_bin() {
        out.extend(scan_bin_dir(&dir, Source::Go));
    }
    out
}

/// Scan a bin directory for executables, returning (name, path) pairs.
/// Non-executable files and dotfiles are ignored.
pub fn scan_bin_dir(dir: &Path, source: Source) -> Vec<Discovered> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if !is_executable(&path) {
            continue;
        }
        out.push(Discovered { name, source, path });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(m) => m.is_file() && m.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Merge discovered binaries into the registry.
///
/// Rules:
/// - Manual tools (and aliases) are always kept, with their source untouched.
/// - Auto-discovered tools update the source/path of existing entries.
/// - New binaries are appended.
/// - Tools that no longer resolve to an existing binary are kept (they may be
///   used from another machine) but their path is cleared.
pub fn merge_discovered(registry: &mut ToolsFile, discovered: &[Discovered]) -> Result<()> {
    let existing: HashSet<String> = registry.tools.iter().map(|t| t.name.clone()).collect();
    let mut new_entries: Vec<Tool> = Vec::new();
    for d in discovered {
        if existing.contains(&d.name) {
            if let Some(t) = registry.tools.iter_mut().find(|t| t.name == d.name) {
                // Manual tools and aliases are never overwritten by discovery.
                if t.alias_of.is_none() && t.source != Some(Source::Manual) {
                    t.source = Some(d.source);
                    t.path = Some(d.path.to_string_lossy().to_string());
                }
            }
        } else {
            new_entries.push(Tool {
                name: d.name.clone(),
                source: Some(d.source),
                path: Some(d.path.to_string_lossy().to_string()),
                added_at: None,
                alias_of: None,
            });
        }
    }
    registry.tools.extend(new_entries);
    // Clear paths that no longer resolve (unless manual or alias).
    for t in &mut registry.tools {
        if t.alias_of.is_none() && t.source != Some(Source::Manual) {
            if let Some(p) = &t.path {
                if !Path::new(p).exists() {
                    t.path = None;
                }
            }
        }
    }
    Ok(())
}

/// Build the matching indexes: real tool names and alias map.
pub fn build_indexes(registry: &ToolsFile) -> (HashSet<String>, HashMap<String, String>) {
    let mut names = HashSet::new();
    let mut aliases = HashMap::new();
    for t in &registry.tools {
        match &t.alias_of {
            Some(target) => {
                aliases.insert(t.name.clone(), target.clone());
            }
            None => {
                names.insert(t.name.clone());
            }
        }
    }
    (names, aliases)
}

/// Resolve a tool name through aliases; returns the target name.
pub fn resolve_name(registry: &ToolsFile, name: &str) -> String {
    let mut cur = name;
    let mut guard = 0;
    loop {
        guard += 1;
        let Some(t) = registry.tools.iter().find(|t| t.name == cur) else {
            return cur.to_string();
        };
        match &t.alias_of {
            Some(target) => {
                cur = target;
                if guard > 32 {
                    return cur.to_string();
                }
            }
            None => return cur.to_string(),
        }
    }
}

/// Find a tool by name (case-sensitive), used by `add`/`remove`/`stats`.
pub fn find_tool<'a>(registry: &'a ToolsFile, _name: &str) -> Option<&'a Tool> {
    registry.tools.iter().find(|t| t.name == _name)
}

/// Remove a tool from the registry by name.
pub fn remove_tool(registry: &mut ToolsFile, name: &str) -> bool {
    let before = registry.tools.len();
    registry.tools.retain(|t| t.name != name);
    registry.tools.len() != before
}

/// Add a manual tool (or alias). Overwrites an existing entry with the same name.
pub fn add_manual(
    registry: &mut ToolsFile,
    name: &str,
    path: Option<String>,
    alias_of: Option<String>,
    today: &str,
) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("tool name must not be empty");
    }
    if let Some(a) = &alias_of {
        if a.trim().is_empty() {
            anyhow::bail!("--alias-of must not be empty");
        }
    }
    registry.tools.retain(|t| t.name != name);
    registry.tools.push(Tool {
        name: name.to_string(),
        source: Some(Source::Manual),
        path,
        added_at: Some(today.to_string()),
        alias_of: alias_of.map(|a| a.trim().to_string()),
    });
    Ok(())
}

/// Sort tools by name.
pub fn sort_by_name(registry: &mut ToolsFile) {
    registry.tools.sort_by(|a, b| a.name.cmp(&b.name));
}

/// Resolve the absolute path of a binary on PATH (used by `add` without --path).
pub fn which(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(m) = fs::metadata(&candidate) {
                    if m.permissions().mode() & 0o111 != 0 {
                        return Some(candidate);
                    }
                }
            }
            #[cfg(not(unix))]
            {
                return Some(candidate);
            }
        }
    }
    None
}

/// Group tools by source, for summaries.
pub fn count_by_source(registry: &ToolsFile) -> Vec<(Source, usize)> {
    let mut m: HashMap<Option<Source>, usize> = HashMap::new();
    for t in &registry.tools {
        *m.entry(t.source).or_insert(0) += 1;
    }
    let mut v: Vec<(Source, usize)> = m
        .into_iter()
        .filter_map(|(k, n)| k.map(|k| (k, n)))
        .collect();
    v.sort_by_key(|(s, _)| s.label().to_string());
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make_bin(dir: &Path, name: &str) {
        let p = dir.join(name);
        fs::write(&p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn temp() -> tempfile::TempDir {
        tempfile::TempDir::new().unwrap()
    }

    #[test]
    fn scan_bin_dir_basics() {
        let t = temp();
        let dir = t.path().join("bin");
        fs::create_dir_all(&dir).unwrap();
        make_bin(&dir, "bat");
        make_bin(&dir, "rg");
        fs::write(dir.join("note.txt"), "x").unwrap(); // not executable
        fs::write(dir.join(".hidden"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(dir.join(".hidden"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(dir.join("subdir")).unwrap();

        let found = scan_bin_dir(&dir, Source::Cargo);
        let names: Vec<&str> = found.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["bat", "rg"]);
        assert!(found.iter().all(|d| d.source == Source::Cargo));
        // missing dir -> empty
        assert!(scan_bin_dir(&t.path().join("nope"), Source::Go).is_empty());
    }

    #[test]
    fn scan_bin_dir_symlinks_count() {
        let t = temp();
        let dir = t.path().join("bin");
        fs::create_dir_all(&dir).unwrap();
        make_bin(&dir, "real");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let found = scan_bin_dir(&dir, Source::Brew);
        assert!(found.iter().any(|d| d.name == "link"));
    }

    #[test]
    fn merge_preserves_manual_and_aliases() {
        let mut reg = ToolsFile::new();
        reg.tools.push(Tool {
            name: "mine".into(),
            source: Some(Source::Manual),
            path: Some("/x/mine".into()),
            added_at: Some("t".into()),
            alias_of: None,
        });
        reg.tools.push(Tool {
            name: "ll".into(),
            source: Some(Source::Manual),
            path: None,
            added_at: None,
            alias_of: Some("ls".into()),
        });

        let t = temp();
        let p = t.path().join("bin");
        fs::create_dir_all(&p).unwrap();
        make_bin(&p, "rg");
        make_bin(&p, "mine"); // manual tool exists on disk too
        let discovered = scan_bin_dir(&p, Source::Cargo);
        merge_discovered(&mut reg, &discovered).unwrap();

        let mine = find_tool(&reg, "mine").unwrap();
        assert_eq!(mine.source, Some(Source::Manual)); // source untouched
        assert_eq!(mine.path.as_deref(), Some("/x/mine")); // path untouched for manual
        let rg = find_tool(&reg, "rg").unwrap();
        assert_eq!(rg.source, Some(Source::Cargo));
        assert!(rg.path.as_deref().unwrap().ends_with("/bin/rg"));
        let ll = find_tool(&reg, "ll").unwrap();
        assert!(ll.alias_of.is_some()); // alias preserved, not overwritten
        assert_eq!(ll.source, Some(Source::Manual));
    }

    #[test]
    fn merge_updates_existing_auto_source_and_clears_dead_paths() {
        let mut reg = ToolsFile::new();
        let t = temp();
        let p = t.path().join("bin");
        fs::create_dir_all(&p).unwrap();
        // existing entry pointing to a now-missing binary
        reg.tools.push(Tool {
            name: "gone".into(),
            source: Some(Source::Go),
            path: Some("/missing/gone".into()),
            added_at: None,
            alias_of: None,
        });
        make_bin(&p, "rg");
        let discovered = scan_bin_dir(&p, Source::Brew);
        merge_discovered(&mut reg, &discovered).unwrap();

        assert_eq!(find_tool(&reg, "gone").unwrap().path, None); // cleared
        assert_eq!(find_tool(&reg, "gone").unwrap().source, Some(Source::Go)); // kept
        assert_eq!(find_tool(&reg, "rg").unwrap().source, Some(Source::Brew));
    }

    #[test]
    fn build_indexes_and_resolve() {
        let mut reg = ToolsFile::new();
        reg.tools.push(Tool {
            name: "ls".into(),
            source: Some(Source::Brew),
            path: None,
            added_at: None,
            alias_of: None,
        });
        reg.tools.push(Tool {
            name: "ll".into(),
            source: Some(Source::Manual),
            path: None,
            added_at: None,
            alias_of: Some("ls".into()),
        });
        reg.tools.push(Tool {
            name: "l".into(),
            source: Some(Source::Manual),
            path: None,
            added_at: None,
            alias_of: Some("ll".into()),
        });
        let (names, aliases) = build_indexes(&reg);
        assert!(names.contains("ls"));
        assert!(!names.contains("ll"));
        assert_eq!(aliases.get("ll"), Some(&"ls".to_string()));
        assert_eq!(resolve_name(&reg, "l"), "ls"); // chained aliases
        assert_eq!(resolve_name(&reg, "ls"), "ls");
        assert_eq!(resolve_name(&reg, "unknown"), "unknown");
    }

    #[test]
    fn find_and_remove() {
        let mut reg = ToolsFile::new();
        add_manual(&mut reg, "foo", Some("/x/foo".into()), None, "2025-01-01").unwrap();
        assert!(find_tool(&reg, "foo").is_some());
        assert!(remove_tool(&mut reg, "foo"));
        assert!(!remove_tool(&mut reg, "foo"));
        assert!(find_tool(&reg, "foo").is_none());
    }

    #[test]
    fn add_manual_validates() {
        let mut reg = ToolsFile::new();
        assert!(add_manual(&mut reg, "  ", None, None, "t").is_err());
        assert!(add_manual(&mut reg, "ok", None, Some("  ".to_string()), "t").is_err());
        add_manual(
            &mut reg,
            "ok",
            None,
            Some("target".to_string()),
            "2025-01-01",
        )
        .unwrap();
        let t = find_tool(&reg, "ok").unwrap();
        assert_eq!(t.alias_of.as_deref(), Some("target"));
        assert_eq!(t.added_at.as_deref(), Some("2025-01-01"));
        assert_eq!(t.source, Some(Source::Manual));
        // overwrite same name
        add_manual(&mut reg, "ok", Some("/new".into()), None, "2025-01-02").unwrap();
        assert_eq!(reg.tools.len(), 1);
        assert_eq!(find_tool(&reg, "ok").unwrap().path.as_deref(), Some("/new"));
    }

    #[test]
    fn scan_skips_dangling_symlinks() {
        let t = temp();
        let dir = t.path().join("bin");
        fs::create_dir_all(&dir).unwrap();
        make_bin(&dir, "real");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("missing-target"), dir.join("dangling")).unwrap();
        let found = scan_bin_dir(&dir, Source::Cargo);
        let names: Vec<&str> = found.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["real"]);
    }

    #[test]
    fn resolve_name_breaks_alias_cycles() {
        let mut reg = ToolsFile::new();
        reg.tools.push(Tool {
            name: "a".into(),
            source: Some(Source::Manual),
            path: None,
            added_at: None,
            alias_of: Some("b".into()),
        });
        reg.tools.push(Tool {
            name: "b".into(),
            source: Some(Source::Manual),
            path: None,
            added_at: None,
            alias_of: Some("a".into()),
        });
        let resolved = resolve_name(&reg, "a");
        assert!(resolved == "a" || resolved == "b"); // terminates
        assert_eq!(resolve_name(&reg, "unknown"), "unknown");
    }

    #[test]
    fn find_tool_not_found() {
        let reg = ToolsFile::new();
        assert!(find_tool(&reg, "nothing").is_none());
    }

    #[test]
    fn which_finds_on_path() {
        let _g = crate::testutil::env_lock();
        let t = temp();
        let dir = t.path().join("pbin");
        fs::create_dir_all(&dir).unwrap();
        make_bin(&dir, "ztool-test");
        let old = std::env::var_os("PATH");
        let old_str = old
            .clone()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        std::env::set_var("PATH", format!("{}:{}", dir.display(), old_str));
        assert!(which("ztool-test").is_some());
        assert!(which("definitely-not-a-real-tool-xyz").is_none());
        if let Some(o) = old {
            std::env::set_var("PATH", o);
        } else {
            std::env::remove_var("PATH");
        }
    }

    #[test]
    fn count_by_source_groups() {
        let mut reg = ToolsFile::new();
        for (name, src) in [
            ("a", Source::Brew),
            ("b", Source::Brew),
            ("c", Source::Cargo),
            ("d", Source::Manual),
        ] {
            reg.tools.push(Tool {
                name: name.into(),
                source: Some(src),
                path: None,
                added_at: None,
                alias_of: None,
            });
        }
        let counts = count_by_source(&reg);
        assert_eq!(counts.len(), 3);
        assert!(counts.contains(&(Source::Brew, 2)));
        assert!(counts.contains(&(Source::Cargo, 1)));
        assert!(counts.contains(&(Source::Manual, 1)));
    }

    #[test]
    fn sort_by_name_orders() {
        let mut reg = ToolsFile::new();
        for n in ["z", "a", "m"] {
            reg.tools.push(Tool {
                name: n.into(),
                source: None,
                path: None,
                added_at: None,
                alias_of: None,
            });
        }
        sort_by_name(&mut reg);
        let names: Vec<&str> = reg.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["a", "m", "z"]);
    }
}
