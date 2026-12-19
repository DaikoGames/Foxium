//! G5.3: the page tools panel, and view source.
//!
//! Servo sends every console message and every script error that no handler
//! caught to the embedder. Before this panel, Foxium dropped them, so a page
//! that failed showed an empty area and gave no reason. The panel keeps the
//! last [`MAX_LINES`] messages of each tab and shows them under the page.
//!
//! View source fetches the address again and shows the bytes the server sends,
//! the way `view-source:` does in Chrome. It never changes the page.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use gtk4::prelude::*;

/// The most lines one tab keeps. Older lines fall out.
pub const MAX_LINES: usize = 300;

/// The largest file the source window shows.
pub const MAX_SOURCE_BYTES: usize = 2_000_000;

/// The most requests one tab keeps for the Network view. Older rows fall out.
pub const MAX_REQUESTS: usize = 300;

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const USER_AGENT: &str = concat!("Foxium/", env!("CARGO_PKG_VERSION"));

/// One console message, or one script error, of a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub level: String,
    pub message: String,
}

impl Line {
    pub fn new(level: &str, message: &str) -> Self {
        Self {
            level: level.to_string(),
            message: message.to_string(),
        }
    }

    /// One row of the panel: the level in a fixed width, then the message. A
    /// message with several lines keeps them in one block, so the levels of
    /// the next message stay in one column.
    pub fn render(&self) -> String {
        let level = self.level.to_uppercase();
        let mut text = format!("{level:<5} ");
        let mut first = true;
        for row in self.message.lines() {
            if !first {
                text.push_str("\n      ");
            }
            text.push_str(row);
            first = false;
        }
        text
    }
}

/// The messages of every tab, with the cap.
#[derive(Debug, Default)]
pub struct LogBook {
    tabs: HashMap<u64, Vec<Line>>,
}

impl LogBook {
    pub fn push(&mut self, tab: u64, line: Line) {
        let lines = self.tabs.entry(tab).or_default();
        lines.push(line);
        if lines.len() > MAX_LINES {
            let extra = lines.len() - MAX_LINES;
            lines.drain(..extra);
        }
    }

    pub fn clear(&mut self, tab: u64) {
        self.tabs.remove(&tab);
    }

    pub fn lines(&self, tab: u64) -> &[Line] {
        self.tabs.get(&tab).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Every line of `tab` as the text view shows it.
    pub fn text(&self, tab: u64) -> String {
        let mut text = String::new();
        for line in self.lines(tab) {
            text.push_str(&line.render());
            text.push('\n');
        }
        text
    }
}

/// One change to the page, made from the Elements view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeEdit {
    /// Set one attribute; an empty `value` removes it.
    SetAttr {
        index: usize,
        name: String,
        value: String,
    },
    RemoveAttr { index: usize, name: String },
    /// Delete the element and everything inside it.
    Remove { index: usize },
    /// Append one empty element of `tag` as the last child.
    AddChild { index: usize, tag: String },
    /// Replace the element's own HTML, so attributes, text and children of
    /// the whole subtree change at once.
    ReplaceHtml { index: usize, html: String },
}

/// One CSS change, made from the Styles part of the Elements view.
///
/// A rule is named by its sheet (its position in `document.styleSheets`; `None`
/// for the element's own `style` attribute) and by its path inside that sheet
/// (`[2]` is the third top-level rule, `[1, 0]` the first rule of the second
/// `@media` block). The page finds the rule again with those numbers, so a
/// change can never land on a different rule that merely looks the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CssEdit {
    /// Set one declaration of a rule; an empty value removes it.
    SetDeclaration {
        sheet: Option<usize>,
        path: Vec<usize>,
        name: String,
        value: String,
    },
    RemoveDeclaration {
        sheet: Option<usize>,
        path: Vec<usize>,
        name: String,
    },
    /// Turn a declaration off without losing it, or back on again.
    SetEnabled {
        sheet: Option<usize>,
        path: Vec<usize>,
        name: String,
        enabled: bool,
    },
    SetSelector {
        sheet: usize,
        path: Vec<usize>,
        selector: String,
    },
    /// Add or remove one class on the selected element.
    ToggleClass { index: usize, name: String },
}

impl CssEdit {
    /// The rule this change names, as `sheet|path`, or `inline` for the
    /// element's own style attribute.
    pub fn target(&self) -> String {
        let (sheet, path) = match self {
            Self::SetDeclaration { sheet, path, .. } => (*sheet, path.clone()),
            Self::RemoveDeclaration { sheet, path, .. } => (*sheet, path.clone()),
            Self::SetEnabled { sheet, path, .. } => (*sheet, path.clone()),
            Self::SetSelector { sheet, path, .. } => (Some(*sheet), path.clone()),
            Self::ToggleClass { .. } => (None, Vec::new()),
        };
        match sheet {
            Some(sheet) => format!("{sheet}|{}", path_text(&path)),
            None => "inline".to_string(),
        }
    }
}

/// A rule path as text: `[1, 0]` becomes "1.0".
pub fn path_text(path: &[usize]) -> String {
    path.iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// The path a rule's `sheet|path` text names. `None` for broken text.
pub fn parse_path(text: &str) -> Option<Vec<usize>> {
    if text.is_empty() {
        return Some(Vec::new());
    }
    text.split('.')
        .map(|part| part.parse::<usize>().ok())
        .collect::<Option<Vec<usize>>>()
}

/// The box model of one element, in pixels. The four sides are top, right,
/// bottom, left, as CSS writes them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoxModel {
    pub margin: [f64; 4],
    pub border: [f64; 4],
    pub padding: [f64; 4],
    pub content: (f64, f64),
    pub width: f64,
    pub height: f64,
}

/// One attribute of the selected element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    pub name: String,
    pub value: String,
}

/// The resource kinds the Network filter can pick, in the order the button
/// walks through them. `all` is no filter.
pub const NETWORK_KINDS: [&str; 7] = [
    "all",
    "document",
    "script",
    "style",
    "image",
    "font",
    "other",
];

/// Fill the Network list with the rows that pass the filters, and keep the
/// same rows in `shown` so a click finds its request. The start time is the
/// time the engine saw the load, relative to the first row of the tab: it is
/// measured, not modelled. Returns the number of rows shown.
pub fn fill_network(
    model: &gtk4::ListStore,
    shown: &mut Vec<RequestRow>,
    rows: &[RequestRow],
    needle: &str,
    kind: &str,
    failed: bool,
) -> usize {
    // The model is filled before `shown` is written: a change to the model
    // fires the view's selection signal, and that signal reads `shown`, so
    // `shown` must not be held on loan while the model changes.
    let mut kept: Vec<RequestRow> = Vec::new();
    let mut lines: Vec<(String, String, String, String, String, String)> = Vec::new();
    let base = rows.first().map(|row| row.at).unwrap_or(0);
    for row in rows {
        if !request_passes(row, needle, kind, failed) {
            continue;
        }
        let start = if base == 0 {
            String::new()
        } else {
            format!("+{:.3} s", row.at.saturating_sub(base) as f64 / 1000.0)
        };
        // G8.6: the state column is the real one. A row whose response has not
        // arrived yet says so with a dash; a blocked row never has one.
        let state = if row.blocked {
            "blocked".to_string()
        } else if let Some(response) = &row.response {
            response.state()
        } else {
            "\u{2014}".to_string()
        };
        lines.push((
            row.method.clone(),
            row.url.clone(),
            row.kind(),
            start,
            state,
            kept.len().to_string(),
        ));
        kept.push(row.clone());
    }
    model.clear();
    for (method, url, kind, start, state, index) in &lines {
        model.insert_with_values(
            None,
            &[
                (0u32, method),
                (1u32, url),
                (2u32, kind),
                (3u32, start),
                (4u32, state),
                (5u32, index),
            ],
        );
    }
    let count = kept.len();
    *shown = kept;
    count
}

/// What Servo's network stack reported for one load.
///
/// Browser-internal: the status and the headers come from the host, which
/// removes every credential before the message is built. Nothing here is
/// visible to the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseFacts {
    /// The status Servo received. `None` before a response exists and after a
    /// network failure, which is a different thing from `404`.
    pub status: Option<u16>,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    /// The redirect chain, oldest first, ending with the final URL.
    pub url_list: Vec<String>,
    /// True once the body was consumed, so the abort and error state is final.
    pub finished: bool,
    pub from_cache: bool,
    pub aborted: bool,
    pub error: Option<String>,
    /// When the response arrived, in milliseconds since the Unix epoch.
    pub at: u64,
}

impl ResponseFacts {
    /// The status line, or why there is none.
    pub fn state(&self) -> String {
        if let Some(error) = &self.error {
            return format!("failed: {error}");
        }
        if self.aborted {
            return "aborted".into();
        }
        match self.status {
            Some(status) => {
                let mut text = format!("{status}");
                if !self.status_text.is_empty() {
                    text.push(' ');
                    text.push_str(&self.status_text);
                }
                if self.from_cache {
                    text.push_str(" (from cache)");
                }
                text
            }
            None => "no response".into(),
        }
    }
}

/// One row of the Network view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestRow {
    pub method: String,
    pub url: String,
    pub destination: String,
    pub main_frame: bool,
    pub redirect: bool,
    /// The page that asked for the load, when the engine knows it.
    pub referrer: String,
    /// The headers the page sent, as the engine saw them.
    pub headers: Vec<(String, String)>,
    /// True when a Foxium block rule cancelled this load.
    pub blocked: bool,
    /// Milliseconds since the Unix epoch, when the engine saw the load.
    pub at: u64,
    /// G8.6: the request id Servo gave this load, once a response names it.
    pub request_id: String,
    /// G8.6: what the network stack reported, when it reported anything.
    pub response: Option<ResponseFacts>,
}

impl RequestRow {
    /// The resource kind, from the destination the engine reports.
    pub fn kind(&self) -> String {
        if self.destination.is_empty() {
            "other".into()
        } else {
            self.destination.to_lowercase()
        }
    }

    /// The row line: method, address, and the facts the engine gave.
    pub fn render(&self) -> String {
        let mut text = format!("{:<6} {}", self.method, self.url);
        if !self.destination.is_empty() {
            text.push_str(&format!("  [{}]", self.kind()));
        }
        if self.main_frame {
            text.push_str("  (document)");
        }
        if self.redirect {
            text.push_str("  (redirect)");
        }
        if self.blocked {
            text.push_str("  (blocked by Foxium)");
        }
        if let Some(response) = &self.response {
            let state = response.state();
            if !state.is_empty() {
                text.push_str(&format!("  {state}"));
            }
        }
        text
    }

    /// The details of this request, for the pane under the list. Values the
    /// engine does not send are named as not available, never as zero.
    pub fn details(&self) -> String {
        let mut text = String::new();
        text.push_str(&format!("{} {}\n", self.method, self.url));
        text.push_str(&format!("kind           {}\n", self.kind()));
        text.push_str(&format!(
            "main frame     {}\n",
            if self.main_frame { "yes" } else { "no" }
        ));
        text.push_str(&format!(
            "redirect       {}\n",
            if self.redirect { "yes" } else { "no" }
        ));
        if self.referrer.is_empty() {
            text.push_str("referrer       (none sent)\n");
        } else {
            text.push_str(&format!("referrer       {}\n", self.referrer));
        }
        if self.blocked {
            text.push_str("blocked        yes, by a Foxium block rule\n");
        }
        text.push_str("\nrequest headers (from the page)\n");
        if self.headers.is_empty() {
            text.push_str("  (none)\n");
        }
        for (name, value) in &self.headers {
            let shown = if is_sensitive(name) {
                "(hidden: sensitive)".to_string()
            } else {
                value.clone()
            };
            text.push_str(&format!("  {name}: {shown}\n"));
        }
        text.push_str("\nresponse\n");
        let Some(response) = &self.response else {
            text.push_str("  status         not available\n");
            text.push_str("                 no response yet: the load is running,\n");
            text.push_str("                 or it was blocked before the network\n");
            text.push_str("  headers        (none)\n");
            text.push_str("  body           not observed: Foxium reads no body\n");
            text.push_str("  elapsed        not available\n");
            return text;
        };
        text.push_str(&format!("  status         {}\n", response.state()));
        if let Some(status) = response.status {
            text.push_str(&format!(
                "  code           {status}{}\n",
                if response.finished { "" } else { " (headers only)" }
            ));
        }
        if response.from_cache {
            text.push_str("  cache          answered from the cache\n");
        }
        if !response.url_list.is_empty() {
            text.push_str(&format!("  final url      {}\n", self.url));
            text.push_str("  redirects      ");
            text.push_str(&format!("{}\n", response.url_list.len().saturating_sub(1)));
            for step in &response.url_list {
                text.push_str(&format!("    {step}\n"));
            }
        }
        if response.at >= self.at {
            text.push_str(&format!(
                "  elapsed        {} ms\n",
                response.at.saturating_sub(self.at)
            ));
        }
        text.push_str("  body           not observed: Foxium reads no body\n");
        text.push_str("\nresponse headers (browser-internal)\n");
        if response.headers.is_empty() {
            text.push_str("  (none)\n");
        }
        for (name, value) in &response.headers {
            let shown = if is_sensitive(name) {
                "(hidden: sensitive)".to_string()
            } else {
                value.clone()
            };
            text.push_str(&format!("  {name}: {shown}\n"));
        }
        text
    }
}

/// True when a header name carries a secret, so the details pane hides it.
///
/// The value never leaves the panel: it is not logged, not written and not
/// sent anywhere. A cookie or an authorization token is masked because a
/// screenshot of the panel must not give it away.
pub fn is_sensitive(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cookie"
            | "set-cookie"
            | "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "x-auth-token"
    )
}

/// True when `row` passes the Network filters. `needle` is lowercase; `kind`
/// is a resource kind or `"all"`; `failed` keeps only blocked loads.
pub fn request_passes(row: &RequestRow, needle: &str, kind: &str, failed: bool) -> bool {
    if failed && !row.blocked {
        return false;
    }
    if kind != "all" && row.kind() != kind {
        return false;
    }
    needle.is_empty() || row.url.to_lowercase().contains(needle)
}

/// What the panel's controls ask the window to do.
pub struct PageToolsActions {
    /// Read the element tree of the page again.
    pub dom: Rc<dyn Fn()>,
    /// Read the styles of node number `i` of the last tree.
    pub styles: Rc<dyn Fn(usize)>,
    /// Change the page: an attribute, a child, or the HTML of one element.
    pub edit: Rc<dyn Fn(NodeEdit)>,
    /// Change one CSS rule or declaration of the page.
    pub css_edit: Rc<dyn Fn(CssEdit)>,
    /// Read the styles of the selected element again.
    pub restyle: Rc<dyn Fn(usize)>,
    /// The address patterns the engine blocks.
    pub block: Rc<dyn Fn(Vec<String>)>,
    /// Read the storage of the page (localStorage, sessionStorage, cookies).
    pub storage: Rc<dyn Fn()>,
    /// Run one line of JavaScript in the page.
    pub run: Rc<dyn Fn(String)>,
    /// List the page's scripts and style sheets in the console.
    pub scripts: Rc<dyn Fn()>,
    /// Drop the console lines of the active tab.
    pub clear: Rc<dyn Fn()>,
    /// Hide the panel.
    pub close: Rc<dyn Fn()>,
    /// A click or a focus inside the panel takes the keyboard back from the
    /// page, or the typed line would go to the page instead of the field.
    pub took_focus: Rc<dyn Fn()>,
}

/// The Developer tools panel, docked under the page.
///
/// Two tabs, as Chrome has them: **Elements** is a tree of the page's elements
/// with the styles of the selected one, and **Console** is every message the
/// page wrote, plus a field that runs one line of JavaScript. It lives inside
/// the browser window, so it can never open off the screen.
pub struct PageTools {
    pub root: gtk4::Box,
    notebook: gtk4::Notebook,
    // Console
    buffer: gtk4::TextBuffer,
    view: gtk4::TextView,
    /// Marks the last row, so a new line scrolls into view.
    tail: gtk4::TextMark,
    entry: gtk4::Entry,
    /// Which kinds of line the console shows: 0 all, 1 errors, 2 warnings,
    /// 3 logs and info. Chrome has the same filter.
    filter: Rc<Cell<u8>>,
    // Elements
    tree: gtk4::TreeStore,
    tree_view: gtk4::TreeView,
    search: gtk4::SearchEntry,
    /// The last tree the page sent, so the search can rebuild it.
    dom: Rc<RefCell<String>>,
    styles: gtk4::TextBuffer,
    details: gtk4::Label,
    /// The attributes of the selected element: one row of two entries each.
    attrs: Rc<RefCell<Vec<AttrRow>>>,
    attrs_list: gtk4::ListBox,
    make_attr: Rc<dyn Fn() -> AttrRow>,
    /// The box model of the selected element.
    box_model: gtk4::DrawingArea,
    box_data: Rc<RefCell<BoxModel>>,
    /// The node number the last styles answer describes.
    selected: Rc<Cell<usize>>,
    /// The label of the selected element, so a new tree can put the selection
    /// back on the same element after an edit.
    selected_label: Rc<RefCell<String>>,
    /// Reads the styles of one node again: the selection came back after an
    /// edit, and the element it points at may have changed.
    restyle: Rc<dyn Fn(usize)>,
    /// True while the selection is being put back, so the refill does not fire
    /// a chain of style requests.
    restoring: Rc<Cell<bool>>,
    /// True while `selected` points at a real element.
    has_selection: Rc<Cell<bool>>,
    /// The HTML of the selected element, which "Edit HTML" opens with.
    last_html: Rc<RefCell<String>>,
    /// The console line of the Elements view (a refused edit, for example).
    notice: Rc<RefCell<String>>,
    // Elements: CSS rules and their declarations
    /// The rules of the selected element, as the page sent them.
    css: Rc<RefCell<serde_json::Value>>,
    rules: gtk4::ListStore,
    rules_view: gtk4::TreeView,
    decls: Rc<RefCell<Vec<DeclRow>>>,
    decls_list: gtk4::ListBox,
    make_decl: Rc<dyn Fn(&str) -> DeclRow>,
    /// The line under the declaration list: what the page answered when it
    /// refused a declaration.
    decls_notice: gtk4::Label,
    /// The rule on show, by its stable key: `inline` for the element's own
    /// style attribute, `sheet|path` for a style sheet rule. A row number is
    /// not an identity, so an edit is never aimed with one.
    selected_rule: Rc<RefCell<Option<String>>>,
    /// The declaration the developer picked, by name, so a refresh of the
    /// styles keeps it picked.
    selected_decl: Rc<RefCell<Option<String>>>,
    /// The property and value fields of "Add declaration".
    decl_name: gtk4::Entry,
    decl_value: gtk4::Entry,
    /// The selector field of "Change selector".
    selector_entry: gtk4::Entry,
    /// The class field of "Toggle class".
    class_entry: gtk4::Entry,
    /// The URL field of "Block".
    block_entry: gtk4::Entry,
    /// The Network view: one row per request, then that request's details.
    network: gtk4::ListStore,
    network_view: gtk4::TreeView,
    network_details: gtk4::TextBuffer,
    /// The requests of each tab, filtered for the view.
    requests: Rc<RefCell<HashMap<u64, Vec<RequestRow>>>>,
    network_filter: gtk4::Entry,
    network_kind: Rc<Cell<u8>>,
    network_failed: Rc<Cell<bool>>,
    network_keep: Rc<Cell<bool>>,
    /// The rows the list shows, in list order, so a click finds its request.
    shown: Rc<RefCell<Vec<RequestRow>>>,
    /// The block patterns in force, lowercase substrings.
    blocks: Rc<RefCell<Vec<String>>>,
    block_label: gtk4::Label,
    // Application
    storage: gtk4::TextBuffer,
    /// The tab the console and the tree show.
    tab: Rc<Cell<u64>>,
    log: Rc<RefCell<LogBook>>,
}

impl PageTools {
    pub fn new(actions: PageToolsActions) -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.add_css_class("page-tools");

        // Shared with the panels below: the last tree, the line filter, the
        // lines themselves, and the tab on show. Each panel rebuilds from
        // these when its control changes.
        let dom = Rc::new(RefCell::new(String::new()));
        let choice = Rc::new(Cell::new(0u8));
        let book = Rc::new(RefCell::new(LogBook::default()));
        let tab = Rc::new(Cell::new(u64::MAX));
        // The element the side pane describes: its number in the tree, whether
        // there is one at all, and its last HTML (the dialog opens with it).
        let selected = Rc::new(Cell::new(usize::MAX));
        let has_selection = Rc::new(Cell::new(false));
        let selected_label = Rc::new(RefCell::new(String::new()));
        let restoring = Rc::new(Cell::new(false));
        let last_html = Rc::new(RefCell::new(String::new()));
        let notice = Rc::new(RefCell::new(String::new()));

        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        header.add_css_class("page-tools-header");
        let title = gtk4::Label::new(Some("Developer tools"));
        title.add_css_class("page-tools-title");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        header.append(&title);

        let read = gtk4::Button::with_label("Read page");
        read.add_css_class("page-tools-button");
        read.set_tooltip_text(Some("Read the element tree of this page again"));
        let close = gtk4::Button::with_label("×");
        close.add_css_class("page-tools-button");
        close.set_tooltip_text(Some("Hide the developer tools (F12)"));
        {
            let action = actions.dom.clone();
            read.connect_clicked(move |_| action());
        }
        {
            let action = actions.close.clone();
            close.connect_clicked(move |_| action());
        }
        header.append(&read);
        header.append(&close);
        root.append(&header);

        // ---------------------------------------------------------- Elements
        let tree = gtk4::TreeStore::new(&[gtk4::glib::Type::STRING, gtk4::glib::Type::STRING]);
        let tree_view = gtk4::TreeView::with_model(&tree);
        tree_view.add_css_class("devtools-tree");
        tree_view.set_headers_visible(false);
        tree_view.set_enable_tree_lines(true);
        tree_view.set_show_expanders(true);
        tree_view.set_level_indentation(14);
        let cell = gtk4::CellRendererText::new();
        let column = gtk4::TreeViewColumn::new();
        column.pack_start(&cell, true);
        column.add_attribute(&cell, "text", 0);
        tree_view.append_column(&column);

        tree_view.set_vexpand(true);
        let tree_scroller = gtk4::ScrolledWindow::new();
        tree_scroller.add_css_class("devtools-tree-frame");
        tree_scroller.set_child(Some(&tree_view));
        tree_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        tree_scroller.set_hexpand(true);
        tree_scroller.set_vexpand(true);

        let details = gtk4::Label::new(Some("Select an element to see its styles."));
        details.add_css_class("devtools-details");
        details.set_xalign(0.0);
        details.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        details.set_selectable(true);

        // Chrome's Ctrl+F: type part of a tag, an id, a class or the text of a
        // node, and the tree keeps only the rows that match, with their
        // parents. Enter or the arrows step from one match to the next.
        let search = gtk4::SearchEntry::new();
        search.add_css_class("devtools-search");
        search.set_placeholder_text(Some("Find an element or text (tag, id, class, text)…"));
        search.set_hexpand(true);
        let previous_match = gtk4::Button::with_label("↑");
        previous_match.add_css_class("devtools-small-button");
        previous_match.set_tooltip_text(Some("Select the previous match (Enter goes forward)"));
        let next_match = gtk4::Button::with_label("↓");
        next_match.add_css_class("devtools-small-button");
        next_match.set_tooltip_text(Some("Select the next match (Enter does the same)"));
        {
            let tree = tree.clone();
            let tree_view = tree_view.clone();
            let dom = dom.clone();
            let details = details.clone();
            search.connect_search_changed(move |entry| {
                let needle = entry.text().to_lowercase();
                refill_tree(&tree, &dom.borrow(), &needle);
                tree_view.expand_all();
                if needle.is_empty() {
                    details.set_text("");
                } else {
                    let total = count_nodes(&dom.borrow());
                    details.set_text(&format!(
                        "{} of {total} element(s) match \"{needle}\"",
                        count_rows(&tree)
                    ));
                }
            });
        }
        {
            let tree_view = tree_view.clone();
            search.connect_activate(move |_| step_selection(&tree_view, true));
        }
        {
            let tree_view = tree_view.clone();
            next_match.connect_clicked(move |_| step_selection(&tree_view, true));
        }
        {
            let tree_view = tree_view.clone();
            previous_match.connect_clicked(move |_| step_selection(&tree_view, false));
        }
        let search_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        search_row.append(&search);
        search_row.append(&previous_match);
        search_row.append(&next_match);
        let tree_box = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        tree_box.append(&search_row);
        tree_box.append(&tree_scroller);
        tree_box.set_hexpand(true);

        // The attributes of the selected element: one row of two entries per
        // attribute, always editable. There is no cell editor, so GTK has no
        // editable to tear down while it walks the cell area; that teardown is
        // what logged `gtk_css_node_insert_after`. Enter and a click on another
        // widget commit, Escape puts the page's value back, and an empty value
        // removes the attribute, as Chrome does.
        let attrs: Rc<RefCell<Vec<AttrRow>>> = Rc::new(RefCell::new(Vec::new()));
        let attrs_list = gtk4::ListBox::new();
        attrs_list.add_css_class("devtools-attrs");
        attrs_list.set_selection_mode(gtk4::SelectionMode::Single);
        let make_attr: Rc<dyn Fn() -> AttrRow> = {
            let selected = selected.clone();
            let has_selection = has_selection.clone();
            let edit = actions.edit.clone();
            let list = attrs_list.clone();
            Rc::new(move || attr_row(&list, &selected, &has_selection, &edit))
        };
        let attrs_scroller = gtk4::ScrolledWindow::new();
        attrs_scroller.set_child(Some(&attrs_list));
        attrs_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        attrs_scroller.set_height_request(110);

        // Add and remove an attribute, and the node edits Chrome offers.
        let attr_index = selected.clone();
        let attr_ready = has_selection.clone();
        let add_attr = gtk4::Button::with_label("Add attribute");
        add_attr.add_css_class("devtools-small-button");
        add_attr.set_tooltip_text(Some("Add an empty attribute, then edit it"));
        {
            let ready = attr_ready.clone();
            let edit = actions.edit.clone();
            let index = attr_index.clone();
            let keep = attrs.clone();
            add_attr.connect_clicked(move |_| {
                if !ready.get() {
                    return;
                }
                // A name the page has not used yet, so it is easy to replace.
                let name = format!("data-foxium-{}", keep.borrow().len() + 1);
                edit(NodeEdit::SetAttr {
                    index: index.get(),
                    name,
                    value: String::new(),
                });
            });
        }
        let remove_attr = gtk4::Button::with_label("Remove attribute");
        remove_attr.add_css_class("devtools-small-button");
        remove_attr.set_tooltip_text(Some("Remove the attribute selected above"));
        {
            let view = attrs_list.clone();
            let rows = attrs.clone();
            let ready = has_selection.clone();
            let index = selected.clone();
            let edit = actions.edit.clone();
            remove_attr.connect_clicked(move |_| {
                if !ready.get() {
                    return;
                }
                // The row the developer last put the cursor in.
                let Some(row) = view.selected_row() else {
                    return;
                };
                let rows = rows.borrow();
                let Some(row) = rows.iter().find(|candidate| candidate.row == row) else {
                    return;
                };
                let name = row.page.borrow().0.clone();
                if name.is_empty() {
                    return;
                }
                edit(NodeEdit::RemoveAttr {
                    index: index.get(),
                    name,
                });
            });
        }
        let delete_node = gtk4::Button::with_label("Delete element");
        delete_node.add_css_class("devtools-small-button");
        delete_node.set_tooltip_text(Some("Remove the selected element from the page"));
        {
            let ready = has_selection.clone();
            let index = selected.clone();
            let edit = actions.edit.clone();
            delete_node.connect_clicked(move |_| {
                if ready.get() {
                    edit(NodeEdit::Remove { index: index.get() });
                }
            });
        }
        let add_node = gtk4::Button::with_label("Add child");
        add_node.add_css_class("devtools-small-button");
        add_node.set_tooltip_text(Some("Add an empty <div> inside the selected element"));
        {
            let ready = has_selection.clone();
            let index = selected.clone();
            let edit = actions.edit.clone();
            add_node.connect_clicked(move |_| {
                if ready.get() {
                    edit(NodeEdit::AddChild {
                        index: index.get(),
                        tag: "div".to_string(),
                    });
                }
            });
        }
        let edit_html = gtk4::Button::with_label("Edit HTML");
        edit_html.add_css_class("devtools-small-button");
        edit_html.set_tooltip_text(Some("Edit the HTML of the selected element"));
        {
            let root_window = root.clone();
            let ready = has_selection.clone();
            let index = selected.clone();
            let edit = actions.edit.clone();
            let html_slot = last_html.clone();
            edit_html.connect_clicked(move |_| {
                if !ready.get() {
                    return;
                }
                let start = html_slot.borrow().clone();
                if start.is_empty() {
                    return;
                }
                let apply = edit.clone();
                let index = index.get();
                open_html_dialog(&root_window, &start, move |html| {
                    apply(NodeEdit::ReplaceHtml { index, html });
                });
            });
        }
        let attr_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        attr_row.add_css_class("devtools-attr-row");
        attr_row.append(&add_attr);
        attr_row.append(&remove_attr);
        attr_row.append(&delete_node);
        attr_row.append(&add_node);
        attr_row.append(&edit_html);

        // The rules that match the selected element. A rule from a style sheet
        // is editable in place: the change goes to that rule in the page, not
        // to a copy.
        let css: Rc<RefCell<serde_json::Value>> = Rc::new(RefCell::new(serde_json::Value::Null));
        let rules = gtk4::ListStore::new(&[gtk4::glib::Type::STRING, gtk4::glib::Type::STRING, gtk4::glib::Type::STRING]);
        let rules_view = gtk4::TreeView::with_model(&rules);
        rules_view.add_css_class("devtools-rules");
        rules_view.set_headers_visible(true);
        for (title, column_index) in [("selector", 0u32), ("source", 1u32)] {
            let cell = gtk4::CellRendererText::new();
            let column = gtk4::TreeViewColumn::with_attributes(
                title,
                &cell,
                &[("text", column_index as i32)],
            );
            column.set_expand(column_index == 0);
            rules_view.append_column(&column);
        }
        let rules_scroller = gtk4::ScrolledWindow::new();
        rules_scroller.set_child(Some(&rules_view));
        rules_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        rules_scroller.set_height_request(64);

        // The declarations of the rule on show: a `GtkListBox` whose rows hold
        // a property field and a value field that are always there. No cell
        // editor is used, so GTK has no editable to tear down while it walks the
        // cell area, which is what logged `gtk_css_node_insert_after`.
        let decls: Rc<RefCell<Vec<DeclRow>>> = Rc::new(RefCell::new(Vec::new()));
        let decls_list = gtk4::ListBox::new();
        decls_list.add_css_class("devtools-decls");
        decls_list.set_selection_mode(gtk4::SelectionMode::Single);
        // The picked rule and declaration are kept by name, never by row
        // number: the rows are rebuilt after every change, and a row number
        // would then name another rule.
        let selected_rule: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let selected_decl: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let make_decl: Rc<dyn Fn(&str) -> DeclRow> = {
            let css = css.clone();
            let decl = selected_decl.clone();
            let edit = actions.css_edit.clone();
            let list = decls_list.clone();
            Rc::new(move |key: &str| decl_row(&list, key, &css, &decl, &edit))
        };
        // The declaration the developer picks is kept by name, so the refresh
        // after a change can put the selection back on it.
        {
            let rows = decls.clone();
            let decl = selected_decl.clone();
            decls_list.connect_row_selected(move |_, row| {
                let Some(row) = row else {
                    return;
                };
                let rows = rows.borrow();
                let Some(index) = rows.iter().position(|candidate| candidate.row == *row) else {
                    return;
                };
                let name = rows[index].page.borrow().0.clone();
                if !name.is_empty() {
                    *decl.borrow_mut() = Some(name);
                }
            });
        }
        let decls_scroller = gtk4::ScrolledWindow::new();
        decls_scroller.set_child(Some(&decls_list));
        decls_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        decls_scroller.set_height_request(84);
        // The line under the list: the reason the page gave when it refused a
        // declaration, so an invalid value is never silent.
        let decls_notice = gtk4::Label::new(None);
        decls_notice.add_css_class("devtools-notice");
        decls_notice.set_xalign(0.0);
        decls_notice.set_wrap(true);
        decls_notice.set_selectable(true);

        let decl_name = gtk4::Entry::new();
        decl_name.set_placeholder_text(Some("property"));
        decl_name.set_width_chars(10);
        let decl_value = gtk4::Entry::new();
        decl_value.set_placeholder_text(Some("value"));
        decl_value.set_hexpand(true);
        let add_decl = gtk4::Button::with_label("Add declaration");
        add_decl.add_css_class("devtools-small-button");
        {
            let css = css.clone();
            let rule = selected_rule.clone();
            let name = decl_name.clone();
            let value = decl_value.clone();
            let decl = selected_decl.clone();
            let edit = actions.css_edit.clone();
            add_decl.connect_clicked(move |_| {
                let name = name.text().trim().to_string();
                let value = value.text().to_string();
                if name.is_empty() {
                    return;
                }
                let Some((sheet, path)) = css_target(&css, &rule) else {
                    return;
                };
                *decl.borrow_mut() = Some(name.clone());
                edit(CssEdit::SetDeclaration {
                    sheet,
                    path,
                    name,
                    value,
                });
            });
        }
        let remove_decl = gtk4::Button::with_label("Remove");
        remove_decl.add_css_class("devtools-small-button");
        {
            let decl = selected_decl.clone();
            let css = css.clone();
            let rule = selected_rule.clone();
            let edit = actions.css_edit.clone();
            remove_decl.connect_clicked(move |_| {
                let Some(name) = decl.borrow().clone() else {
                    return;
                };
                let Some((sheet, path)) = css_target(&css, &rule) else {
                    return;
                };
                *decl.borrow_mut() = None;
                edit(CssEdit::RemoveDeclaration { sheet, path, name });
            });
        }
        let disable_decl = gtk4::Button::with_label("Disable / enable");
        disable_decl.add_css_class("devtools-small-button");
        disable_decl.set_tooltip_text(Some(
            "Turn this declaration off and keep it, then turn it on again",
        ));
        {
            let decl = selected_decl.clone();
            let rows = decls.clone();
            let css = css.clone();
            let rule = selected_rule.clone();
            let edit = actions.css_edit.clone();
            disable_decl.connect_clicked(move |_| {
                let Some(name) = decl.borrow().clone() else {
                    return;
                };
                // The state the row shows is the state the page has.
                let rows = rows.borrow();
                let Some(row) = rows.iter().find(|row| row.page.borrow().0 == name) else {
                    return;
                };
                let enable = !row.state.is_active();
                let Some((sheet, path)) = css_target(&css, &rule) else {
                    return;
                };
                edit(CssEdit::SetEnabled {
                    sheet,
                    path,
                    name,
                    enabled: enable,
                });
            });
        }
        let selector_entry = gtk4::Entry::new();
        selector_entry.set_placeholder_text(Some("selector"));
        selector_entry.set_hexpand(true);
        let set_selector = gtk4::Button::with_label("Change selector");
        set_selector.add_css_class("devtools-small-button");
        {
            let css = css.clone();
            let rule = selected_rule.clone();
            let entry = selector_entry.clone();
            let edit = actions.css_edit.clone();
            set_selector.connect_clicked(move |_| {
                let text = entry.text().trim().to_string();
                if text.is_empty() {
                    return;
                }
                let Some((sheet, path)) = css_target(&css, &rule) else {
                    return;
                };
                let Some(sheet) = sheet else {
                    // The element's own style has no selector.
                    return;
                };
                edit(CssEdit::SetSelector {
                    sheet,
                    path,
                    selector: text,
                });
            });
        }
        let class_entry = gtk4::Entry::new();
        class_entry.set_placeholder_text(Some("class"));
        class_entry.set_width_chars(12);
        let toggle_class = gtk4::Button::with_label("Toggle class");
        toggle_class.add_css_class("devtools-small-button");
        {
            let entry = class_entry.clone();
            let selected = selected.clone();
            let ready = has_selection.clone();
            let edit = actions.css_edit.clone();
            toggle_class.connect_clicked(move |_| {
                let name = entry.text().trim().to_string();
                if name.is_empty() || !ready.get() {
                    return;
                }
                edit(CssEdit::ToggleClass {
                    index: selected.get(),
                    name,
                });
            });
        }
        let rule_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        rule_row.add_css_class("devtools-attr-row");
        rule_row.append(&decl_name);
        rule_row.append(&decl_value);
        rule_row.append(&add_decl);
        rule_row.append(&remove_decl);
        rule_row.append(&disable_decl);
        let rule_row2 = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        rule_row2.add_css_class("devtools-attr-row");
        rule_row2.append(&selector_entry);
        rule_row2.append(&set_selector);
        rule_row2.append(&class_entry);
        rule_row2.append(&toggle_class);

        // A click on a rule fills the declaration list and the selector field.
        // The picked rule is kept by its key, its sheet and path, so a rebuild
        // of the list can put the same rule on show again and can never aim an
        // edit at a rule that merely sits in the same row.
        {
            let css = css.clone();
            let decls = decls.clone();
            let rules = rules.clone();
            let selected_rule = selected_rule.clone();
            let selected_decl = selected_decl.clone();
            let entry = selector_entry.clone();
            let decls_list = decls_list.clone();
            let decls = decls.clone();
            let make_decl = make_decl.clone();
            rules_view.selection().connect_changed(move |selection| {
                let Some((_, iter)) = selection.selected() else {
                    return;
                };
                let key = rules
                    .get_value(&iter, 2)
                    .get::<String>()
                    .unwrap_or_default();
                if key.is_empty() {
                    return;
                }
                let value = css.borrow();
                let Some(index) = rule_index_of(&value, &key) else {
                    return;
                };
                *selected_rule.borrow_mut() = Some(key);
                let wanted = selected_decl.borrow().clone();
                let row = fill_declarations(
                    &value,
                    index,
                    &decls_list,
                    &decls,
                    make_decl.as_ref(),
                    wanted.as_deref(),
                );
                let selector = value
                    .get("rules")
                    .and_then(|rules| rules.get(index))
                    .and_then(|rule| rule.get("selector"))
                    .and_then(|selector| selector.as_str())
                    .unwrap_or("")
                    .to_string();
                drop(value);
                if let Some(row) = row {
                    let rows = decls.borrow();
                    decls_list.select_row(rows.get(row).map(|row| &row.row));
                }
                entry.set_text(&selector);
            });
        }

        // The box model, drawn as Chrome draws it: margin, border, padding and
        // the content box, each with its size.
        let box_data = Rc::new(RefCell::new(BoxModel::default()));
        let box_model = gtk4::DrawingArea::new();
        box_model.add_css_class("devtools-box");
        box_model.set_content_height(150);
        {
            let model = box_data.clone();
            box_model.set_draw_func(move |_, cr, width, height| {
                draw_box_model(cr, width, height, &model.borrow());
            });
        }

        let styles_view = gtk4::TextView::new();
        styles_view.add_css_class("devtools-styles");
        styles_view.set_editable(false);
        styles_view.set_cursor_visible(false);
        styles_view.set_monospace(true);
        styles_view.set_wrap_mode(gtk4::WrapMode::WordChar);
        styles_view.set_top_margin(4);
        styles_view.set_left_margin(6);
        let styles = styles_view.buffer();
        let styles_scroller = gtk4::ScrolledWindow::new();
        styles_scroller.set_child(Some(&styles_view));
        styles_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        styles_scroller.set_vexpand(true);

        styles_scroller.set_height_request(110);
        styles_scroller.set_vexpand(false);

        let side = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        side.add_css_class("devtools-side");
        side.append(&details);
        side.append(&attrs_scroller);
        side.append(&attr_row);
        side.append(&rules_scroller);
        side.append(&decls_scroller);
        side.append(&decls_notice);
        side.append(&rule_row);
        side.append(&rule_row2);
        side.append(&box_model);
        side.append(&styles_scroller);
        side.set_width_request(360);
        let side_scroller = gtk4::ScrolledWindow::new();
        side_scroller.set_child(Some(&side));
        side_scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        side_scroller.set_vexpand(true);
        side_scroller.set_min_content_height(120);

        let split = gtk4::Paned::new(gtk4::Orientation::Horizontal);
        split.set_start_child(Some(&tree_box));
        split.set_end_child(Some(&side_scroller));
        split.set_position(520);
        split.set_resize_start_child(true);
        split.set_resize_end_child(false);
        split.set_vexpand(true);
        let elements_page = split;

        // ----------------------------------------------------------- Console
        let view = gtk4::TextView::new();
        view.add_css_class("page-tools-text");
        view.set_editable(false);
        view.set_cursor_visible(false);
        view.set_monospace(true);
        view.set_wrap_mode(gtk4::WrapMode::Char);
        view.set_top_margin(4);
        view.set_bottom_margin(4);
        let buffer = view.buffer();
        let tail = buffer.create_mark(Some("page-tools-tail"), &buffer.end_iter(), false);
        let scroller = gtk4::ScrolledWindow::new();
        scroller.add_css_class("page-tools-scroll");
        scroller.set_child(Some(&view));
        scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        scroller.set_vexpand(true);

        let entry = gtk4::Entry::new();
        entry.set_placeholder_text(Some("Run JavaScript in this page…"));
        entry.set_hexpand(true);
        let run = gtk4::Button::with_label("Run");
        run.add_css_class("devtools-run-button");
        let scripts = gtk4::Button::with_label("Scripts");
        scripts.add_css_class("devtools-small-button");
        scripts.set_tooltip_text(Some("List the scripts and style sheets of this page"));
        let clear = gtk4::Button::with_label("Clear");
        clear.add_css_class("devtools-small-button");
        clear.set_tooltip_text(Some("Remove the lines of this page"));
        // Chrome's console filter: every line, or only one kind. A button that
        // cycles keeps the control inside the panel; a dropdown opens a popup
        // over the page, where a press never arrives.
        let filter = gtk4::Button::with_label(FILTER_NAMES[0]);
        filter.add_css_class("devtools-small-button");
        filter.set_tooltip_text(Some("Show all lines, only errors, only warnings, or logs"));
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        row.add_css_class("devtools-run");
        row.append(&entry);
        row.append(&run);
        row.append(&scripts);
        row.append(&clear);
        row.append(&filter);
        {
            let buffer = buffer.clone();
            let tail = tail.clone();
            let view = view.clone();
            let book = book.clone();
            let choice = choice.clone();
            let tab = tab.clone();
            filter.connect_clicked(move |button| {
                let next = (choice.get() + 1) % FILTER_NAMES.len() as u8;
                choice.set(next);
                button.set_label(FILTER_NAMES[next as usize]);
                refill_console(&buffer, &tail, &view, &book.borrow(), tab.get(), next);
            });
        }
        {
            let field = entry.clone();
            let console = buffer.clone();
            let action = actions.run.clone();
            let submit: Rc<dyn Fn()> = Rc::new(move || {
                let code = field.text().to_string();
                if code.trim().is_empty() {
                    return;
                }
                field.set_text("");
                let line = Line::new("input", &format!("> {code}"));
                let mut end = console.end_iter();
                console.insert(&mut end, &format!("{}\n", line.render()));
                action(code);
            });
            let pressed = submit.clone();
            run.connect_clicked(move |_| pressed());
            entry.connect_activate(move |_| submit());
        }
        {
            let action = actions.scripts.clone();
            scripts.connect_clicked(move |_| action());
        }
        {
            let action = actions.clear.clone();
            clear.connect_clicked(move |_| action());
        }
        let console_page = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        console_page.append(&scroller);
        console_page.append(&row);

        // ------------------------------------------------------- Application
        let storage_view = gtk4::TextView::new();
        storage_view.add_css_class("devtools-styles");
        storage_view.set_editable(false);
        storage_view.set_cursor_visible(false);
        storage_view.set_monospace(true);
        storage_view.set_wrap_mode(gtk4::WrapMode::Char);
        storage_view.set_top_margin(4);
        storage_view.set_left_margin(6);
        let storage = storage_view.buffer();
        let storage_scroller = gtk4::ScrolledWindow::new();
        storage_scroller.set_child(Some(&storage_view));
        storage_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        storage_scroller.set_vexpand(true);
        let storage_read = gtk4::Button::with_label("Read storage");
        storage_read.add_css_class("devtools-small-button");
        storage_read.set_tooltip_text(Some("Read localStorage, sessionStorage and cookies"));
        let storage_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        storage_row.add_css_class("devtools-run");
        let storage_hint = gtk4::Label::new(Some("storage of this page"));
        storage_hint.add_css_class("devtools-details");
        storage_hint.set_hexpand(true);
        storage_hint.set_xalign(0.0);
        storage_row.append(&storage_hint);
        storage_row.append(&storage_read);
        let storage_page = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        storage_page.append(&storage_scroller);
        storage_page.append(&storage_row);
        {
            let action = actions.storage.clone();
            storage_read.connect_clicked(move |_| action());
        }

        // ----------------------------------------------------------- Network
        // Every web request the page starts, as the engine sees it before the
        // network does. Servo 0.8 reports a load when it starts and not when
        // it ends: this view shows the start, the headers the page sent and
        // the facts around them, and names the rest as not available.
        let network = gtk4::ListStore::new(&[
            gtk4::glib::Type::STRING,
            gtk4::glib::Type::STRING,
            gtk4::glib::Type::STRING,
            gtk4::glib::Type::STRING,
            gtk4::glib::Type::STRING,
            gtk4::glib::Type::STRING,
        ]);
        let network_view = gtk4::TreeView::with_model(&network);
        network_view.add_css_class("devtools-network");
        network_view.set_headers_visible(true);
        for (title, column_index, expand) in [
            ("method", 0u32, false),
            ("address", 1, true),
            ("kind", 2, false),
            ("start", 3, false),
            ("state", 4, false),
        ] {
            let cell = gtk4::CellRendererText::new();
            let column = gtk4::TreeViewColumn::with_attributes(
                title,
                &cell,
                &[("text", column_index as i32)],
            );
            column.set_expand(expand);
            network_view.append_column(&column);
        }
        let network_scroller = gtk4::ScrolledWindow::new();
        network_scroller.set_child(Some(&network_view));
        network_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        network_scroller.set_vexpand(true);

        let network_details_view = gtk4::TextView::new();
        network_details_view.add_css_class("devtools-styles");
        network_details_view.set_editable(false);
        network_details_view.set_cursor_visible(false);
        network_details_view.set_monospace(true);
        network_details_view.set_wrap_mode(gtk4::WrapMode::WordChar);
        network_details_view.set_top_margin(4);
        network_details_view.set_left_margin(6);
        let network_details = network_details_view.buffer();
        let details_scroller = gtk4::ScrolledWindow::new();
        details_scroller.set_child(Some(&network_details_view));
        details_scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
        details_scroller.set_height_request(170);
        network_details.set_text(
            "Select a request to see its headers and what the engine can tell about it.",
        );

        let network_filter = gtk4::Entry::new();
        network_filter.set_placeholder_text(Some("Filter by address"));
        network_filter.set_hexpand(true);
        let network_kind = Rc::new(Cell::new(0u8));
        let kind_button = gtk4::Button::with_label("kind: all");
        kind_button.add_css_class("devtools-small-button");
        let network_failed = Rc::new(Cell::new(false));
        let failed_button = gtk4::ToggleButton::with_label("blocked only");
        failed_button.add_css_class("devtools-small-button");
        let network_keep = Rc::new(Cell::new(false));
        let keep_button = gtk4::ToggleButton::with_label("keep log");
        keep_button.add_css_class("devtools-small-button");
        keep_button.set_tooltip_text(Some("Keep the requests of this tab across a navigation"));
        let clear_button = gtk4::Button::with_label("Clear");
        clear_button.add_css_class("devtools-small-button");
        let filter_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        filter_row.add_css_class("devtools-attr-row");
        filter_row.append(&network_filter);
        filter_row.append(&kind_button);
        filter_row.append(&failed_button);
        filter_row.append(&keep_button);
        filter_row.append(&clear_button);

        let block_entry = gtk4::Entry::new();
        block_entry.set_placeholder_text(Some("Address part to block, for example /ads.js"));
        block_entry.set_hexpand(true);
        let block_button = gtk4::Button::with_label("Block");
        block_button.add_css_class("devtools-small-button");
        let clear_blocks = gtk4::Button::with_label("Unblock all");
        clear_blocks.add_css_class("devtools-small-button");
        let block_label = gtk4::Label::new(Some("no block rule"));
        block_label.add_css_class("devtools-details");
        let block_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        block_row.add_css_class("devtools-attr-row");
        block_row.append(&block_entry);
        block_row.append(&block_button);
        block_row.append(&clear_blocks);
        block_row.append(&block_label);

        let network_hint = gtk4::Label::new(Some(
            "Requests of this page, as the engine reports them. Nothing is recorded while the panel is closed.",
        ));
        network_hint.add_css_class("devtools-details");
        network_hint.set_xalign(0.0);
        network_hint.set_wrap(true);
        let network_page = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        network_page.append(&filter_row);
        network_page.append(&network_scroller);
        network_page.append(&details_scroller);
        network_page.append(&block_row);
        network_page.append(&network_hint);
        let requests: Rc<RefCell<HashMap<u64, Vec<RequestRow>>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let shown: Rc<RefCell<Vec<RequestRow>>> = Rc::new(RefCell::new(Vec::new()));
        let blocks: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        {
            let repaint = Rc::new({
                let shown = shown.clone();
                let requests = requests.clone();
                let model = network.clone();
                let filter = network_filter.clone();
                let kind = network_kind.clone();
                let failed = network_failed.clone();
                let active = Rc::clone(&tab);
                move || {
                    let tab = active.get();
                    let needle = filter.text().to_lowercase();
                    let name = NETWORK_KINDS[kind.get() as usize % NETWORK_KINDS.len()];
                    let rows = requests.borrow().get(&tab).cloned().unwrap_or_default();
                    let mut shown = shown.borrow_mut();
                    fill_network(&model, &mut shown, &rows, &needle, name, failed.get());
                }
            });

            {
                let repaint = repaint.clone();
                network_filter.connect_changed(move |_| repaint());
            }
            {
                let repaint = repaint.clone();
                let network_kind = network_kind.clone();
                kind_button.connect_clicked(move |button| {
                    let next = (network_kind.get() + 1) % NETWORK_KINDS.len() as u8;
                    network_kind.set(next);
                    button.set_label(&format!(
                        "kind: {}",
                        NETWORK_KINDS[next as usize % NETWORK_KINDS.len()]
                    ));
                    repaint();
                });
            }
            {
                let repaint = repaint.clone();
                let network_failed = network_failed.clone();
                failed_button.connect_toggled(move |button| {
                    network_failed.set(button.is_active());
                    repaint();
                });
            }
            {
                let keep = network_keep.clone();
                keep_button.connect_toggled(move |button| keep.set(button.is_active()));
            }
            {
                let repaint = repaint.clone();
                let requests = requests.clone();
                let active = Rc::clone(&tab);
                clear_button.connect_clicked(move |_| {
                    requests.borrow_mut().remove(&active.get());
                    repaint();
                });
            }
            {
                let repaint = repaint.clone();
                let blocks = blocks.clone();
                let entry = block_entry.clone();
                let label = block_label.clone();
                let action = actions.block.clone();
                block_button.connect_clicked(move |_| {
                    let pattern = entry.text().trim().to_lowercase();
                    if pattern.is_empty() {
                        return;
                    }
                    let mut list = blocks.borrow_mut();
                    if list.len() < 32 && !list.contains(&pattern) {
                        list.push(pattern);
                    }
                    label.set_text(&format!("{} block rule(s)", list.len()));
                    action(list.clone());
                    entry.set_text("");
                    repaint();
                });
            }
            {
                let repaint = repaint.clone();
                let blocks = blocks.clone();
                let label = block_label.clone();
                let action = actions.block.clone();
                clear_blocks.connect_clicked(move |_| {
                    blocks.borrow_mut().clear();
                    label.set_text("no block rule");
                    action(Vec::new());
                    repaint();
                });
            }

            // A click on a request shows its details.
            let shown_for_view = shown.clone();
            let network = network.clone();
            let buffer = network_details.clone();
            network_view.selection().connect_changed(move |selection| {
                let Some((_, iter)) = selection.selected() else {
                    return;
                };
                let index = network
                    .get_value(&iter, 5)
                    .get::<String>()
                    .ok()
                    .and_then(|text| text.parse::<usize>().ok());
                let Some(index) = index else {
                    return;
                };
                // A row can arrive while the list is rewritten (a page that
                // loads many files, such as a player fetching its engine), and
                // the selection then fires inside that borrow. Showing the
                // details can wait for the next click; a panic here would end
                // the browser.
                if let Ok(rows) = shown_for_view.try_borrow() {
                    if let Some(row) = rows.get(index) {
                        buffer.set_text(&row.details());
                    }
                }
            });
        }

        let notebook = gtk4::Notebook::new();
        notebook.add_css_class("devtools-notebook");
        notebook.set_vexpand(true);
        notebook.append_page(&elements_page, Some(&gtk4::Label::new(Some("Elements"))));
        notebook.append_page(&console_page, Some(&gtk4::Label::new(Some("Console"))));
        notebook.append_page(&network_page, Some(&gtk4::Label::new(Some("Network"))));
        notebook.append_page(&storage_page, Some(&gtk4::Label::new(Some("Application"))));
        {
            let action = actions.dom.clone();
            notebook.connect_switch_page(move |_, _, page| {
                if page == 0 {
                    action();
                }
            });
        }
        notebook.set_height_request(340);
        root.append(&notebook);

        // A click in the tree asks for that node's styles, and highlights it in
        // the page, as Chrome does.
        {
            let action = actions.styles.clone();
            let tree = tree.clone();
            let selected = selected.clone();
            let has_selection = has_selection.clone();
            let label = selected_label.clone();
            let restoring = restoring.clone();
            tree_view.selection().connect_changed(move |selection| {
                let Some((_, iter)) = selection.selected() else {
                    return;
                };
                let index = tree.get_value(&iter, 1).get::<String>().unwrap_or_default();
                if let Ok(index) = index.parse::<usize>() {
                    selected.set(index);
                    has_selection.set(true);
                    *label.borrow_mut() = tree.get_value(&iter, 0).get().unwrap_or_default();
                    if restoring.get() {
                        return;
                    }
                    action(index);
                }
            });
        }

        // A click anywhere in the panel is chrome input, not page input.
        {
            let action = actions.took_focus.clone();
            let click = gtk4::GestureClick::new();
            click.connect_pressed(move |_, _, _, _| action());
            root.add_controller(click);
        }
        {
            let action = actions.took_focus.clone();
            let focus = gtk4::EventControllerFocus::new();
            focus.connect_enter(move |_| action());
            entry.add_controller(focus);
        }

        // The panel is hidden by hiding the box itself. A Revealer still takes
        // its child's height out of the page area while it is closed, and the
        // page then never got the space back.
        root.set_visible(false);

        Self {
            root,
            notebook,
            buffer,
            view,
            tail,
            entry,
            filter: choice,
            tree,
            tree_view,
            search,
            dom,
            styles,
            details,
            attrs,
            attrs_list,
            make_attr,
            box_model,
            box_data,
            selected,
            selected_label,
            restyle: actions.styles.clone(),
            restoring,
            has_selection,
            last_html,
            notice,
            css,
            rules,
            rules_view,
            decls,
            decls_list,
            make_decl,
            decls_notice,
            selected_rule,
            selected_decl,
            decl_name,
            decl_value,
            selector_entry,
            class_entry,
            block_entry,
            network,
            network_view,
            network_details,
            requests,
            network_filter,
            network_kind,
            network_failed,
            network_keep,
            shown,
            blocks,
            block_label,
            storage,
            // No tab has this id, so the first `show_tab` always paints.
            tab,
            log: book,
        }
    }

    /// The node the Elements view has selected, or `usize::MAX` for none.
    pub fn selected_index(&self) -> usize {
        if self.has_selection.get() {
            self.selected.get()
        } else {
            usize::MAX
        }
    }

    pub fn set_open(&self, open: bool) {
        self.root.set_visible(open);
    }

    pub fn is_open(&self) -> bool {
        self.root.is_visible()
    }

    /// Read the element tree the page answered with. Chrome shows it as a
    /// tree; `i` in the JSON is the node number the styles request uses.
    pub fn set_dom(&self, json: &str) {
        *self.dom.borrow_mut() = json.to_string();
        let previous_index = self.selected.get();
        self.styles.set_text("");
        self.details.set_text("Select an element to see its styles.");
        clear_attr_rows(&self.attrs, &self.attrs_list);
        self.selected.set(usize::MAX);
        self.has_selection.set(false);
        *self.box_data.borrow_mut() = BoxModel::default();
        self.box_model.queue_draw();
        if serde_json::from_str::<serde_json::Value>(json).is_err() {
            self.tree.clear();
            self.details.set_text("The page did not answer with an element tree.");
            return;
        }
        let needle = self.search.text().to_lowercase();
        // The tree was built again, so the selection is put back on the same
        // element: an edit must not throw the user to the root of the page.
        // The label is read first: a refilled view selects its first row while
        // it is filled, and that would replace the label of the real selection.
        let wanted = self.selected_label.borrow().clone();
        self.restoring.set(true);
        refill_tree(&self.tree, json, &needle);
        self.tree_view.expand_all();
        self.tree_view.selection().unselect_all();
        let mut restored_index = usize::MAX;
        if !wanted.is_empty() {
            if let Some(iter) = find_label(&self.tree, &wanted) {
                self.tree_view.selection().select_iter(&iter);
                restored_index = self.selected.get();
            } else if previous_index != usize::MAX
                && let Some(iter) = {
                    // The edit changed what the search matches, so the element is
                    // not in the filtered view any more. The whole tree is read
                    // again, and the same node number picks the element out.
                    if find_node(&self.tree, previous_index).is_none() && !needle.is_empty() {
                        self.search.set_text("");
                        refill_tree(&self.tree, json, "");
                        self.tree_view.expand_all();
                    }
                    find_node(&self.tree, previous_index)
                }
            {
                // The label of the element changed, because an id, a class or a
                // tag was edited. The node number is the same, so the same
                // element stays selected, and its new label is what the next
                // refresh looks for.
                let label = self.tree.get_value(&iter, 0).get::<String>().unwrap_or_default();
                *self.selected_label.borrow_mut() = label;
                self.selected.set(previous_index);
                self.has_selection.set(true);
                self.tree_view.selection().select_iter(&iter);
                restored_index = previous_index;
            }
        }
        let restored = restored_index != usize::MAX;
        self.restoring.set(false);
        if restored {
            // The page changed, so the side pane reads that element again.
            (self.restyle)(restored_index);
        }
        if !restored && !wanted.is_empty() {
            // The element is gone from the page.
            self.has_selection.set(false);
            clear_attr_rows(&self.attrs, &self.attrs_list);
            *self.selected_label.borrow_mut() = String::new();
            *self.box_data.borrow_mut() = BoxModel::default();
            self.box_model.queue_draw();
        }
        let count = count_nodes(json);
        self.details.set_text(&if needle.is_empty() {
            format!("{count} element(s)")
        } else {
            format!("{count} element(s); showing those that match \"{needle}\"")
        });
    }

    /// Shows the storage the page answered with: local storage, session
    /// storage, and cookies. Chrome keeps this in its Application tab.
    pub fn set_storage(&self, json: &str) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
            self.storage.set_text("The page did not answer with its storage.");
            return;
        };
        let mut text = String::new();
        for (key, title) in [
            ("local", "localStorage"),
            ("session", "sessionStorage"),
            ("cookies", "document.cookie"),
        ] {
            text.push_str(title);
            text.push('\n');
            match value.get(key) {
                Some(serde_json::Value::Object(map)) if !map.is_empty() => {
                    let mut names: Vec<&String> = map.keys().collect();
                    names.sort();
                    for name in names {
                        text.push_str(&format!(
                            "  {name} = {}\n",
                            map[name].as_str().unwrap_or("")
                        ));
                    }
                }
                Some(serde_json::Value::String(cookies)) if !cookies.is_empty() => {
                    for part in cookies.split(';') {
                        if !part.trim().is_empty() {
                            text.push_str(&format!("  {}\n", part.trim()));
                        }
                    }
                }
                _ => text.push_str("  (empty)\n"),
            }
            text.push('\n');
        }
        self.storage.set_text(&text);
    }

    /// Shows the styles, attributes and box model of the node the page
    /// answered for.
    pub fn set_styles(&self, json: &str) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
            self.details.set_text("The page did not answer with styles.");
            return;
        };
        if value.get("missing").is_some() {
            self.details.set_text("That element is no longer in the page.");
            clear_attr_rows(&self.attrs, &self.attrs_list);
            self.has_selection.set(false);
            return;
        }
        if value.get("notElement").is_some() {
            // A text or comment node is in the tree, but it is not an element:
            // the page gives it no attributes, no box and no rules. Nothing of
            // the last element is left on show under it.
            self.details
                .set_text("This node is text or a comment, not an element: the page gives it no styles.");
            clear_attr_rows(&self.attrs, &self.attrs_list);
            self.has_selection.set(false);
            self.rules.clear();
            clear_decl_rows(&self.decls, &self.decls_list);
            *self.selected_rule.borrow_mut() = None;
            *self.selected_decl.borrow_mut() = None;
            self.selector_entry.set_text("");
            *self.box_data.borrow_mut() = BoxModel::default();
            self.box_model.queue_draw();
            return;
        }
        // The element changed: its HTML is what "Edit HTML" starts from.
        let outer = value
            .get("outer")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        *self.last_html.borrow_mut() = outer.to_string();
        let label = value
            .get("label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("element");
        self.details.set_text(label);

        // Attributes, in the order the page listed them. A field that has the
        // focus keeps what the developer is typing, so a refresh of the styles
        // does not throw typing away.
        fill_attrs(&value, &self.attrs_list, &self.attrs, self.make_attr.as_ref());

        // The box model, drawn below the attributes.
        let mut model = BoxModel::default();
        if let Some(layout) = value.get("layout") {
            model.margin = sides(layout.get("margin"));
            model.border = sides(layout.get("border"));
            model.padding = sides(layout.get("padding"));
            model.content = (
                number(layout.get("content").and_then(|value| value.get(0))),
                number(layout.get("content").and_then(|value| value.get(1))),
            );
            model.width = number(layout.get("width"));
            model.height = number(layout.get("height"));
        }
        *self.box_data.borrow_mut() = model;
        self.box_model.queue_draw();

        // The rules of the element, each one editable in place. A rule of a
        // style sheet that the page will not let a script read is shown but
        // marked as unchangeable, because Servo refuses the write there.
        *self.css.borrow_mut() = value.clone();
        // The picked rule and declaration are read before the lists are
        // rebuilt: they are kept by name, so the rebuild puts the same ones
        // back and can never show, or edit, another rule.
        let previous_rule = self.selected_rule.borrow().clone();
        let previous_decl = self.selected_decl.borrow().clone();
        self.rules.clear();
        clear_decl_rows(&self.decls, &self.decls_list);
        let mut text = String::new();
        let notice = self.notice.borrow().clone();
        self.decls_notice.set_text(&notice);
        if !notice.is_empty() {
            text.push_str(&notice);
            text.push_str("\n\n");
        }
        let rules = value
            .get("rules")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (index, rule) in rules.iter().enumerate() {
            let selector = rule
                .get("selector")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let source = rule
                .get("source")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let from = rule
                .get("from")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let editable = rule
                .get("editable")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let shown = if from.is_empty() {
                selector.to_string()
            } else {
                format!("\u{21b3} {selector}  (from {from})")
            };
            let source = if editable {
                source.to_string()
            } else {
                format!("{source} (not editable)")
            };
            // The third column holds the rule's key, not its row number: the
            // row is only a place in the list.
            let position = rule_key(&value, index).unwrap_or_default();
            self.rules.insert_with_values(None, &[(0u32, &shown), (1u32, &source), (2u32, &position)]);
        }
        // The rule the developer was working on comes back, found by its key.
        // The row is selected again, and the one handler that owns the
        // declaration list fills it, so both lists always name the same rule.
        let picked = match previous_rule.as_deref() {
            Some(key) => rule_index_of(&value, key),
            // Nothing is picked yet: show the first rule, as Chrome does.
            None if !rules.is_empty() => Some(0),
            None => None,
        };
        match picked {
            Some(index) => {
                if let Some(key) = rule_key(&value, index) {
                    *self.selected_rule.borrow_mut() = Some(key);
                }
                // The declaration the developer picked comes back too, when the
                // rule still has it.
                *self.selected_decl.borrow_mut() = previous_decl.clone();
                // The lists are filled here and not by the signal of the rule
                // list: a row that is already selected sends no signal, and
                // the declarations would then still show the old rule.
                let row = fill_declarations(
                    &value,
                    index,
                    &self.decls_list,
                    &self.decls,
                    self.make_decl.as_ref(),
                    previous_decl.as_deref(),
                );
                if let Some(row) = row {
                    let rows = self.decls.borrow();
                    self.decls_list.select_row(rows.get(row).map(|row| &row.row));
                }
                let selector = value
                    .get("rules")
                    .and_then(|rules| rules.get(index))
                    .and_then(|rule| rule.get("selector"))
                    .and_then(|selector| selector.as_str())
                    .unwrap_or("")
                    .to_string();
                self.selector_entry.set_text(&selector);
                self.rules_view
                    .selection()
                    .select_path(&gtk4::TreePath::from_indices(&[index as i32]));
            }
            None => {
                // The rule is gone from the page. Another rule is not put in
                // its place, because that would move an edit to a rule the
                // developer never picked.
                *self.selected_rule.borrow_mut() = None;
                *self.selected_decl.borrow_mut() = None;
                self.selector_entry.set_text("");
                if previous_rule.is_some() {
                    text.push_str("the rule you picked is no longer in this page\n\n");
                }
            }
        }
        if rules.is_empty() {
            text.push_str("rules: no style sheet of this page matches this element\n\n");
        }

        // What the page reports about its own style sheets: how many a script
        // may read, which custom properties the rules set, and whether the
        // engine offers its own default style sheet at all.
        let total = value
            .get("sheets")
            .and_then(|sheets| sheets.get("total"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let unreadable = value
            .get("sheets")
            .and_then(|sheets| sheets.get("unreadable"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        text.push_str(&format!(
            "style sheets: {total}, unreadable by a script: {unreadable}\n"
        ));
        if let Some(custom) = value.get("custom").and_then(serde_json::Value::as_array) {
            if !custom.is_empty() {
                text.push_str("custom properties\n");
                for item in custom {
                    let name = item
                        .get(0)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let value = item
                        .get(1)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    text.push_str(&format!("  {name}: {value};\n"));
                }
            }
        }
        text.push_str("browser default styles: the engine exposes no user-agent sheet\n\n");
        text.push_str("computed\n");
        if let Some(styles) = value.get("styles").and_then(serde_json::Value::as_object) {
            for (name, value) in styles {
                let value = value.as_str().unwrap_or("");
                if !value.is_empty() {
                    text.push_str(&format!("  {name}: {value};\n"));
                }
            }
        }
        self.styles.set_text(&text);
    }

    /// Shows one tab: 0 is Elements, 1 is Console, 2 is Network, 3 is
    /// Application.
    pub fn select_tab(&self, page: u32) {
        self.notebook.set_current_page(Some(page));
    }

    /// Puts the caret in the JavaScript field.
    pub fn focus_console(&self) {
        self.notebook.set_current_page(Some(1));
        self.entry.grab_focus();
    }

    /// Points the text view at `tab`. It repaints only when the tab changes:
    /// lines of another tab are stored and appear when that tab comes back.
    pub fn show_tab(&self, tab: u64) {
        if self.tab.get() == tab {
            return;
        }
        self.tab.set(tab);
        refill_console(
            &self.buffer,
            &self.tail,
            &self.view,
            &self.log.borrow(),
            tab,
            self.filter.get(),
        );
        // Another page has another tree, so the old one goes away at once.
        self.tree.clear();
        self.styles.set_text("");
        self.details.set_text("Select an element to see its styles.");
        clear_attr_rows(&self.attrs, &self.attrs_list);
        self.has_selection.set(false);
        self.selected.set(usize::MAX);
        self.notice.borrow_mut().clear();
        *self.box_data.borrow_mut() = BoxModel::default();
        self.box_model.queue_draw();
        self.repaint_network();
    }

    /// Keeps one message. The text view takes it only while it shows that tab.
    pub fn append(&self, tab: u64, level: &str, message: &str) {
        let line = Line::new(level, message);
        self.log.borrow_mut().push(tab, line.clone());
        if tab != self.tab.get() || !passes(level, self.filter.get()) {
            return;
        }
        let mut end = self.buffer.end_iter();
        self.buffer.insert(&mut end, &format!("{}\n", line.render()));
        self.scroll_to_end();
    }

    /// The lines kept for `tab`, for the Developer tools window.
    pub fn lines(&self, tab: u64) -> Vec<Line> {
        self.log.borrow().lines(tab).to_vec()
    }

    /// Drops every line of `tab`. A new document starts with an empty panel.
    /// The request list survives when "keep log" is on, as in other developer
    /// tools: the developer asked for the log across navigation.
    pub fn clear(&self, tab: u64) {
        self.log.borrow_mut().clear(tab);
        if !self.network_keep.get() {
            self.requests.borrow_mut().remove(&tab);
            if tab == self.tab.get() {
                self.repaint_network();
            }
        }
        if tab == self.tab.get() {
            self.buffer.set_text("");
        }
    }

    /// True when the Network list keeps its requests across a navigation.
    pub fn keep_log(&self) -> bool {
        self.network_keep.get()
    }

    /// Keeps one request of `tab` for the Network view.
    ///
    /// Servo asks about the same load more than once, so an identical row that
    /// follows another is the same request and is not listed twice.
    pub fn add_request(&self, tab: u64, row: RequestRow) {
        let mut requests = self.requests.borrow_mut();
        let list = requests.entry(tab).or_default();
        if list.last() == Some(&row) {
            return;
        }
        // G8 M7: a row with a request id is identified by that id and its hop
        // address. Two concurrent requests to the same address have different
        // ids, so the second one is kept. A redirect hop keeps the id and has
        // a new address, so it is kept too.
        if !row.request_id.is_empty() {
            if list.iter().rev().any(|existing| {
                existing.request_id == row.request_id
                    && existing.url == row.url
                    && existing.method == row.method
            }) {
                return;
            }
        } else {
            // Kept for callers without an id: an identical row within a second
            // is the same load.
            if list.iter().rev().any(|existing| {
                existing.method == row.method
                    && existing.url == row.url
                    && existing.at.abs_diff(row.at) < 1_000
            }) {
                return;
            }
        }
        // G8.6: a response can overtake its request, because the network thread
        // reports the response directly while the request travels through the
        // host loop. A row that a response created, and that still has no
        // request facts, is this request and not a second one.
        // Only the newest row can be the one this request belongs to: an older
        // row of the same address is a load of its own.
        let overtaken = list.last().filter(|existing| {
            existing.method == row.method
                && existing.url == row.url
                && existing.response.is_some()
                && existing.referrer.is_empty()
                && existing.headers.is_empty()
                && !existing.blocked
                && (existing.request_id.is_empty() || existing.request_id == row.request_id)
        });
        let overtaken = if overtaken.is_some() {
            Some(list.len() - 1)
        } else {
            None
        };
        if let Some(index) = overtaken {
            let existing = &mut list[index];
            if existing.request_id.is_empty() {
                existing.request_id = row.request_id;
            }
            existing.destination = row.destination;
            existing.main_frame = row.main_frame;
            existing.redirect = row.redirect;
            existing.referrer = row.referrer;
            existing.headers = row.headers;
            existing.blocked = row.blocked;
            existing.at = row.at;
            drop(requests);
            if tab == self.tab.get() {
                self.repaint_network();
            }
            return;
        }
        list.push(row);
        if list.len() > MAX_REQUESTS {
            let extra = list.len() - MAX_REQUESTS;
            list.drain(..extra);
        }
        drop(requests);
        if tab == self.tab.get() {
            self.repaint_network();
        }
    }

    /// G8.6: attaches what the network stack saw to the row of its load.
    ///
    /// G8 M7: the request event and the response carry the same request id, so
    /// the id and the hop address match a response to its row. A response whose
    /// address differs from its hop falls back to the id of an unmatched row.
    /// A response that matches no row gets one of its own: a load the observer
    /// never showed is still a load the user may want to see.
    pub fn add_response(
        &self,
        tab: u64,
        request_id: &str,
        method: &str,
        url: &str,
        destination: &str,
        main_frame: bool,
        response: ResponseFacts,
    ) {
        let mut requests = self.requests.borrow_mut();
        let list = requests.entry(tab).or_default();
        // G8 M7: the id is the correlation key. Matching by address first is
        // kept as a fallback for a row that came without an id, and for a
        // response whose address differs from its hop (a filtered response).
        let found = list
            .iter()
            .rposition(|row| {
                !request_id.is_empty()
                    && row.request_id == request_id
                    && row.method == method
                    && row.url == url
            })
            .or_else(|| {
                list.iter().rposition(|row| {
                    !request_id.is_empty()
                        && row.request_id == request_id
                        && row.method == method
                        && row.response.is_none()
                })
            })
            .or_else(|| {
                list.iter().rposition(|row| {
                    row.url == url
                        && row.method == method
                        && row.request_id.is_empty()
                        && row.response.is_none()
                })
            });
        match found {
            Some(index) => {
                let row = &mut list[index];
                row.request_id = request_id.to_string();
                row.response = Some(response);
            }
            None => {
                list.push(RequestRow {
                    method: method.to_string(),
                    url: url.to_string(),
                    destination: destination.to_string(),
                    main_frame,
                    redirect: false,
                    referrer: String::new(),
                    headers: Vec::new(),
                    blocked: false,
                    at: response.at,
                    request_id: request_id.to_string(),
                    response: Some(response),
                });
                if list.len() > MAX_REQUESTS {
                    let extra = list.len() - MAX_REQUESTS;
                    list.drain(..extra);
                }
            }
        }
        drop(requests);
        if tab == self.tab.get() {
            self.repaint_network();
        }
    }

    /// Draws the Network view of the tab on show, with its filters.
    fn repaint_network(&self) {
        let tab = self.tab.get();
        let needle = self.network_filter.text().to_lowercase();
        let kind = NETWORK_KINDS[(self.network_kind.get() as usize) % NETWORK_KINDS.len()];
        let rows = self
            .requests
            .borrow()
            .get(&tab)
            .cloned()
            .unwrap_or_default();
        let mut shown = self.shown.borrow_mut();
        fill_network(
            &self.network,
            &mut shown,
            &rows,
            &needle,
            kind,
            self.network_failed.get(),
        );
    }

    /// Shows one line above the styles of the selected element, for an edit
    /// the page refused.
    pub fn note(&self, tab: u64, text: &str) {
        if tab != self.tab.get() {
            return;
        }
        *self.notice.borrow_mut() = text.to_string();
        self.decls_notice.set_text(text);
    }

    /// Removes the line about a refused change, after a change the page took:
    /// an old reason must not stay under a value that is now right.
    pub fn clear_note(&self, tab: u64) {
        if tab != self.tab.get() {
            return;
        }
        self.notice.borrow_mut().clear();
        self.decls_notice.set_text("");
    }

    fn scroll_to_end(&self) {
        self.buffer.move_mark(&self.tail, &self.buffer.end_iter());
        self.view.scroll_mark_onscreen(&self.tail);
    }
}

/// One row of the declaration list: the property, its value, the state and a
/// button that removes it.
struct DeclRow {
    row: gtk4::ListBoxRow,
    name: gtk4::Entry,
    value: gtk4::Entry,
    state: gtk4::CheckButton,
    /// The name and value the page holds, so Escape can put them back and a
    /// commit sends only a change that is real.
    page: Rc<RefCell<(String, String)>>,
    /// The rule this row belongs to, by its stable key. A commit goes to this
    /// rule even after another rule was picked, so a field of one rule can never
    /// change another rule.
    key: String,
    /// True while this code sets the state itself, so the change is not sent
    /// back to the page.
    quiet: Rc<Cell<bool>>,
}

/// One row of the attribute list: the name, the value and a button that removes
/// it.
struct AttrRow {
    row: gtk4::ListBoxRow,
    name: gtk4::Entry,
    value: gtk4::Entry,
    /// The name and value the page holds, for Escape and for "no change".
    page: Rc<RefCell<(String, String)>>,
}

/// Makes one declaration row and connects it to the page.
///
/// The fields are always editable. GTK's tree cell editor creates and destroys
/// its editable inside the cell area's own teardown, which is what logged
/// `gtk_css_node_insert_after`; a row of entries has no editor to tear down.
fn decl_row(
    list: &gtk4::ListBox,
    key: &str,
    css: &Rc<RefCell<serde_json::Value>>,
    decl: &Rc<RefCell<Option<String>>>,
    edit: &Rc<dyn Fn(CssEdit)>,
) -> DeclRow {
    let row = gtk4::ListBoxRow::new();
    row.add_css_class("devtools-decl-line");
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    let name = gtk4::Entry::new();
    name.add_css_class("devtools-decl-name");
    name.set_width_chars(12);
    let value = gtk4::Entry::new();
    value.add_css_class("devtools-decl-value");
    value.set_hexpand(true);
    let state = gtk4::CheckButton::new();
    state.set_tooltip_text(Some("Turn this declaration off and keep it, then on again"));
    let remove = gtk4::Button::with_label("\u{00d7}");
    remove.add_css_class("devtools-small-button");
    remove.set_tooltip_text(Some("Remove this declaration"));
    line.append(&name);
    line.append(&value);
    line.append(&state);
    line.append(&remove);
    row.set_child(Some(&line));
    list.append(&row);

    let page: Rc<RefCell<(String, String)>> = Rc::new(RefCell::new((String::new(), String::new())));
    let quiet = Rc::new(Cell::new(false));
    let commit: Rc<dyn Fn()> = {
        let css = css.clone();
        let decl = decl.clone();
        let edit = edit.clone();
        let page = page.clone();
        let name = name.clone();
        let value = value.clone();
        let key = key.to_string();
        Rc::new(move || {
            commit_declaration(&css, &edit, &decl, &key, &page, &name, &value);
        })
    };
    // A press in a field picks its row, so the buttons under the list act on
    // the declaration the developer is working on.
    for field in [&name, &value] {
        let list = list.clone();
        let row = row.clone();
        let focus = gtk4::EventControllerFocus::new();
        focus.connect_enter(move |_| {
            list.select_row(Some(&row));
        });
        field.add_controller(focus);
    }
    // Escape puts the page's values back. The focus does not move, so the
    // commit that follows a later focus loss finds nothing to send.
    for field in [&name, &value] {
        let page = page.clone();
        let name = name.clone();
        let value = value.clone();
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk4::gdk::Key::Escape {
                let (page_name, page_value) = page.borrow().clone();
                name.set_text(&page_name);
                value.set_text(&page_value);
            }
            gtk4::glib::Propagation::Proceed
        });
        field.add_controller(keys);
    }
    // Enter commits, and so does a click on another widget: the field loses the
    // focus and the value it holds is sent.
    {
        let commit = commit.clone();
        name.connect_activate(move |_| commit());
    }
    {
        let commit = commit.clone();
        value.connect_activate(move |_| commit());
    }
    for field in [&name, &value] {
        let commit = commit.clone();
        let focus = gtk4::EventControllerFocus::new();
        focus.connect_leave(move |_| commit());
        field.add_controller(focus);
    }
    // The state of a declaration is a change of its own.
    {
        let css = css.clone();
        let page = page.clone();
        let edit = edit.clone();
        let quiet = quiet.clone();
        let key = key.to_string();
        state.connect_toggled(move |button| {
            if quiet.get() {
                return;
            }
            let enabled = button.is_active();
            let name = page.borrow().0.clone();
            if name.is_empty() {
                return;
            }
            let Some((sheet, path)) = rule_target_by_key(&css.borrow(), &key) else {
                return;
            };
            edit(CssEdit::SetEnabled {
                sheet,
                path,
                name,
                enabled,
            });
        });
    }
    {
        let css = css.clone();
        let page = page.clone();
        let edit = edit.clone();
        let key = key.to_string();
        remove.connect_clicked(move |_| {
            let name = page.borrow().0.clone();
            if name.is_empty() {
                return;
            }
            let Some((sheet, path)) = rule_target_by_key(&css.borrow(), &key) else {
                return;
            };
            edit(CssEdit::RemoveDeclaration { sheet, path, name });
        });
    }
    DeclRow {
        row,
        name,
        value,
        state,
        page,
        key: key.to_string(),
        quiet,
    }
}

/// Sends the value shown in one declaration row, when it differs from the value
/// the page holds.
///
/// The rule is found again from the key the row was made for, so an edit always
/// lands on the rule the fields belong to, and never on the rule that happens to
/// be picked when the commit runs.
/// What a declaration row means after a commit.
#[derive(Debug, PartialEq, Eq)]
pub enum DeclChange {
    /// The same property, with a new value.
    Set { name: String, value: String },
    /// A new property name for the same place: the old declaration goes and the
    /// new one takes its value.
    Rename { from: String, to: String, value: String },
    /// Nothing to send.
    Nothing,
}

/// Reads one declaration row: the name and value the page holds, and the name
/// and value the fields hold now.
///
/// An empty name is not a declaration and sends nothing. The same text as the
/// page sends nothing. This is a pure function, so the rule of a commit is
/// tested without a window.
pub fn declaration_change(
    page_name: &str,
    page_value: &str,
    new_name: &str,
    new_value: &str,
) -> DeclChange {
    let new_name = new_name.trim();
    if new_name.is_empty() || page_name.is_empty() {
        return DeclChange::Nothing;
    }
    if new_name == page_name && new_value == page_value {
        return DeclChange::Nothing;
    }
    if new_name == page_name {
        DeclChange::Set {
            name: new_name.to_string(),
            value: new_value.to_string(),
        }
    } else {
        DeclChange::Rename {
            from: page_name.to_string(),
            to: new_name.to_string(),
            value: new_value.to_string(),
        }
    }
}

fn commit_declaration(
    css: &Rc<RefCell<serde_json::Value>>,
    edit: &Rc<dyn Fn(CssEdit)>,
    decl: &Rc<RefCell<Option<String>>>,
    key: &str,
    page: &Rc<RefCell<(String, String)>>,
    name_entry: &gtk4::Entry,
    value_entry: &gtk4::Entry,
) {
    let (page_name, page_value) = page.borrow().clone();
    let wanted = name_entry.text().trim().to_string();
    if !wanted.is_empty() && !valid_property_name(&wanted) {
        // CSS would silently ignore the name, so nothing is sent and the field
        // says what is wrong.
        name_entry.set_text(&page_name);
        name_entry.add_css_class("devtools-refused");
        name_entry.set_tooltip_text(Some(
            "That is not a property name: letters, digits and -, not a digit first",
        ));
        return;
    }
    name_entry.remove_css_class("devtools-refused");
    match declaration_change(&page_name, &page_value, &name_entry.text(), &value_entry.text()) {
        DeclChange::Nothing => {
            // A name that was emptied comes back from the page.
            if !page_name.is_empty() && name_entry.text().trim().is_empty() {
                name_entry.set_text(&page_name);
            }
        }
        DeclChange::Set { name, value } => {
            let Some((sheet, path)) = rule_target_by_key(&css.borrow(), key) else {
                return;
            };
            edit(CssEdit::SetDeclaration {
                sheet,
                path,
                name: name.clone(),
                value,
            });
            *decl.borrow_mut() = Some(name);
        }
        DeclChange::Rename { from, to, value } => {
            let Some((sheet, path)) = rule_target_by_key(&css.borrow(), key) else {
                return;
            };
            edit(CssEdit::RemoveDeclaration {
                sheet,
                path: path.clone(),
                name: from,
            });
            edit(CssEdit::SetDeclaration {
                sheet,
                path,
                name: to.clone(),
                value,
            });
            *decl.borrow_mut() = Some(to);
        }
    }
}

/// Makes one attribute row and connects it to the page.
fn attr_row(
    list: &gtk4::ListBox,
    selected: &Rc<Cell<usize>>,
    has_selection: &Rc<Cell<bool>>,
    edit: &Rc<dyn Fn(NodeEdit)>,
) -> AttrRow {
    let row = gtk4::ListBoxRow::new();
    row.add_css_class("devtools-attr-line");
    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    let name = gtk4::Entry::new();
    name.add_css_class("devtools-attr-name");
    name.set_width_chars(11);
    let value = gtk4::Entry::new();
    value.add_css_class("devtools-attr-value");
    value.set_hexpand(true);
    let remove = gtk4::Button::with_label("\u{00d7}");
    remove.add_css_class("devtools-small-button");
    remove.set_tooltip_text(Some("Remove this attribute"));
    line.append(&name);
    line.append(&value);
    line.append(&remove);
    row.set_child(Some(&line));
    list.append(&row);

    let page: Rc<RefCell<(String, String)>> = Rc::new(RefCell::new((String::new(), String::new())));
    let commit: Rc<dyn Fn()> = {
        let selected = selected.clone();
        let has_selection = has_selection.clone();
        let edit = edit.clone();
        let page = page.clone();
        let name = name.clone();
        let value = value.clone();
        Rc::new(move || {
            commit_attribute(
                &selected,
                &has_selection,
                &edit,
                &page,
                &name,
                &value,
            );
        })
    };
    for field in [&name, &value] {
        let list = list.clone();
        let row = row.clone();
        let focus = gtk4::EventControllerFocus::new();
        focus.connect_enter(move |_| {
            list.select_row(Some(&row));
        });
        field.add_controller(focus);
    }
    for field in [&name, &value] {
        let page = page.clone();
        let name = name.clone();
        let value = value.clone();
        let keys = gtk4::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk4::gdk::Key::Escape {
                let (page_name, page_value) = page.borrow().clone();
                name.set_text(&page_name);
                value.set_text(&page_value);
            }
            gtk4::glib::Propagation::Proceed
        });
        field.add_controller(keys);
    }
    {
        let commit = commit.clone();
        name.connect_activate(move |_| commit());
    }
    {
        let commit = commit.clone();
        value.connect_activate(move |_| commit());
    }
    for field in [&name, &value] {
        let commit = commit.clone();
        let focus = gtk4::EventControllerFocus::new();
        focus.connect_leave(move |_| commit());
        field.add_controller(focus);
    }
    {
        let selected = selected.clone();
        let has_selection = has_selection.clone();
        let page = page.clone();
        let edit = edit.clone();
        remove.connect_clicked(move |_| {
            if !has_selection.get() {
                return;
            }
            let name = page.borrow().0.clone();
            if name.is_empty() {
                return;
            }
            edit(NodeEdit::RemoveAttr {
                index: selected.get(),
                name,
            });
        });
    }
    AttrRow {
        row,
        name,
        value,
        page,
    }
}

/// Sends the value shown in one attribute row, when it differs from the value
/// the page holds.
/// What an attribute row means after a commit.
#[derive(Debug, PartialEq, Eq)]
pub enum AttrChange {
    Set { name: String, value: String },
    Rename { from: String, to: String, value: String },
    /// An empty value removes the attribute, as in Chrome's Elements view.
    Remove { name: String },
    Nothing,
}

/// Whether HTML allows `name` as an attribute name.
///
/// A name that HTML refuses would make `setAttribute` throw, and a rename sends
/// "remove the old one, set the new one": the old attribute would be gone and
/// the new one never set. The name is therefore checked before anything is
/// sent.
pub fn valid_attribute_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    // HTML: no space, `"`, `'`, `>`, `/`, `=` and no control character, and the
    // first character is not a digit.
    if name.chars().next().is_some_and(|first| first.is_ascii_digit()) {
        return false;
    }
    !name.chars().any(|letter| {
        letter.is_whitespace()
            || letter.is_control()
            || matches!(letter, '"' | '\'' | '>' | '/' | '=')
    })
}

/// Whether `name` looks like a CSS property name: a letter or a `-` first, then
/// letters, digits and `-`. A name CSS does not know would make
/// `setProperty` do nothing, so it is refused before it is sent.
pub fn valid_property_name(name: &str) -> bool {
    let name = name.trim();
    let mut letters = name.chars();
    let Some(first) = letters.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '-') {
        return false;
    }
    letters.all(|letter| letter.is_ascii_alphanumeric() || letter == '-')
}

/// Reads one attribute row, the same way `declaration_change` reads a
/// declaration. Pure, so the rule is tested without a window.
pub fn attribute_change(
    page_name: &str,
    page_value: &str,
    new_name: &str,
    new_value: &str,
) -> AttrChange {
    let new_name = new_name.trim();
    if new_name.is_empty() || page_name.is_empty() {
        return AttrChange::Nothing;
    }
    if new_name == page_name && new_value == page_value {
        return AttrChange::Nothing;
    }
    if new_name != page_name {
        return AttrChange::Rename {
            from: page_name.to_string(),
            to: new_name.to_string(),
            value: new_value.to_string(),
        };
    }
    if new_value.is_empty() {
        return AttrChange::Remove {
            name: page_name.to_string(),
        };
    }
    AttrChange::Set {
        name: page_name.to_string(),
        value: new_value.to_string(),
    }
}

fn commit_attribute(
    selected: &Rc<Cell<usize>>,
    has_selection: &Rc<Cell<bool>>,
    edit: &Rc<dyn Fn(NodeEdit)>,
    page: &Rc<RefCell<(String, String)>>,
    name_entry: &gtk4::Entry,
    value_entry: &gtk4::Entry,
) {
    if !has_selection.get() {
        return;
    }
    let (page_name, page_value) = page.borrow().clone();
    let index = selected.get();
    let wanted = name_entry.text().trim().to_string();
    if !wanted.is_empty() && !valid_attribute_name(&wanted) {
        // Nothing is sent: a refused rename would leave the old attribute
        // removed and the new one missing. The field says what is wrong.
        name_entry.set_text(&page_name);
        name_entry.add_css_class("devtools-refused");
        name_entry.set_tooltip_text(Some(
            "That name is not allowed: no space, no \" ' > / =, and not a digit first",
        ));
        return;
    }
    name_entry.remove_css_class("devtools-refused");
    let change = attribute_change(
        &page_name,
        &page_value,
        &name_entry.text(),
        &value_entry.text(),
    );
    match change {
        AttrChange::Nothing => {
            if !page_name.is_empty() && name_entry.text().trim().is_empty() {
                name_entry.set_text(&page_name);
            }
        }
        AttrChange::Set { name, value } => edit(NodeEdit::SetAttr { index, name, value }),
        AttrChange::Remove { name } => edit(NodeEdit::RemoveAttr { index, name }),
        AttrChange::Rename { from, to, value } => {
            edit(NodeEdit::RemoveAttr { index, name: from });
            edit(NodeEdit::SetAttr {
                index,
                name: to,
                value,
            });
        }
    }
}

/// Removes every declaration row.
fn clear_decl_rows(rows: &Rc<RefCell<Vec<DeclRow>>>, list: &gtk4::ListBox) {
    for row in rows.borrow_mut().drain(..) {
        list.remove(&row.row);
    }
}

/// Removes every attribute row.
fn clear_attr_rows(rows: &Rc<RefCell<Vec<AttrRow>>>, list: &gtk4::ListBox) {
    for row in rows.borrow_mut().drain(..) {
        list.remove(&row.row);
    }
}

/// Fills the declaration list of rule `index` from the styles answer.
///
/// A row is changed in place, never destroyed, while the rule stays the same: a
/// field that the developer is typing in keeps its text. The row of the
/// declaration named `wanted` is returned.
fn fill_declarations(
    css: &serde_json::Value,
    index: usize,
    list: &gtk4::ListBox,
    rows: &Rc<RefCell<Vec<DeclRow>>>,
    make: &dyn Fn(&str) -> DeclRow,
    wanted: Option<&str>,
) -> Option<usize> {
    let key = rule_key(css, index).unwrap_or_default();
    let Some(decls) = css
        .get("rules")
        .and_then(|rules| rules.get(index))
        .and_then(|rule| rule.get("decls"))
        .and_then(serde_json::Value::as_array)
    else {
        clear_decl_rows(rows, list);
        return None;
    };
    // A row belongs to the rule it was made for. When another rule comes, its
    // fields must go, because they would send their text to the rule they were
    // made for, which is not the rule on show.
    if rows.borrow().first().is_some_and(|row| row.key != key) {
        clear_decl_rows(rows, list);
    }
    let mut picked = None;
    let mut row = 0usize;
    for decl in decls {
        let name = decl
            .get(0)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let value = decl
            .get(1)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let active = decl
            .get(3)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        if name.is_empty() {
            continue;
        }
        {
            let mut rows = rows.borrow_mut();
            if row >= rows.len() {
                let made = make(&key);
                rows.push(made);
            }
            let entry = &rows[row];
            *entry.page.borrow_mut() = (name.to_string(), value.to_string());
            // A field with the focus keeps what the developer typed.
            if !entry.name.has_focus() {
                entry.name.set_text(name);
            }
            if !entry.value.has_focus() {
                entry.value.set_text(value);
            }
            if entry.state.is_active() != active {
                entry.quiet.set(true);
                entry.state.set_active(active);
                entry.quiet.set(false);
            }
        }
        if Some(name) == wanted {
            picked = Some(row);
        }
        row += 1;
    }
    // The declarations the rule no longer has go away.
    {
        let mut rows = rows.borrow_mut();
        while rows.len() > row {
            if let Some(gone) = rows.pop() {
                list.remove(&gone.row);
            }
        }
    }
    picked
}

/// Fills the attribute list of the selected element, in the order the page
/// lists the attributes. A name the page repeats keeps its own row, so a
/// malformed page can be read and repaired.
fn fill_attrs(
    value: &serde_json::Value,
    list: &gtk4::ListBox,
    rows: &Rc<RefCell<Vec<AttrRow>>>,
    make: &dyn Fn() -> AttrRow,
) {
    let items = value
        .get("attrs")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut kept = 0usize;
    for item in &items {
        let name = item
            .get(0)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let value = item
            .get(1)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        {
            let mut rows = rows.borrow_mut();
            if kept >= rows.len() {
                let made = make();
                rows.push(made);
            }
            let entry = &rows[kept];
            *entry.page.borrow_mut() = (name.to_string(), value.to_string());
            if !entry.name.has_focus() {
                entry.name.set_text(name);
            }
            if !entry.value.has_focus() {
                entry.value.set_text(value);
            }
        }
        kept += 1;
    }
    let mut rows = rows.borrow_mut();
    while rows.len() > kept {
        if let Some(gone) = rows.pop() {
            list.remove(&gone.row);
        }
    }
}

/// The stable key of rule `index` of a styles answer: `inline` for the
/// element's own style attribute, `sheet|path` such as `0|2` or `0|1.0` for a
/// rule of a style sheet. The key names exactly one rule, so it survives a
/// rebuild of the list; a row number does not.
pub fn rule_key(css: &serde_json::Value, index: usize) -> Option<String> {
    let rule = css.get("rules")?.as_array()?.get(index)?;
    match rule.get("sheet").and_then(serde_json::Value::as_u64) {
        Some(sheet) => {
            let path = rule
                .get("path")
                .and_then(serde_json::Value::as_array)
                .map(|path| {
                    path.iter()
                        .filter_map(serde_json::Value::as_u64)
                        .map(|step| step as usize)
                        .collect::<Vec<usize>>()
                })
                .unwrap_or_default();
            Some(format!("{sheet}|{}", path_text(&path)))
        }
        None => Some("inline".to_string()),
    }
}

/// The row of the rule a key names, or `None` when the answer has no such rule
/// any more.
pub fn rule_index_of(css: &serde_json::Value, key: &str) -> Option<usize> {
    let rules = css.get("rules")?.as_array()?;
    (0..rules.len()).find(|index| rule_key(css, *index).as_deref() == Some(key))
}

/// The sheet and path a key names: `None` for the element's own style, which
/// has no sheet. `None` for the whole result when the answer has no rule of
/// that key, so a change is never aimed at a rule that is not there.
pub fn rule_target_by_key(
    css: &serde_json::Value,
    key: &str,
) -> Option<(Option<usize>, Vec<usize>)> {
    rule_index_of(css, key)?;
    if key == "inline" {
        return Some((None, Vec::new()));
    }
    let (sheet, path) = key.split_once('|')?;
    let sheet = sheet.parse::<usize>().ok()?;
    let path = parse_path(path)?;
    Some((Some(sheet), path))
}

/// The sheet and path of the rule the Styles view has picked, or `None` when
/// no rule is picked or the last answer has no such rule.
fn css_target(
    css: &Rc<RefCell<serde_json::Value>>,
    key: &Rc<RefCell<Option<String>>>,
) -> Option<(Option<usize>, Vec<usize>)> {
    let key = key.borrow().clone()?;
    let value = css.borrow();
    rule_target_by_key(&value, &key)
}

/// What a CSS edit answer says: the page made the change, or it did not and
/// says why. `None` when the answer is not a CSS answer at all.
pub enum CssOutcome {
    Done,
    Problem(String),
}

/// Reads the answer of `css_edit_script`. The page reports what it holds after
/// the change, so the panel shows a refused change instead of a success it did
/// not see.
pub fn css_answer(text: &str) -> Option<CssOutcome> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("foxium").and_then(serde_json::Value::as_str) != Some("css") {
        return None;
    }
    let ok = value
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let note = value
        .get("note")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let got = value
        .get("got")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    if ok {
        if note.is_empty() {
            Some(CssOutcome::Done)
        } else if got.is_empty() {
            Some(CssOutcome::Problem(note))
        } else {
            Some(CssOutcome::Problem(format!("{note} ({got})")))
        }
    } else {
        Some(CssOutcome::Problem(if note.is_empty() {
            "the page refused it".to_string()
        } else {
            note
        }))
    }
}

/// One number of the box model, or `0` when the page did not send it.
fn number(value: Option<&serde_json::Value>) -> f64 {
    value
        .and_then(serde_json::Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
}

/// The four sides of one box band, top first. A short array is filled with
/// zeros on the right, as CSS fills a box with four values.
fn sides(value: Option<&serde_json::Value>) -> [f64; 4] {
    let mut out = [0.0; 4];
    if let Some(items) = value.and_then(serde_json::Value::as_array) {
        for (index, item) in items.iter().take(4).enumerate() {
            out[index] = number(Some(item));
        }
    }
    out
}

/// Draws the box model: margin, border, padding and content, each with its
/// numbers, on the colours the panel uses.
fn draw_box_model(cr: &gtk4::cairo::Context, width: i32, height: i32, model: &BoxModel) {
    let width = f64::from(width.max(1));
    let height = f64::from(height.max(1));
    cr.set_source_rgb(0.09, 0.09, 0.10);
    let _ = cr.paint();

    let horizontal = model.margin[3] + model.border[3] + model.padding[3] + model.content.0;
    let vertical = model.margin[0] + model.border[0] + model.padding[0] + model.content.1;
    if horizontal <= 0.0 || vertical <= 0.0 {
        return;
    }
    // One scale for both axes keeps the drawing honest: a wide element looks
    // wide.
    let scale = (width / horizontal).min(height / vertical);
    let left = (width - horizontal * scale) / 2.0;
    let top = (height - vertical * scale) / 2.0;
    let margin = [
        model.margin[0] * scale,
        model.margin[1] * scale,
        model.margin[2] * scale,
        model.margin[3] * scale,
    ];
    let border = [
        model.border[0] * scale,
        model.border[1] * scale,
        model.border[2] * scale,
        model.border[3] * scale,
    ];
    let padding = [
        model.padding[0] * scale,
        model.padding[1] * scale,
        model.padding[2] * scale,
        model.padding[3] * scale,
    ];

    // Each band is drawn as the ring around the next one.
    let mut x = left;
    let mut y = top;
    let mut w = horizontal * scale;
    let mut h = vertical * scale;
    let bands: [(&[f64; 4], (f64, f64, f64)); 3] = [
        (&margin, (0.36, 0.30, 0.20)),
        (&border, (0.40, 0.36, 0.22)),
        (&padding, (0.24, 0.32, 0.24)),
    ];
    for (band, colour) in bands {
        cr.set_source_rgb(colour.0, colour.1, colour.2);
        cr.rectangle(x, y, w, h);
        let _ = cr.fill();
        cr.set_source_rgb(0.55, 0.55, 0.58);
        cr.set_line_width(1.0);
        cr.rectangle(x + 0.5, y + 0.5, w - 1.0, h - 1.0);
        let _ = cr.stroke();
        x += band[3];
        y += band[0];
        w -= band[1] + band[3];
        h -= band[0] + band[2];
    }
    // The content box is what is left after every band, so the right and the
    // bottom band always stay inside the drawing.
    let w = w.max(1.0);
    let h = h.max(1.0);
    cr.set_source_rgb(0.16, 0.22, 0.30);
    cr.rectangle(x, y, w, h);
    let _ = cr.fill();
    cr.set_source_rgb(0.55, 0.55, 0.58);
    cr.rectangle(x + 0.5, y + 0.5, w - 1.0, h - 1.0);
    let _ = cr.stroke();
    let (content_w, content_h) = (w, h);

    // The numbers, where there is room for them.
    cr.set_source_rgb(0.92, 0.92, 0.92);
    cr.select_font_face("Sans", gtk4::cairo::FontSlant::Normal, gtk4::cairo::FontWeight::Normal);
    cr.set_font_size(10.0);
    let mut label = |text: String, centre_x: f64, centre_y: f64| {
        let Ok(extents) = cr.text_extents(&text) else {
            return;
        };
        cr.move_to(centre_x - extents.width() / 2.0, centre_y + extents.height() / 2.0);
        let _ = cr.show_text(&text);
    };
    label(format_size(model.content.0), x + content_w / 2.0, y + content_h / 2.0);
    if padding[0] >= 11.0 {
        label(format_size(model.padding[0]), x + content_w / 2.0, top + margin[0] + border[0] + padding[0] / 2.0);
    }
    if margin[0] >= 11.0 {
        label(format_size(model.margin[0]), width / 2.0, top + margin[0] / 2.0);
    }
    if border[0] >= 11.0 {
        label(
            format_size(model.border[0]),
            width / 2.0,
            top + margin[0] + border[0] / 2.0,
        );
    }
    if margin[3] >= 24.0 {
        label(format_size(model.margin[3]), left + margin[3] / 2.0, top + margin[0] + content_h / 2.0);
    }
}

/// A size without a pointless `.0`.
fn format_size(value: f64) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{}", value.round() as i64)
    } else {
        format!("{value:.1}")
    }
}

/// Opens a window that edits the HTML of one element. `apply` runs with the
/// new HTML when the user presses Apply, and never when the text is unchanged.
fn open_html_dialog<W: IsA<gtk4::Widget>>(parent: &W, start: &str, apply: impl Fn(String) + 'static) {
    let window = gtk4::Window::new();
    window.set_title(Some("Edit HTML"));
    window.set_default_size(720, 460);
    window.set_modal(true);
    if let Some(root) = parent.root().and_downcast::<gtk4::Window>() {
        window.set_transient_for(Some(&root));
    }
    let box_ = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let view = gtk4::TextView::new();
    view.set_monospace(true);
    view.set_wrap_mode(gtk4::WrapMode::Char);
    view.buffer().set_text(start);
    let scroller = gtk4::ScrolledWindow::new();
    scroller.set_child(Some(&view));
    scroller.set_vexpand(true);
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    row.set_halign(gtk4::Align::End);
    let cancel = gtk4::Button::with_label("Cancel");
    let save = gtk4::Button::with_label("Apply");
    save.add_css_class("devtools-run-button");
    row.append(&cancel);
    row.append(&save);
    box_.append(&scroller);
    box_.append(&row);
    box_.set_margin_top(8);
    box_.set_margin_bottom(8);
    box_.set_margin_start(8);
    box_.set_margin_end(8);
    window.set_child(Some(&box_));
    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        let window = window.clone();
        let buffer = view.buffer();
        let start = start.to_string();
        save.connect_clicked(move |_| {
            let mut end = buffer.end_iter();
            let html = buffer.text(&buffer.start_iter(), &mut end, false).to_string();
            if html != start {
                apply(html);
            }
            window.close();
        });
    }
    window.present();
}

/// The four settings of the console filter, in the order the button cycles
/// through them.
const FILTER_NAMES: [&str; 4] = ["All lines", "Errors", "Warnings", "Logs"];

/// True when a line of `level` belongs in a console with filter `choice`.
fn passes(level: &str, choice: u8) -> bool {
    let level = level.to_lowercase();
    match choice {
        1 => level == "error",
        2 => level == "warn" || level == "warning",
        3 => level == "log" || level == "info" || level == "input",
        _ => true,
    }
}

/// Repaints the console of `tab` with the lines the filter keeps.
fn refill_console(
    buffer: &gtk4::TextBuffer,
    tail: &gtk4::TextMark,
    view: &gtk4::TextView,
    book: &LogBook,
    tab: u64,
    choice: u8,
) {
    let mut text = String::new();
    for line in book.lines(tab) {
        if passes(&line.level, choice) {
            text.push_str(&line.render());
            text.push('\n');
        }
    }
    buffer.set_text(&text);
    buffer.move_mark(tail, &buffer.end_iter());
    view.scroll_mark_onscreen(tail);
}

/// The first row of the tree whose node number is `index`, depth first.
///
/// The number is the engine's own node number, the same column the styles
/// request uses. It survives an edit of an attribute, and the label does not.
fn find_node(tree: &gtk4::TreeStore, index: usize) -> Option<gtk4::TreeIter> {
    fn walk(
        tree: &gtk4::TreeStore,
        parent: Option<&gtk4::TreeIter>,
        index: &str,
    ) -> Option<gtk4::TreeIter> {
        let mut iter = tree.iter_nth_child(parent, 0);
        let mut nth = 0i32;
        while let Some(current) = iter {
            let number = tree.get_value(&current, 1).get::<String>().unwrap_or_default();
            if number == index {
                return Some(current);
            }
            if let Some(found) = walk(tree, Some(&current), index) {
                return Some(found);
            }
            nth += 1;
            iter = tree.iter_nth_child(parent, nth);
        }
        None
    }
    walk(tree, None, &index.to_string())
}

/// The first row of the tree whose label is `label`, depth first.
fn find_label(tree: &gtk4::TreeStore, label: &str) -> Option<gtk4::TreeIter> {
    fn walk(
        tree: &gtk4::TreeStore,
        parent: Option<&gtk4::TreeIter>,
        label: &str,
    ) -> Option<gtk4::TreeIter> {
        let mut iter = tree.iter_nth_child(parent, 0);
        let mut index = 0i32;
        while let Some(current) = iter {
            let text = tree.get_value(&current, 0).get::<String>().unwrap_or_default();
            if text == label {
                return Some(current);
            }
            if let Some(found) = walk(tree, Some(&current), label) {
                return Some(found);
            }
            index += 1;
            iter = tree.iter_nth_child(parent, index);
        }
        None
    }
    walk(tree, None, label)
}

/// Every row of a tree store, in the order the view shows them.
fn tree_paths(store: &gtk4::TreeStore) -> Vec<gtk4::TreePath> {
    fn walk(
        store: &gtk4::TreeStore,
        parent: Option<&gtk4::TreeIter>,
        prefix: &[i32],
        out: &mut Vec<gtk4::TreePath>,
    ) {
        let mut nth = 0i32;
        while let Some(iter) = store.iter_nth_child(parent, nth) {
            let mut path = prefix.to_vec();
            path.push(nth);
            out.push(gtk4::TreePath::from_indices(&path));
            walk(store, Some(&iter), &path, out);
            nth += 1;
        }
    }
    let mut out = Vec::new();
    walk(store, None, &[], &mut out);
    out
}

/// How many rows the tree shows now.
fn count_rows(store: &gtk4::TreeStore) -> usize {
    tree_paths(store).len()
}

/// Selects the next or the previous row of the visible tree and scrolls to it.
/// The search field keeps only matching rows, so this steps through the
/// matches. The last row wraps to the first one, as Chrome's Ctrl+F does.
fn step_selection(view: &gtk4::TreeView, forward: bool) {
    let Some(store) = view
        .model()
        .and_then(|model| model.downcast::<gtk4::TreeStore>().ok())
    else {
        return;
    };
    let paths = tree_paths(&store);
    if paths.is_empty() {
        return;
    }
    let current = view
        .selection()
        .selected()
        .map(|(model, iter)| model.path(&iter));
    let position = current.and_then(|path| paths.iter().position(|candidate| *candidate == path));
    let next = match (position, forward) {
        (Some(index), true) => (index + 1) % paths.len(),
        (Some(0), false) | (None, false) => paths.len() - 1,
        (Some(index), false) => index - 1,
        (None, true) => 0,
    };
    let path = &paths[next];
    view.selection().select_path(path);
    view.scroll_to_cell(Some(path), None, false, 0.0, 0.0);
}

/// Rebuilds the tree from the last JSON. With a `needle`, it keeps the elements
/// whose label or text matches and the parents of those, as Chrome's search
/// does.
fn refill_tree(tree: &gtk4::TreeStore, json: &str, needle: &str) {
    tree.clear();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return;
    };
    let mut count = 0usize;
    fill_tree(tree, None, &value, 0, needle, &mut count);
}

fn matches(node: &serde_json::Value, needle: &str) -> bool {
    let label = node
        .get("label")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if label.to_lowercase().contains(needle) {
        return true;
    }
    // Chrome also finds a node by its text. A text node's label is the word
    // "text", so without this a search for a word of the page would fail.
    if let Some(text) = node.get("text").and_then(serde_json::Value::as_str)
        && text.to_lowercase().contains(needle)
    {
        return true;
    }
    node.get("kids")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|kids| kids.iter().any(|kid| matches(kid, needle)))
}

fn fill_tree(
    tree: &gtk4::TreeStore,
    parent: Option<&gtk4::TreeIter>,
    node: &serde_json::Value,
    depth: usize,
    needle: &str,
    count: &mut usize,
) {
    const LIMIT: usize = 4000;
    if depth > 14 || *count >= LIMIT {
        return;
    }
    if !needle.is_empty() && !matches(node, needle) {
        return;
    }
    let label = node
        .get("label")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("?");
    let index = node
        .get("i")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        .to_string();
    let iter = tree.append(parent);
    tree.set(&iter, &[(0u32, &label.to_string()), (1u32, &index)]);
    *count += 1;
    if let Some(kids) = node.get("kids").and_then(serde_json::Value::as_array) {
        for kid in kids {
            fill_tree(tree, Some(&iter), kid, depth + 1, needle, count);
        }
    }
}

/// How many elements the tree has.
fn count_nodes(json: &str) -> usize {
    fn count(node: &serde_json::Value) -> usize {
        1 + node
            .get("kids")
            .and_then(serde_json::Value::as_array)
            .map_or(0, |kids| kids.iter().map(count).sum())
    }
    serde_json::from_str::<serde_json::Value>(json).map_or(0, |value| count(&value))
}

/// Fetches `url` again and returns the file. A page that is not http or https
/// has no file to show, so it is refused here.
pub fn fetch_source(url: &str) -> Result<String, String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("only an http or https page has a file to show".to_string());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent(USER_AGENT)
        .build()
        .into();
    let mut response = agent.get(url).call().map_err(describe)?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("the server answered HTTP {status}"));
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_SOURCE_BYTES as u64)
        .read_to_vec()
        .map_err(describe)?;
    let mut text = String::from_utf8_lossy(&bytes).to_string();
    if bytes.len() >= MAX_SOURCE_BYTES {
        text.push_str("\n\n[the file is larger than 2 MB; this is the start of it]");
    }
    Ok(text)
}

fn describe(error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(code) => format!("the server answered HTTP {code}"),
        ureq::Error::HostNotFound => "the host was not found".to_string(),
        ureq::Error::BadUri(reason) => format!("that address cannot be fetched: {reason}"),
        ureq::Error::Io(error) => format!("the connection failed: {error}"),
        ureq::Error::Timeout(_) => "the server did not answer in time".to_string(),
        ureq::Error::Tls(reason) => format!("the secure connection failed: {reason}"),
        ureq::Error::ConnectionFailed => "the connection failed".to_string(),
        ureq::Error::TooManyRedirects => "the server redirected too many times".to_string(),
        ureq::Error::BodyExceedsLimit(limit) => {
            format!("the file is larger than {limit} bytes")
        }
        other => format!("the fetch failed: {other}"),
    }
}

/// Shows `body` as selectable text in its own window. The source window and
/// every message use it, so they look the same.
pub fn open_text_window<W: IsA<gtk4::Window>>(parent: &W, title: &str, body: &str) {
    let window = gtk4::Window::new();
    window.set_title(Some(title));
    window.set_default_size(1000, 720);
    window.set_transient_for(Some(parent));
    window.add_css_class("source-window");

    let header = gtk4::HeaderBar::new();
    let label = gtk4::Label::new(Some(title));
    label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    header.set_title_widget(Some(&label));
    let copy = gtk4::Button::with_label("Copy");
    copy.set_tooltip_text(Some("Copy the whole text"));
    let whole = body.to_string();
    copy.connect_clicked(move |_| {
        if let Some(display) = gtk4::gdk::Display::default() {
            display.clipboard().set_text(&whole);
        }
    });
    header.pack_start(&copy);
    window.set_titlebar(Some(&header));

    let view = gtk4::TextView::new();
    view.add_css_class("source-text");
    view.set_monospace(true);
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_wrap_mode(gtk4::WrapMode::None);
    view.buffer().set_text(body);
    let scroller = gtk4::ScrolledWindow::new();
    scroller.set_child(Some(&view));
    scroller.set_policy(gtk4::PolicyType::Automatic, gtk4::PolicyType::Automatic);
    scroller.set_vexpand(true);
    window.set_child(Some(&scroller));
    window.present();
}

#[cfg(test)]
mod tests {

    fn request(url: &str, kind: &str, blocked: bool) -> RequestRow {
        RequestRow {
            method: "GET".into(),
            url: url.into(),
            destination: kind.into(),
            main_frame: false,
            redirect: false,
            referrer: String::new(),
            headers: Vec::new(),
            blocked,
            at: 1_000,
            request_id: String::new(),
            response: None,
        }
    }

    #[test]
    fn the_filter_matches_address_kind_and_blocked() {
        let style = request("http://127.0.0.1/a.css", "Style", false);
        assert!(request_passes(&style, "", "all", false));
        assert!(request_passes(&style, "a.css", "all", false));
        assert!(!request_passes(&style, "b.js", "all", false));
        assert!(request_passes(&style, "", "style", false));
        assert!(!request_passes(&style, "", "script", false));
        assert!(!request_passes(&style, "", "all", true));
        let blocked = request("http://127.0.0.1/ads.js", "Script", true);
        assert!(request_passes(&blocked, "", "all", true));
    }

    #[test]
    fn a_blocked_row_says_who_blocked_it() {
        let row = request("http://127.0.0.1/ads.js", "Script", true);
        assert!(row.render().contains("blocked by Foxium"));
        assert!(row.details().contains("by a Foxium block rule"));
    }

    #[test]
    fn the_details_never_show_a_cookie_or_a_token() {
        let mut row = request("http://127.0.0.1/", "Document", false);
        row.headers = vec![
            ("cookie".into(), "session=secret".into()),
            ("accept".into(), "text/html".into()),
            ("authorization".into(), "Bearer secret".into()),
        ];
        let text = row.details();
        assert!(!text.contains("secret"), "{text}");
        assert!(text.contains("accept: text/html"));
        assert!(is_sensitive("Cookie"));
        assert!(is_sensitive("AUTHORIZATION"));
        assert!(!is_sensitive("accept"));
    }

    #[test]
    fn the_details_name_a_missing_status_as_missing() {
        let row = request("http://127.0.0.1/", "Document", false);
        let text = row.details();
        assert!(text.contains("status         not available"));
        assert!(!text.contains("200"));
    }

    #[test]
    fn a_css_target_names_the_sheet_and_the_path() {
        let edit = CssEdit::SetDeclaration {
            sheet: Some(2),
            path: vec![1, 0],
            name: "color".into(),
            value: "red".into(),
        };
        assert_eq!(edit.target(), "2|1.0");
        let inline = CssEdit::SetDeclaration {
            sheet: None,
            path: Vec::new(),
            name: "top".into(),
            value: "0".into(),
        };
        assert_eq!(inline.target(), "inline");
        assert_eq!(path_text(&[3, 1]), "3.1");
        assert_eq!(parse_path("3.1"), Some(vec![3, 1]));
        assert_eq!(parse_path(""), Some(Vec::new()));
        assert_eq!(parse_path("x"), None);
    }

    /// One styles answer: the inline rule, then two style sheet rules, one of
    /// them inside a block.
    fn styles_answer() -> serde_json::Value {
        serde_json::json!({
            "rules": [
                {
                    "selector": "element.style",
                    "source": "inline",
                    "sheet": serde_json::Value::Null,
                    "path": [],
                    "decls": [["top", "0px", "", true], ["color", "red", "", true]]
                },
                {
                    "selector": "#box",
                    "source": "<style> #1",
                    "sheet": 0,
                    "path": [2],
                    "decls": [["color", "rgb(200, 0, 0)", "", true]]
                },
                {
                    "selector": "#box .inner",
                    "source": "<style> #1",
                    "sheet": 0,
                    "path": [1, 0],
                    "decls": [["padding-top", "8px", "", false]]
                }
            ]
        })
    }

    #[test]
    fn a_rule_key_names_one_rule_and_not_a_row() {
        let css = styles_answer();
        assert_eq!(rule_key(&css, 0).as_deref(), Some("inline"));
        assert_eq!(rule_key(&css, 1).as_deref(), Some("0|2"));
        assert_eq!(rule_key(&css, 2).as_deref(), Some("0|1.0"));
        assert_eq!(rule_key(&css, 3), None);
        // The key comes back to the same row, and its target is the same rule.
        assert_eq!(rule_index_of(&css, "0|2"), Some(1));
        assert_eq!(rule_target_by_key(&css, "0|2"), Some((Some(0), vec![2])));
        assert_eq!(rule_target_by_key(&css, "0|1.0"), Some((Some(0), vec![1, 0])));
        assert_eq!(rule_target_by_key(&css, "inline"), Some((None, Vec::new())));
        // A row number is not a key, and a rule that is not there has no
        // target: a change is never aimed at the wrong rule.
        assert_eq!(rule_index_of(&css, "1"), None);
        assert_eq!(rule_target_by_key(&css, "1"), None);
        assert_eq!(rule_target_by_key(&css, "0|9"), None);
        assert_eq!(rule_target_by_key(&css, "x"), None);
    }

    #[test]
    fn a_rebuilt_list_finds_the_same_rule_by_its_key() {
        let css = styles_answer();
        // The page now has no inline style, so every rule moved up one row.
        let mut rebuilt = styles_answer();
        rebuilt["rules"].as_array_mut().unwrap().remove(0);
        assert_eq!(rule_index_of(&rebuilt, "0|2"), Some(0));
        assert_eq!(rule_target_by_key(&rebuilt, "0|2"), Some((Some(0), vec![2])));
        // The inline rule is gone, and with it its target.
        assert_eq!(rule_index_of(&rebuilt, "inline"), None);
        assert_eq!(rule_target_by_key(&rebuilt, "inline"), None);
    }

    #[test]
    fn a_css_answer_says_when_the_page_did_not_make_the_change() {
        assert!(matches!(
            css_answer(r#"{"foxium":"css","ok":true,"note":"","got":"red"}"#),
            Some(CssOutcome::Done)
        ));
        match css_answer(
            r#"{"foxium":"css","ok":false,"note":"the engine did not take that declaration","got":""}"#,
        ) {
            Some(CssOutcome::Problem(note)) => assert!(note.contains("did not take")),
            _ => panic!("a refused change must be a problem"),
        }
        match css_answer(r#"{"foxium":"css","ok":true,"note":"the rule kept its old value","got":"red"}"#) {
            Some(CssOutcome::Problem(note)) => {
                assert!(note.contains("kept its old value"));
                assert!(note.contains("red"));
            }
            _ => panic!("a value the page kept must be a problem"),
        }
        // The answer of an element change is not a style answer.
        assert!(css_answer("ok").is_none());
        assert!(css_answer("").is_none());
        assert!(css_answer("refused: no such method").is_none());
    }
    use super::*;

    #[test]
    fn a_line_keeps_its_level_in_one_column() {
        let line = Line::new("error", "Error at https://example.test/a.js:1:2 boom");
        assert_eq!(
            line.render(),
            "ERROR Error at https://example.test/a.js:1:2 boom"
        );
        // A long level is not cut; the message still starts after a space.
        let line = Line::new("table", "a\tb");
        assert!(line.render().starts_with("TABLE a"));
    }

    #[test]
    fn several_rows_of_one_message_stay_together() {
        let line = Line::new("log", "first\nsecond");
        assert_eq!(line.render(), "LOG   first\n      second");
    }

    #[test]
    fn a_tab_keeps_the_last_lines_only() {
        let mut book = LogBook::default();
        for index in 0..(MAX_LINES + 20) {
            book.push(7, Line::new("log", &format!("line {index}")));
        }
        assert_eq!(book.lines(7).len(), MAX_LINES);
        assert_eq!(book.lines(7)[0].message, "line 20");
        assert_eq!(
            book.lines(7)[MAX_LINES - 1].message,
            format!("line {}", MAX_LINES + 19)
        );
        // Another tab keeps its own lines.
        assert!(book.lines(8).is_empty());
    }

    #[test]
    fn clearing_one_tab_keeps_the_others() {
        let mut book = LogBook::default();
        book.push(1, Line::new("log", "one"));
        book.push(2, Line::new("warn", "two"));
        book.clear(1);
        assert!(book.lines(1).is_empty());
        assert_eq!(book.lines(2).len(), 1);
        assert_eq!(book.text(2), "WARN  two\n");
    }

    #[test]
    fn a_page_that_is_not_http_has_no_file() {
        let error = fetch_source("about:blank").unwrap_err();
        assert!(error.contains("http"), "{error}");
    }
}

/// G6.3: the rules that turn one edited field into one change of the page. The
/// lists are GTK widgets, but the decision of what to send is a pure function,
/// so it is tested here without a window.
#[cfg(test)]
mod g63_tests {
    use super::*;

    fn styles() -> serde_json::Value {
        serde_json::json!({
            "rules": [
                {
                    "selector": "#box",
                    "source": "inline",
                    "decls": [["color", "red", "", true], ["display", "none", "", false]]
                },
                {
                    "selector": "#box .inner",
                    "source": "a.css:2",
                    "sheet": 0,
                    "path": [2],
                    "decls": []
                }
            ]
        })
    }

    #[test]
    fn a_rule_key_names_one_rule() {
        let css = styles();
        assert_eq!(rule_key(&css, 0).as_deref(), Some("inline"));
        assert_eq!(rule_key(&css, 1).as_deref(), Some("0|2"));
        assert_eq!(rule_key(&css, 2), None);
    }

    #[test]
    fn a_rule_key_survives_a_rebuild_and_aims_the_change() {
        let css = styles();
        assert_eq!(rule_index_of(&css, "0|2"), Some(1));
        assert_eq!(rule_target_by_key(&css, "inline"), Some((None, Vec::new())));
        assert_eq!(rule_target_by_key(&css, "0|2"), Some((Some(0), vec![2])));
        // A rule that is not in the answer has no target, so a change can never
        // land on the rule that sits in the same row.
        assert_eq!(rule_index_of(&css, "0|1"), None);
        assert_eq!(rule_target_by_key(&css, "0|1"), None);
    }

    #[test]
    fn a_declaration_field_sends_only_a_real_change() {
        assert_eq!(
            declaration_change("color", "red", "color", "red"),
            DeclChange::Nothing
        );
        assert_eq!(
            declaration_change("color", "red", "   ", "blue"),
            DeclChange::Nothing
        );
        assert_eq!(
            declaration_change("", "", "color", "blue"),
            DeclChange::Nothing
        );
        assert_eq!(
            declaration_change("color", "red", "color", "blue"),
            DeclChange::Set {
                name: "color".into(),
                value: "blue".into()
            }
        );
    }

    #[test]
    fn a_new_declaration_name_is_a_rename() {
        assert_eq!(
            declaration_change("color", "red", "  background-color ", "red"),
            DeclChange::Rename {
                from: "color".into(),
                to: "background-color".into(),
                value: "red".into()
            }
        );
    }

    #[test]
    fn an_attribute_field_sends_only_a_real_change() {
        assert_eq!(
            attribute_change("id", "box", "id", "box"),
            AttrChange::Nothing
        );
        assert_eq!(
            attribute_change("id", "box", "", "box"),
            AttrChange::Nothing
        );
        assert_eq!(
            attribute_change("id", "box", "id", "frame"),
            AttrChange::Set {
                name: "id".into(),
                value: "frame".into()
            }
        );
    }

    #[test]
    fn an_attribute_name_html_refuses_is_never_sent() {
        // The name that was tried in the running browser, and that used to
        // remove the old attribute before the new name was refused.
        assert!(!valid_attribute_name("1bad"));
        assert!(!valid_attribute_name("a b"));
        assert!(!valid_attribute_name("a>b"));
        assert!(!valid_attribute_name(""));
        assert!(valid_attribute_name("data-foxium-4"));
        assert!(valid_attribute_name("aria-label"));
        assert!(valid_attribute_name("_private"));
    }

    #[test]
    fn a_property_name_css_would_ignore_is_not_sent() {
        assert!(!valid_property_name("1bad"));
        assert!(!valid_property_name("two words"));
        assert!(!valid_property_name(""));
        assert!(valid_property_name("background-color"));
        assert!(valid_property_name("--custom"));
    }

    #[test]
    fn an_empty_attribute_value_removes_the_attribute() {
        assert_eq!(
            attribute_change("id", "box", "id", ""),
            AttrChange::Remove {
                name: "id".into()
            }
        );
        assert_eq!(
            attribute_change("id", "box", "data-box", ""),
            AttrChange::Rename {
                from: "id".into(),
                to: "data-box".into(),
                value: "".into()
            }
        );
    }
}
