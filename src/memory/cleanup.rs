//! Cleanup suggestions for a scope near its limits (0089): the entries tasks have
//! gone longest without, by the task ledger's injection times. Read-only and
//! deterministic; the user removes entries with `/config memory remove`.

use std::collections::HashMap;

use crate::memory::store::{Entry, Usage};

/// Entries one review lists.
pub const LISTED: usize = 15;

pub struct Candidate<'a> {
    pub entry: &'a Entry,
    /// The last time a task was given it, when the ledger has one.
    pub injected: Option<u64>,
}

impl Candidate<'_> {
    /// The time ranked by: the last injection, or the last update without one.
    fn used(&self) -> u64 {
        self.injected.unwrap_or(0).max(self.entry.updated)
    }
}

/// The `limit` entries least recently used, oldest first; ties put the larger first.
pub fn candidates<'a>(
    entries: &'a [Entry],
    injected: &HashMap<String, u64>,
    limit: usize,
) -> Vec<Candidate<'a>> {
    let mut all: Vec<Candidate> = entries
        .iter()
        .map(|entry| Candidate {
            entry,
            injected: injected.get(&entry.id).copied(),
        })
        .collect();
    all.sort_by(|a, b| {
        a.used()
            .cmp(&b.used())
            .then(b.entry.content.len().cmp(&a.entry.content.len()))
            .then(a.entry.id.cmp(&b.entry.id))
    });
    all.truncate(limit);
    all
}

/// The review's text: usage, the candidates, and how to remove one.
pub fn render(
    scope: &str,
    entries: &[Entry],
    injected: &HashMap<String, u64>,
    ledger_since: Option<u64>,
    now: u64,
) -> String {
    let usage = Usage::of(entries);
    let mut text = crate::trf!("storage.memory", usage.summary());
    if entries.is_empty() {
        text.push_str(crate::tr!("storage.empty_memory"));
        return text;
    }
    let listed = candidates(entries, injected, LISTED);
    text.push_str(&crate::trf!("storage.oldest", listed.len()));
    for candidate in &listed {
        let entry = candidate.entry;
        let when = match candidate.injected {
            Some(at) => crate::trf!("storage.injected", now.saturating_sub(at) / 86_400),
            None => crate::trf!(
                "storage.not_injected",
                crate::session::time::stamp(entry.updated)
            ),
        };
        text.push_str(&crate::trf!(
            "storage.memory_row",
            crate::text::head(&entry.id, 8),
            crate::text::clip_width(&crate::text::visible_row(&entry.title), 60),
            entry.content.len()
        ));
    }
    let freed: usize = listed.iter().map(|c| c.entry.content.len()).sum();
    text.push_str(&crate::trf!(
        "storage.memory_remove",
        freed / 1024,
        match ledger_since {
            Some(since) => crate::trf!("storage.ledger_start", crate::session::time::stamp(since)),
            None => crate::tr!("storage.no_ledger").into(),
        }
    ));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, updated: u64, size: usize) -> Entry {
        Entry {
            version: 1,
            id: id.into(),
            title: format!("title {id}"),
            content: "x".repeat(size),
            source: "test".into(),
            created: updated,
            updated,
            provenance: Vec::new(),
        }
    }

    #[test]
    fn the_least_recently_used_come_first() {
        let entries = vec![
            entry("recent", 100, 10),
            entry("injected-long-ago", 50, 10),
            entry("old-small", 10, 1),
            entry("old-large", 10, 500),
        ];
        // "recent" was updated at 100 but injected at 900; "injected-long-ago" at 60.
        let injected = HashMap::from([
            ("recent".to_owned(), 900),
            ("injected-long-ago".to_owned(), 60),
        ]);
        let order: Vec<&str> = candidates(&entries, &injected, 10)
            .iter()
            .map(|c| c.entry.id.as_str())
            .collect();
        assert_eq!(
            order,
            ["old-large", "old-small", "injected-long-ago", "recent"]
        );
        assert_eq!(candidates(&entries, &injected, 2).len(), 2);
        let text = render("项目", &entries, &injected, Some(60), 60 + 3 * 86_400);
        assert!(text.contains("4 条"), "{text}");
        assert!(text.contains("3 天前注入"), "{text}");
        assert!(text.contains("台账里没有注入记录"), "{text}");
        assert!(text.contains("/config memory remove <id>"), "{text}");
        assert!(render("项目", &[], &injected, None, 0).contains("没有记忆条目"));
    }

    #[test]
    fn usage_takes_the_larger_share() {
        let few_large: Vec<Entry> = (0..10)
            .map(|i| entry(&i.to_string(), 0, 25 * 1024))
            .collect();
        let usage = Usage::of(&few_large);
        assert_eq!(usage.entries, 10);
        assert!((usage.ratio() - 250.0 / 300.0).abs() < 1e-9);
        assert!(usage.near_full());
        let many_small: Vec<Entry> = (0..205).map(|i| entry(&i.to_string(), 0, 1)).collect();
        assert!(Usage::of(&many_small).near_full());
        assert!(!Usage::of(&many_small[..100]).near_full());
        assert!(Usage::of(&few_large).summary().contains("已用 83%"));
    }
}
