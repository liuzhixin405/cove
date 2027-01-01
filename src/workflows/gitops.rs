//! Git for `/diff git` and `/commit`: read-only listings, and a commit that takes
//! only staged content unless `--all`/`--only` select files through a temporary
//! index built from HEAD (the user's own index is never rewritten by the selection).

use std::path::{Component, Path, PathBuf};

use crate::domain::{Error, Result};

const DIFF_LIMIT: usize = 256 * 1024;

pub struct Git {
    pub root: PathBuf,
    /// Temporary index (`GIT_INDEX_FILE`) for `--all`/`--only`.
    index: Option<PathBuf>,
}

/// Runs git in `dir`; a failure carries git's own message. Diffs are clipped for display
/// later, so the output bound is generous.
async fn git_in(dir: &Path, index: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut git = crate::process::git::Git::new(dir)
        .arg("--literal-pathspecs")
        .args(args.iter().copied())
        .limit(64 * 1024 * 1024);
    if let Some(index) = index {
        git = git.env("GIT_INDEX_FILE", index);
    }
    git.text(&tokio_util::sync::CancellationToken::new()).await
}

fn bounded(mut text: String) -> String {
    if text.len() > DIFF_LIMIT {
        text.truncate(text.floor_char_boundary(DIFF_LIMIT));
        text.push_str(crate::tr!("storage.diff_limit"));
    }
    text
}

/// `/diff git` (full patches) or `/diff git --stat` (file lists, untracked included).
pub async fn diff(cwd: &Path, stat: bool) -> Result<String> {
    let sections: &[(&str, &[&str])] = if stat {
        &[
            (
                crate::tr!("storage.staged"),
                &["diff", "--cached", "--stat"],
            ),
            (crate::tr!("storage.unstaged"), &["diff", "--stat"]),
            (
                crate::tr!("storage.untracked"),
                &["ls-files", "--others", "--exclude-standard"],
            ),
        ]
    } else {
        &[
            (crate::tr!("storage.staged_diff"), &["diff", "--cached"]),
            (crate::tr!("storage.unstaged_diff"), &["diff"]),
        ]
    };
    let mut out = String::new();
    for (title, args) in sections {
        let text = git_in(cwd, None, args).await?;
        if !text.trim().is_empty() {
            out.push_str(&format!("# {title}\n{}\n", text.trim_end()));
        }
    }
    if out.is_empty() {
        out.push_str(crate::tr!("storage.no_diff"));
    }
    Ok(bounded(out))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Scope {
    Staged,
    All,
    Only(Vec<String>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct CommitArgs {
    pub preview: bool,
    /// `--no-review`: commit without the AI review.
    pub review: bool,
    pub scope: Scope,
    pub message: String,
}

pub const COMMIT_USAGE: &str =
    "/commit [--preview] [--no-review] [--all | --only <paths>... --] [message]";

/// Parses the words after `/commit`.
pub fn parse_commit(args: &[&str]) -> std::result::Result<CommitArgs, String> {
    let mut rest = args;
    let (mut preview, mut review) = (false, true);
    while let Some(flag) = rest.first() {
        match *flag {
            "--preview" => preview = true,
            "--no-review" => review = false,
            _ => break,
        }
        rest = &rest[1..];
    }
    let scope = match rest.first().copied() {
        Some("--all") => {
            rest = &rest[1..];
            Scope::All
        }
        Some("--only") => {
            let end = rest
                .iter()
                .position(|arg| *arg == "--")
                .filter(|end| *end >= 2)
                .ok_or_else(|| crate::trf!("storage.commit_usage"))?;
            let paths = rest[1..end].iter().map(|path| (*path).to_owned()).collect();
            rest = &rest[end + 1..];
            Scope::Only(paths)
        }
        _ => Scope::Staged,
    };
    if let Some(flag) = rest.first().filter(|arg| arg.starts_with("--")) {
        return Err(crate::trf!("storage.commit_flag"));
    }
    let message = rest.join(" ");
    let message = message
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(&message)
        .trim()
        .to_owned();
    Ok(CommitArgs {
        preview,
        review,
        scope,
        message: if message.is_empty() {
            "auto-commit".into()
        } else {
            message
        },
    })
}

/// `base/relative` without `.`/`..`, lexically (the path may be deleted).
fn normalize(base: &Path, relative: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in base.join(relative).components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

impl Git {
    /// The repository containing `cwd`.
    pub async fn open(cwd: &Path) -> Result<Self> {
        let root = git_in(cwd, None, &["rev-parse", "--show-toplevel"]).await?;
        let root = PathBuf::from(root.trim()).canonicalize()?;
        Ok(Self { root, index: None })
    }

    pub async fn run(&self, args: &[&str]) -> Result<String> {
        git_in(&self.root, self.index.as_deref(), args).await
    }

    /// Repository-relative, `/`-separated paths for `--only`; each must stay inside.
    pub fn repo_paths(&self, cwd: &Path, paths: &[String]) -> Result<Vec<String>> {
        paths
            .iter()
            .map(|path| {
                let absolute = normalize(cwd, Path::new(path));
                let relative = absolute
                    .strip_prefix(&self.root)
                    .ok()
                    .filter(|relative| !path.is_empty() && !relative.as_os_str().is_empty())
                    .ok_or_else(|| Error::Tool(crate::trf!("storage.commit_path")))?;
                Ok(relative.to_string_lossy().replace('\\', "/"))
            })
            .collect()
    }

    /// Builds the temporary index from HEAD (empty before the first commit) plus `paths`
    /// (everything when `None`). The returned directory owns the index file.
    pub async fn select(&mut self, paths: Option<&[String]>) -> Result<tempfile::TempDir> {
        let dir = tempfile::Builder::new()
            .prefix("cove-commit-index-")
            .tempdir()?;
        self.index = Some(dir.path().join("index"));
        let tree = if self
            .run(&["rev-parse", "--verify", "-q", "HEAD"])
            .await
            .is_ok()
        {
            "HEAD"
        } else {
            "--empty"
        };
        self.run(&["read-tree", tree]).await?;
        let mut add = vec!["add", "-A"];
        if let Some(paths) = paths {
            add.push("--");
            add.extend(paths.iter().map(String::as_str));
        }
        self.run(&add).await?;
        Ok(dir)
    }

    pub fn uses_temporary_index(&self) -> bool {
        self.index.is_some()
    }

    /// Paths of the selected index content.
    pub async fn staged_files(&self) -> Result<Vec<String>> {
        Ok(self
            .run(&["diff", "--cached", "--name-only", "-z"])
            .await?
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Selected files whose working-tree content differs from what would be committed.
    pub async fn unstaged_among(&self, files: &[String]) -> Result<String> {
        let mut args = vec!["diff", "--name-only", "--"];
        args.extend(files.iter().map(String::as_str));
        Ok(self.run(&args).await?.trim().to_owned())
    }

    /// After a commit through the temporary index, the user's index learns the
    /// committed content of those files (other staged entries are kept).
    pub async fn sync_index(&self) -> Result<()> {
        let committed = git_in(
            &self.root,
            None,
            &[
                "diff-tree",
                "--root",
                "--no-commit-id",
                "--name-only",
                "-r",
                "-z",
                "HEAD",
            ],
        )
        .await?;
        let names: Vec<&str> = committed.split('\0').filter(|n| !n.is_empty()).collect();
        if names.is_empty() {
            return Ok(());
        }
        let mut args = vec!["reset", "-q", "HEAD", "--"];
        args.extend(names);
        git_in(&self.root, None, &args).await.map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_arguments() {
        assert_eq!(
            parse_commit(&[]).unwrap(),
            CommitArgs {
                preview: false,
                review: true,
                scope: Scope::Staged,
                message: "auto-commit".into()
            }
        );
        assert_eq!(
            parse_commit(&["--preview", "--only", "a.rs", "b.rs", "--", "\"fix", "it\""]).unwrap(),
            CommitArgs {
                preview: true,
                review: true,
                scope: Scope::Only(vec!["a.rs".into(), "b.rs".into()]),
                message: "fix it".into()
            }
        );
        assert_eq!(parse_commit(&["--all", "m"]).unwrap().scope, Scope::All);
        let skipped = parse_commit(&["--no-review", "--preview", "--all", "m"]).unwrap();
        assert!(!skipped.review && skipped.preview && skipped.scope == Scope::All);
        assert!(parse_commit(&["--only", "--"]).is_err());
        assert!(parse_commit(&["--push"]).is_err());
    }

    #[test]
    fn paths_must_stay_in_the_repository() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let git = Git {
            root: root.clone(),
            index: None,
        };
        let sub = root.join("sub");
        assert_eq!(
            git.repo_paths(&sub, &["../a/./b.rs".into()]).unwrap(),
            ["a/b.rs"]
        );
        assert!(git.repo_paths(&root, &["../outside".into()]).is_err());
        assert!(git.repo_paths(&root, &[".".into()]).is_err());
    }
}
