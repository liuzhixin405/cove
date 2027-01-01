//! Stateful interactive browser session over CDP: headless by default, with an explicit
//! visible mode for user handoff,
//! persistent `<data_dir>/browser-profile` login storage with cross-process locking,
//! accessibility snapshots (`[ref=eN]`), trusted mouse/keyboard input, and file-chooser
//! interception.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    domain::{Error, Result},
    process::ManagedChild,
    tools::browser::{
        Cdp, Guard, Reach,
        ax::{HiddenFileInput, PageHeader, RefBook, render_snapshot},
        blocked_ws_urls, detect, loopback_only, push_task, request_addresses, request_allowed,
    },
};

const PASSWORD_REFUSED: &str = "password fields are never filled by cove; call `question` so the user can sign in directly in the open browser window, then call `browser` with action=\"snapshot\"";

/// Element locator accepted by interactive actions: snapshot `ref` (`e1`) or CSS `selector`.
#[derive(Clone, Debug)]
pub enum ElementTarget {
    Ref(String),
    Selector(String),
}

impl ElementTarget {
    pub fn from_parts(r: Option<&str>, selector: Option<&str>) -> Result<Self> {
        if let Some(r) = r.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Self::Ref(normalize_ref(r)));
        }
        if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Self::Selector(sel.to_owned()));
        }
        Err(Error::Tool(
            "this browser action requires `ref` (e.g. \"e3\" from snapshot) or CSS `selector`"
                .into(),
        ))
    }

    pub fn optional(r: Option<&str>, selector: Option<&str>) -> Option<Self> {
        if let Some(r) = r.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(Self::Ref(normalize_ref(r)));
        }
        if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(Self::Selector(sel.to_owned()));
        }
        None
    }
}

/// Strips optional `[ref=...]` or `ref=` wrappers so `"e3"`, `"ref=e3"` and `"[ref=e3]"` all work.
pub fn normalize_ref(raw: &str) -> String {
    let trimmed = raw.trim();
    let unwrapped = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
        .trim();
    unwrapped
        .strip_prefix("ref=")
        .unwrap_or(unwrapped)
        .trim()
        .to_owned()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollDirection {
    #[default]
    Down,
    Up,
}

#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    pub url: String,
    pub page: Option<String>,
    pub new_tab: bool,
    pub allow_local: bool,
    pub headless: Option<bool>,
    pub ephemeral: bool,
    pub filter: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TabSummary {
    pub id: String,
    pub url: String,
    pub title: String,
    pub active: bool,
}

#[derive(Clone, Debug)]
pub struct SessionStatus {
    pub running: bool,
    pub headed: bool,
    pub allow_local: bool,
    pub profile_dir: PathBuf,
    pub profile_mode: &'static str,
    pub tabs: Vec<TabSummary>,
}

enum ProfileHolder {
    Persistent {
        dir: PathBuf,
        _lock: File,
    },
    /// A throw-away directory removed after the browser exits ([`ProfileHolder::cleanup`]);
    /// `Drop` makes one last attempt.
    Temporary {
        dir: PathBuf,
        busy: bool,
    },
}

impl Drop for ProfileHolder {
    fn drop(&mut self) {
        if let Self::Temporary { dir, .. } = self
            && dir.exists()
        {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl ProfileHolder {
    fn temporary(busy: bool) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("cove-browser-")
            .tempdir()?
            .keep();
        Ok(Self::Temporary { dir, busy })
    }

    fn path(&self) -> &Path {
        match self {
            Self::Persistent { dir, .. } | Self::Temporary { dir, .. } => dir,
        }
    }

    fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent { .. })
    }

    /// Removes a temporary profile once the browser has exited; Windows keeps files locked
    /// for a moment after the process ends, so removal is retried.
    async fn cleanup(&self) {
        let Self::Temporary { dir, .. } = self else {
            return;
        };
        let dir = dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for _ in 0..10 {
                if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        })
        .await;
    }

    fn note(&self) -> Option<&'static str> {
        match self {
            Self::Persistent { .. } => None,
            Self::Temporary { busy: true, .. } => Some("temporary(profile_in_use)"),
            Self::Temporary { busy: false, .. } => Some("temporary"),
        }
    }

    fn mode_label(&self) -> &'static str {
        match self {
            Self::Persistent { .. } => crate::tr!("engine.persistent"),
            Self::Temporary { busy: true, .. } => crate::tr!("engine.busy"),
            Self::Temporary { busy: false, .. } => crate::tr!("engine.temporary"),
        }
    }
}

#[derive(Clone, Debug)]
struct Tab {
    id: String,
    target_id: String,
    session_id: String,
    url: String,
    title: String,
    allow_local: bool,
    extra_blocked_ws: HashSet<String>,
    refs: RefBook,
    /// Bumped on every main-frame navigation; a snapshot taken across one drops its refs.
    nav_epoch: u64,
    pending_file_chooser: Option<i64>,
    last_dialog: Option<String>,
}

struct TabBook {
    tabs: Vec<Tab>,
    active: Option<String>,
    next_num: usize,
    dialog_override: Option<(bool, Option<String>)>,
    /// Maps child CDP `sessionId` (iframes, dedicated workers) to its parent `sessionId`.
    parent_sessions: HashMap<String, String>,
    /// Maps attached CDP `sessionId` to `(target_id, kind)`.
    session_targets: HashMap<String, (String, String)>,
    /// Frames by frame id (a page or out-of-process iframe target's own frame id is its
    /// target id): their parent and whether the document they show has a loopback origin.
    frames: HashMap<String, Frame>,
    /// Isolated worlds for focus checks by `(session, frame)`; dropped when the frame
    /// shows another document.
    worlds: HashMap<(String, String), i64>,
    /// Host names (not loopback literals, which bypass the proxy) a request of a tab with
    /// `allow_local` reached on loopback, with the addresses; see [`TabBook::proxy_allows`].
    loopback_hosts: HashMap<String, HashSet<std::net::IpAddr>>,
    /// The page that opened each page target (`targetInfo.openerId`), by target id: a tab
    /// a click opened is followed; one that merely attached meanwhile is not.
    openers: HashMap<String, String>,
}

#[derive(Clone, Debug, Default)]
struct Frame {
    parent: Option<String>,
    loopback: bool,
    /// Whether the frame has shown a document yet (its first navigation is its parent's).
    committed: bool,
}

/// Whether the request headers show no initiator off loopback: an `Origin` or `Referer`
/// that is present must be a loopback origin (`null`, a sandboxed frame's, is not).
fn initiator_on_loopback(headers: &Value) -> bool {
    let Some(headers) = headers.as_object() else {
        return true;
    };
    headers.iter().all(|(name, value)| {
        !(name.eq_ignore_ascii_case("origin") || name.eq_ignore_ascii_case("referer"))
            || value.as_str().is_some_and(origin_is_loopback)
    })
}

/// Whether a document origin (or URL) is on this machine: `localhost`, `*.localhost`,
/// `127.0.0.0/8`, `::1`. Opaque origins (`null`, sandboxed frames) are not.
fn origin_is_loopback(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == "localhost" || domain.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// A web origin (http/https), as opposed to `about:blank`, `data:` or an opaque origin.
fn web_origin(origin: &str) -> bool {
    url::Url::parse(origin.trim()).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

impl Default for TabBook {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active: None,
            next_num: 1,
            dialog_override: None,
            parent_sessions: HashMap::new(),
            session_targets: HashMap::new(),
            frames: HashMap::new(),
            worlds: HashMap::new(),
            loopback_hosts: HashMap::new(),
            openers: HashMap::new(),
        }
    }
}

impl TabBook {
    fn register_session(
        &mut self,
        session_id: String,
        parent_session: Option<String>,
        target_id: String,
        kind: String,
    ) {
        if let Some(parent) = parent_session.filter(|p| !p.is_empty() && p != &session_id) {
            self.parent_sessions.insert(session_id.clone(), parent);
        }
        self.session_targets.insert(session_id, (target_id, kind));
    }

    fn remove_session(&mut self, session_id: &str) {
        self.parent_sessions.remove(session_id);
        self.parent_sessions.retain(|_, p| p != session_id);
        self.session_targets.remove(session_id);
        self.worlds.retain(|(sess, _), _| sess != session_id);
    }

    fn root_session<'a>(&'a self, session_id: &'a str) -> &'a str {
        let mut cur = session_id;
        for _ in 0..8 {
            match self.parent_sessions.get(cur) {
                Some(parent) if parent != cur => cur = parent.as_str(),
                _ => break,
            }
        }
        cur
    }

    fn tab_for_session(&self, sess: &str) -> Option<&Tab> {
        let root = self.root_session(sess);
        let root_tid = self.session_targets.get(root).map(|(tid, _)| tid.as_str());
        self.tabs
            .iter()
            .find(|t| t.session_id == root || root_tid.is_some_and(|tid| t.target_id == tid))
    }

    fn frame_loopback(&self, frame: &str) -> Option<bool> {
        self.frames.get(frame).map(|f| f.loopback)
    }

    /// What `session` (a page, an iframe, a worker) may reach as a whole: loopback only in
    /// a tab opened with `allow_local`, and never through an out-of-process iframe (or
    /// a worker below one) whose document is not itself on loopback.
    fn reach_for_session(&self, session_id: Option<&str>) -> Reach {
        let Some(sess) = session_id else {
            return Reach::PublicOnly;
        };
        let Some(tab) = self.tab_for_session(sess) else {
            return Reach::PublicOnly;
        };
        if !tab.allow_local {
            return Reach::PublicOnly;
        }
        let mut cur = sess;
        for _ in 0..8 {
            if let Some((target, kind)) = self.session_targets.get(cur)
                && kind == "iframe"
                && self.frame_loopback(target) != Some(true)
            {
                return Reach::PublicOnly;
            }
            match self.parent_sessions.get(cur) {
                Some(parent) if parent != cur => cur = parent.as_str(),
                _ => break,
            }
        }
        Reach::PublicAndLoopback
    }

    /// The tab a frame belongs to: up its parents to a tab's main frame (whose id is the
    /// page target's id). An out-of-process frame whose parent frame is not known yet
    /// goes up through the session that attached it.
    fn tab_for_frame(&self, frame: &str) -> Option<&Tab> {
        let mut cur = frame.to_owned();
        for _ in 0..16 {
            if let Some(tab) = self.tabs.iter().find(|t| t.target_id == cur) {
                return Some(tab);
            }
            let parent = self.frames.get(&cur).and_then(|f| f.parent.clone());
            cur = match parent {
                Some(parent) => parent,
                None => {
                    let sess = self
                        .session_targets
                        .iter()
                        .find(|(_, (tid, kind))| *tid == cur && kind == "iframe")
                        .map(|(sess, _)| sess)?;
                    let parent_sess = self.parent_sessions.get(sess)?;
                    self.session_targets.get(parent_sess)?.0.clone()
                }
            };
        }
        None
    }

    /// What one paused request may reach, from the frame that made it (requests pause
    /// browser-wide, so the frame is what is known). Loopback needs a tab opened with
    /// `allow_local` and a loopback document behind the request: that frame's; for a
    /// navigation, `frame` is the frame navigated, not who asked, so a subframe needs a
    /// loopback parent and either no document yet or a loopback one (a public frame cannot
    /// send itself to loopback). Navigations also need `initiator_ok`: no `Origin`/`Referer`
    /// off loopback (a public frame sending the page or a sibling there). A frame no tab
    /// owns gets public only.
    fn request_reach(&self, frame: &str, document: bool, initiator_ok: bool) -> Reach {
        let Some(tab) = self.tab_for_frame(frame) else {
            return Reach::PublicOnly;
        };
        if !tab.allow_local || (document && !initiator_ok) {
            return Reach::PublicOnly;
        }
        let deciding = if document {
            if frame == tab.target_id {
                return Reach::PublicAndLoopback;
            }
            let current = self.frames.get(frame);
            if current.is_some_and(|f| f.committed && !f.loopback) {
                return Reach::PublicOnly;
            }
            current.and_then(|f| f.parent.clone())
        } else {
            Some(frame.to_owned())
        };
        if deciding.is_some_and(|f| self.frame_loopback(&f) == Some(true)) {
            Reach::PublicAndLoopback
        } else {
            Reach::PublicOnly
        }
    }

    fn frame_attached(&mut self, frame: &str, parent: Option<&str>) {
        let entry = self.frames.entry(frame.to_owned()).or_default();
        if let Some(parent) = parent.filter(|p| !p.is_empty()) {
            entry.parent = Some(parent.to_owned());
        }
    }

    fn frame_detached(&mut self, frame: &str) {
        self.frames.remove(frame);
        self.worlds.retain(|(_, f), _| f != frame);
    }

    /// A frame committed a document of `origin`. Returns the tab to take loopback access
    /// from when its main frame left loopback for a web origin (including a page restored
    /// from the back/forward cache, which pauses no request).
    fn frame_navigated(
        &mut self,
        session: &str,
        frame: &str,
        parent: Option<&str>,
        origin: &str,
    ) -> Option<String> {
        self.frame_attached(frame, parent);
        self.worlds.retain(|(_, f), _| f != frame);
        let loopback = origin_is_loopback(origin);
        if let Some(entry) = self.frames.get_mut(frame) {
            entry.loopback = loopback;
            entry.committed = true;
        }
        let main = parent.is_none()
            && self
                .session_targets
                .get(session)
                .is_some_and(|(target, kind)| kind == "page" && target == frame);
        if !main {
            return None;
        }
        self.main_frame_navigated(session);
        (!loopback && web_origin(origin))
            .then(|| {
                self.tabs
                    .iter()
                    .find(|t| t.session_id == session && t.allow_local)
                    .map(|t| t.id.clone())
            })
            .flatten()
    }

    fn ws_patterns_for_session(&self, session_id: Option<&str>) -> Vec<String> {
        let reach = self.reach_for_session(session_id);
        let mut patterns = blocked_ws_urls(reach);
        if let Some(sess) = session_id
            && let Some(tab) = self.tab_for_session(sess)
        {
            for extra in &tab.extra_blocked_ws {
                if !patterns.contains(extra) {
                    patterns.push(extra.clone());
                }
            }
        }
        patterns
    }

    /// Each session of the tab rooted at `root_sess` with its WebSocket block list.
    fn ws_lists_for_tab(&self, root_sess: &str, target_id: &str) -> WsLists {
        self.sessions_for_tab(root_sess, target_id)
            .into_iter()
            .map(|sess| {
                let patterns = self.ws_patterns_for_session(Some(&sess));
                (sess, patterns)
            })
            .collect()
    }

    /// The WebSocket block lists of the tab that `session` belongs to.
    fn ws_lists_for_session(&self, session: &str) -> WsLists {
        match self.tab_for_session(session) {
            Some(tab) => self.ws_lists_for_tab(&tab.session_id, &tab.target_id),
            None => Vec::new(),
        }
    }

    fn set_page_allow_local(&mut self, page_id: &str, allow_local: bool) -> WsLists {
        let Some((root_sess, target_id)) =
            self.tabs.iter_mut().find(|t| t.id == page_id).map(|tab| {
                tab.allow_local = allow_local;
                (tab.session_id.clone(), tab.target_id.clone())
            })
        else {
            return Vec::new();
        };
        if !self.tabs.iter().any(|t| t.allow_local) {
            self.loopback_hosts.clear();
        }
        self.ws_lists_for_tab(&root_sess, &target_id)
    }

    /// Whether the proxy may connect to `host` at `ip`: public addresses always; loopback
    /// only at an address the Fetch check itself resolved the name to, entirely on
    /// loopback, for a request it let reach there (decided by the request's frame), while
    /// some tab still has `allow_local`. A name later rebound elsewhere gets nothing new.
    fn proxy_allows(&self, host: &str, ip: std::net::IpAddr) -> bool {
        crate::tools::web::is_public(ip)
            || (ip.is_loopback()
                && self.tabs.iter().any(|t| t.allow_local)
                && self
                    .loopback_hosts
                    .get(host)
                    .is_some_and(|ips| ips.contains(&ip)))
    }

    /// Records the addresses an allowed request's host name resolved to when all are on
    /// loopback (only a request with loopback reach passes then); a name resolving to a
    /// public address is forgotten.
    fn note_loopback_host(&mut self, host: &str, addresses: &[std::net::IpAddr]) {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if !addresses.is_empty() && addresses.iter().all(std::net::IpAddr::is_loopback) {
            self.loopback_hosts
                .entry(host)
                .or_default()
                .extend(addresses.iter().copied());
        } else {
            self.loopback_hosts.remove(&host);
        }
    }

    fn note_blocked_ws_host(
        &mut self,
        session_id: Option<&str>,
        host: &str,
    ) -> (WsLists, Option<(String, String)>) {
        let patterns_to_add = [format!("ws://{host}*"), format!("wss://{host}*")];
        let Some(sess) = session_id else {
            return (Vec::new(), None);
        };
        let target_info = self.session_targets.get(sess).cloned();
        let root = self.root_session(sess).to_owned();
        let root_tid = self
            .session_targets
            .get(&root)
            .map(|(tid, _)| tid.clone())
            .unwrap_or_default();
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| t.session_id == root || (!root_tid.is_empty() && t.target_id == root_tid))
        {
            for pat in patterns_to_add {
                tab.extra_blocked_ws.insert(pat);
            }
        }
        (self.ws_lists_for_tab(&root, &root_tid), target_info)
    }

    fn sessions_for_tab(&self, root_sess: &str, tab_target_id: &str) -> Vec<String> {
        let mut out = vec![root_sess.to_owned()];
        for (sess, (tid, _)) in &self.session_targets {
            if sess != root_sess {
                let r = self.root_session(sess);
                let r_tid = self
                    .session_targets
                    .get(r)
                    .map(|(t, _)| t.as_str())
                    .unwrap_or(tid.as_str());
                if r == root_sess || (!tab_target_id.is_empty() && r_tid == tab_target_id) {
                    out.push(sess.clone());
                }
            }
        }
        out
    }

    fn frame_sessions_for_page(&self, page_id: &str) -> Vec<String> {
        let Some((root_sess, tab_tid)) = self
            .tabs
            .iter()
            .find(|t| t.id == page_id)
            .map(|t| (t.session_id.as_str(), t.target_id.as_str()))
        else {
            return Vec::new();
        };
        let mut out = vec![root_sess.to_owned()];
        for (sess, (tid, kind)) in &self.session_targets {
            if sess != root_sess && matches!(kind.as_str(), "page" | "iframe") {
                let r = self.root_session(sess);
                let r_tid = self
                    .session_targets
                    .get(r)
                    .map(|(t, _)| t.as_str())
                    .unwrap_or(tid.as_str());
                if r == root_sess || (!tab_tid.is_empty() && r_tid == tab_tid) {
                    out.push(sess.clone());
                }
            }
        }
        out
    }

    /// The tab whose main frame `frame_id` is, when that tab may currently reach loopback.
    fn local_tab_of_main_frame(&self, frame_id: &str) -> Option<String> {
        self.tabs
            .iter()
            .find(|t| t.allow_local && t.target_id == frame_id)
            .map(|t| t.id.clone())
    }

    /// The main frame of `session`'s tab committed a new document: refs of the old one are
    /// forgotten (a new renderer may reuse their backend node ids).
    fn main_frame_navigated(&mut self, session: &str) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.session_id == session) {
            tab.refs.reset();
            tab.nav_epoch += 1;
        }
    }

    /// A tab that was not among `before` and that the page `page_id` opened (a popup or
    /// `target=_blank` link after a click); a page that merely attached meanwhile (the
    /// browser's first blank tab, under load) is not one.
    fn opened_by(&self, page_id: &str, before: &HashSet<String>) -> Option<String> {
        self.tabs
            .iter()
            .filter(|t| !before.contains(&t.id))
            .find(|t| {
                // The opener may be an out-of-process frame of the page: its tab counts.
                self.openers
                    .get(&t.target_id)
                    .and_then(|opener| self.tab_for_frame(opener))
                    .is_some_and(|tab| tab.id == page_id)
            })
            .map(|t| t.id.clone())
    }

    /// Whether a page `page_id` opened since `before` (the targets with openers then)
    /// attached but is not a tab yet.
    fn popup_pending(&self, page_id: &str, before: &HashSet<String>) -> bool {
        self.openers.iter().any(|(target, opener)| {
            !before.contains(target)
                && !self.tabs.iter().any(|t| &t.target_id == target)
                && self
                    .tab_for_frame(opener)
                    .is_some_and(|tab| tab.id == page_id)
        })
    }

    fn upsert_page(
        &mut self,
        target_id: String,
        session_id: String,
        url: String,
        title: String,
        allow_local: bool,
    ) -> String {
        self.session_targets
            .insert(session_id.clone(), (target_id.clone(), "page".into()));
        if let Some(existing) = self.tabs.iter_mut().find(|t| t.target_id == target_id) {
            existing.session_id = session_id;
            if !url.is_empty() {
                existing.url = url;
            }
            if !title.is_empty() {
                existing.title = title;
            }
            return existing.id.clone();
        }
        let id = format!("p{}", self.next_num);
        self.next_num += 1;
        if self.active.is_none() {
            self.active = Some(id.clone());
        }
        self.tabs.push(Tab {
            id: id.clone(),
            target_id,
            session_id,
            url,
            title,
            allow_local,
            extra_blocked_ws: HashSet::new(),
            refs: RefBook::default(),
            nav_epoch: 0,
            pending_file_chooser: None,
            last_dialog: None,
        });
        id
    }

    fn update_info(&mut self, target_id: &str, url: &str, title: &str) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.target_id == target_id) {
            if !url.is_empty() {
                tab.url = url.to_owned();
            }
            if !title.is_empty() {
                tab.title = title.to_owned();
            }
        }
    }

    fn remove_target(&mut self, target_id: &str) {
        self.frames.remove(target_id);
        self.openers.remove(target_id);
        let removed_sessions: Vec<String> = self
            .session_targets
            .iter()
            .filter_map(|(sess, (tid, _))| (tid == target_id).then_some(sess.clone()))
            .collect();
        for sess in removed_sessions {
            self.remove_session(&sess);
        }
        let was_active = self
            .tabs
            .iter()
            .find(|t| t.target_id == target_id)
            .map(|t| t.id.clone());
        self.tabs.retain(|t| t.target_id != target_id);
        if was_active.is_some() && self.active == was_active {
            self.active = self.tabs.last().map(|t| t.id.clone());
        }
    }

    fn resolve_id(&self, requested: Option<&str>) -> Result<String> {
        if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
            if self.tabs.iter().any(|t| t.id == req) {
                return Ok(req.to_owned());
            }
            let available: Vec<&str> = self.tabs.iter().map(|t| t.id.as_str()).collect();
            return Err(Error::Tool(format!(
                "unknown browser page '{req}' (open pages: {})",
                if available.is_empty() {
                    "none".into()
                } else {
                    available.join(", ")
                }
            )));
        }
        if let Some(active) = &self.active
            && self.tabs.iter().any(|t| &t.id == active)
        {
            return Ok(active.clone());
        }
        self.tabs
            .last()
            .map(|t| t.id.clone())
            .ok_or_else(|| Error::Tool("no open browser page; call action=\"open\" first".into()))
    }
}

struct LiveSession {
    cdp: Arc<Cdp>,
    child: tokio::sync::Mutex<ManagedChild>,
    profile: ProfileHolder,
    headed: bool,
    guard: Arc<Guard>,
    book: Arc<Mutex<TabBook>>,
    interceptor: tokio::task::JoinHandle<()>,
    tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    _proxy: super::proxy::Proxy,
    /// Serializes actions; `status` and `close` never wait for it.
    action: tokio::sync::Mutex<()>,
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.interceptor.abort();
        if let Ok(mut list) = self.tasks.lock() {
            for task in list.drain(..) {
                task.abort();
            }
        }
    }
}

impl LiveSession {
    fn is_alive(&self) -> bool {
        !self.cdp.is_closed()
    }

    /// Waits for this session's turn to run an action.
    async fn turn(&self, cancel: &CancellationToken) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        tokio::select! {
            _ = cancel.cancelled() => Err(Error::Cancelled),
            turn = self.action.lock() => Ok(turn),
        }
    }

    async fn apply_page_reach(&self, page_id: &str, allow_local: bool) {
        let lists = self
            .book
            .lock()
            .map(|mut b| b.set_page_allow_local(page_id, allow_local))
            .unwrap_or_default();
        set_ws_lists(&self.cdp, lists).await;
    }

    /// Closes the browser; an action still running fails as its connection goes away.
    /// Returns why the browser process could not be confirmed stopped, if it could not.
    async fn shutdown(&self) -> Option<String> {
        self.interceptor.abort();
        if let Ok(mut list) = self.tasks.lock() {
            for task in list.drain(..) {
                task.abort();
            }
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            self.cdp.call("Browser.close", json!({}), None),
        )
        .await;
        let stopped = self.child.lock().await.stop().await;
        self.profile.cleanup().await;
        stopped.err().map(|err| err.to_string())
    }
}

/// Sends each session its WebSocket block list.
/// WebSocket URL block lists to set, by session.
type WsLists = Vec<(String, Vec<String>)>;

async fn set_ws_lists(cdp: &Cdp, lists: WsLists) {
    for (sess, blocked) in lists {
        let _ = cdp
            .call(
                "Network.setBlockedURLs",
                json!({ "urls": blocked }),
                Some(&sess),
            )
            .await;
    }
}

fn is_user_page_url(url: &str) -> bool {
    !url.starts_with("devtools://")
        && !url.starts_with("chrome-extension://")
        && !url.starts_with("edge://extensions")
}

fn gui_available() -> bool {
    if cfg!(windows) || cfg!(target_os = "macos") {
        true
    } else {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    }
}

fn resolved_headed(headless_override: Option<bool>, gui_available: bool) -> bool {
    match headless_override {
        Some(true) => false,
        Some(false) => gui_available,
        None => false,
    }
}

fn display_env_vars() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for key in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
    ] {
        if let Ok(val) = std::env::var(key)
            && !val.is_empty()
        {
            out.push((key.to_owned(), val));
        }
    }
    out
}

/// WebSocket blocking, page domains and nested auto-attach for a new target, then lets it
/// run. Its requests are already paused by the browser-wide interception.
///
/// All commands are sent in order before any reply is awaited, the release last: a popup
/// waiting for the debugger answers none of them until it is released (it has no renderer
/// yet), and the ones queued before the release take effect before its document runs.
async fn attach_interactive_target(cdp: &Cdp, session: &str, kind: &str, ws_blocked: &[String]) {
    let mut calls: Vec<(&str, Value)> = Vec::new();
    if matches!(
        kind,
        "page" | "iframe" | "worker" | "shared_worker" | "service_worker"
    ) {
        calls.push(("Network.enable", json!({})));
        calls.push(("Network.setBlockedURLs", json!({"urls": ws_blocked})));
    }
    if matches!(kind, "page" | "iframe") {
        // Frame events tell which document makes a request (`TabBook::request_reach`).
        calls.push(("Page.enable", json!({})));
    }
    if kind == "page" {
        calls.push(("DOM.enable", json!({})));
        calls.push(("Accessibility.enable", json!({})));
        calls.push((
            "Page.setInterceptFileChooserDialog",
            json!({"enabled": true}),
        ));
    }
    calls.push((
        "Target.setAutoAttach",
        json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
    ));
    calls.push(("Runtime.runIfWaitingForDebugger", json!({})));
    // `join_all` polls in order, and the connection's sink is a fair lock: the messages
    // leave in this order.
    futures_util::future::join_all(
        calls
            .into_iter()
            .map(|(method, params)| cdp.call(method, params, Some(session))),
    )
    .await;
}
/// Session-scoped interactive browser controller shared by `WorkflowTools` and `/browser`.
pub struct BrowserManager {
    data_dir: PathBuf,
    browser_path: Option<PathBuf>,
    live: tokio::sync::Mutex<Option<Arc<LiveSession>>>,
}

impl BrowserManager {
    pub fn new(data_dir: PathBuf, browser_path: Option<PathBuf>) -> Self {
        Self {
            data_dir,
            browser_path,
            live: tokio::sync::Mutex::new(None),
        }
    }

    pub fn profile_dir(&self) -> PathBuf {
        self.data_dir.join("browser-profile")
    }

    fn profile_lock_path(&self) -> PathBuf {
        self.data_dir.join("browser-profile.lock")
    }

    pub async fn status(&self) -> SessionStatus {
        // Starting a browser holds the slot for up to 20 s; status does not wait for it.
        let Ok(mut guard) = tokio::time::timeout(Duration::from_secs(1), self.live.lock()).await
        else {
            return SessionStatus {
                running: true,
                headed: false,
                allow_local: false,
                profile_dir: self.profile_dir(),
                profile_mode: crate::tr!("engine.starting_browser"),
                tabs: Vec::new(),
            };
        };
        if guard.as_ref().is_some_and(|s| !s.is_alive())
            && let Some(dead) = guard.take()
        {
            dead.shutdown().await;
        }
        let Some(live) = guard.clone() else {
            return SessionStatus {
                running: false,
                headed: false,
                allow_local: false,
                profile_dir: self.profile_dir(),
                profile_mode: crate::tr!("engine.not_started"),
                tabs: Vec::new(),
            };
        };
        drop(guard);
        let (tabs, any_local) = live
            .book
            .lock()
            .map(|b| {
                let active = b.active.clone();
                let any_local = b.tabs.iter().any(|t| t.allow_local);
                let list = b
                    .tabs
                    .iter()
                    .map(|t| TabSummary {
                        id: t.id.clone(),
                        url: t.url.clone(),
                        title: t.title.clone(),
                        active: active.as_deref() == Some(t.id.as_str()),
                    })
                    .collect();
                (list, any_local)
            })
            .unwrap_or_default();
        SessionStatus {
            running: true,
            headed: live.headed,
            allow_local: any_local,
            profile_dir: live.profile.path().to_path_buf(),
            profile_mode: live.profile.mode_label(),
            tabs,
        }
    }

    /// Stops the browser; why its process could not be confirmed stopped, if it could not.
    pub async fn shutdown(&self) -> Option<String> {
        let live = self.live.lock().await.take();
        match live {
            Some(session) => session.shutdown().await,
            None => None,
        }
    }

    /// The running session, after dropping a dead one; actions then take its turn.
    async fn current(&self) -> Result<Arc<LiveSession>> {
        let mut slot = self.live.lock().await;
        if slot.as_ref().is_some_and(|s| !s.is_alive())
            && let Some(dead) = slot.take()
        {
            dead.shutdown().await;
        }
        slot.clone().ok_or_else(|| {
            Error::Tool(
                "no interactive browser is open; call `browser` with action=\"open\" and a `url` first"
                    .into(),
            )
        })
    }

    /// The current URL of `page` (the active tab by default).
    pub async fn page_url(&self, page: Option<&str>) -> Result<String> {
        let live = self.current().await?;
        let b = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?;
        let id = b.resolve_id(page)?;
        Ok(b.tabs
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.url.clone())
            .unwrap_or_default())
    }

    pub async fn clear_profile(&self) -> Result<String> {
        self.shutdown().await;
        let lock_path = self.profile_lock_path();
        let _lock = crate::persist::try_lock(&lock_path, Duration::from_secs(2), |_| {
            Error::Tool(crate::tr!("engine.profile_busy").into())
        })?;
        let dir = self.profile_dir();
        // Browser child processes of a session that just closed may still hold files for
        // a moment (Windows refuses to delete them); the same retries as a temporary
        // profile's cleanup.
        let mut attempt = 0;
        while dir.exists() {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => break,
                Err(_) if attempt < 10 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(crate::trf!(
            "engine.profile_cleared",
            crate::paths::display(&dir)
        ))
    }

    fn prepare_profile(&self, ephemeral: bool) -> Result<ProfileHolder> {
        if ephemeral {
            return ProfileHolder::temporary(false);
        }
        let dir = self.profile_dir();
        std::fs::create_dir_all(&dir)?;
        let lock_path = self.profile_lock_path();
        match crate::persist::try_lock(&lock_path, Duration::from_millis(200), |_| {
            Error::Tool("browser profile busy".into())
        }) {
            Ok(lock) => {
                let _ = std::fs::remove_file(dir.join("DevToolsActivePort"));
                Ok(ProfileHolder::Persistent { dir, _lock: lock })
            }
            Err(_) => ProfileHolder::temporary(true),
        }
    }

    async fn launch(
        &self,
        headless_override: Option<bool>,
        ephemeral: bool,
        cancel: &CancellationToken,
    ) -> Result<LiveSession> {
        let executable = detect(self.browser_path.as_deref()).ok_or_else(|| {
            Error::Tool(
                "interactive browser needs Chrome or Edge (none found; set browser_path or COVE_BROWSER)".into(),
            )
        })?;
        let book = Arc::new(Mutex::new(TabBook::default()));
        let proxy = {
            let book = book.clone();
            super::proxy::Proxy::start(Arc::new(move |host: &str, ip| {
                book.lock().is_ok_and(|b| b.proxy_allows(host, ip))
            }))
            .await?
        };
        let profile = self.prepare_profile(ephemeral)?;
        let headed = resolved_headed(headless_override, gui_available());
        let mut args: Vec<String> = vec![
            "--remote-debugging-port=0".into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--disable-sync".into(),
            "--disable-default-apps".into(),
            "--disable-features=Translate,MediaRouter,OptimizationHints".into(),
            "--hide-crash-restore-bubble".into(),
            "--password-store=basic".into(),
            "--window-size=1280,860".into(),
        ];
        if !headed {
            args.extend(
                [
                    "--headless=new",
                    "--disable-gpu",
                    "--mute-audio",
                    "--hide-scrollbars",
                ]
                .into_iter()
                .map(String::from),
            );
        }
        args.push(proxy.arg());
        args.push(format!(
            "--user-data-dir={}",
            crate::paths::plain(profile.path()).to_string_lossy()
        ));
        args.push("about:blank".into());

        let program = executable
            .to_str()
            .ok_or_else(|| Error::Tool("browser path is not valid UTF-8".into()))?;
        let display_vars = if headed {
            display_env_vars()
        } else {
            Vec::new()
        };
        let mut child = ManagedChild::spawn_with(
            &std::env::current_exe()?,
            profile.path(),
            program,
            &args,
            &[],
            &display_vars,
            cancel,
        )
        .await?;

        let port_file = profile.path().join("DevToolsActivePort");
        let connected = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            let endpoint = loop {
                if cancel.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                if let Ok(text) = std::fs::read_to_string(&port_file) {
                    let mut lines = text.lines();
                    if let (Some(port), Some(path)) = (lines.next(), lines.next())
                        && port.trim().parse::<u16>().is_ok()
                    {
                        break format!("ws://127.0.0.1:{}{}", port.trim(), path.trim());
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(Error::Tool("browser did not start in 20 s".into()));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            Cdp::connect(&endpoint).await
        }
        .await;
        let (cdp, mut events) = match connected {
            Ok(connected) => connected,
            Err(err) => {
                let _ = child.stop().await;
                profile.cleanup().await;
                return Err(err);
            }
        };
        let guard = Arc::new(Guard::default());
        let tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::default();

        let interceptor = {
            let cdp = cdp.clone();
            let guard = guard.clone();
            let book = book.clone();
            let tasks = tasks.clone();
            tokio::spawn(async move {
                let mut seen = HashSet::new();
                while let Some(event) = events.recv().await {
                    let method = event.get("method").and_then(Value::as_str).unwrap_or("");
                    let params = event.get("params").cloned().unwrap_or(Value::Null);
                    let session = event
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    match method {
                        "Target.attachedToTarget" => {
                            let Some(child_session) =
                                params.get("sessionId").and_then(Value::as_str)
                            else {
                                continue;
                            };
                            if !seen.insert(child_session.to_owned()) {
                                continue;
                            }
                            let child_session = child_session.to_owned();
                            let kind = params
                                .pointer("/targetInfo/type")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let target_id = params
                                .pointer("/targetInfo/targetId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let url = params
                                .pointer("/targetInfo/url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let title = params
                                .pointer("/targetInfo/title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let ws_blocked = if let Ok(mut b) = book.lock() {
                                b.register_session(
                                    child_session.clone(),
                                    if kind == "page" {
                                        None
                                    } else {
                                        session.clone()
                                    },
                                    target_id.clone(),
                                    kind.clone(),
                                );
                                if kind == "iframe" {
                                    // Until its own frame events arrive: the document it
                                    // attaches with (a frame attaches once it shows one).
                                    let frame = b.frames.entry(target_id.clone()).or_default();
                                    frame.loopback = origin_is_loopback(&url);
                                    frame.committed |= !url.is_empty() && url != "about:blank";
                                }
                                if let Some(opener) = params
                                    .pointer("/targetInfo/openerId")
                                    .and_then(Value::as_str)
                                    .filter(|o| !o.is_empty())
                                {
                                    b.openers.insert(target_id.clone(), opener.to_owned());
                                }
                                b.ws_patterns_for_session(Some(&child_session))
                            } else {
                                blocked_ws_urls(Reach::PublicOnly)
                            };
                            let cdp = cdp.clone();
                            let book = book.clone();
                            let handle = tokio::spawn(async move {
                                attach_interactive_target(&cdp, &child_session, &kind, &ws_blocked)
                                    .await;
                                if kind == "page"
                                    && is_user_page_url(&url)
                                    && let Ok(mut b) = book.lock()
                                {
                                    b.upsert_page(target_id, child_session, url, title, false);
                                }
                            });
                            push_task(&tasks, handle);
                        }
                        "Target.detachedFromTarget" => {
                            if let Some(detached) = params.get("sessionId").and_then(Value::as_str)
                            {
                                seen.remove(detached);
                                if let Ok(mut b) = book.lock() {
                                    b.remove_session(detached);
                                }
                            }
                        }
                        "Target.targetInfoChanged" => {
                            let target_id = params
                                .pointer("/targetInfo/targetId")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let url = params
                                .pointer("/targetInfo/url")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let title = params
                                .pointer("/targetInfo/title")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if let Ok(mut b) = book.lock() {
                                b.update_info(target_id, url, title);
                            }
                        }
                        "Target.targetDestroyed" => {
                            if let Some(target_id) = params.get("targetId").and_then(Value::as_str)
                                && let Ok(mut b) = book.lock()
                            {
                                b.remove_target(target_id);
                            }
                        }
                        "Page.frameAttached" => {
                            if let (Some(frame), parent) = (
                                params.get("frameId").and_then(Value::as_str),
                                params.get("parentFrameId").and_then(Value::as_str),
                            ) && let Ok(mut b) = book.lock()
                            {
                                b.frame_attached(frame, parent);
                            }
                        }
                        "Page.frameDetached" => {
                            if let Some(frame) = params.get("frameId").and_then(Value::as_str)
                                && params.get("reason").and_then(Value::as_str) != Some("swap")
                                && let Ok(mut b) = book.lock()
                            {
                                b.frame_detached(frame);
                            }
                        }
                        "Page.frameNavigated" => {
                            let Some(sess) = session.clone() else {
                                continue;
                            };
                            let frame = params.pointer("/frame/id").and_then(Value::as_str);
                            let parent = params.pointer("/frame/parentId").and_then(Value::as_str);
                            let origin = params
                                .pointer("/frame/securityOrigin")
                                .and_then(Value::as_str)
                                .filter(|o| !o.is_empty())
                                .or_else(|| params.pointer("/frame/url").and_then(Value::as_str))
                                .unwrap_or("");
                            let Some(frame) = frame else {
                                continue;
                            };
                            let lists = book.lock().ok().map(|mut b| {
                                match b.frame_navigated(&sess, frame, parent, origin) {
                                    // The main frame left loopback: so does the tab.
                                    Some(tab) => b.set_page_allow_local(&tab, false),
                                    // An iframe's document decides its session's WebSockets.
                                    None => b.ws_lists_for_session(&sess),
                                }
                            });
                            if let Some(lists) = lists.filter(|l| !l.is_empty()) {
                                let cdp = cdp.clone();
                                push_task(
                                    &tasks,
                                    tokio::spawn(async move { set_ws_lists(&cdp, lists).await }),
                                );
                            }
                        }
                        "Page.fileChooserOpened" => {
                            if let (Some(sess), Some(backend_id)) = (
                                session.as_deref(),
                                params.get("backendNodeId").and_then(Value::as_i64),
                            ) && let Ok(mut b) = book.lock()
                                && let Some(tab) = b.tabs.iter_mut().find(|t| t.session_id == sess)
                            {
                                tab.pending_file_chooser = Some(backend_id);
                            }
                        }
                        "Page.javascriptDialogOpening" => {
                            let Some(sess) = session.clone() else {
                                continue;
                            };
                            let dialog_type = params
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("dialog")
                                .to_owned();
                            let message = params
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let (accept, prompt_text, note) = {
                                let override_cfg =
                                    book.lock().ok().and_then(|b| b.dialog_override.clone());
                                match override_cfg {
                                    Some((acc, txt)) => (
                                        acc,
                                        txt,
                                        format!(
                                            "{dialog_type} {message:?} -> {}",
                                            if acc { "accepted" } else { "dismissed" }
                                        ),
                                    ),
                                    None if dialog_type == "alert" => {
                                        (true, None, format!("alert {message:?} -> accepted"))
                                    }
                                    None => (
                                        false,
                                        None,
                                        format!(
                                            "{dialog_type} {message:?} -> dismissed (pass accept_dialog=true to accept)"
                                        ),
                                    ),
                                }
                            };
                            if let Ok(mut b) = book.lock()
                                && let Some(tab) = b.tabs.iter_mut().find(|t| t.session_id == sess)
                            {
                                tab.last_dialog = Some(note);
                            }
                            let cdp = cdp.clone();
                            let handle = tokio::spawn(async move {
                                let mut args = json!({ "accept": accept });
                                if let Some(text) = prompt_text {
                                    args["promptText"] = json!(text);
                                }
                                let _ = cdp
                                    .call("Page.handleJavaScriptDialog", args, Some(&sess))
                                    .await;
                            });
                            push_task(&tasks, handle);
                        }
                        "Network.webSocketCreated" => {
                            let Some(ws_url) =
                                params.get("url").and_then(Value::as_str).map(str::to_owned)
                            else {
                                continue;
                            };
                            let current_reach = book
                                .lock()
                                .map(|b| b.reach_for_session(session.as_deref()))
                                .unwrap_or(Reach::PublicOnly);
                            let cdp = cdp.clone();
                            let guard = guard.clone();
                            let book = book.clone();
                            let handle = tokio::spawn(async move {
                                if let Err(reason) = request_allowed(&ws_url, current_reach).await {
                                    let sess = session.as_deref();
                                    if guard.counts(None) {
                                        guard.note(format!("websocket: {reason}"), false);
                                    }
                                    let host = url::Url::parse(&ws_url)
                                        .ok()
                                        .and_then(|u| u.host_str().map(str::to_owned))
                                        .unwrap_or_default();
                                    if !host.is_empty() {
                                        let (lists, target_info) = book
                                            .lock()
                                            .map(|mut b| b.note_blocked_ws_host(sess, &host))
                                            .unwrap_or_default();
                                        set_ws_lists(&cdp, lists).await;
                                        match target_info
                                            .as_ref()
                                            .map(|(tid, kind)| (tid.as_str(), kind.as_str()))
                                        {
                                            Some((_, "page" | "iframe")) => {
                                                let _ = cdp
                                                    .call(
                                                        "Page.navigate",
                                                        json!({ "url": "about:blank" }),
                                                        sess,
                                                    )
                                                    .await;
                                            }
                                            Some((tid, _)) => {
                                                let _ = cdp
                                                    .call(
                                                        "Target.closeTarget",
                                                        json!({ "targetId": tid }),
                                                        None,
                                                    )
                                                    .await;
                                            }
                                            None => {}
                                        }
                                    }
                                }
                            });
                            push_task(&tasks, handle);
                        }
                        "Fetch.requestPaused" => {
                            let cdp = cdp.clone();
                            let guard = guard.clone();
                            let book = book.clone();
                            let document = params.get("resourceType").and_then(Value::as_str)
                                == Some("Document");
                            let frame = params
                                .get("frameId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let initiator_ok = params
                                .pointer("/request/headers")
                                .is_none_or(initiator_on_loopback);
                            let (current_reach, local_tab) = book
                                .lock()
                                .map(|b| {
                                    let local_tab = document
                                        .then(|| b.local_tab_of_main_frame(&frame))
                                        .flatten();
                                    (b.request_reach(&frame, document, initiator_ok), local_tab)
                                })
                                .unwrap_or((Reach::PublicOnly, None));
                            let handle = tokio::spawn(async move {
                                let id = params
                                    .get("requestId")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                let url = params
                                    .pointer("/request/url")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let sess = session.as_deref();
                                let mut reach = current_reach;
                                // A tab keeps loopback access only while its page is on loopback:
                                // leaving it downgrades the tab before the new document runs.
                                if let Some(tab_id) = local_tab
                                    && (url.starts_with("http://") || url.starts_with("https://"))
                                    && !loopback_only(url).await
                                {
                                    reach = Reach::PublicOnly;
                                    let lists = book
                                        .lock()
                                        .map(|mut b| b.set_page_allow_local(&tab_id, false))
                                        .unwrap_or_default();
                                    set_ws_lists(&cdp, lists).await;
                                }
                                match request_addresses(url, reach).await {
                                    Ok(addresses) => {
                                        if let Some(host) = url::Url::parse(url)
                                            .ok()
                                            .and_then(|u| u.domain().map(str::to_owned))
                                            && let Ok(mut b) = book.lock()
                                        {
                                            b.note_loopback_host(&host, &addresses);
                                        }
                                        let _ = cdp
                                            .call(
                                                "Fetch.continueRequest",
                                                json!({"requestId": id}),
                                                sess,
                                            )
                                            .await;
                                    }
                                    Err(reason) => {
                                        if guard.counts(Some(&frame)) {
                                            guard.note(reason, document);
                                        }
                                        let _ = cdp
                                            .call(
                                                "Fetch.failRequest",
                                                json!({"requestId": id, "errorReason": "BlockedByClient"}),
                                                sess,
                                            )
                                            .await;
                                    }
                                }
                            });
                            push_task(&tasks, handle);
                        }
                        _ => {}
                    }
                }
            })
        };

        let live = LiveSession {
            cdp,
            child: tokio::sync::Mutex::new(child),
            profile,
            headed,
            guard,
            book,
            interceptor,
            tasks,
            _proxy: proxy,
            action: tokio::sync::Mutex::new(()),
        };
        if let Err(err) = Self::prepare(&live).await {
            live.shutdown().await;
            return Err(err);
        }
        Ok(live)
    }

    /// Target discovery, auto-attach and the first tab of a freshly started browser.
    async fn prepare(live: &LiveSession) -> Result<()> {
        let headed = live.headed;
        // Every request of every target (pages, frames in other processes, workers) pauses
        // here, from its first one on: an interception set up per target once it attached
        // missed what a frame sent before that. Without it the browser is not used.
        live.cdp
            .call(
                "Fetch.enable",
                json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]}),
                None,
            )
            .await?;
        live.cdp
            .call("Target.setDiscoverTargets", json!({"discover": true}), None)
            .await?;
        live.cdp
            .call(
                "Target.setAutoAttach",
                json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
                None,
            )
            .await?;
        live.cdp
            .call(
                "Browser.setDownloadBehavior",
                json!({"behavior": "deny"}),
                None,
            )
            .await?;

        // Give `Target.setAutoAttach` a brief moment to attach startup page targets before checking `getTargets`,
        // and skip any target already claimed in `session_targets` so we never open duplicate CDP sessions.
        for _ in 0..10 {
            if live
                .book
                .lock()
                .map(|b| !b.tabs.is_empty())
                .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let default_ws_blocked = blocked_ws_urls(Reach::PublicOnly);
        let targets = live.cdp.call("Target.getTargets", json!({}), None).await?;
        if let Some(infos) = targets.get("targetInfos").and_then(Value::as_array) {
            for info in infos {
                let kind = info.get("type").and_then(Value::as_str).unwrap_or("");
                let tid = info.get("targetId").and_then(Value::as_str).unwrap_or("");
                let url = info.get("url").and_then(Value::as_str).unwrap_or("");
                let title = info.get("title").and_then(Value::as_str).unwrap_or("");
                if kind == "page" && !tid.is_empty() && is_user_page_url(url) {
                    let already = live
                        .book
                        .lock()
                        .map(|b| {
                            b.tabs.iter().any(|t| t.target_id == tid)
                                || b.session_targets
                                    .values()
                                    .any(|(known_tid, _)| known_tid == tid)
                        })
                        .unwrap_or(false);
                    if !already
                        && let Ok(res) = live
                            .cdp
                            .call(
                                "Target.attachToTarget",
                                json!({"targetId": tid, "flatten": true}),
                                None,
                            )
                            .await
                        && let Some(sess) = res.get("sessionId").and_then(Value::as_str)
                    {
                        attach_interactive_target(&live.cdp, sess, "page", &default_ws_blocked)
                            .await;
                        if let Ok(mut b) = live.book.lock() {
                            b.upsert_page(
                                tid.to_owned(),
                                sess.to_owned(),
                                url.to_owned(),
                                title.to_owned(),
                                false,
                            );
                        }
                    }
                }
            }
        }

        let has_tab = live
            .book
            .lock()
            .map(|b| !b.tabs.is_empty())
            .unwrap_or(false);
        if !has_tab {
            let created = live
                .cdp
                .call("Target.createTarget", json!({"url": "about:blank"}), None)
                .await?;
            if let Some(tid) = created.get("targetId").and_then(Value::as_str) {
                wait_for_target(&live.book, tid, Duration::from_secs(5)).await?;
            }
        }

        if !headed
            && let Some(sess) = live
                .book
                .lock()
                .ok()
                .and_then(|b| b.tabs.first().map(|t| t.session_id.clone()))
        {
            let _ = live
                .cdp
                .call(
                    "Emulation.setDeviceMetricsOverride",
                    json!({"width": 1280, "height": 860, "deviceScaleFactor": 1, "mobile": false}),
                    Some(&sess),
                )
                .await;
        }

        Ok(())
    }

    pub async fn open(&self, opts: OpenOptions, cancel: &CancellationToken) -> Result<String> {
        let url = check_open_url(&opts.url, opts.allow_local).await?;

        let live = {
            let mut slot = self.live.lock().await;
            if slot.as_ref().is_some_and(|s| !s.is_alive())
                && let Some(dead) = slot.take()
            {
                dead.shutdown().await;
            }
            match slot.as_ref() {
                Some(running) => {
                    if opts.ephemeral && running.profile.is_persistent() {
                        return Err(Error::Tool(
                            "the interactive browser is already running with the persistent login profile; call `browser` with action=\"close\" first, then open again with ephemeral=true".into(),
                        ));
                    }
                    let wants_headed = match opts.headless {
                        Some(true) => Some(false),
                        Some(false) if gui_available() => Some(true),
                        _ => None,
                    };
                    if wants_headed.is_some_and(|headed| headed != running.headed) {
                        return Err(Error::Tool(format!(
                            "the interactive browser is already running {}; call `browser` with action=\"close\" first to switch",
                            if running.headed {
                                "with a visible window"
                            } else {
                                "headless"
                            }
                        )));
                    }
                }
                None => {
                    let launched = self.launch(opts.headless, opts.ephemeral, cancel).await?;
                    *slot = Some(Arc::new(launched));
                }
            }
            slot.clone().expect("live browser initialized")
        };
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        live.guard.reset();

        let page_id = if opts.new_tab {
            let created = live
                .cdp
                .call("Target.createTarget", json!({"url": "about:blank"}), None)
                .await?;
            let tid = created
                .get("targetId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let id = wait_for_target(&live.book, &tid, Duration::from_secs(10)).await?;
            if let Ok(mut b) = live.book.lock() {
                b.active = Some(id.clone());
            }
            if !live.headed
                && let Some(sess) = session_for_page(&live.book, &id)
            {
                let _ = live
                    .cdp
                    .call(
                        "Emulation.setDeviceMetricsOverride",
                        json!({"width": 1280, "height": 860, "deviceScaleFactor": 1, "mobile": false}),
                        Some(&sess),
                    )
                    .await;
            }
            id
        } else {
            let requested = live
                .book
                .lock()
                .map_err(|_| Error::Tool("poisoned".into()))?
                .resolve_id(opts.page.as_deref());
            match requested {
                Ok(existing) => {
                    if let Ok(mut b) = live.book.lock() {
                        b.active = Some(existing.clone());
                    }
                    existing
                }
                // A page that was asked for by id must exist.
                Err(err) if opts.page.is_some() => return Err(err),
                Err(_) => {
                    let created = live
                        .cdp
                        .call("Target.createTarget", json!({"url": "about:blank"}), None)
                        .await?;
                    let tid = created
                        .get("targetId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let id = wait_for_target(&live.book, &tid, Duration::from_secs(10)).await?;
                    if let Ok(mut b) = live.book.lock() {
                        b.active = Some(id.clone());
                    }
                    id
                }
            }
        };

        // Apply per-tab `allow_local` strictly from THIS `open` call (both upgrade and downgrade).
        // A tab still showing a non-loopback page is emptied first, so that page never runs
        // with loopback access while the new one loads.
        if opts.allow_local {
            let showing = live
                .book
                .lock()
                .ok()
                .and_then(|b| {
                    b.tabs
                        .iter()
                        .find(|t| t.id == page_id)
                        .map(|t| t.url.clone())
                })
                .unwrap_or_default();
            if !origin_is_loopback(&showing)
                && showing != "about:blank"
                && let Some(sess) = session_for_page(&live.book, &page_id)
            {
                live.cdp
                    .call("Page.navigate", json!({"url": "about:blank"}), Some(&sess))
                    .await?;
            }
        }
        live.apply_page_reach(&page_id, opts.allow_local).await;

        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;
        let nav = live
            .cdp
            .call("Page.navigate", json!({"url": url}), Some(&sess))
            .await?;
        if let Some(err_text) = nav.get("errorText").and_then(Value::as_str) {
            if live.guard.document_blocked() {
                return Err(Error::Tool(format!(
                    "refusing {url}: {}",
                    live.guard.reasons().join("; ")
                )));
            }
            return Err(Error::Tool(format!(
                "navigation to {url} failed: {err_text}"
            )));
        }
        settle_best_effort(&live.cdp, &sess, Duration::from_secs(12), cancel).await?;
        capture_page_snapshot(live, &page_id, opts.filter.as_deref()).await
    }

    pub async fn snapshot(
        &self,
        page: Option<&str>,
        filter: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        if let Ok(mut b) = live.book.lock() {
            b.active = Some(page_id.clone());
        }
        if let Some(sess) = session_for_page(&live.book, &page_id) {
            settle_best_effort(&live.cdp, &sess, Duration::from_secs(2), cancel).await?;
        }
        capture_page_snapshot(live, &page_id, filter).await
    }

    pub async fn click(
        &self,
        page: Option<&str>,
        target: ElementTarget,
        double_click: bool,
        accept_dialog: Option<bool>,
        prompt_text: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;
        let (backend_id, object_id) = resolve_element(live, &page_id, &sess, &target).await?;

        let tabs_before: HashSet<String> = live
            .book
            .lock()
            .map(|b| b.tabs.iter().map(|t| t.id.clone()).collect())
            .unwrap_or_default();
        let openers_before: HashSet<String> = live
            .book
            .lock()
            .map(|b| b.openers.keys().cloned().collect())
            .unwrap_or_default();

        let dialog = DialogOverride::set(&live.book, accept_dialog, prompt_text);

        let _ = live
            .cdp
            .call(
                "DOM.scrollIntoViewIfNeeded",
                json!({"backendNodeId": backend_id}),
                Some(&sess),
            )
            .await;

        let point = element_center(&live.cdp, &sess, backend_id).await;
        let (px, py) = point.unwrap_or((-1.0, -1.0));
        let hit = call_on_object(&live.cdp, &sess, &object_id, HIT_TEST, json!([px, py])).await?;
        match hit.as_str().unwrap_or("") {
            "detached" => {
                return Err(Error::Tool(
                    "the element is no longer on the page; call `browser` with action=\"snapshot\" and use a fresh ref".into(),
                ));
            }
            "offscreen" => {
                return Err(Error::Tool(
                    "the element is outside the visible area even after scrolling (inside a clipped or hidden container); scroll its container or open the part of the page that shows it".into(),
                ));
            }
            covered if covered.starts_with("covered:") => {
                return Err(Error::Tool(format!(
                    "the click would land on `{}`, which covers the element (a dialog, banner or overlay); close or dismiss it first",
                    crate::text::short(&covered["covered:".len()..], 120)
                )));
            }
            _ => {}
        }

        let clicked_via_mouse = match point {
            Some((cx, cy)) => {
                let _ = live
                    .cdp
                    .call(
                        "Input.dispatchMouseEvent",
                        json!({"type": "mouseMoved", "x": cx, "y": cy}),
                        Some(&sess),
                    )
                    .await;
                let mut clicked = mouse_click(&live.cdp, &sess, cx, cy, 1).await?;
                if clicked && double_click {
                    clicked = mouse_click(&live.cdp, &sess, cx, cy, 2).await?;
                }
                clicked
            }
            None => false,
        };

        // No box to click (zero size): the element's own click.
        if !clicked_via_mouse {
            call_on_object(
                &live.cdp,
                &sess,
                &object_id,
                "function() { if (typeof this.click === 'function') this.click(); }",
                json!([]),
            )
            .await?;
        }

        tokio::time::sleep(Duration::from_millis(250)).await;
        drop(dialog);
        // A click into a frame moves focus there; under load the renderers may not have
        // caught up yet. Wait until the page shows the frame focused, so the next key's
        // password check looks inside it (`focus_in_entered_frame`).
        let into_frame = call_on_object(
            &live.cdp,
            &sess,
            &object_id,
            "function() { return /^i?frame$/i.test(this.tagName || ''); }",
            json!([]),
        )
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
        if into_frame {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < deadline {
                let focused = call_on_object(
                    &live.cdp,
                    &sess,
                    &object_id,
                    "function() { return this.ownerDocument.activeElement === this; }",
                    json!([]),
                )
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
                if focused {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        // A popup this click opened is known from its attach event at once, but becomes a
        // tab only once its setup is answered (after its renderer starts): wait for that.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline
            && live
                .book
                .lock()
                .is_ok_and(|b| b.popup_pending(&page_id, &openers_before))
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let target_page = {
            let new_tab = live.book.lock().ok().and_then(|mut b| {
                let opened = b.opened_by(&page_id, &tabs_before);
                if let Some(id) = &opened {
                    b.active = Some(id.clone());
                } else if b.tabs.iter().any(|t| t.id == page_id) {
                    b.active = Some(page_id.clone());
                }
                opened.or_else(|| b.active.clone())
            });
            new_tab.unwrap_or(page_id)
        };

        if let Some(active_sess) = session_for_page(&live.book, &target_page) {
            settle_best_effort(&live.cdp, &active_sess, Duration::from_secs(4), cancel).await?;
        }
        capture_page_snapshot(live, &target_page, None).await
    }

    pub async fn type_text(
        &self,
        page: Option<&str>,
        target: ElementTarget,
        text: &str,
        clear: bool,
        submit: bool,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;
        let (backend_id, object_id) = resolve_element(live, &page_id, &sess, &target).await?;

        let check = call_on_object(
            &live.cdp,
            &sess,
            &object_id,
            "function() {
                const tag = (this.tagName || '').toLowerCase();
                const type = ((this.getAttribute && this.getAttribute('type')) || this.type || '').toLowerCase();
                const ac = ((this.getAttribute && this.getAttribute('autocomplete')) || '').toLowerCase();
                if (type === 'password' || (tag === 'input' && ac.includes('password'))) return 'password';
                if (tag === 'label' && this.control) {
                    const ct = ((this.control.getAttribute && this.control.getAttribute('type')) || this.control.type || '').toLowerCase();
                    if (ct === 'password') return 'password';
                }
                const selfEditable = (this instanceof HTMLInputElement || this instanceof HTMLTextAreaElement || this.isContentEditable);
                if (!selfEditable && this.querySelector && this.querySelector('input[type=\"password\"]')) {
                    return 'password';
                }
                if (!selfEditable) {
                    const role = ((this.getAttribute && this.getAttribute('role')) || '').toLowerCase();
                    if (role !== 'textbox' && role !== 'searchbox' && role !== 'combobox' && role !== 'spinbutton') {
                        return 'not_editable';
                    }
                }
                this.scrollIntoView({block: 'center'});
                if (typeof this.focus === 'function') this.focus();
                return selfEditable ? 'editable' : 'role_editable';
            }",
            json!([]),
        )
        .await?;

        match check.as_str() {
            Some("password") => return Err(Error::Tool(PASSWORD_REFUSED.into())),
            Some("not_editable") => {
                return Err(Error::Tool(
                    "target element is not an editable text field; pass a textbox or searchbox ref"
                        .into(),
                ));
            }
            _ => {}
        }

        let _ = live
            .cdp
            .call(
                "DOM.focus",
                json!({"backendNodeId": backend_id}),
                Some(&sess),
            )
            .await;

        let frame_sessions = live
            .book
            .lock()
            .map(|b| b.frame_sessions_for_page(&page_id))
            .unwrap_or_else(|_| vec![sess.clone()]);
        ensure_no_password_focus(&live.cdp, &live.book, &frame_sessions).await?;

        if check.as_str() == Some("role_editable") {
            let landed_inside = call_on_object(
                &live.cdp,
                &sess,
                &object_id,
                "function() {
                    const active = document.activeElement;
                    return !!active && (active === this || (this.contains && this.contains(active)));
                }",
                json!([]),
            )
            .await?;
            if landed_inside != json!(true) {
                return Err(Error::Tool(
                    "target element could not receive keyboard focus; pass the inner textbox ref"
                        .into(),
                ));
            }
        }

        if clear {
            let _ = call_on_object(
                &live.cdp,
                &sess,
                &object_id,
                "function() {
                    if (this instanceof HTMLInputElement || this instanceof HTMLTextAreaElement) {
                        const proto = this instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                        const desc = Object.getOwnPropertyDescriptor(proto, 'value');
                        if (desc && desc.set) desc.set.call(this, ''); else this.value = '';
                        this.dispatchEvent(new Event('input', {bubbles: true}));
                    } else if (this.isContentEditable) {
                        const sel = window.getSelection();
                        const range = document.createRange();
                        range.selectNodeContents(this);
                        sel.removeAllRanges();
                        sel.addRange(range);
                        document.execCommand('delete', false, null);
                    }
                }",
                json!([]),
            )
            .await;
        }

        if !text.is_empty() {
            // `clear` fired `input`: a page script may have moved focus since the check.
            ensure_no_password_focus(&live.cdp, &live.book, &frame_sessions).await?;
            live.cdp
                .call("Input.insertText", json!({"text": text}), Some(&sess))
                .await?;
            let _ = call_on_object(
                &live.cdp,
                &sess,
                &object_id,
                "function(expected, cleared) {
                    if (this instanceof HTMLInputElement || this instanceof HTMLTextAreaElement) {
                        if (cleared && this.value !== expected) {
                            const proto = this instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                            const desc = Object.getOwnPropertyDescriptor(proto, 'value');
                            if (desc && desc.set) desc.set.call(this, expected); else this.value = expected;
                            this.dispatchEvent(new Event('input', {bubbles: true}));
                        }
                        this.dispatchEvent(new Event('change', {bubbles: true}));
                    }
                }",
                json!([text, clear]),
            )
            .await;
        } else if clear {
            let _ = call_on_object(
                &live.cdp,
                &sess,
                &object_id,
                "function() { this.dispatchEvent(new Event('change', {bubbles: true})); }",
                json!([]),
            )
            .await;
        }

        if submit {
            ensure_no_password_focus(&live.cdp, &live.book, &frame_sessions).await?;
            dispatch_key(&live.cdp, &sess, "Enter").await?;
        }

        tokio::time::sleep(Duration::from_millis(150)).await;
        settle_best_effort(&live.cdp, &sess, Duration::from_secs(3), cancel).await?;
        capture_page_snapshot(live, &page_id, None).await
    }

    pub async fn press(
        &self,
        page: Option<&str>,
        target: Option<ElementTarget>,
        key: &str,
        accept_dialog: Option<bool>,
        prompt_text: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;

        if let Some(target) = target {
            let (backend_id, object_id) = resolve_element(live, &page_id, &sess, &target).await?;
            let is_pw = call_on_object(
                &live.cdp,
                &sess,
                &object_id,
                "function() {
                    const tag = (this.tagName || '').toLowerCase();
                    const type = ((this.getAttribute && this.getAttribute('type')) || this.type || '').toLowerCase();
                    const ac = ((this.getAttribute && this.getAttribute('autocomplete')) || '').toLowerCase();
                    if (type === 'password' || (tag === 'input' && ac.includes('password'))) return true;
                    if (tag === 'label' && this.control) {
                        const ct = ((this.control.getAttribute && this.control.getAttribute('type')) || this.control.type || '').toLowerCase();
                        if (ct === 'password') return true;
                    }
                    const selfEditable = (this instanceof HTMLInputElement || this instanceof HTMLTextAreaElement || this.isContentEditable);
                    return !selfEditable && !!(this.querySelector && this.querySelector('input[type=\"password\"]'));
                }",
                json!([]),
            )
            .await?;
            if is_pw == json!(true) {
                return Err(Error::Tool(PASSWORD_REFUSED.into()));
            }
            let _ = live
                .cdp
                .call(
                    "DOM.focus",
                    json!({"backendNodeId": backend_id}),
                    Some(&sess),
                )
                .await;
            let _ = call_on_object(
                &live.cdp,
                &sess,
                &object_id,
                "function() { if (typeof this.focus === 'function') this.focus(); }",
                json!([]),
            )
            .await;
        }

        let frame_sessions = live
            .book
            .lock()
            .map(|b| b.frame_sessions_for_page(&page_id))
            .unwrap_or_else(|_| vec![sess.clone()]);
        ensure_no_password_focus(&live.cdp, &live.book, &frame_sessions).await?;

        let dialog = DialogOverride::set(&live.book, accept_dialog, prompt_text);

        dispatch_key(&live.cdp, &sess, key.trim()).await?;
        tokio::time::sleep(Duration::from_millis(180)).await;
        drop(dialog);
        settle_best_effort(&live.cdp, &sess, Duration::from_secs(3), cancel).await?;
        capture_page_snapshot(live, &page_id, None).await
    }

    pub async fn select(
        &self,
        page: Option<&str>,
        target: ElementTarget,
        value: &str,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;
        let (_, object_id) = resolve_element(live, &page_id, &sess, &target).await?;

        let selected = call_on_object(
            &live.cdp,
            &sess,
            &object_id,
            "function(choice) {
                if (this instanceof HTMLSelectElement) {
                    const lower = choice.trim().toLowerCase();
                    let found = Array.from(this.options).find(o => o.value === choice || o.text.trim() === choice || o.label.trim() === choice);
                    if (!found) {
                        found = Array.from(this.options).find(o => o.value.toLowerCase() === lower || o.text.trim().toLowerCase() === lower);
                    }
                    if (!found) return { ok: false, reason: 'option not found' };
                    this.value = found.value;
                    found.selected = true;
                    this.dispatchEvent(new Event('input', {bubbles: true}));
                    this.dispatchEvent(new Event('change', {bubbles: true}));
                    return { ok: true };
                }
                return { ok: false, reason: 'target is not a <select> element; click the combobox and then click its option ref' };
            }",
            json!([value]),
        )
        .await?;

        if selected.get("ok").and_then(Value::as_bool) != Some(true) {
            let reason = selected
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("selection failed");
            return Err(Error::Tool(reason.to_owned()));
        }

        tokio::time::sleep(Duration::from_millis(150)).await;
        settle_best_effort(&live.cdp, &sess, Duration::from_secs(2), cancel).await?;
        capture_page_snapshot(live, &page_id, None).await
    }

    pub async fn hover(
        &self,
        page: Option<&str>,
        target: ElementTarget,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;
        let (backend_id, _) = resolve_element(live, &page_id, &sess, &target).await?;

        let _ = live
            .cdp
            .call(
                "DOM.scrollIntoViewIfNeeded",
                json!({"backendNodeId": backend_id}),
                Some(&sess),
            )
            .await;
        if let Some((cx, cy)) = element_center(&live.cdp, &sess, backend_id).await {
            let _ = live
                .cdp
                .call(
                    "Input.dispatchMouseEvent",
                    json!({"type": "mouseMoved", "x": cx, "y": cy}),
                    Some(&sess),
                )
                .await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        settle_best_effort(&live.cdp, &sess, Duration::from_secs(2), cancel).await?;
        capture_page_snapshot(live, &page_id, None).await
    }

    pub async fn scroll(
        &self,
        page: Option<&str>,
        target: Option<ElementTarget>,
        direction: ScrollDirection,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;

        if let Some(target) = target {
            let (backend_id, _) = resolve_element(live, &page_id, &sess, &target).await?;
            live.cdp
                .call(
                    "DOM.scrollIntoViewIfNeeded",
                    json!({"backendNodeId": backend_id}),
                    Some(&sess),
                )
                .await?;
        } else {
            let dy = match direction {
                ScrollDirection::Down => 600,
                ScrollDirection::Up => -600,
            };
            let _ = live
                .cdp
                .call(
                    "Runtime.evaluate",
                    json!({"expression": format!("window.scrollBy(0, {dy})"), "returnByValue": true}),
                    Some(&sess),
                )
                .await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        settle_best_effort(&live.cdp, &sess, Duration::from_secs(2), cancel).await?;
        capture_page_snapshot(live, &page_id, None).await
    }

    pub async fn upload(
        &self,
        page: Option<&str>,
        target: Option<ElementTarget>,
        canonical_files: &[PathBuf],
        cancel: &CancellationToken,
    ) -> Result<String> {
        if canonical_files.is_empty() {
            return Err(Error::Tool(
                "upload requires at least one file in `files`".into(),
            ));
        }
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;

        let file_backend_id = if let Some(target) = target {
            let (backend_id, object_id) = resolve_element(live, &page_id, &sess, &target).await?;
            resolve_file_input_backend(&live.cdp, &sess, backend_id, &object_id).await?
        } else if let Some(pending) = live.book.lock().ok().and_then(|b| {
            b.tabs
                .iter()
                .find(|t| t.id == page_id)
                .and_then(|t| t.pending_file_chooser)
        }) {
            pending
        } else {
            let (inputs, _) = discover_special_inputs(&live.cdp, &sess).await;
            if inputs.len() == 1 {
                inputs[0].backend_node_id
            } else if inputs.is_empty() {
                return Err(Error::Tool(
                    "no active file chooser or `<input type=\"file\">` found; click the upload button first or pass `ref`/`selector`".into(),
                ));
            } else {
                return Err(Error::Tool(
                    "multiple file inputs exist on this page; pass `ref` or `selector` to choose one"
                        .into(),
                ));
            }
        };

        let plain_files: Vec<String> = canonical_files
            .iter()
            .map(|p| crate::paths::plain(p).to_string_lossy().into_owned())
            .collect();

        live.cdp
            .call(
                "DOM.setFileInputFiles",
                json!({
                    "files": plain_files,
                    "backendNodeId": file_backend_id,
                }),
                Some(&sess),
            )
            .await?;

        if let Ok(mut b) = live.book.lock()
            && let Some(tab) = b.tabs.iter_mut().find(|t| t.id == page_id)
        {
            tab.pending_file_chooser = None;
        }

        tokio::time::sleep(Duration::from_millis(250)).await;
        settle_best_effort(&live.cdp, &sess, Duration::from_secs(3), cancel).await?;
        capture_page_snapshot(live, &page_id, None).await
    }

    pub async fn tabs(&self, activate: Option<&str>, cancel: &CancellationToken) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        if let Some(page) = activate.map(str::trim).filter(|s| !s.is_empty()) {
            let resolved = live
                .book
                .lock()
                .map_err(|_| Error::Tool("poisoned".into()))?
                .resolve_id(Some(page))?;
            let target_id = live.book.lock().ok().and_then(|mut b| {
                b.active = Some(resolved.clone());
                b.tabs
                    .iter()
                    .find(|t| t.id == resolved)
                    .map(|t| t.target_id.clone())
            });
            if let Some(tid) = target_id {
                let _ = live
                    .cdp
                    .call("Target.activateTarget", json!({"targetId": tid}), None)
                    .await;
            }
        }
        let lines = live
            .book
            .lock()
            .map(|b| {
                let active = b.active.clone();
                b.tabs
                    .iter()
                    .map(|t| {
                        let mark = if active.as_deref() == Some(t.id.as_str()) {
                            "*"
                        } else {
                            " "
                        };
                        format!(
                            "{mark} {}  {}  ({})",
                            t.id,
                            crate::text::short(&crate::text::one_line(&t.title), 100),
                            crate::text::one_line(&t.url)
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(format!(
            "open tabs ({}):\n{}",
            lines.len(),
            lines.join("\n")
        ))
    }

    pub async fn back(&self, page: Option<&str>, cancel: &CancellationToken) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;
        let history = live
            .cdp
            .call("Page.getNavigationHistory", json!({}), Some(&sess))
            .await?;
        let idx = history
            .get("currentIndex")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        if idx > 0
            && let Some(entry_id) = history
                .get("entries")
                .and_then(Value::as_array)
                .and_then(|arr| arr.get(idx - 1))
                .and_then(|e| e.get("id"))
                .and_then(Value::as_i64)
        {
            live.cdp
                .call(
                    "Page.navigateToHistoryEntry",
                    json!({"entryId": entry_id}),
                    Some(&sess),
                )
                .await?;
            settle_best_effort(&live.cdp, &sess, Duration::from_secs(5), cancel).await?;
        }
        capture_page_snapshot(live, &page_id, None).await
    }

    pub async fn reload(&self, page: Option<&str>, cancel: &CancellationToken) -> Result<String> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;
        live.cdp.call("Page.reload", json!({}), Some(&sess)).await?;
        settle_best_effort(&live.cdp, &sess, Duration::from_secs(8), cancel).await?;
        capture_page_snapshot(live, &page_id, None).await
    }

    pub async fn screenshot(
        &self,
        page: Option<&str>,
        max_height: u32,
        cancel: &CancellationToken,
    ) -> Result<(String, Vec<u8>, usize)> {
        let live = self.current().await?;
        let _turn = live.turn(cancel).await?;
        let live = &*live;
        let page_id = live
            .book
            .lock()
            .map_err(|_| Error::Tool("poisoned".into()))?
            .resolve_id(page)?;
        let sess = session_for_page(&live.book, &page_id)
            .ok_or_else(|| Error::Tool("browser tab detached".into()))?;
        let url = live
            .book
            .lock()
            .ok()
            .and_then(|b| {
                b.tabs
                    .iter()
                    .find(|t| t.id == page_id)
                    .map(|t| t.url.clone())
            })
            .unwrap_or_default();
        let metrics = live
            .cdp
            .call("Page.getLayoutMetrics", json!({}), Some(&sess))
            .await?;
        let width = metrics
            .pointer("/cssLayoutViewport/clientWidth")
            .and_then(Value::as_f64)
            .unwrap_or(1280.0)
            .max(1.0);
        let height = metrics
            .pointer("/cssContentSize/height")
            .and_then(Value::as_f64)
            .unwrap_or(860.0)
            .clamp(1.0, f64::from(max_height.max(1)));
        let result = live
            .cdp
            .call(
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "captureBeyondViewport": true,
                    "clip": {"x": 0, "y": 0, "width": width, "height": height, "scale": 1}
                }),
                Some(&sess),
            )
            .await?;
        let bytes = BASE64
            .decode(result["data"].as_str().unwrap_or(""))
            .map_err(|_| Error::Tool("invalid screenshot data".into()))?;
        Ok((url, bytes, live.guard.blocked()))
    }

    pub async fn has_live_session(&self) -> bool {
        let guard = self.live.lock().await;
        guard.as_ref().is_some_and(|s| s.is_alive())
    }

    pub async fn close(&self, page: Option<&str>) -> Result<String> {
        let mut slot = self.live.lock().await;
        let Some(live) = slot.clone() else {
            return Ok("interactive browser is already closed".into());
        };
        if !live.is_alive() {
            slot.take();
            drop(slot);
            live.shutdown().await;
            return Ok("interactive browser is already closed".into());
        }
        if let Some(req) = page.map(str::trim).filter(|s| !s.is_empty()) {
            let (target_id, others) = {
                let b = live
                    .book
                    .lock()
                    .map_err(|_| Error::Tool("poisoned".into()))?;
                let id = b.resolve_id(Some(req))?;
                let tid = b
                    .tabs
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| t.target_id.clone())
                    .ok_or_else(|| Error::Tool("tab not found".into()))?;
                (tid, b.tabs.len().saturating_sub(1))
            };
            if others == 0 {
                slot.take();
                drop(slot);
                let note = live.shutdown().await;
                return Ok(format!(
                    "closed tab {req} and stopped interactive browser{}",
                    stop_note(note)
                ));
            }
            drop(slot);
            // The record goes only once the page is really gone: a failed close must not
            // leave a page nobody can see or reach.
            let closed = live
                .cdp
                .call("Target.closeTarget", json!({"targetId": target_id}), None)
                .await?;
            if closed.get("success").and_then(Value::as_bool) == Some(false) {
                return Err(Error::Tool(format!("browser refused to close tab {req}")));
            }
            if let Ok(mut b) = live.book.lock() {
                b.remove_target(&target_id);
            }
            return Ok(format!("closed tab {req} ({others} tab(s) still open)"));
        }
        slot.take();
        drop(slot);
        let note = live.shutdown().await;
        Ok(format!("closed interactive browser{}", stop_note(note)))
    }
}

fn stop_note(error: Option<String>) -> String {
    error
        .map(|err| format!(" (the browser process could not be confirmed stopped: {err})"))
        .unwrap_or_default()
}

/// The trimmed URL when `open` may load it: http(s), and an address the reach allows.
/// Checked before asking for approval, so nobody is asked about a URL that is refused.
pub async fn check_open_url(raw: &str, allow_local: bool) -> Result<String> {
    let url = raw.trim().to_owned();
    let parsed = url::Url::parse(&url).map_err(|err| Error::Tool(format!("invalid URL: {err}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Error::Tool("only http(s) URLs can be opened".into()));
    }
    let reach = if allow_local {
        Reach::PublicAndLoopback
    } else {
        Reach::PublicOnly
    };
    if let Err(reason) = request_allowed(&url, reach).await {
        return Err(Error::Tool(format!("refusing {url}: {reason}")));
    }
    Ok(url)
}

/// Where a click at `(x, y)` (main-frame viewport coordinates; `x < 0`: the element has no
/// box) would land, run on the element: `detached`, `nobox`, `offscreen`,
/// `covered:<what covers it>`, or `ok`. Elements inside a subframe are not hit-tested
/// (their coordinates are the main frame's).
const HIT_TEST: &str = "function(x, y) {
    if (!this.isConnected) return 'detached';
    if (x < 0) return 'nobox';
    let top = null;
    try { top = window.top.document; } catch (_) {}
    if (this.ownerDocument !== document || top !== document) return 'ok';
    if (x >= window.innerWidth || y >= window.innerHeight) return 'offscreen';
    let hit = document.elementFromPoint(x, y);
    while (hit && hit.shadowRoot) {
        const inner = hit.shadowRoot.elementFromPoint(x, y);
        if (!inner || inner === hit) break;
        hit = inner;
    }
    for (let node = hit; node; node = node.parentNode || node.host) {
        if (node === this) return 'ok';
    }
    if (!hit) return 'covered:nothing';
    let what = hit.tagName.toLowerCase();
    if (hit.id) what += '#' + hit.id;
    if (typeof hit.className === 'string' && hit.className.trim()) {
        what += '.' + hit.className.trim().split(/\\s+/).slice(0, 2).join('.');
    }
    return 'covered:' + what;
}";

/// A pressed mouse button: released when dropped (the action was cancelled between press
/// and release), so the page is not left with the button held down.
struct MouseDown {
    cdp: Arc<Cdp>,
    session: String,
    x: f64,
    y: f64,
    count: u32,
    armed: bool,
}

impl MouseDown {
    fn release_event(&self) -> Value {
        json!({"type": "mouseReleased", "x": self.x, "y": self.y, "button": "left", "buttons": 0, "clickCount": self.count})
    }
}

impl Drop for MouseDown {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (cdp, session, event) = (self.cdp.clone(), self.session.clone(), self.release_event());
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = cdp
                    .call("Input.dispatchMouseEvent", event, Some(&session))
                    .await;
            });
        }
    }
}

/// One press and release at `(x, y)`. `Ok(false)`: the first press could not be sent, so
/// nothing was clicked (the caller may fall back to the element's own click). A failed
/// release is an error, never retried as another click.
async fn mouse_click(cdp: &Arc<Cdp>, session: &str, x: f64, y: f64, count: u32) -> Result<bool> {
    let pressed = cdp
        .call(
            "Input.dispatchMouseEvent",
            json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": count}),
            Some(session),
        )
        .await;
    if let Err(err) = pressed {
        return if count == 1 { Ok(false) } else { Err(err) };
    }
    let mut down = MouseDown {
        cdp: cdp.clone(),
        session: session.to_owned(),
        x,
        y,
        count,
        armed: true,
    };
    let released = cdp
        .call(
            "Input.dispatchMouseEvent",
            down.release_event(),
            Some(session),
        )
        .await;
    down.armed = released.is_err();
    released.map(|_| true)
}

/// `accept_dialog` of one action: applies to dialogs while it lives, cleared on drop even
/// when the action returns early.
struct DialogOverride<'a> {
    book: Option<&'a Mutex<TabBook>>,
}

impl<'a> DialogOverride<'a> {
    fn set(book: &'a Mutex<TabBook>, accept: Option<bool>, prompt_text: Option<String>) -> Self {
        let Some(accept) = accept else {
            return Self { book: None };
        };
        if let Ok(mut b) = book.lock() {
            b.dialog_override = Some((accept, prompt_text));
        }
        Self { book: Some(book) }
    }
}

impl Drop for DialogOverride<'_> {
    fn drop(&mut self) {
        if let Some(book) = self.book
            && let Ok(mut b) = book.lock()
        {
            b.dialog_override = None;
        }
    }
}

fn session_for_page(book: &Mutex<TabBook>, page_id: &str) -> Option<String> {
    book.lock().ok().and_then(|b| {
        b.tabs
            .iter()
            .find(|t| t.id == page_id)
            .map(|t| t.session_id.clone())
    })
}

async fn wait_for_target(
    book: &Mutex<TabBook>,
    target_id: &str,
    timeout: Duration,
) -> Result<String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(id) = book.lock().ok().and_then(|b| {
            b.tabs
                .iter()
                .find(|t| t.target_id == target_id)
                .map(|t| t.id.clone())
        }) {
            return Ok(id);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Tool("browser tab did not attach in time".into()));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

async fn settle_best_effort(
    cdp: &Cdp,
    session: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if let Ok(res) = cdp
            .call(
                "Runtime.evaluate",
                json!({"expression": "document.readyState", "returnByValue": true}),
                Some(session),
            )
            .await
            && res.pointer("/result/value").and_then(Value::as_str) == Some("complete")
        {
            tokio::time::sleep(Duration::from_millis(120)).await;
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

async fn capture_page_snapshot(
    live: &LiveSession,
    page_id: &str,
    filter: Option<&str>,
) -> Result<String> {
    let sess = session_for_page(&live.book, page_id)
        .ok_or_else(|| Error::Tool("browser tab detached".into()))?;

    if let Ok(meta) = live
        .cdp
        .call(
            "Runtime.evaluate",
            json!({
                "expression": "({ url: location.href, title: document.title || '' })",
                "returnByValue": true
            }),
            Some(&sess),
        )
        .await
        && let Some(obj) = meta.pointer("/result/value")
    {
        let url = obj.get("url").and_then(Value::as_str).unwrap_or("");
        let title = obj.get("title").and_then(Value::as_str).unwrap_or("");
        if let Ok(mut b) = live.book.lock()
            && let Some(tab) = b.tabs.iter_mut().find(|t| t.id == page_id)
        {
            if !url.is_empty() {
                tab.url = url.to_owned();
            }
            tab.title = title.to_owned();
        }
    }

    let ax = live
        .cdp
        .call("Accessibility.getFullAXTree", json!({}), Some(&sess))
        .await?;
    let nodes = ax
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let (hidden_files, password_backends) = discover_special_inputs(&live.cdp, &sess).await;

    let (mut refs, epoch) = live
        .book
        .lock()
        .ok()
        .and_then(|b| {
            b.tabs
                .iter()
                .find(|t| t.id == page_id)
                .map(|t| (t.refs.clone(), t.nav_epoch))
        })
        .unwrap_or_default();
    let (url, title, allow_local, file_chooser_open, last_dialog) = live
        .book
        .lock()
        .ok()
        .and_then(|mut b| {
            b.tabs.iter_mut().find(|t| t.id == page_id).map(|t| {
                (
                    t.url.clone(),
                    t.title.clone(),
                    t.allow_local,
                    t.pending_file_chooser.is_some(),
                    t.last_dialog.take(),
                )
            })
        })
        .unwrap_or_default();

    let header = PageHeader {
        page_id,
        url: &url,
        title: &title,
        headed: live.headed,
        allow_local,
        profile_note: live.profile.note(),
        file_chooser_open,
        last_dialog: last_dialog.as_deref(),
        blocked_requests: live.guard.blocked(),
    };

    let rendered = render_snapshot(
        &header,
        &nodes,
        &hidden_files,
        &password_backends,
        filter,
        &mut refs,
    );
    if let Ok(mut b) = live.book.lock()
        && let Some(tab) = b.tabs.iter_mut().find(|t| t.id == page_id)
    {
        if tab.nav_epoch != epoch {
            // The page navigated while this snapshot was taken: its refs may name nodes
            // of either document.
            refs.reset();
        }
        tab.refs = refs;
    }
    Ok(rendered)
}

async fn resolve_element(
    live: &LiveSession,
    page_id: &str,
    session: &str,
    target: &ElementTarget,
) -> Result<(i64, String)> {
    match target {
        ElementTarget::Ref(r) => {
            let backend_id = live
                .book
                .lock()
                .ok()
                .and_then(|b| {
                    b.tabs
                        .iter()
                        .find(|t| t.id == page_id)
                        .and_then(|t| t.refs.get(r))
                })
                .ok_or_else(|| {
                    Error::Tool(format!(
                        "unknown element ref `{r}` on page {page_id}; call `browser` with action=\"snapshot\" to get fresh refs"
                    ))
                })?;
            let resolved = live
                .cdp
                .call(
                    "DOM.resolveNode",
                    json!({"backendNodeId": backend_id}),
                    Some(session),
                )
                .await
                .map_err(|_| {
                    Error::Tool(format!(
                        "element `{r}` is no longer attached to the DOM; call action=\"snapshot\" to refresh"
                    ))
                })?;
            let object_id = resolved
                .pointer("/object/objectId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::Tool(format!("could not resolve DOM object for `{r}`")))?
                .to_owned();
            Ok((backend_id, object_id))
        }
        ElementTarget::Selector(selector) => {
            let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            let eval = live
                .cdp
                .call(
                    "Runtime.evaluate",
                    json!({
                        "expression": format!("document.querySelector({sel_json})"),
                        "returnByValue": false
                    }),
                    Some(session),
                )
                .await?;
            let object_id = eval
                .pointer("/result/objectId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Error::Tool(format!("no element matched selector `{selector}`")))?
                .to_owned();
            let desc = live
                .cdp
                .call(
                    "DOM.describeNode",
                    json!({"objectId": object_id}),
                    Some(session),
                )
                .await?;
            let backend_id = desc
                .pointer("/node/backendNodeId")
                .and_then(Value::as_i64)
                .ok_or_else(|| Error::Tool(format!("could not describe `{selector}`")))?;
            Ok((backend_id, object_id))
        }
    }
}

async fn element_center(cdp: &Cdp, session: &str, backend_id: i64) -> Option<(f64, f64)> {
    let quads = cdp
        .call(
            "DOM.getContentQuads",
            json!({"backendNodeId": backend_id}),
            Some(session),
        )
        .await
        .ok()?;
    let quad = quads
        .get("quads")
        .and_then(Value::as_array)?
        .first()?
        .as_array()?;
    if quad.len() < 8 {
        return None;
    }
    let xs = [
        quad[0].as_f64()?,
        quad[2].as_f64()?,
        quad[4].as_f64()?,
        quad[6].as_f64()?,
    ];
    let ys = [
        quad[1].as_f64()?,
        quad[3].as_f64()?,
        quad[5].as_f64()?,
        quad[7].as_f64()?,
    ];
    let min_x = xs.iter().copied().fold(f64::INFINITY, f64::min);
    let max_x = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.iter().copied().fold(f64::INFINITY, f64::min);
    let max_y = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if (max_x - min_x) < 1.0 || (max_y - min_y) < 1.0 || max_x <= 0.0 || max_y <= 0.0 {
        return None;
    }
    Some(((min_x + max_x) * 0.5, (min_y + max_y) * 0.5))
}

async fn call_on_object(
    cdp: &Cdp,
    session: &str,
    object_id: &str,
    function_declaration: &str,
    args_values: Value,
) -> Result<Value> {
    let args: Vec<Value> = args_values
        .as_array()
        .map(|arr| arr.iter().map(|v| json!({"value": v})).collect())
        .unwrap_or_default();
    let res = cdp
        .call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": function_declaration,
                "arguments": args,
                "returnByValue": true,
                "awaitPromise": true
            }),
            Some(session),
        )
        .await?;
    if let Some(exc) = res.get("exceptionDetails") {
        let msg = exc
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .unwrap_or("DOM operation threw an exception");
        return Err(Error::Tool(crate::text::short(msg, 240)));
    }
    Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
}

async fn resolve_file_input_backend(
    cdp: &Cdp,
    session: &str,
    backend_id: i64,
    object_id: &str,
) -> Result<i64> {
    let is_file = call_on_object(
        cdp,
        session,
        object_id,
        "function() { return this instanceof HTMLInputElement && (this.type || '').toLowerCase() === 'file'; }",
        json!([]),
    )
    .await?;
    if is_file == json!(true) {
        return Ok(backend_id);
    }
    let nested = cdp
        .call(
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": "function() { return this.querySelector ? this.querySelector('input[type=\"file\"]') : null; }",
                "returnByValue": false
            }),
            Some(session),
        )
        .await?;
    if let Some(child_obj) = nested
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let desc = cdp
            .call(
                "DOM.describeNode",
                json!({"objectId": child_obj}),
                Some(session),
            )
            .await?;
        if let Some(cid) = desc.pointer("/node/backendNodeId").and_then(Value::as_i64) {
            return Ok(cid);
        }
    }
    Err(Error::Tool(
        "target element is not an `<input type=\"file\">`; click the upload trigger first or point `ref`/`selector` at the file input".into(),
    ))
}

async fn discover_special_inputs(cdp: &Cdp, session: &str) -> (Vec<HiddenFileInput>, HashSet<i64>) {
    let Ok(doc) = cdp
        .call("DOM.getDocument", json!({"depth": 0}), Some(session))
        .await
    else {
        return (Vec::new(), HashSet::new());
    };
    let Some(root_id) = doc.pointer("/root/nodeId").and_then(Value::as_i64) else {
        return (Vec::new(), HashSet::new());
    };
    let mut files = Vec::new();
    if let Ok(found) = cdp
        .call(
            "DOM.querySelectorAll",
            json!({"nodeId": root_id, "selector": "input[type=\"file\"]"}),
            Some(session),
        )
        .await
        && let Some(node_ids) = found.get("nodeIds").and_then(Value::as_array)
    {
        for nid in node_ids.iter().filter_map(Value::as_i64).take(8) {
            if let Ok(desc) = cdp
                .call("DOM.describeNode", json!({"nodeId": nid}), Some(session))
                .await
                && let Some(backend_node_id) =
                    desc.pointer("/node/backendNodeId").and_then(Value::as_i64)
            {
                let attrs = desc
                    .pointer("/node/attributes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut label = String::new();
                let mut multiple = false;
                let mut iter = attrs.iter();
                while let Some(k) = iter.next().and_then(Value::as_str) {
                    let v = iter.next().and_then(Value::as_str).unwrap_or("");
                    match k {
                        "aria-label" | "name" | "id" | "accept"
                            if label.is_empty() && !v.is_empty() =>
                        {
                            label = v.to_owned();
                        }
                        "multiple" => multiple = true,
                        _ => {}
                    }
                }
                files.push(HiddenFileInput {
                    backend_node_id,
                    label,
                    multiple,
                });
            }
        }
    }

    let mut passwords = HashSet::new();
    if let Ok(found) = cdp
        .call(
            "DOM.querySelectorAll",
            json!({"nodeId": root_id, "selector": "input[type=\"password\"]"}),
            Some(session),
        )
        .await
        && let Some(node_ids) = found.get("nodeIds").and_then(Value::as_array)
    {
        for nid in node_ids.iter().filter_map(Value::as_i64).take(16) {
            if let Ok(desc) = cdp
                .call("DOM.describeNode", json!({"nodeId": nid}), Some(session))
                .await
                && let Some(backend_node_id) =
                    desc.pointer("/node/backendNodeId").and_then(Value::as_i64)
            {
                passwords.insert(backend_node_id);
            }
        }
    }

    (files, passwords)
}

/// Walks from the focused element (`this`) through open shadow roots and accessible frames.
/// Returns `true` on a password field, `false` when focus provably is elsewhere, or the
/// element the walk cannot see into (a frame without an accessible document, or a possible
/// closed shadow host) for the protocol to inspect.
const FOCUS_WALK: &str = "function() {
    const isPw = (el) => {
        if (!el || !el.tagName) return false;
        const tag = el.tagName.toLowerCase();
        const attr = (node, name) => ((node.getAttribute && node.getAttribute(name)) || '').toLowerCase();
        if (tag === 'input' && ((el.type || '').toLowerCase() === 'password' || attr(el, 'type') === 'password' || attr(el, 'autocomplete').includes('password'))) return true;
        if (tag === 'label' && el.control && el.control !== el) return isPw(el.control);
        return false;
    };
    let cur = this;
    for (let i = 0; i < 32 && cur; i++) {
        if (isPw(cur)) return true;
        const tag = (cur.tagName || '').toLowerCase();
        if (tag === 'iframe' || tag === 'frame') {
            let doc = null;
            try { doc = cur.contentDocument; } catch (_) {}
            if (!doc) return cur;
            if (!doc.activeElement) return false;
            cur = doc.activeElement;
            continue;
        }
        if (cur.shadowRoot) {
            if (!cur.shadowRoot.activeElement) return false;
            cur = cur.shadowRoot.activeElement;
            continue;
        }
        if (['input', 'textarea', 'select', 'option', 'button', 'a', 'img'].includes(tag)) return false;
        return cur;
    }
    return null;
}";

const FOCUS_UNKNOWN: &str = "cannot confirm that keyboard focus is outside a password field";

fn remote_object_id(result: &Value) -> Option<String> {
    result
        .get("objectId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// A fresh isolated world of `frame_id`: page scripts cannot redefine what it sees.
/// The isolated world of `frame_id` for focus checks, made once per document: page scripts
/// cannot redefine what it sees. `fresh` makes a new one (the cached one failed).
async fn isolated_context(
    cdp: &Cdp,
    book: &Mutex<TabBook>,
    session: &str,
    frame_id: &str,
    fresh: bool,
) -> Result<i64> {
    let key = (session.to_owned(), frame_id.to_owned());
    if !fresh && let Some(context) = book.lock().ok().and_then(|b| b.worlds.get(&key).copied()) {
        return Ok(context);
    }
    let context = cdp
        .call(
            "Page.createIsolatedWorld",
            json!({"frameId": frame_id, "worldName": "cove-focus-check"}),
            Some(session),
        )
        .await?
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::Tool("no isolated context".into()))?;
    if let Ok(mut b) = book.lock() {
        b.worlds.insert(key, context);
    }
    Ok(context)
}

/// Whether focus in `frame_id` (of `session`) is on a password field. Errors mean "cannot
/// tell"; the caller refuses then.
fn password_focus_in_frame<'a>(
    cdp: &'a Cdp,
    book: &'a Mutex<TabBook>,
    session: &'a str,
    frame_id: &'a str,
    depth: usize,
    fresh: bool,
) -> futures_util::future::BoxFuture<'a, Result<bool>> {
    Box::pin(async move {
        if depth > 6 {
            return Err(Error::Tool("frames nested too deeply".into()));
        }
        let context = isolated_context(cdp, book, session, frame_id, fresh).await?;
        let active = cdp
            .call(
                "Runtime.evaluate",
                json!({"expression": "document.activeElement", "contextId": context, "returnByValue": false}),
                Some(session),
            )
            .await?;
        if active.get("exceptionDetails").is_some() {
            return Err(Error::Tool("reading the focused element failed".into()));
        }
        let Some(mut element) = remote_object_id(&active["result"]) else {
            // Only an explicit `null` means nothing is focused. A frame whose scripts are
            // disabled (a `sandbox` without `allow-scripts`) gives `undefined`: its
            // accessibility tree, which needs no script, answers instead.
            let result = &active["result"];
            if result.get("type").and_then(Value::as_str) == Some("object")
                && result.get("subtype").and_then(Value::as_str) == Some("null")
            {
                return Ok(false);
            }
            let tree = cdp
                .call(
                    "Accessibility.getFullAXTree",
                    json!({"frameId": frame_id}),
                    Some(session),
                )
                .await?;
            let nodes = tree
                .get("nodes")
                .and_then(Value::as_array)
                .ok_or_else(|| Error::Tool("no accessibility tree for the frame".into()))?;
            return super::ax::focused_password(nodes).ok_or_else(|| {
                Error::Tool("focus is in a frame nested in a frame without scripts".into())
            });
        };
        for _ in 0..16 {
            let walked = cdp
                .call(
                    "Runtime.callFunctionOn",
                    json!({"objectId": element, "functionDeclaration": FOCUS_WALK, "returnByValue": false}),
                    Some(session),
                )
                .await?;
            if walked.get("exceptionDetails").is_some() {
                return Err(Error::Tool("the focus walk threw".into()));
            }
            let result = &walked["result"];
            if result.get("type").and_then(Value::as_str) == Some("boolean") {
                return Ok(result.get("value") == Some(&json!(true)));
            }
            let Some(opaque) = remote_object_id(result) else {
                return Err(Error::Tool("the focus walk gave no answer".into()));
            };
            let described = cdp
                .call(
                    "DOM.describeNode",
                    json!({"objectId": opaque, "depth": 1, "pierce": true}),
                    Some(session),
                )
                .await?;
            let node = &described["node"];
            let name = node
                .get("nodeName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            if name == "IFRAME" || name == "FRAME" {
                let child = node
                    .get("frameId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::Tool("frame without an id".into()))?;
                let own_session = book.lock().ok().and_then(|b| {
                    b.session_targets
                        .iter()
                        .find(|(_, (target, kind))| target == child && kind == "iframe")
                        .map(|(sess, _)| sess.clone())
                });
                // An out-of-process frame has its own session: focus is checked there now,
                // waiting while the frame shows nothing focused (a click's focus may still be
                // on its way to the frame's process, and the key would follow it in).
                if let Some(child_session) = own_session {
                    return focus_in_entered_frame(cdp, book, &child_session, child, depth, fresh)
                        .await;
                }
                return password_focus_in_frame(cdp, book, session, child, depth + 1, fresh).await;
            }
            // JavaScript cannot see a closed shadow root; the protocol can.
            let closed: Vec<i64> = node
                .get("shadowRoots")
                .and_then(Value::as_array)
                .map(|roots| {
                    roots
                        .iter()
                        .filter(|root| {
                            root.get("shadowRootType").and_then(Value::as_str) == Some("closed")
                        })
                        .filter_map(|root| root.get("backendNodeId").and_then(Value::as_i64))
                        .collect()
                })
                .unwrap_or_default();
            let mut inner = None;
            for backend in closed {
                let root = cdp
                    .call(
                        "DOM.resolveNode",
                        json!({"backendNodeId": backend, "executionContextId": context}),
                        Some(session),
                    )
                    .await?;
                let root = remote_object_id(&root["object"])
                    .ok_or_else(|| Error::Tool("closed shadow root not resolvable".into()))?;
                let focused = cdp
                    .call(
                        "Runtime.callFunctionOn",
                        json!({"objectId": root, "functionDeclaration": "function() { return this.activeElement; }", "returnByValue": false}),
                        Some(session),
                    )
                    .await?;
                if let Some(found) = remote_object_id(&focused["result"]) {
                    inner = Some(found);
                    break;
                }
            }
            match inner {
                Some(found) => element = found,
                None => return Ok(false),
            }
        }
        Err(Error::Tool("focus nested too deeply".into()))
    })
}

/// [`password_focus_in_frame`] for an out-of-process frame its parent shows focused. While
/// the frame's document has nothing focused (the body), focus may still be arriving;
/// asks again for up to [`FOCUS_ARRIVAL`] before taking "nothing focused" for an answer.
async fn focus_in_entered_frame(
    cdp: &Cdp,
    book: &Mutex<TabBook>,
    session: &str,
    frame_id: &str,
    depth: usize,
    fresh: bool,
) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + FOCUS_ARRIVAL;
    loop {
        let context = isolated_context(cdp, book, session, frame_id, fresh).await?;
        let settled = cdp
            .call(
                "Runtime.evaluate",
                json!({"expression": "!!document.activeElement && document.activeElement !== document.body", "contextId": context, "returnByValue": true}),
                Some(session),
            )
            .await?;
        let focused = settled.pointer("/result/value") == Some(&json!(true));
        // No boolean back: the frame runs no scripts and the check below reads its
        // accessibility tree instead; waiting would not change that.
        let unreadable = settled.pointer("/result/type").and_then(Value::as_str) != Some("boolean");
        if focused || unreadable || tokio::time::Instant::now() >= deadline {
            return password_focus_in_frame(cdp, book, session, frame_id, depth + 1, fresh).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// How long an out-of-process frame its parent shows focused may show nothing focused
/// before that counts as the answer.
const FOCUS_ARRIVAL: Duration = Duration::from_millis(1000);

/// Refuses keyboard input when focus is, or might be, on a password field in any frame of
/// the page. A frame whose session went away meanwhile is skipped; any other failure to
/// tell refuses.
async fn ensure_no_password_focus(
    cdp: &Cdp,
    book: &Mutex<TabBook>,
    sessions: &[String],
) -> Result<()> {
    for sess in sessions {
        let frame = book.lock().ok().and_then(|b| {
            b.session_targets
                .get(sess)
                .map(|(target, _)| target.clone())
        });
        let Some(frame) = frame else {
            continue;
        };
        // A cached world dies with its document; one retry in a fresh world before refusing.
        let checked = match password_focus_in_frame(cdp, book, sess, &frame, 0, false).await {
            Err(_) => password_focus_in_frame(cdp, book, sess, &frame, 0, true).await,
            done => done,
        };
        match checked {
            Ok(false) => {}
            Ok(true) => return Err(Error::Tool(PASSWORD_REFUSED.into())),
            Err(_)
                if !book
                    .lock()
                    .is_ok_and(|b| b.session_targets.contains_key(sess)) => {}
            Err(err) => {
                return Err(Error::Tool(format!(
                    "{FOCUS_UNKNOWN} ({err}); call `browser` with action=\"snapshot\" and retry, or ask the user to type it in the open window"
                )));
            }
        }
    }
    Ok(())
}

/// One key press as CDP describes it.
#[derive(Debug, PartialEq, Eq)]
struct KeySpec {
    key: String,
    /// Physical key (`KeyA`, `Digit7`, `Enter`); empty when there is none to name.
    code: String,
    /// Windows virtual key code; 0 for characters without a layout-independent key, so a
    /// `.` is never taken for VK 46 (Delete) or a `(` for VK 40 (ArrowDown).
    vk: i32,
    text: Option<String>,
}

fn key_spec(raw_key: &str) -> Result<KeySpec> {
    let named = |key: &str, code: &str, vk: i32, text: Option<&str>| KeySpec {
        key: key.into(),
        code: code.into(),
        vk,
        text: text.map(str::to_owned),
    };
    Ok(match raw_key {
        "Enter" | "Return" => named("Enter", "Enter", 13, Some("\r")),
        "Tab" => named("Tab", "Tab", 9, None),
        "Escape" | "Esc" => named("Escape", "Escape", 27, None),
        "Backspace" => named("Backspace", "Backspace", 8, None),
        "Delete" => named("Delete", "Delete", 46, None),
        "Space" | " " => named(" ", "Space", 32, Some(" ")),
        "ArrowUp" | "Up" => named("ArrowUp", "ArrowUp", 38, None),
        "ArrowDown" | "Down" => named("ArrowDown", "ArrowDown", 40, None),
        "ArrowLeft" | "Left" => named("ArrowLeft", "ArrowLeft", 37, None),
        "ArrowRight" | "Right" => named("ArrowRight", "ArrowRight", 39, None),
        "Home" => named("Home", "Home", 36, None),
        "End" => named("End", "End", 35, None),
        "PageUp" => named("PageUp", "PageUp", 33, None),
        "PageDown" => named("PageDown", "PageDown", 34, None),
        other => {
            let mut chars = other.chars();
            let (Some(ch), None) = (chars.next(), chars.next()) else {
                return Err(Error::Tool(format!(
                    "unsupported key `{other}`; use Enter, Tab, Escape, Backspace, Delete, Space, ArrowUp/Down/Left/Right, Home, End, PageUp, PageDown, or a single character"
                )));
            };
            let (vk, code) = if ch.is_ascii_alphabetic() {
                (
                    i32::from(ch.to_ascii_uppercase() as u8),
                    format!("Key{}", ch.to_ascii_uppercase()),
                )
            } else if ch.is_ascii_digit() {
                (i32::from(ch as u8), format!("Digit{ch}"))
            } else {
                (0, String::new())
            };
            KeySpec {
                key: other.into(),
                code,
                vk,
                text: Some(other.into()),
            }
        }
    })
}

async fn dispatch_key(cdp: &Cdp, session: &str, raw_key: &str) -> Result<()> {
    let spec = key_spec(raw_key)?;
    let mut down = json!({
        "type": if spec.text.is_some() { "keyDown" } else { "rawKeyDown" },
        "key": spec.key,
        "windowsVirtualKeyCode": spec.vk,
        "nativeVirtualKeyCode": spec.vk,
    });
    if !spec.code.is_empty() {
        down["code"] = json!(spec.code);
    }
    if let Some(t) = &spec.text {
        down["text"] = json!(t);
        down["unmodifiedText"] = json!(t);
    }
    cdp.call("Input.dispatchKeyEvent", down, Some(session))
        .await?;

    let mut up = json!({
        "type": "keyUp",
        "key": spec.key,
        "windowsVirtualKeyCode": spec.vk,
        "nativeVirtualKeyCode": spec.vk,
    });
    if !spec.code.is_empty() {
        up["code"] = json!(spec.code);
    }
    cdp.call("Input.dispatchKeyEvent", up, Some(session))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_window_mode_defaults_to_headless() {
        assert!(!resolved_headed(None, true));
        assert!(!resolved_headed(None, false));
        assert!(!resolved_headed(Some(true), true));
        assert!(resolved_headed(Some(false), true));
        assert!(!resolved_headed(Some(false), false));
    }

    #[test]
    fn normalizes_ref_syntax_variants() {
        assert_eq!(normalize_ref("e12"), "e12");
        assert_eq!(normalize_ref("ref=e12"), "e12");
        assert_eq!(normalize_ref("[ref=e12]"), "e12");
        assert_eq!(normalize_ref("  [ ref=e7 ] "), "e7");
    }

    #[test]
    fn blocked_ws_patterns_distinguish_public_and_loopback() {
        let pub_only = blocked_ws_urls(Reach::PublicOnly);
        assert!(pub_only.iter().any(|p| p == "ws://127.*"));
        assert!(pub_only.iter().any(|p| p == "ws://localhost*"));
        assert!(pub_only.iter().any(|p| p == "ws://192.168.*"));

        let local_ok = blocked_ws_urls(Reach::PublicAndLoopback);
        assert!(!local_ok.iter().any(|p| p == "ws://127.*"));
        assert!(!local_ok.iter().any(|p| p == "ws://localhost*"));
        assert!(local_ok.iter().any(|p| p == "ws://192.168.*"));
        assert!(local_ok.iter().any(|p| p == "ws://10.*"));
        assert!(local_ok.iter().any(|p| p == "ws://172.16.*"));
    }

    #[test]
    fn single_characters_never_borrow_a_navigation_key_code() {
        for ch in [".", "(", "-", "'", "%", "$", "&", "!", "中"] {
            let spec = key_spec(ch).unwrap();
            assert_eq!(spec.vk, 0, "{ch}");
            assert!(spec.code.is_empty(), "{ch}");
            assert_eq!(spec.text.as_deref(), Some(ch));
        }
        let a = key_spec("a").unwrap();
        assert_eq!((a.vk, a.code.as_str()), (65, "KeyA"));
        let seven = key_spec("7").unwrap();
        assert_eq!((seven.vk, seven.code.as_str()), (55, "Digit7"));
        assert_eq!(key_spec("Delete").unwrap().vk, 46);
        assert!(key_spec("F13").is_err());
    }

    #[test]
    fn leaving_loopback_in_the_main_frame_is_detected_only_for_local_tabs() {
        let mut book = TabBook::default();
        let p1 = book.upsert_page(
            "t1".into(),
            "s1".into(),
            "http://127.0.0.1:3000".into(),
            String::new(),
            false,
        );
        book.register_session(
            "s1f".into(),
            Some("s1".into()),
            "f1".into(),
            "iframe".into(),
        );
        assert_eq!(book.local_tab_of_main_frame("t1"), None);
        book.set_page_allow_local(&p1, true);
        assert_eq!(book.local_tab_of_main_frame("t1"), Some(p1.clone()));
        // A subframe document or another frame id is not the tab's main frame.
        assert_eq!(book.local_tab_of_main_frame("other"), None);
        assert_eq!(book.local_tab_of_main_frame("f1"), None);
        book.set_page_allow_local(&p1, false);
        assert_eq!(book.reach_for_session(Some("s1f")), Reach::PublicOnly);

        book.main_frame_navigated("s1");
        assert_eq!(book.tabs[0].nav_epoch, 1);
    }

    #[test]
    fn per_tab_allow_local_isolates_tabs_and_downgrades_on_reopen() {
        let mut book = TabBook::default();
        let p1 = book.upsert_page(
            "t1".into(),
            "s1".into(),
            "http://127.0.0.1:3000".into(),
            "Local".into(),
            false,
        );
        let p2 = book.upsert_page(
            "t2".into(),
            "s2".into(),
            "https://example.com".into(),
            "Public".into(),
            false,
        );
        book.register_session(
            "s1_iframe".into(),
            Some("s1".into()),
            "f1".into(),
            "iframe".into(),
        );
        book.register_session(
            "s2_iframe".into(),
            Some("s2".into()),
            "f2".into(),
            "iframe".into(),
        );
        book.frame_navigated("s1_iframe", "f1", Some("t1"), "http://localhost:3000");

        let lists = book.set_page_allow_local(&p1, true);
        let list = |sess: &str| {
            lists
                .iter()
                .find(|(s, _)| s == sess)
                .map(|(_, l)| l.clone())
                .unwrap_or_default()
        };
        assert!(!list("s1").iter().any(|p| p == "ws://127.*"));
        assert!(!list("s1_iframe").iter().any(|p| p == "ws://127.*"));
        assert_eq!(book.reach_for_session(Some("s1")), Reach::PublicAndLoopback);
        assert_eq!(
            book.reach_for_session(Some("s1_iframe")),
            Reach::PublicAndLoopback
        );
        // Tab p2 and its child frame remain strictly PublicOnly.
        assert_eq!(book.reach_for_session(Some("s2")), Reach::PublicOnly);
        assert_eq!(book.reach_for_session(Some("s2_iframe")), Reach::PublicOnly);
        assert_eq!(book.reach_for_session(None), Reach::PublicOnly);

        // Reopening p1 without allow_local downgrades p1 and its child frame back to PublicOnly.
        let lists = book.set_page_allow_local(&p1, false);
        assert!(
            lists
                .iter()
                .all(|(_, l)| l.iter().any(|p| p == "ws://127.*"))
        );
        assert_eq!(book.reach_for_session(Some("s1")), Reach::PublicOnly);
        assert_eq!(book.reach_for_session(Some("s1_iframe")), Reach::PublicOnly);

        // Dynamic DNS-rebinding WebSocket host block stays scoped to the offending tab.
        let (lists, target) = book.note_blocked_ws_host(Some("s2_iframe"), "rebind.test");
        assert_eq!(target, Some(("f2".to_owned(), "iframe".to_owned())));
        assert!(
            lists
                .iter()
                .all(|(_, l)| l.iter().any(|p| p == "ws://rebind.test*"))
        );
        assert!(
            lists
                .iter()
                .all(|(_, l)| l.iter().any(|p| p == "wss://rebind.test*"))
        );
        assert!(
            !book
                .ws_patterns_for_session(Some(&p1))
                .iter()
                .any(|p| p == "ws://rebind.test*")
        );
        let _ = p2;
    }

    #[test]
    fn loopback_follows_the_document_behind_each_request() {
        let mut book = TabBook::default();
        let p1 = book.upsert_page(
            "t1".into(),
            "s1".into(),
            "http://127.0.0.1:3000".into(),
            String::new(),
            false,
        );
        book.set_page_allow_local(&p1, true);
        assert_eq!(
            book.frame_navigated("s1", "t1", None, "http://127.0.0.1:3000"),
            None
        );
        // A public out-of-process iframe in the local page: its session reaches public only.
        book.register_session("sx".into(), Some("s1".into()), "fx".into(), "iframe".into());
        book.frame_attached("fx", Some("t1"));
        book.frame_navigated("sx", "fx", Some("t1"), "https://ads.example");
        assert_eq!(book.reach_for_session(Some("sx")), Reach::PublicOnly);
        assert_eq!(book.request_reach("fx", false, true), Reach::PublicOnly);
        // Same-process frames: a sandboxed (opaque) frame and a public one get public only;
        // a same-origin srcdoc frame and the page itself reach loopback.
        book.frame_navigated("s1", "sandboxed", Some("t1"), "null");
        book.frame_navigated("s1", "srcdoc", Some("t1"), "http://127.0.0.1:3000");
        assert_eq!(
            book.request_reach("sandboxed", false, true),
            Reach::PublicOnly
        );
        assert_eq!(
            book.request_reach("srcdoc", false, true),
            Reach::PublicAndLoopback
        );
        assert_eq!(
            book.request_reach("t1", false, true),
            Reach::PublicAndLoopback
        );
        // Frame navigations: decided by the parent's document; the main frame's own is the
        // opened page. A frame no tab owns (a service worker's request) gets public only.
        book.frame_attached("child", Some("sandboxed"));
        assert_eq!(book.request_reach("child", true, true), Reach::PublicOnly);
        assert_eq!(
            book.request_reach("t1", true, true),
            Reach::PublicAndLoopback
        );
        assert_eq!(book.request_reach("", false, true), Reach::PublicOnly);
        // An out-of-process frame whose parent frame is not known yet: found through the
        // session that attached it, and public only until it commits a loopback document.
        book.register_session("sy".into(), Some("s1".into()), "fy".into(), "iframe".into());
        assert_eq!(
            book.tab_for_frame("fy").map(|t| t.id.clone()),
            Some(p1.clone())
        );
        assert_eq!(book.request_reach("fy", false, true), Reach::PublicOnly);
        // A navigation is decided for the frame navigated, so who asked matters: a public
        // frame cannot send itself to loopback, a new frame of the local page can be
        // loaded there, and an `Origin`/`Referer` off loopback refuses it (a public frame
        // sending the page or a sibling).
        book.frame_attached("fresh", Some("t1"));
        assert_eq!(
            book.request_reach("fresh", true, true),
            Reach::PublicAndLoopback
        );
        assert_eq!(book.request_reach("fx", true, true), Reach::PublicOnly);
        assert_eq!(book.request_reach("fresh", true, false), Reach::PublicOnly);
        assert_eq!(book.request_reach("t1", true, false), Reach::PublicOnly);
        assert!(initiator_on_loopback(&json!({"Accept": "*/*"})));
        assert!(initiator_on_loopback(
            &json!({"referer": "http://localhost:3000/a", "Origin": "http://127.0.0.1:3000"})
        ));
        assert!(!initiator_on_loopback(&json!({"Origin": "null"})));
        assert!(!initiator_on_loopback(
            &json!({"Referer": "https://ads.example/x"})
        ));
        // about:blank in the main frame keeps the tab; a web origin elsewhere ends it,
        // including one restored from the back/forward cache.
        assert_eq!(book.frame_navigated("s1", "t1", None, "about:blank"), None);
        assert_eq!(
            book.frame_navigated("s1", "t1", None, "https://example.com"),
            Some(p1.clone())
        );
        book.set_page_allow_local(&p1, false);
        assert_eq!(book.request_reach("t1", true, true), Reach::PublicOnly);
        assert!(origin_is_loopback("http://[::1]:8080"));
        assert!(origin_is_loopback("http://app.localhost"));
        assert!(!origin_is_loopback("null"));
        assert!(!origin_is_loopback("http://127.0.0.1.example.com"));
    }

    #[test]
    fn a_click_follows_only_a_tab_its_page_opened() {
        let mut book = TabBook::default();
        let p1 = book.upsert_page(
            "t1".into(),
            "s1".into(),
            "http://a".into(),
            String::new(),
            false,
        );
        let before: HashSet<String> = [p1.clone()].into();
        // The browser's first blank tab attaching late, with no opener: not the click's.
        book.upsert_page(
            "t0".into(),
            "s0".into(),
            "about:blank".into(),
            String::new(),
            false,
        );
        assert_eq!(book.opened_by(&p1, &before), None);
        // A popup the page opened is; until it is a tab, the click waits for it.
        book.openers.insert("t2".into(), "t1".into());
        assert!(book.popup_pending(&p1, &HashSet::new()));
        assert!(!book.popup_pending(&p1, &["t2".to_owned()].into()));
        let popup = book.upsert_page(
            "t2".into(),
            "s2".into(),
            "http://a/popup".into(),
            String::new(),
            false,
        );
        assert_eq!(book.opened_by(&p1, &before), Some(popup.clone()));
        assert!(!book.popup_pending(&p1, &HashSet::new()));
        // A popup opened from an out-of-process frame of the page names that frame.
        book.register_session("sf".into(), Some("s1".into()), "tf".into(), "iframe".into());
        book.openers.insert("t3".into(), "tf".into());
        book.upsert_page(
            "t3".into(),
            "s3".into(),
            "http://b/popup".into(),
            String::new(),
            false,
        );
        let before: HashSet<String> = book
            .tabs
            .iter()
            .filter(|t| t.target_id != "t3")
            .map(|t| t.id.clone())
            .collect();
        assert!(book.opened_by(&p1, &before).is_some());
        // A closed tab leaves no record behind.
        book.remove_target("t2");
        assert!(!book.openers.contains_key("t2"));
        let _ = popup;
    }

    #[test]
    fn the_proxy_lets_a_name_reach_loopback_only_where_the_fetch_check_saw_it() {
        let mut book = TabBook::default();
        let p1 = book.upsert_page(
            "t1".into(),
            "s1".into(),
            "http://127.0.0.1:3000".into(),
            String::new(),
            false,
        );
        book.set_page_allow_local(&p1, true);
        let local: std::net::IpAddr = [127, 0, 0, 1].into();
        let public: std::net::IpAddr = [93, 184, 216, 34].into();
        // A public name the local page loaded, later rebound to loopback: refused.
        book.note_loopback_host("attacker.example", &[public]);
        assert!(!book.proxy_allows("attacker.example", local));
        assert!(book.proxy_allows("attacker.example", public));
        // A dev name that resolved to loopback: that address only.
        book.note_loopback_host("App.Test.", &[local]);
        assert!(book.proxy_allows("app.test", local));
        assert!(!book.proxy_allows("app.test", [127, 0, 0, 2].into()));
        // Resolving it to a public address later forgets it; so does losing allow_local.
        book.note_loopback_host("app.test", &[public]);
        assert!(!book.proxy_allows("app.test", local));
        book.note_loopback_host("app.test", &[local]);
        book.set_page_allow_local(&p1, false);
        assert!(!book.proxy_allows("app.test", local));
    }

    #[tokio::test]
    async fn push_task_prunes_completed_handles() {
        let tasks: Mutex<Vec<tokio::task::JoinHandle<()>>> = Mutex::new(Vec::new());
        for _ in 0..24 {
            let h = tokio::spawn(async {});
            push_task(&tasks, h);
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let last = tokio::spawn(async {});
        push_task(&tasks, last);
        let remaining = tasks.lock().unwrap().len();
        assert!(
            remaining <= 2,
            "completed task handles must be pruned, got {remaining}"
        );
    }
}
