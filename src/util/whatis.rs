//! One-line descriptions for external commands, for command-name completion
//! (`wh<Tab>` offering `whatis` with "display whatis entries for keyword").
//! Fish gets this from the same source (`apropos`/the system's `whatis`
//! database) via its own `__fish_describe_command`, but that path is only
//! reachable once an external command is already known (see
//! `builtins/control/cmd.rs`'s `fish_complete_cmd`) -- completing the
//! command *name* itself never goes through fish at all, so it needs its
//! own lookup.

use crate::lang::errors::CrushResult;
use crate::util::subprocess::run_with_timeout;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const APROPOS_TIMEOUT: Duration = Duration::from_millis(300);
/// How long a cached whatis database (macOS only, see `run_apropos`) is
/// trusted before a rebuild is triggered -- matches fish's own choice in
/// `__fish_apropos` (which calls it "like a week").
const CACHE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Every name ever looked up, for the life of this process. `None` means
/// "already looked up, nothing found" -- distinct from "never asked" (an
/// absent key) -- so a name with no man page is never re-queried either,
/// not just one that resolved successfully.
static DESCRIPTION_CACHE: LazyLock<Mutex<HashMap<String, Option<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// One `apropos` call can be building the cache at a time -- repeated
/// keystrokes against a still-missing/stale cache shouldn't each spawn
/// their own redundant `makewhatis` run.
#[cfg(target_os = "macos")]
static BUILDING_CACHE: AtomicBool = AtomicBool::new(false);

/// Fetches a one-line description for every name in `candidates` -- callers
/// are expected to have already filtered `candidates` down to names
/// starting with `prefix` (see `complete_path_entries`); `prefix` here is
/// used only to build the one query that covers all of them at once, not to
/// re-filter. Names already seen in a previous call (found or not) are
/// answered straight from the cache without shelling out again, so
/// narrowing or widening the same prefix as the user types never repeats
/// work for a name already looked up.
pub fn describe_commands(prefix: &str, candidates: &[String]) -> HashMap<String, String> {
    let mut result = HashMap::new();
    let mut uncached: Vec<&String> = Vec::new();
    {
        let cache = DESCRIPTION_CACHE.lock();
        for name in candidates {
            match cache.get(name) {
                Some(Some(d)) => {
                    result.insert(name.clone(), d.clone());
                }
                Some(None) => {}
                None => uncached.push(name),
            }
        }
    }
    if uncached.is_empty() {
        return result;
    }

    let mut found: HashMap<String, String> = HashMap::new();
    if let Some(output) = run_apropos(prefix) {
        parse_apropos_output(&output, &mut found);
    }

    let mut cache = DESCRIPTION_CACHE.lock();
    for name in uncached {
        match found.get(name) {
            Some(d) => {
                cache.insert(name.clone(), Some(d.clone()));
                result.insert(name.clone(), d.clone());
            }
            None => {
                cache.insert(name.clone(), None);
            }
        }
    }
    result
}

/// Parses `apropos`'s own output format -- one line per man page, shaped
/// like `name(section), alias(section) - description` -- into `name ->
/// description`. Best-effort: a line that doesn't look like that (no
/// " - " separator, or an empty description) is simply skipped rather than
/// treated as an error, same as `syntax_highlight`'s own tolerance for
/// malformed input elsewhere in this codebase. When the same name appears
/// more than once (multiple man sections, or an alias list), the first
/// description wins -- this is best-effort documentation for a completion
/// candidate, not an authoritative lookup that needs to pick the "right"
/// one.
fn parse_apropos_output(output: &str, into: &mut HashMap<String, String>) {
    for line in output.lines() {
        let Some(sep) = line.find(" - ") else {
            continue;
        };
        let names_part = &line[..sep];
        let desc_part = line[sep + 3..].trim();
        if desc_part.is_empty() {
            continue;
        }
        for name_entry in names_part.split(',') {
            let Some(name) = name_entry.trim().split('(').next() else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            into.entry(name.to_string()).or_insert_with(|| desc_part.to_string());
        }
    }
}

/// Deliberately unanchored (plain `prefix`, not `^prefix`) -- unlike fish's own
/// `__fish_apropos "^$argv"`, which anchors to the start of the *whole line*, not
/// to each individual name on it. Confirmed directly: `whatis`'s own man page is
/// filed as "man(1), apropos(1), whatis(1) - display online manual documentation
/// pages" -- keyed first under "man", so an anchored `^wh` search (what fish
/// itself does, and misses "whatis" for exactly this reason) never matches that
/// line at all, even though "whatis" is right there as its third name. An
/// unanchored search returns far more lines (e.g. "w" alone: ~2300 vs ~10 on this
/// machine) but costs no more time (still one call, ~30-40ms either way once the
/// database is warm) and no correctness risk: `parse_apropos_output` only ever
/// extracts names from each line's own name list, and `describe_commands` only
/// ever looks up names already confirmed to be real `$PATH` candidates, so a line
/// that matched on its description text rather than a name just contributes
/// entries nothing ever reads.
#[cfg(target_os = "macos")]
fn run_apropos(prefix: &str) -> Option<String> {
    // Mirrors fish's own `__fish_apropos` detection exactly: if `apropos`
    // isn't the stock, slow BSD binary at /usr/bin/apropos (e.g. a
    // homebrew-installed man-db providing its own, already-indexed
    // apropos), it's already fast -- use it directly. The cache-building
    // dance below exists specifically for the stock macOS binary's own
    // broken system whatis database (the system volume it would live under
    // is read-only, so `apropos` tries and fails to rebuild it on every
    // call), not as a general-purpose cache crush needs regardless of
    // platform.
    let is_stock = crate::lang::command_invocation::resolve_external_command("apropos")
        .ok()
        .flatten()
        .map(|p| p == std::path::Path::new("/usr/bin/apropos"))
        .unwrap_or(false);
    if !is_stock {
        let mut cmd = Command::new("apropos");
        cmd.arg(prefix);
        return run_with_timeout(cmd, APROPOS_TIMEOUT);
    }

    let Ok(dir) = cache_dir() else {
        return None;
    };
    let whatis_db = dir.join("whatis");
    if !whatis_db.is_file() {
        // Never built on this machine -- skip the description this one time
        // (building it synchronously here would mean paying the exact ~1s
        // stall this whole thing exists to avoid) and kick off a background
        // build so the next lookup has something to use.
        spawn_cache_build(dir, whatis_db);
        return None;
    }
    if is_stale(&whatis_db) {
        spawn_cache_build(dir.clone(), whatis_db.clone());
    }
    let mut cmd = Command::new("/usr/bin/apropos");
    cmd.env("MANPATH", &dir);
    cmd.arg(prefix);
    run_with_timeout(cmd, APROPOS_TIMEOUT)
}

/// See the `#[cfg(target_os = "macos")]` version's own doc comment for why this
/// is unanchored.
#[cfg(not(target_os = "macos"))]
fn run_apropos(prefix: &str) -> Option<String> {
    // Every other OS's own apropos already has a real, system-maintained
    // index (man-db and friends) -- the same assumption fish's own
    // `__fish_apropos` makes, gating its caching workaround on `uname =
    // Darwin` specifically rather than applying it everywhere.
    let mut cmd = Command::new("apropos");
    cmd.arg(prefix);
    run_with_timeout(cmd, APROPOS_TIMEOUT)
}

#[cfg(target_os = "macos")]
fn is_stale(whatis_db: &std::path::Path) -> bool {
    std::fs::metadata(whatis_db)
        .and_then(|m| m.modified())
        .map(|modified| {
            modified
                .elapsed()
                .map(|age| age >= CACHE_MAX_AGE)
                .unwrap_or(false)
        })
        .unwrap_or(true)
}

#[cfg(target_os = "macos")]
fn cache_dir() -> CrushResult<PathBuf> {
    Ok(crate::lang::interactive::cache_dir()?.join("whatis"))
}

#[cfg(target_os = "macos")]
fn spawn_cache_build(dir: PathBuf, whatis_db: PathBuf) {
    if BUILDING_CACHE.swap(true, Ordering::SeqCst) {
        return;
    }
    // Deliberately untracked/unjoined, the same pattern crush's own async
    // print threads already use: this is session-level maintenance, not
    // part of any job, and nothing needs to wait for it or know when it's
    // done -- the next `describe_commands` call just finds a fresher (or
    // first-ever) cache file whenever it happens to be ready.
    let spawned = std::thread::Builder::new()
        .name("whatis-cache-build".to_string())
        .spawn(move || {
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(manpath_output) = Command::new("/usr/bin/manpath").output() {
                if let Ok(manpath_str) = String::from_utf8(manpath_output.stdout) {
                    let dirs: Vec<PathBuf> = manpath_str
                        .trim()
                        .split(':')
                        .filter(|s| !s.is_empty())
                        .filter_map(|s| std::fs::canonicalize(s).ok())
                        .collect();
                    if !dirs.is_empty() {
                        let mut cmd = Command::new("/usr/libexec/makewhatis");
                        cmd.arg("-o").arg(&whatis_db);
                        cmd.args(&dirs);
                        let _ = cmd.output();
                    }
                }
            }
            BUILDING_CACHE.store(false, Ordering::SeqCst);
        })
        .is_ok();
    if !spawned {
        BUILDING_CACHE.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::parse_apropos_output;
    use std::collections::HashMap;

    #[test]
    fn parses_a_simple_line() {
        let mut into = HashMap::new();
        parse_apropos_output("ls(1)                    - list directory contents", &mut into);
        assert_eq!(into.get("ls").map(|s| s.as_str()), Some("list directory contents"));
    }

    #[test]
    fn parses_multiple_aliases_on_one_line() {
        let mut into = HashMap::new();
        parse_apropos_output(
            "grep(1), egrep(1), fgrep(1) - file pattern searcher",
            &mut into,
        );
        assert_eq!(into.get("grep").map(|s| s.as_str()), Some("file pattern searcher"));
        assert_eq!(into.get("egrep").map(|s| s.as_str()), Some("file pattern searcher"));
        assert_eq!(into.get("fgrep").map(|s| s.as_str()), Some("file pattern searcher"));
    }

    #[test]
    fn first_description_wins_for_a_repeated_name() {
        let mut into = HashMap::new();
        parse_apropos_output("whatis(1) - first\nwhatis(1) - second", &mut into);
        assert_eq!(into.get("whatis").map(|s| s.as_str()), Some("first"));
    }

    #[test]
    fn ignores_lines_with_no_separator_or_empty_description() {
        let mut into = HashMap::new();
        parse_apropos_output("not a valid line\nfoo(1) -   \n", &mut into);
        assert!(into.is_empty());
    }
}
