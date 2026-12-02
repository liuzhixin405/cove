//! Directories no tool may read, list or write, however wide the workspace:
//! cove's own data directory (configuration with API keys, sessions,
//! permission rules) when it lies inside the workspace, as it does when cove
//! starts in the home directory.

use std::{
    path::{Path, PathBuf},
    sync::RwLock,
};

static PROTECTED: RwLock<Vec<String>> = RwLock::new(Vec::new());
static ACTIVE_SESSION_SCOPE: RwLock<String> = RwLock::new(String::new());

/// Records the foreground session's ID so `<data_dir>/tool-outputs/shell/<session>/<id>.log`
/// may be read back by the active session and its sub-agents, while logs of other sessions stay off limits.
pub fn set_active_session_scope(scope: &str) {
    if !scope.is_empty()
        && let Ok(mut slot) = ACTIVE_SESSION_SCOPE.write()
    {
        scope.clone_into(&mut slot);
    }
}

/// Keeps every tool out of `dir` from now on.
pub fn protect(dir: &Path) {
    let dir = crate::paths::key(&dir.canonicalize().unwrap_or_else(|_| dir.to_owned()));
    if let Ok(mut protected) = PROTECTED.write()
        && !protected.contains(&dir)
    {
        protected.push(dir);
    }
}

/// Whether `path` is a protected directory or lies below one. `path` should be
/// absolute; the walkers and the path resolver pass canonical paths.
pub fn is_protected(path: &Path) -> bool {
    let path = crate::paths::key(path);
    PROTECTED.read().is_ok_and(|protected| {
        protected
            .iter()
            .any(|dir| path == *dir || path.starts_with(&format!("{dir}/")))
    })
}

/// Whether `path` is protected when accessed from `workspace_root`:
/// a cove-managed git worktree (`<data_dir>/worktrees/...`) or check slot
/// (`<data_dir>/check-slots/...`) may access files inside its own `workspace_root`, while
/// `<data_dir>` configuration, sessions, keys and other worktrees stay completely off limits.
pub fn is_protected_in(workspace_root: &Path, path: &Path) -> bool {
    let root_key = crate::paths::key(workspace_root);
    let path_key = crate::paths::key(path);
    PROTECTED.read().is_ok_and(|protected| {
        protected.iter().any(|dir| {
            let under_dir = path_key == *dir || path_key.starts_with(&format!("{dir}/"));
            if !under_dir {
                return false;
            }
            let isolated_workspace = (root_key.starts_with(&format!("{dir}/worktrees/"))
                || root_key.starts_with(&format!("{dir}/check-slots/"))
                || root_key.starts_with(&format!("{dir}/race/")))
                && (path_key == root_key || path_key.starts_with(&format!("{root_key}/")));
            !isolated_workspace
        })
    })
}

/// Whether `path` is one of cove's own spilled tool-output regular files for the active
/// session (`<data_dir>/tool-outputs/output_<16hex>_*.txt` or
/// `<data_dir>/tool-outputs/shell/<active_or_local_scope>/<digits>.log`).
/// Directories and other sessions' shell logs are never readable.
pub fn is_readable_tool_output_for(path: &Path, local_scope: Option<&str>) -> bool {
    let key = crate::paths::key(path);
    let active = ACTIVE_SESSION_SCOPE
        .read()
        .ok()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let local = local_scope.map(str::to_ascii_lowercase).unwrap_or_default();
    PROTECTED.read().is_ok_and(|protected| {
        protected.iter().any(|dir| {
            let prefix = format!("{dir}/tool-outputs/");
            let Some(rest) = key.strip_prefix(&prefix) else {
                return false;
            };
            // Case 1: content-addressed spill file directly under `tool-outputs/`:
            // `output_<16 hex chars>_<tool>.txt` (no subdirectories).
            if !rest.contains('/') {
                return is_spilled_output_filename(rest);
            }
            // Case 2: active session or current sub-agent shell log:
            // `shell/<scope>/<digits>.log`.
            if let Some(after_shell) = rest.strip_prefix("shell/")
                && let Some((scope, file)) = after_shell.split_once('/')
                && !file.contains('/')
                && !scope.is_empty()
                && ((scope == active && !active.is_empty())
                    || (scope == local && !local.is_empty()))
            {
                return file.strip_suffix(".log").is_some_and(|stem| {
                    !stem.is_empty() && stem.chars().all(|c| c.is_ascii_digit())
                });
            }
            false
        })
    })
}

fn is_spilled_output_filename(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("output_") else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(".txt") else {
        return false;
    };
    let Some((hash_hex, suffix)) = stem.split_once('_') else {
        return false;
    };
    !suffix.is_empty() && hash_hex.len() == 16 && hash_hex.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn is_readable_tool_output(path: &Path) -> bool {
    is_readable_tool_output_for(path, None)
}

/// The protected directories below `root`, relative with `/` separators (for the
/// exclude lists of ripgrep and the snapshot repository).
pub fn below(root: &Path) -> Vec<String> {
    let root = crate::paths::key(&root.canonicalize().unwrap_or_else(|_| root.to_owned()));
    PROTECTED
        .read()
        .map(|protected| {
            protected
                .iter()
                .filter_map(|dir| dir.strip_prefix(&format!("{root}/")).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Why `dir` is too wide for a workspace: the home directory or a filesystem root.
pub fn too_wide(dir: &Path) -> Option<&'static str> {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_owned());
    if dir.parent().is_none() || crate::paths::key(&dir).ends_with(':') {
        return Some("a filesystem root");
    }
    let home: Option<PathBuf> = crate::extensions::skills::home_dir();
    let home = home.map(|home| {
        crate::paths::key(&home.canonicalize().unwrap_or_else(|_| home.clone()))
            .trim_end_matches('/')
            .to_owned()
    })?;
    let dir = crate::paths::key(&dir).trim_end_matches('/').to_owned();
    if home == dir {
        return Some("your home directory");
    }
    // `C:\Users`, `/home`: every user's home directory lies below.
    home.starts_with(&format!("{dir}/"))
        .then_some("a directory holding your home directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_directories_and_their_contents_are_recognized() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join(".cove");
        std::fs::create_dir_all(data.join("sessions")).unwrap();
        protect(&data);
        let canonical = data.canonicalize().unwrap();
        assert!(is_protected(&canonical));
        assert!(is_protected(&canonical.join("config.json")));
        assert!(!is_protected(
            &root.path().canonicalize().unwrap().join(".cove-other")
        ));
        assert_eq!(below(root.path()), [".cove"]);
        assert!(too_wide(Path::new("/")).is_some());
        assert!(too_wide(root.path()).is_none());
        if let Some(home) = crate::extensions::skills::home_dir()
            && let Some(parent) = home.parent()
        {
            assert!(
                too_wide(parent).is_some(),
                "{}",
                crate::paths::display(parent)
            );
        }
    }
}
