//! The part of a diff the built-in reviewer reads (0100): third-party, generated and
//! binary files are left out before the diff is cut to its size cap, so the cap goes
//! to the code the change actually wrote. The reviewer is told which files were left
//! out and which did not fit.

/// Directories holding code copied in from elsewhere.
const VENDORED_DIRS: &[&str] = &[
    "vendor",
    "vendors",
    "third_party",
    "third-party",
    "node_modules",
];

/// File name endings of generated files (minified bundles, source maps).
const GENERATED_SUFFIXES: &[&str] = &[".min.js", ".min.css", ".map"];

/// Lock files written by package managers.
const LOCK_FILES: &[&str] = &[
    "cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "go.sum",
    "poetry.lock",
    "gemfile.lock",
    "composer.lock",
];

/// One `diff --git` section of a unified diff.
struct FileSection<'a> {
    /// The path the section changes; empty for text before the first section.
    path: String,
    text: &'a str,
}

/// What the built-in reviewer is given of a diff.
#[derive(Debug, PartialEq)]
pub struct ReviewDiff {
    /// The sections worth reviewing, in diff order, cut to the size cap.
    pub text: String,
    /// Files left out: third-party, generated or binary.
    pub left_out: Vec<String>,
    /// Reviewed files that did not fit in the cap, in whole or in part.
    pub cut: Vec<String>,
}

impl ReviewDiff {
    /// The diff and, after it, the notes on what is not in it.
    pub fn for_prompt(&self) -> String {
        let mut text = self.text.clone();
        if !self.cut.is_empty() {
            text.push_str(&format!(
                "\n... [diff truncated; read these files for the rest: {}]",
                self.cut.join(", ")
            ));
        }
        if !self.left_out.is_empty() {
            text.push_str(&format!(
                "\n[left out of this diff as third-party, generated or binary files; do not review or read them: {}]",
                self.left_out.join(", ")
            ));
        }
        text
    }
}

/// `diff` without third-party, generated and binary files, cut to `max_bytes`.
pub fn reviewable(diff: &str, max_bytes: usize) -> ReviewDiff {
    let mut kept = Vec::new();
    let mut left_out = Vec::new();
    for section in sections(diff) {
        if !section.path.is_empty() && not_written_by_hand(&section) {
            left_out.push(section.path);
        } else {
            kept.push(section);
        }
    }
    let whole: String = kept.iter().map(|section| section.text).collect();
    let text = crate::text::head(&whole, max_bytes).to_owned();
    // A section ending past the cap is not shown in full.
    let mut cut = Vec::new();
    let mut end = 0;
    for section in &kept {
        end += section.text.len();
        if end > text.len() && !section.path.is_empty() {
            cut.push(section.path.clone());
        }
    }
    ReviewDiff {
        text,
        left_out,
        cut,
    }
}

/// The diff split at its `diff --git` lines.
fn sections(diff: &str) -> Vec<FileSection<'_>> {
    let mut sections = Vec::new();
    let mut start = 0;
    let mut path = String::new();
    let mut offset = 0;
    for line in diff.split_inclusive('\n') {
        if let Some(header) = line.strip_prefix("diff --git ") {
            if offset > start {
                sections.push(FileSection {
                    path: std::mem::take(&mut path),
                    text: &diff[start..offset],
                });
            }
            start = offset;
            path = header_path(header.trim_end());
        }
        offset += line.len();
    }
    if offset > start {
        sections.push(FileSection {
            path,
            text: &diff[start..offset],
        });
    }
    sections
}

/// The new path of a `diff --git a/<old> b/<new>` header.
fn header_path(header: &str) -> String {
    // Paths with special characters are quoted: `"a/<old>" "b/<new>"`.
    if let Some(quoted) = header.strip_suffix('"')
        && let Some(at) = quoted.rfind("\"b/")
    {
        return quoted[at + 3..].to_owned();
    }
    // Unrenamed, the header is `a/P b/P`: its two halves have the same length.
    if header.starts_with("a/") && header.len() >= 5 {
        let half = (header.len() - 5) / 2;
        let middle = 2 + half;
        if header.is_char_boundary(middle)
            && header[middle..].starts_with(" b/")
            && header[2..middle] == header[middle + 3..]
        {
            return header[middle + 3..].to_owned();
        }
    }
    match header.rfind(" b/") {
        Some(at) => header[at + 3..].to_owned(),
        None => header.to_owned(),
    }
}

fn not_written_by_hand(section: &FileSection) -> bool {
    let binary = section
        .text
        .lines()
        .any(|line| line.starts_with("Binary files ") || line == "GIT binary patch");
    binary || generated_path(&section.path)
}

/// A third-party, generated or lock file, by its path alone.
fn generated_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let mut parts: Vec<&str> = lower.split('/').collect();
    let name = parts.pop().unwrap_or_default();
    parts.iter().any(|dir| VENDORED_DIRS.contains(dir))
        || GENERATED_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || LOCK_FILES.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, body: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nindex 1..2 100644\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n{body}"
        )
    }

    fn binary(path: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\nindex 0..1\nBinary files /dev/null and b/{path} differ\n"
        )
    }

    #[test]
    fn third_party_generated_and_binary_files_are_left_out_and_named() {
        let vendor = file(
            "assets/vendor/GLTFLoader.js",
            &"+class GLTFLoader {}\n".repeat(3000),
        );
        let diff = [
            vendor,
            binary("assets/models/Soldier.glb"),
            file("package-lock.json", "+\"lockfileVersion\": 3\n"),
            file("js/world.js", "-const size = 40;\n+const size = 80;\n"),
        ]
        .concat();
        let review = reviewable(&diff, 40 * 1024);
        assert!(review.text.contains("+const size = 80;"), "{}", review.text);
        assert!(!review.text.contains("GLTFLoader {}"), "{}", review.text);
        assert_eq!(
            review.left_out,
            [
                "assets/vendor/GLTFLoader.js",
                "assets/models/Soldier.glb",
                "package-lock.json"
            ]
        );
        assert!(review.cut.is_empty());
        let prompt = review.for_prompt();
        assert!(
            prompt.contains("do not review or read them: assets/vendor/GLTFLoader.js, assets/models/Soldier.glb, package-lock.json"),
            "{prompt}"
        );
    }

    #[test]
    fn files_past_the_cap_are_named() {
        let diff = [
            file("src/a.rs", &"+let a = 1;\n".repeat(200)),
            file("src/b.rs", &"+let b = 2;\n".repeat(200)),
            file("src/c.rs", "+let c = 3;\n"),
        ]
        .concat();
        let review = reviewable(&diff, 3000);
        assert!(review.text.len() <= 3000);
        assert!(review.text.contains("src/a.rs"));
        assert_eq!(review.cut, ["src/b.rs", "src/c.rs"]);
        assert!(
            review
                .for_prompt()
                .contains("read these files for the rest: src/b.rs, src/c.rs")
        );
        let small = reviewable(&diff, 1_000_000);
        assert!(small.cut.is_empty());
        assert_eq!(small.text, diff);
        assert_eq!(small.for_prompt(), diff);
    }

    #[test]
    fn paths_are_judged_by_directory_and_name() {
        assert!(generated_path("vendor/x.go"));
        assert!(generated_path("web/node_modules/pkg/index.js"));
        assert!(generated_path("lib/Third_Party/z.c"));
        assert!(generated_path("dist/app.min.js"));
        assert!(generated_path("Cargo.lock"));
        assert!(generated_path("sub/go.sum"));
        // A component, not a substring; a file named like a directory is code.
        assert!(!generated_path("src/vendored/x.rs"));
        assert!(!generated_path("src/vendor.rs"));
        assert!(!generated_path("src/main.rs"));
    }

    #[test]
    fn header_paths_with_spaces_and_renames() {
        assert_eq!(header_path("a/my b/x.rs b/my b/x.rs"), "my b/x.rs");
        assert_eq!(header_path("a/old.rs b/new.rs"), "new.rs");
        // Without the `a/` prefix (never asked for, but must not panic on UTF-8).
        assert_eq!(header_path("中文 b/中文"), "中文");
        assert_eq!(
            header_path(r#""a/d\303\251j\303\240.rs" "b/d\303\251j\303\240.rs""#),
            r"d\303\251j\303\240.rs"
        );
    }
}
