//! Compact accessibility-tree snapshot and `[ref=eN]` element mapping over CDP
//! `Accessibility.getFullAXTree` payloads.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use serde_json::Value;

const SNAPSHOT_BYTES_LIMIT: usize = 24 * 1024;
const LABEL_MAX_BYTES: usize = 240;
const VALUE_MAX_BYTES: usize = 200;
const URL_MAX_BYTES: usize = 160;

/// Metadata shown at the top of an interactive page snapshot.
pub struct PageHeader<'a> {
    pub page_id: &'a str,
    pub url: &'a str,
    pub title: &'a str,
    pub headed: bool,
    pub allow_local: bool,
    pub profile_note: Option<&'a str>,
    pub file_chooser_open: bool,
    pub last_dialog: Option<&'a str>,
    pub blocked_requests: usize,
}

/// Extra `<input type="file">` controls discovered in DOM when CSS hides them from AXTree.
#[derive(Clone, Debug)]
pub struct HiddenFileInput {
    pub backend_node_id: i64,
    pub label: String,
    pub multiple: bool,
}

#[derive(Clone, Debug)]
struct AxItem {
    role: String,
    name: String,
    value: String,
    url: Option<String>,
    backend_node_id: Option<i64>,
    ignored: bool,
    checked: Option<String>,
    disabled: bool,
    selected: bool,
    expanded: Option<bool>,
    focused: bool,
    required: bool,
    password: bool,
    level: Option<u64>,
    children: Vec<String>,
}

fn ax_str(node: &Value, field: &str) -> String {
    node.get(field)
        .and_then(|v| v.get("value"))
        .and_then(Value::as_str)
        .map(crate::text::one_line)
        .unwrap_or_default()
}

/// What the accessibility tree of one frame says about focus: `Some(true)` when the
/// focused node is a password field, `Some(false)` when nothing or something else is
/// focused, `None` when focus is on a nested frame (its own tree has to answer). Read
/// where the frame's scripts cannot be (a `sandbox` without `allow-scripts`).
pub(super) fn focused_password(nodes: &[Value]) -> Option<bool> {
    let mut answer = Some(false);
    for (_, item) in nodes.iter().filter_map(parse_ax_node) {
        if !item.focused {
            continue;
        }
        if item.password {
            return Some(true);
        }
        if item.role.eq_ignore_ascii_case("iframe") {
            answer = None;
        }
    }
    answer
}

fn parse_ax_node(node: &Value) -> Option<(String, AxItem)> {
    let id = node.get("nodeId")?.as_str()?.to_owned();
    let ignored = node
        .get("ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let role = ax_str(node, "role");
    let name = ax_str(node, "name");
    let value = ax_str(node, "value");
    let backend_node_id = node.get("backendDOMNodeId").and_then(Value::as_i64);
    let children = node
        .get("childIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut checked = None;
    let mut disabled = false;
    let mut selected = false;
    let mut expanded = None;
    let mut focused = false;
    let mut required = false;
    let mut password = role.eq_ignore_ascii_case("password")
        || node
            .get("role")
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("ProtectedTextField"));
    let mut level = None;
    let mut url = None;

    if let Some(props) = node.get("properties").and_then(Value::as_array) {
        for prop in props {
            let Some(pname) = prop.get("name").and_then(Value::as_str) else {
                continue;
            };
            let pval = prop.get("value").and_then(|v| v.get("value"));
            match pname {
                "checked" => {
                    checked = pval.and_then(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .or_else(|| v.as_bool().map(|b| b.to_string()))
                    });
                }
                "disabled" => {
                    disabled = pval.and_then(Value::as_bool).unwrap_or(false);
                }
                "selected" => {
                    selected = pval.and_then(Value::as_bool).unwrap_or(false);
                }
                "expanded" => {
                    expanded = pval.and_then(Value::as_bool);
                }
                "focused" => {
                    focused = pval.and_then(Value::as_bool).unwrap_or(false);
                }
                "required" => {
                    required = pval.and_then(Value::as_bool).unwrap_or(false);
                }
                "level" => {
                    level = pval.and_then(Value::as_u64);
                }
                "url" => {
                    url = pval
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|u| !u.is_empty() && !u.starts_with("javascript:"))
                        .map(|u| crate::text::short(u, URL_MAX_BYTES));
                }
                "inputType"
                    if pval
                        .and_then(Value::as_str)
                        .is_some_and(|t| t.eq_ignore_ascii_case("password")) =>
                {
                    password = true;
                }
                _ => {}
            }
        }
    }

    Some((
        id,
        AxItem {
            role,
            name,
            value,
            url,
            backend_node_id,
            ignored,
            checked,
            disabled,
            selected,
            expanded,
            focused,
            required,
            password,
            level,
            children,
        },
    ))
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "link"
            | "textbox"
            | "searchbox"
            | "combobox"
            | "listbox"
            | "MenuListPopup"
            | "option"
            | "checkbox"
            | "radio"
            | "switch"
            | "tab"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "slider"
            | "spinbutton"
            | "treeitem"
            | "DisclosureTriangle"
    )
}

fn is_noise_role(role: &str) -> bool {
    matches!(role, "InlineTextBox" | "LineBreak" | "RubyText")
}

fn is_wrapper_role(role: &str) -> bool {
    matches!(
        role,
        "" | "none" | "presentation" | "generic" | "Group" | "group" | "Section" | "Paragraph"
    )
}

#[derive(Debug)]
struct RenderedNode {
    line: Option<String>,
    children: Vec<RenderedNode>,
}

/// Element refs of one tab. A backend node keeps its ref across snapshots and numbers only
/// grow, so a ref from an older snapshot names the same element or none: never another one.
#[derive(Clone, Debug)]
pub struct RefBook {
    by_backend: HashMap<i64, String>,
    by_ref: HashMap<String, i64>,
    next: usize,
}

impl Default for RefBook {
    fn default() -> Self {
        Self {
            by_backend: HashMap::new(),
            by_ref: HashMap::new(),
            next: 1,
        }
    }
}

impl RefBook {
    pub fn get(&self, r: &str) -> Option<i64> {
        self.by_ref.get(r).copied()
    }

    fn assign(&mut self, backend_id: i64) -> String {
        if let Some(existing) = self.by_backend.get(&backend_id) {
            return existing.clone();
        }
        let r = format!("e{}", self.next);
        self.next += 1;
        self.by_backend.insert(backend_id, r.clone());
        self.by_ref.insert(r.clone(), backend_id);
        r
    }

    /// Forgets every ref after the main frame navigated (a new renderer may reuse backend
    /// node ids); numbering continues, so old refs stay unknown instead of being reused.
    pub fn reset(&mut self) {
        self.by_backend.clear();
        self.by_ref.clear();
    }

    /// Past [`MAX_REFS`], keeps only the elements of the latest snapshot.
    fn prune(&mut self, shown: &HashSet<i64>) {
        if self.by_ref.len() <= MAX_REFS {
            return;
        }
        self.by_backend.retain(|backend, _| shown.contains(backend));
        self.by_ref.retain(|_, backend| shown.contains(backend));
    }
}

/// Refs a tab keeps before dropping those no longer on the page.
const MAX_REFS: usize = 2000;

struct Builder<'a, 'b> {
    map: &'a HashMap<String, AxItem>,
    password_backends: &'a HashSet<i64>,
    visited: HashSet<String>,
    refs: &'b mut RefBook,
    shown: usize,
    seen_backends: HashSet<i64>,
}

impl Builder<'_, '_> {
    fn assign_ref(&mut self, backend_id: i64) -> String {
        if self.seen_backends.insert(backend_id) {
            self.shown += 1;
        }
        self.refs.assign(backend_id)
    }

    fn build(&mut self, id: &str) -> Vec<RenderedNode> {
        if !self.visited.insert(id.to_owned()) {
            return Vec::new();
        }
        let Some(item) = self.map.get(id) else {
            return Vec::new();
        };
        if is_noise_role(&item.role) {
            return Vec::new();
        }

        let mut child_nodes = Vec::new();
        for cid in &item.children {
            child_nodes.extend(self.build(cid));
        }

        if item.ignored || matches!(item.role.as_str(), "RootWebArea" | "WebArea") {
            return child_nodes;
        }

        if item.role == "StaticText" {
            let text = crate::text::short(&item.name, LABEL_MAX_BYTES);
            if text.is_empty() {
                return Vec::new();
            }
            return vec![RenderedNode {
                line: Some(format!("text: {text:?}")),
                children: Vec::new(),
            }];
        }

        let interactive = is_interactive_role(&item.role);
        let has_states = item.checked.is_some()
            || item.disabled
            || item.selected
            || item.expanded.is_some()
            || item.focused
            || item.required;

        if !interactive && !has_states && is_wrapper_role(&item.role) && item.name.is_empty() {
            return child_nodes;
        }

        let is_password = item.password
            || item
                .backend_node_id
                .is_some_and(|bid| self.password_backends.contains(&bid))
            || (!item.value.is_empty() && item.value.chars().all(|c| c == '\u{2022}'));

        let redundant_single_text = !item.name.is_empty()
            && child_nodes.len() == 1
            && child_nodes[0].children.is_empty()
            && child_nodes[0].line.as_deref().is_some_and(|l| {
                l == format!(
                    "text: {:?}",
                    crate::text::short(&item.name, LABEL_MAX_BYTES)
                )
            });
        if is_password || redundant_single_text {
            child_nodes.clear();
        }

        let mut head = item.role.to_ascii_lowercase();

        if !item.name.is_empty() {
            head.push(' ');
            head.push_str(&format!(
                "{:?}",
                crate::text::short(&item.name, LABEL_MAX_BYTES)
            ));
        }

        if let Some(level) = item.level {
            head.push_str(&format!(" [level={level}]"));
        }

        let needs_ref = interactive
            || (item.role == "img" && !item.name.is_empty() && item.backend_node_id.is_some());
        if needs_ref && let Some(backend_id) = item.backend_node_id {
            let r = self.assign_ref(backend_id);
            head.push_str(&format!(" [ref={r}]"));
        }

        if item.focused {
            head.push_str(" [focused]");
        }
        if let Some(checked) = &item.checked
            && checked != "false"
        {
            if checked == "true" {
                head.push_str(" [checked]");
            } else {
                head.push_str(&format!(" [checked={checked}]"));
            }
        }
        if item.selected {
            head.push_str(" [selected]");
        }
        if let Some(expanded) = item.expanded {
            head.push_str(if expanded {
                " [expanded]"
            } else {
                " [collapsed]"
            });
        }
        if item.required {
            head.push_str(" [required]");
        }
        if item.disabled {
            head.push_str(" [disabled]");
        }

        if is_password {
            head.push_str(" [password]");
            if !item.value.is_empty() {
                head.push_str(" = \"[redacted]\"");
            }
        } else if !item.value.is_empty() && item.value != item.name {
            head.push_str(&format!(
                " = {:?}",
                crate::text::short(&item.value, VALUE_MAX_BYTES)
            ));
        }

        if let Some(url) = &item.url {
            head.push_str(&format!(" -> {url}"));
        }

        vec![RenderedNode {
            line: Some(head),
            children: child_nodes,
        }]
    }
}

fn flatten_lines(nodes: &[RenderedNode], depth: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(depth.min(12));
    for node in nodes {
        if let Some(line) = &node.line {
            out.push(format!("{indent}- {line}"));
            flatten_lines(&node.children, depth + 1, out);
        } else {
            flatten_lines(&node.children, depth, out);
        }
    }
}

fn snapshot_digest(body: &str, url: &str, title: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    title.hash(&mut hasher);
    body.hash(&mut hasher);
    format!("{:08x}", hasher.finish() as u32)
}

/// Renders CDP `Accessibility.getFullAXTree` nodes into a compact text snapshot, assigning
/// element refs from the tab's `refs`.
pub fn render_snapshot(
    header: &PageHeader<'_>,
    ax_nodes: &[Value],
    hidden_files: &[HiddenFileInput],
    password_backends: &HashSet<i64>,
    filter: Option<&str>,
    refs: &mut RefBook,
) -> String {
    let mut map = HashMap::with_capacity(ax_nodes.len());
    let mut order = Vec::with_capacity(ax_nodes.len());
    let mut referenced = HashSet::with_capacity(ax_nodes.len());

    for raw in ax_nodes {
        if let Some((id, item)) = parse_ax_node(raw) {
            for c in &item.children {
                referenced.insert(c.clone());
            }
            order.push(id.clone());
            map.insert(id, item);
        }
    }

    let roots: Vec<String> = order
        .iter()
        .filter(|id| !referenced.contains(*id))
        .cloned()
        .collect();

    let mut builder = Builder {
        map: &map,
        password_backends,
        visited: HashSet::new(),
        refs,
        shown: 0,
        seen_backends: HashSet::new(),
    };

    let mut rendered = Vec::new();
    if roots.is_empty() {
        if let Some(first) = order.first() {
            rendered.extend(builder.build(first));
        }
    } else {
        for root in &roots {
            rendered.extend(builder.build(root));
        }
    }

    for file_input in hidden_files {
        if !builder.seen_backends.contains(&file_input.backend_node_id) {
            let r = builder.assign_ref(file_input.backend_node_id);
            let label = if file_input.label.trim().is_empty() {
                "file upload input".to_owned()
            } else {
                crate::text::short(&file_input.label, 120)
            };
            let multi = if file_input.multiple {
                " [multiple]"
            } else {
                ""
            };
            rendered.push(RenderedNode {
                line: Some(format!("file_input {label:?} [ref={r}]{multi}")),
                children: Vec::new(),
            });
        }
    }

    let mut lines = Vec::new();
    flatten_lines(&rendered, 0, &mut lines);
    let shown = builder.shown;
    builder.refs.prune(&builder.seen_backends);

    let filter_trimmed = filter.map(str::trim).filter(|f| !f.is_empty());
    if let Some(needle) = filter_trimmed {
        let lower = needle.to_lowercase();
        lines.retain(|line| line.to_lowercase().contains(&lower));
    }

    let raw_body = if lines.is_empty() {
        if filter_trimmed.is_some() {
            "(no elements matched filter)".to_owned()
        } else {
            "(empty page)".to_owned()
        }
    } else {
        lines.join("\n")
    };

    let digest = snapshot_digest(&raw_body, header.url, header.title);
    let body = crate::text::clip(
        &raw_body,
        SNAPSHOT_BYTES_LIMIT,
        "\n[snapshot truncated; pass filter=\"...\" or action=\"scroll\" to inspect more]",
    );

    let mut out = String::new();
    let mode = if header.headed { "headed" } else { "headless" };
    let reach = if header.allow_local {
        "public+localhost"
    } else {
        "public"
    };
    out.push_str(&format!(
        "page={} snapshot={digest} mode={mode} reach={reach} refs={}",
        header.page_id, shown
    ));
    if header.blocked_requests > 0 {
        out.push_str(&format!(" blocked_requests={}", header.blocked_requests));
    }
    if let Some(note) = header.profile_note {
        out.push_str(&format!(" profile={note}"));
    }
    out.push('\n');
    out.push_str(&format!(
        "url: {}\ntitle: {}\n",
        crate::text::one_line(header.url),
        crate::text::short(&crate::text::one_line(header.title), 200)
    ));
    if header.file_chooser_open {
        out.push_str(
            "[active file chooser: call browser with action=\"upload\" and files=[\"path/to/file\"]]\n",
        );
    }
    if let Some(dialog) = header.last_dialog {
        out.push_str(&format!(
            "[dialog: {}]\n",
            crate::text::short(&crate::text::one_line(dialog), 240)
        ));
    }
    out.push_str("elements:\n");
    out.push_str(&body);

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_header() -> PageHeader<'static> {
        PageHeader {
            page_id: "p1",
            url: "https://example.com/write",
            title: "Write Post",
            headed: true,
            allow_local: false,
            profile_note: None,
            file_chooser_open: false,
            last_dialog: None,
            blocked_requests: 0,
        }
    }

    #[test]
    fn collapses_wrappers_assigns_refs_and_masks_passwords() {
        let tree = vec![
            json!({
                "nodeId": "1",
                "ignored": false,
                "role": {"value": "RootWebArea"},
                "name": {"value": "Write Post"},
                "childIds": ["2"]
            }),
            json!({
                "nodeId": "2",
                "ignored": false,
                "role": {"value": "generic"},
                "name": {"value": ""},
                "childIds": ["3", "4", "5", "6"]
            }),
            json!({
                "nodeId": "3",
                "ignored": false,
                "role": {"value": "heading"},
                "name": {"value": "Sign in"},
                "properties": [{"name": "level", "value": {"value": 1}}],
                "childIds": ["3t"]
            }),
            json!({
                "nodeId": "3t",
                "ignored": false,
                "role": {"value": "StaticText"},
                "name": {"value": "Sign in"},
                "childIds": []
            }),
            json!({
                "nodeId": "4",
                "ignored": false,
                "role": {"value": "textbox"},
                "name": {"value": "Username"},
                "value": {"value": "alice"},
                "backendDOMNodeId": 101,
                "childIds": []
            }),
            json!({
                "nodeId": "5",
                "ignored": false,
                "role": {"value": "textbox"},
                "name": {"value": "Password"},
                "value": {"value": "s3cr3t!"},
                "backendDOMNodeId": 102,
                "properties": [{"name": "inputType", "value": {"value": "password"}}],
                "childIds": []
            }),
            json!({
                "nodeId": "6",
                "ignored": true,
                "role": {"value": "generic"},
                "childIds": ["7"]
            }),
            json!({
                "nodeId": "7",
                "ignored": false,
                "role": {"value": "button"},
                "name": {"value": "发布"},
                "backendDOMNodeId": 103,
                "childIds": []
            }),
        ];

        let hidden = vec![HiddenFileInput {
            backend_node_id: 204,
            label: "cover".into(),
            multiple: false,
        }];
        let pw_set = HashSet::new();
        let mut refs = RefBook::default();
        let text = render_snapshot(&sample_header(), &tree, &hidden, &pw_set, None, &mut refs);

        assert!(text.contains("page=p1 snapshot="), "{text}");
        assert!(text.contains("- heading \"Sign in\" [level=1]"), "{text}");
        assert!(!text.contains("text: \"Sign in\""), "{text}");
        assert!(
            text.contains("- textbox \"Username\" [ref=e1] = \"alice\""),
            "{text}"
        );
        assert!(!text.contains("s3cr3t!"), "{text}");
        assert!(
            text.contains("- textbox \"Password\" [ref=e2] [password] = \"[redacted]\""),
            "{text}"
        );
        assert!(text.contains("- button \"发布\" [ref=e3]"), "{text}");
        assert!(text.contains("- file_input \"cover\" [ref=e4]"), "{text}");
        assert_eq!(refs.get("e1"), Some(101));
        assert_eq!(refs.get("e2"), Some(102));
        assert_eq!(refs.get("e3"), Some(103));
        assert_eq!(refs.get("e4"), Some(204));

        // A later snapshot keeps refs of surviving nodes and numbers new ones after the
        // highest so far: an old ref never names a different element.
        let mut next = tree.clone();
        next.retain(|node| node["backendDOMNodeId"] != json!(101));
        next.push(json!({
            "nodeId": "9",
            "ignored": false,
            "role": {"value": "button"},
            "name": {"value": "Cancel"},
            "backendDOMNodeId": 300,
            "childIds": []
        }));
        if let Some(root) = next.iter_mut().find(|n| n["nodeId"] == json!("1")) {
            root["childIds"].as_array_mut().unwrap().push(json!("9"));
        }
        let text = render_snapshot(&sample_header(), &next, &hidden, &pw_set, None, &mut refs);
        assert!(text.contains("- button \"发布\" [ref=e3]"), "{text}");
        assert!(text.contains("- button \"Cancel\" [ref=e5]"), "{text}");
        refs.reset();
        assert_eq!(refs.get("e3"), None);
        let text = render_snapshot(&sample_header(), &next, &[], &pw_set, None, &mut refs);
        assert!(
            !text.contains("[ref=e1]") && !text.contains("[ref=e3]"),
            "{text}"
        );
    }

    #[test]
    fn filter_narrows_lines_and_snapshot_hash_changes_on_update() {
        let tree_a = vec![
            json!({
                "nodeId": "1",
                "ignored": false,
                "role": {"value": "RootWebArea"},
                "childIds": ["2", "3"]
            }),
            json!({
                "nodeId": "2",
                "ignored": false,
                "role": {"value": "button"},
                "name": {"value": "Save Draft"},
                "backendDOMNodeId": 11
            }),
            json!({
                "nodeId": "3",
                "ignored": false,
                "role": {"value": "button"},
                "name": {"value": "Publish"},
                "backendDOMNodeId": 12
            }),
        ];
        let mut tree_b = tree_a.clone();
        tree_b[2]["name"]["value"] = json!("Published!");

        let pw_set = HashSet::new();
        let mut refs = RefBook::default();
        let snap_a = render_snapshot(&sample_header(), &tree_a, &[], &pw_set, None, &mut refs);
        let snap_b = render_snapshot(&sample_header(), &tree_b, &[], &pw_set, None, &mut refs);
        assert_ne!(
            snap_a.lines().next(),
            snap_b.lines().next(),
            "first line hash must change when deep content updates"
        );

        let filtered = render_snapshot(
            &sample_header(),
            &tree_a,
            &[],
            &pw_set,
            Some("publish"),
            &mut refs,
        );
        assert!(filtered.contains("Publish") && !filtered.contains("Save Draft"));
    }
}
