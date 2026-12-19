//! The browser window: layout, chrome wiring, the page rectangle and the
//! engine host lifecycle.
//!
//! Everything here is GTK4. The page area is a plain background until the
//! engine host attaches its window to `page_host`; G3 paints the page into that
//! window. Nothing here polls: the page rectangle comes from the custom layout
//! manager in [`crate::page_layout`], and host events come from an async
//! channel.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::collections::HashMap;

use serde_json::Value;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};

use foxium_engine::host_client::{HostState, SlotEvent, ViewportRequest};
use foxium_engine::protocol::{KeyState, LoadState, NavAction, MAX_CLIPBOARD_BYTES};

use crate::chrome::bookmarks_bar::BookmarksBar;
use crate::chrome::menu::{self, MenuContext};
use crate::chrome::page_menu;
use crate::chrome::page_tools::{self, CssEdit, NodeEdit, PageTools, PageToolsActions, RequestRow};
use crate::chrome::status_bar::StatusBar;
use crate::chrome::tab_strip::TabStrip;
use crate::chrome::toolbar::Toolbar;
use crate::brand;
use crate::devtools::{self, Method};
use crate::chrome::widgets;
use crate::download::{self, Progress};
use crate::engine::{self, Engine};
use crate::engine_client::Viewport;
use crate::input;
use crate::model::{display_url, TabModel};
use crate::navigation::{self, Target};
use crate::page_layout::PageLayout;
use crate::store::audio::{self, AudioPreferences};
use crate::store::bookmarks::{Bookmarks, Toggle};
use crate::store::downloads::{self as download_store, Downloads};
use crate::store::history::{self as history_store, History};
use crate::store::newtab::Shortcuts;
use crate::store::settings::{Density, Settings, Startup, ThemeChoice};
use crate::store::zoom::{self, Zoom};
use crate::extension_host::{ActionButton, Extensions};

/// G7: the browser services an extension may call, in one place.
mod extension_api;
/// G7: the popup and options documents of an extension, as real web documents.
mod extension_document;
use crate::extensions::bridge;
use crate::extensions::install::MAX_PACKAGE_BYTES;
use crate::extensions::integration::ClickTarget;
use crate::extensions::manifest::{self, RunAt};
use crate::extensions::store::{self as extension_store, Store, Target as StoreTarget};
use crate::extensions::registry::Registry;
use crate::extensions::runtime;
use crate::extensions::web_request;
use crate::store::{self, Notice, Profile};
use crate::theme::{Theme, ThemeManager};
use crate::views::newtab::{Actions as NewTabActions, NewTabView};
use crate::views::{bookmarks as bookmarks_view, downloads as downloads_view};
use crate::views::{
    extensions as extensions_view, history as history_view, settings as settings_view,
};

/// The page a new tab or the Home button shows. Servo draws it itself.
const BLANK_PAGE: &str = "about:blank";

/// Default window size, from `docs/M2_UI_DESIGN.md` §2.
const DEFAULT_WIDTH: i32 = 1280;
const DEFAULT_HEIGHT: i32 = 820;
const MIN_WIDTH: i32 = 720;
const MIN_HEIGHT: i32 = 480;

/// The zoom steps a Ctrl + wheel turn or Ctrl + / Ctrl - picks from, in JSON
/// order. 1.0 (100 %) is the default; the list is symmetric around it.
const ZOOM_STEPS: [f32; 14] = [
    0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0,
];
/// The largest step. Servo accepts more (the protocol allows up to 500 %), but
/// the wheel stops at 400 %, the largest browser step in the list.
const MAX_ZOOM: f32 = 4.0;

/// G5.3: what the page tools Scripts button runs. It only reads the page and
/// writes the list to the console, and the host sends that back to the panel,
/// so the list arrives the same way a page's own messages do.
const LIST_SCRIPTS_SCRIPT: &str = r#"(() => {
  const scripts = Array.from(document.scripts);
  console.log("Page tools: " + scripts.length + " script element(s)");
  scripts.slice(0, 100).forEach((element, index) => {
    const where = element.src || "(inline, " + (element.textContent || "").length + " chars)";
    console.log("  " + (index + 1) + ". " + where);
  });
  if (scripts.length > 100) console.log("  … " + (scripts.length - 100) + " more");
  const sheets = Array.from(document.styleSheets).map((sheet) => sheet.href).filter(Boolean);
  console.log("Page tools: " + sheets.length + " style sheet(s)");
  sheets.slice(0, 50).forEach((href, index) => console.log("  " + (index + 1) + ". " + href));
})();"#;

/// G5.4: what the Elements tab reads. It walks the document once, numbers every
/// element and returns the tree as JSON; `window.__foxiumNodes` keeps the
/// elements so the styles request can find the one the user clicked.
const DOM_TREE_SCRIPT: &str = r##"(function () {
  var LIMIT = 4000;
  var nodes = [];
  function name(el) {
    var tag = (el.tagName || el.nodeName || "?").toLowerCase();
    var id = el.id ? "#" + el.id : "";
    var cls = (el.getAttribute && el.getAttribute("class") || "").trim();
    var parts = cls ? cls.split(/\s+/).slice(0, 3) : [];
    return tag + id + (parts.length ? "." + parts.join(".") : "");
  }
  function textOf(el) {
    var out = "";
    for (var c = el.firstChild; c; c = c.nextSibling) {
      if (c.nodeType === 3 && c.nodeValue && c.nodeValue.trim()) out += " " + c.nodeValue.trim();
      if (out.length > 70) break;
    }
    return out.replace(/\s+/g, " ").trim().slice(0, 70);
  }
  function walk(node, depth) {
    if (!node || depth > 14 || nodes.length >= LIMIT) return null;
    if (node.nodeType === 3) {
      if (!node.nodeValue || !node.nodeValue.trim()) return null;
      var t = nodes.length;
      nodes.push(node);
      return { i: t, label: "text", type: "text", text: node.nodeValue.trim().slice(0, 80), kids: [] };
    }
    if (node.nodeType === 8) {
      var c = nodes.length;
      nodes.push(node);
      return { i: c, label: "comment", type: "comment", text: (node.nodeValue || "").slice(0, 60), kids: [] };
    }
    if (node.nodeType !== 1) return null;
    // Foxium's own marks (the selection highlight, the page menu) are not
    // part of the page, so the tree does not show them.
    var id = node.id || "";
    if (id === "__foxium_highlight__" || id === "__foxium_menu__") return null;
    var index = nodes.length;
    nodes.push(node);
    var out = { i: index, label: name(node), type: "element", text: textOf(node), kids: [] };
    var child = node.firstChild;
    while (child && nodes.length < LIMIT) {
      var kid = walk(child, depth + 1);
      if (kid) out.kids.push(kid);
      child = child.nextSibling;
    }
    return out;
  }
  window.__foxiumNodes = nodes;
  try {
    return JSON.stringify(walk(document.documentElement, 0));
  } catch (error) {
    return "";
  }
})()"##;

/// What the Application tab reads: local storage, session storage, cookies.
const STORAGE_SCRIPT: &str = r##"(function () {
  function dump(store) {
    var out = {};
    try {
      for (var i = 0; i < store.length; i += 1) {
        var key = store.key(i);
        out[key] = String(store.getItem(key));
      }
    } catch (error) {
      out["(error)"] = String(error);
    }
    return out;
  }
  var result = { local: dump(window.localStorage), session: dump(window.sessionStorage), cookies: "" };
  try { result.cookies = document.cookie; } catch (error) { result.cookies = String(error); }
  return JSON.stringify(result);
})()"##;

/// The most characters of one element's HTML that the Edit HTML window opens
/// with. A larger element is edited from its start only.
pub const MAX_EDIT_HTML: usize = 400_000;

/// The script that reads everything the Elements view shows for one node: its
/// label, its attributes, its box model, the style sheet rules that match it,
/// and the computed values.
///
/// The rules are the page's own: `document.styleSheets` is read in the page,
/// and each selector is tested with `el.matches`. Nothing is guessed from the
/// computed values, so a rule that does not match never appears.
fn style_script(index: usize) -> String {
    format!(
        r##"(function () {{
  var el = window.__foxiumNodes && window.__foxiumNodes[{index}];
  if (!el) return JSON.stringify({{ missing: 1 }});
  // A text or comment node has no box and no attributes: it is shown in the
  // tree, but the page gives it no styles.
  if (!el.getBoundingClientRect || !el.attributes) return JSON.stringify({{ notElement: 1 }});
  var box = el.getBoundingClientRect();
  var style = getComputedStyle(el);
  window.__foxiumCssOff = window.__foxiumCssOff || {{}};
  function num(text) {{
    var value = parseFloat(text);
    return isFinite(value) ? Math.round(value * 100) / 100 : 0;
  }}
  var names = ["display", "position", "width", "height", "margin", "padding", "border",
    "box-sizing", "font-family", "font-size", "font-weight", "line-height", "color",
    "background-color", "text-align", "overflow", "opacity", "z-index"];
  var styles = {{}};
  for (var i = 0; i < names.length; i += 1) {{
    styles[names[i]] = style.getPropertyValue(names[i]);
  }}
  var attrs = [];
  for (var a = 0; a < el.attributes.length; a += 1) {{
    attrs.push([el.attributes[a].name, el.attributes[a].value]);
  }}
  var classes = (el.getAttribute("class") || "").trim().split(/\s+/).filter(Boolean).slice(0, 3);
  function labelOf(node) {{
    if (!node || !node.tagName) return "node";
    var cls = (node.getAttribute("class") || "").trim().split(/\s+/).filter(Boolean).slice(0, 2);
    return (node.tagName || "?").toLowerCase() + (node.id ? "#" + node.id : "")
      + (cls.length ? "." + cls.join(".") : "");
  }}
  var label = labelOf(el);
  var layout = {{
    margin: [num(style.marginTop), num(style.marginRight), num(style.marginBottom), num(style.marginLeft)],
    border: [num(style.borderTopWidth), num(style.borderRightWidth), num(style.borderBottomWidth), num(style.borderLeftWidth)],
    padding: [num(style.paddingTop), num(style.paddingRight), num(style.paddingBottom), num(style.paddingLeft)],
    width: Math.round(box.width),
    height: Math.round(box.height)
  }};
  layout.content = [
    Math.max(0, layout.width - layout.border[1] - layout.border[3]
      - layout.padding[1] - layout.padding[3]),
    Math.max(0, layout.height - layout.border[0] - layout.border[2]
      - layout.padding[0] - layout.padding[2])
  ];
  // The declarations of one rule, with the ones the developer turned off kept
  // as "off": their value stays in the list, and the rule itself does not have
  // them, so the change really reaches the page.
  function declarations(declStyle, key) {{
    var out = [];
    var off = window.__foxiumCssOff[key] || {{}};
    for (var d = 0; d < declStyle.length && out.length < 40; d += 1) {{
      var name = declStyle[d];
      var value = declStyle.getPropertyValue(name);
      if (!value) continue;
      out.push([name, value, declStyle.getPropertyPriority(name), true]);
    }}
    for (var name in off) {{
      if (out.length >= 40) break;
      out.push([name, off[name][0], off[name][1], false]);
    }}
    return out;
  }}
  function ruleStyle(rule) {{
    return rule.style ? rule.style : null;
  }}
  var rules = [];
  var custom = [];
  var seen = {{}};
  function customOf(declStyle) {{
    if (!declStyle) return;
    for (var d = 0; d < declStyle.length; d += 1) {{
      var name = declStyle[d];
      if (name.indexOf("--") !== 0) continue;
      var value = declStyle.getPropertyValue(name);
      if (value) custom.push([name, value]);
    }}
  }}
  function scan(rulesList, source, sheetIndex, path, from, limit) {{
    if (!rulesList) return;
    for (var r = 0; r < rulesList.length && rules.length < limit; r += 1) {{
      var rule = rulesList[r];
      var here = path.concat([r]);
      if (rule.selectorText && ruleStyle(rule)) {{
        customOf(ruleStyle(rule));
        var selectorText = rule.selectorText;
        var parts = selectorText.split(",");
        var hit = false;
        for (var p = 0; p < parts.length; p += 1) {{
          var selector = parts[p].trim();
          if (!selector) continue;
          try {{ if (el.matches(selector)) {{ hit = true; selectorText = selector; break; }} }}
          catch (error) {{}}
        }}
        if (hit) {{
          // The same key `CssEdit::target` writes: sheet and path, or
          // `inline`. A declaration that is turned off is kept under it.
          var key = sheetIndex + "|" + here.join(".");
          var id = key;
          if (!seen[id]) {{
            seen[id] = 1;
            rules.push({{
              selector: selectorText,
              source: source,
              sheet: sheetIndex,
              path: here,
              editable: true,
              from: from,
              decls: declarations(rule.style, key)
            }});
          }}
        }}
      }} else if (rule.cssRules) {{
        var kind = rule.conditionText ? "@media " + rule.conditionText
          : (rule.name ? "@" + rule.name : "group rule");
        scan(rule.cssRules, source + " \u00b7 " + kind, sheetIndex, here, from, limit);
      }}
    }}
  }}
  function canRead(sheet) {{
    try {{ return !!sheet.cssRules; }} catch (error) {{ return false; }}
  }}
  var sheets = document.styleSheets;
  var unreadable = 0;
  for (var s = 0; s < sheets.length && rules.length < 30; s += 1) {{
    var sheet = sheets[s];
    if (!canRead(sheet)) {{ unreadable += 1; continue; }}
    var source = sheet.href ? sheet.href : "<style> #" + (s + 1);
    try {{ scan(sheet.cssRules, source, s, [], "", 30); }} catch (error) {{ unreadable += 1; }}
  }}
  // The element's own style attribute is a rule too, and it comes first: it
  // wins over every sheet rule of the same weight.
  rules.unshift({{
    selector: "element.style",
    source: "inline",
    sheet: null,
    path: [],
    editable: true,
    from: "",
    decls: declarations(el.style, "inline")
  }});
  customOf(el.style);
  // An inherited value is a declaration of an ancestor rule whose property
  // the element itself does not set and whose computed value is still the
  // ancestor's: that is what "inherited from body" means, and it is checked
  // against the two computed values, never assumed.
  var inherited = 0;
  var node = el.parentElement;
  var depth = 0;
  while (node && depth < 6 && rules.length < 40) {{
    var from = labelOf(node) + (node === document.body ? "" : "");
    var wanted = ["color", "font-family", "font-size", "font-weight", "line-height",
      "text-align", "text-transform", "letter-spacing", "visibility", "cursor"];
    for (var s2 = 0; s2 < sheets.length && rules.length < 40; s2 += 1) {{
      if (!canRead(sheets[s2])) continue;
      var list = sheets[s2].cssRules;
      for (var r2 = 0; r2 < list.length && rules.length < 40; r2 += 1) {{
        var rule2 = list[r2];
        if (!rule2.selectorText || !ruleStyle(rule2)) continue;
        var hit2 = false;
        try {{ hit2 = node.matches(rule2.selectorText); }} catch (error) {{ hit2 = false; }}
        if (!hit2) continue;
        var picked = [];
        for (var d2 = 0; d2 < rule2.style.length; d2 += 1) {{
          var prop = rule2.style[d2];
          if (wanted.indexOf(prop) < 0) continue;
          if (el.style.getPropertyValue(prop)) continue;
          var mine = style.getPropertyValue(prop);
          var theirs = getComputedStyle(node).getPropertyValue(prop);
          if (mine && mine === theirs) picked.push([prop, rule2.style.getPropertyValue(prop), "", true]);
        }}
        if (!picked.length) continue;
        var hid = sheets[s2] + "?" + s2 + "|" + r2;
        if (seen[hid]) continue;
        seen[hid] = 1;
        rules.push({{
          selector: rule2.selectorText,
          source: (sheets[s2].href ? sheets[s2].href : "<style> #" + (s2 + 1)),
          sheet: s2,
          path: [r2],
          editable: true,
          from: from,
          decls: picked
        }});
        inherited += 1;
      }}
    }}
    node = node.parentElement;
    depth += 1;
  }}
  return JSON.stringify({{
    label: label.slice(0, 160),
    attrs: attrs.slice(0, 100),
    layout: layout,
    box: {{ x: Math.round(box.left), y: Math.round(box.top), w: Math.round(box.width), h: Math.round(box.height),
      scrollX: Math.round(window.scrollX), scrollY: Math.round(window.scrollY) }},
    rules: rules,
    inherited: inherited,
    custom: custom.slice(0, 20),
    sheets: {{ total: sheets.length, unreadable: unreadable }},
    styles: styles,
    outer: (el.outerHTML || "").slice(0, 400000)
  }});
}})()"##
    )
}

/// The script that marks one node in the page, so the user sees which element
/// the tree has selected. It draws one box over the element and takes no
/// pointer event, so the page keeps working.
fn highlight_script(index: usize) -> String {
    format!(
        r##"(function () {{
  var ID = "__foxium_highlight__";
  var old = document.getElementById(ID);
  if (old) old.remove();
  var el = window.__foxiumNodes && window.__foxiumNodes[{index}];
  if (!el || !el.getBoundingClientRect) return "";
  var box = el.getBoundingClientRect();
  var mark = document.createElement("div");
  mark.id = ID;
  mark.setAttribute("aria-hidden", "true");
  mark.style.cssText = "position:fixed;z-index:2147483647;pointer-events:none;box-sizing:border-box;"
    + "border:1px solid #ff7a1a;background:rgba(255,122,26,0.15);"
    + "left:" + box.left + "px;top:" + box.top + "px;width:" + box.width + "px;height:" + box.height + "px";
  (document.body || document.documentElement).appendChild(mark);
  return "";
}})()"##
    )
}

/// The style object of the rule a `CssEdit` names, as JavaScript. The path is
/// walked with `cssRules`, so `[1, 0]` is the first rule of the second block.
fn rule_style_js(sheet: Option<usize>, path: &[usize]) -> String {
    match sheet {
        // The element's own style attribute.
        None => "(el.style)".to_string(),
        Some(sheet) => {
            let mut text = format!("(document.styleSheets[{sheet}]");
            for index in path {
                text.push_str(&format!(".cssRules[{index}]"));
            }
            format!("{text}.style)")
        }
    }
}

/// The rule object itself, for `selectorText`.
fn rule_js(sheet: usize, path: &[usize]) -> String {
    let mut text = format!("document.styleSheets[{sheet}]");
    for index in path {
        text.push_str(&format!(".cssRules[{index}]"));
    }
    text
}

/// The script that makes one CSS change in the page.
///
/// Every change goes to the rule the developer picked, in the page itself:
/// `setProperty`, `removeProperty`, `selectorText` and `classList` are the
/// page's own API. The engine re-parses the value and refills the style, so
/// the screen changes at once. A declaration that is turned off is kept in
/// `window.__foxiumCssOff`, keyed by rule and name, so it can come back.
///
/// The script answers with what the page holds after the change. The panel
/// reports that answer, so a refused change is never shown as a success.
/// `index` is the element the Styles view shows; an inline rule needs it.
fn css_edit_script(edit: &CssEdit, index: usize) -> String {
    fn quote(text: &str) -> String {
        serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
    }
    let node = if index == usize::MAX { 0 } else { index };
    let head = format!(
        r##"var el = window.__foxiumNodes && window.__foxiumNodes[{node}];
  function same(a, b) {{
    return String(a).replace(/\s+/g, "").toLowerCase() === String(b).replace(/\s+/g, "").toLowerCase();
  }}
  function report(ok, note, got) {{
    return JSON.stringify({{ foxium: "css", ok: !!ok, note: String(note || ""), got: String(got || "") }});
  }}"##
    );
    // An inline rule is the element's own style attribute, so it needs the
    // element; a style sheet rule is found from its sheet and path alone.
    let guard = |sheet: Option<usize>| {
        if sheet.is_none() {
            "if (!el || !el.style) return report(false, \"the element is gone\", \"\"); "
        } else {
            ""
        }
    };
    let body = match edit {
        CssEdit::SetDeclaration {
            sheet,
            path,
            name,
            value,
        } => {
            let style = rule_style_js(*sheet, path);
            let guard = guard(*sheet);
            let name = quote(name);
            let value = quote(value);
            format!(
                "{guard}var style = {style}; var before = style.getPropertyValue({name}); \
                 var wanted = {value}; \
                 if (!wanted.trim()) style.removeProperty({name}); \
                 else style.setProperty({name}, wanted); \
                 var after = style.getPropertyValue({name}); \
                 if (!wanted.trim()) {{
                   if (after) return report(false, \"the rule still holds that declaration\", after);
                   return report(true, \"\", \"\");
                 }}
                 if (!after) return report(false, \"the engine did not take that declaration\", \"\");
                 if (after === before && !same(after, wanted)) {{
                   return report(true, \"the rule kept its old value\", after);
                 }}
                 return report(true, \"\", after);"
            )
        }
        CssEdit::RemoveDeclaration { sheet, path, name } => {
            let style = rule_style_js(*sheet, path);
            let guard = guard(*sheet);
            let name = quote(name);
            format!(
                "{guard}var style = {style}; style.removeProperty({name}); \
                 var after = style.getPropertyValue({name}); \
                 if (after) return report(false, \"the rule still holds that declaration\", after); \
                 return report(true, \"\", \"\");"
            )
        }
        CssEdit::SetEnabled {
            sheet,
            path,
            name,
            enabled,
        } => {
            let style = rule_style_js(*sheet, path);
            let guard = guard(*sheet);
            let target = quote(&edit.target());
            let name = quote(name);
            if *enabled {
                format!(
                    "{guard}var style = {style}; \
                     var reg = window.__foxiumCssOff = window.__foxiumCssOff || {{}}; \
                     var rule = reg[{target}] || {{}}; var old = rule[{name}]; \
                     if (!old) return report(false, \"no saved value for that declaration\", \"\"); \
                     style.setProperty({name}, old[0], old[1] || \"\"); delete rule[{name}]; \
                     var after = style.getPropertyValue({name}); \
                     if (!after) return report(false, \"the engine did not take the declaration back\", \"\"); \
                     return report(true, \"\", after);"
                )
            } else {
                format!(
                    "{guard}var style = {style}; \
                     var reg = window.__foxiumCssOff = window.__foxiumCssOff || {{}}; \
                     reg[{target}] = reg[{target}] || {{}}; \
                     reg[{target}][{name}] = [style.getPropertyValue({name}), style.getPropertyPriority({name})]; \
                     style.removeProperty({name}); \
                     var after = style.getPropertyValue({name}); \
                     if (after) return report(false, \"the declaration is still on\", after); \
                     return report(true, \"\", \"\");"
                )
            }
        }
        CssEdit::SetSelector {
            sheet,
            path,
            selector,
        } => {
            let rule = rule_js(*sheet, path);
            let selector = quote(selector);
            // The engine keeps the old selector when the new one does not
            // parse, so the answer says which one the page holds now.
            format!(
                "var rule = {rule}; if (!rule) return report(false, \"the rule is gone\", \"\"); \
                 var before = rule.selectorText; rule.selectorText = {selector}; \
                 var after = rule.selectorText; \
                 if (!after) return report(false, \"the engine refused that selector\", \"\"); \
                 if (after === before && !same(after, {selector})) {{
                   return report(false, \"the engine refused that selector\", after);
                 }}
                 return report(true, \"\", after);"
            )
        }
        CssEdit::ToggleClass { name, .. } => {
            let name = quote(name);
            format!(
                "if (!el || !el.classList) return report(false, \"the element is gone\", \"\"); \
                 el.classList.toggle({name}); \
                 return report(true, \"\", el.classList.contains({name}) ? \"on\" : \"off\");"
            )
        }
    };
    format!("(function () {{ {head}\n  {body}\n}})()")
}

/// The script that makes one change to the page. Every name, value and piece
/// of HTML is JSON-escaped, so it can never end the script it is in.
fn edit_script(edit: &NodeEdit) -> String {
    fn quote(text: &str) -> String {
        serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
    }
    let (index, body) = match edit {
        // An empty value sets an empty attribute, as Chrome does; only
        // `RemoveAttr` removes one.
        NodeEdit::SetAttr {
            index,
            name,
            value,
        } => (
            *index,
            format!("el.setAttribute({}, {})", quote(name), quote(value)),
        ),
        NodeEdit::RemoveAttr { index, name } => {
            (*index, format!("el.removeAttribute({})", quote(name)))
        }
        NodeEdit::Remove { index } => (*index, "el.remove()".to_string()),
        NodeEdit::AddChild { index, tag } => (
            *index,
            format!(
                "var kid = document.createElement({}); el.appendChild(kid);",
                quote(tag)
            ),
        ),
        NodeEdit::ReplaceHtml { index, html } => {
            let html: String = html.chars().take(MAX_EDIT_HTML).collect();
            (*index, format!(
                "var t = document.createElement(\"template\"); t.innerHTML = {}; \
                 if (!t.content.firstChild) {{ console.error(\"Foxium: that HTML has no element\"); }} \
                 else {{ el.replaceWith(t.content); }}",
                quote(&html)
            ))
        }
    };
    format!(
        "(function () {{ try {{ var el = window.__foxiumNodes && window.__foxiumNodes[{index}]; \
         if (!el) return \"no element\"; {body}; return \"ok\"; }} \
         catch (error) {{ return \"refused: \" + error; }} }})()"
    )
}

/// What one click on a toolbar button does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ActionClick {
    /// The button declares a popup: open it, and send no click event.
    Popup(String),
    /// No popup: this click event reaches the extension.
    Event(&'static str),
}

/// Decides a toolbar click from the button the extension registered.
///
/// G7.2: a popup wins over the event, and a `page_action` button reports
/// `pageAction.onClicked`. A button that Foxium cannot read is treated as a
/// plain `action` button.
fn action_click(button: Option<&ActionButton>) -> ActionClick {
    match button {
        Some(button) => match button.state.popup.as_deref() {
            Some(path) if !path.is_empty() => ActionClick::Popup(path.to_string()),
            _ if button.state.page_action => ActionClick::Event("pageAction.onClicked"),
            _ => ActionClick::Event("action.onClicked"),
        },
        None => ActionClick::Event("action.onClicked"),
    }
}

/// One extension keyboard shortcut that this browser bound.
#[derive(Debug, Clone)]
struct CommandBinding {
    extension_id: String,
    command: String,
    ctrl: bool,
    shift: bool,
    alt: bool,
    key: gdk::Key,
    /// True for `_execute_action`: the shortcut clicks the toolbar button of
    /// the extension instead of sending `commands.onCommand`.
    opens_action: bool,
}

/// Parses a `commands.suggested_key` such as `Ctrl+Shift+Y` into its parts.
/// `None` for a key this build cannot bind, so the shortcut is reported and
/// not silently bound to something else.
fn parse_command_key(text: &str) -> Option<(bool, bool, bool, gdk::Key)> {
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
    let key_name = parts.pop()?;
    for part in parts {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            "alt" | "option" => alt = true,
            // A Mac key or a browser key is not a shortcut this build binds.
            _ => return None,
        }
    }
    let key_name = match key_name.to_ascii_lowercase().as_str() {
        "comma" => "comma".to_string(),
        "period" => "period".to_string(),
        "space" => "space".to_string(),
        "pageup" => "Page_Up".to_string(),
        "pagedown" => "Page_Down".to_string(),
        "insert" => "Insert".to_string(),
        "delete" => "Delete".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "tab" => "Tab".to_string(),
        "escape" => "Escape".to_string(),
        other => other.to_string(),
    };
    let key = gdk::Key::from_name(&key_name).or_else(|| gdk::Key::from_name(&key_name.to_ascii_lowercase()))?;
    if key == gdk::Key::VoidSymbol {
        return None;
    }
    // The manifest writes `Y`; a key event carries `y` with Shift held. One
    // case, so a manifest shortcut and a real key compare equal.
    Some((ctrl, shift, alt, key.to_lower()))
}

/// A `tabs.sendMessage` that is waiting for the content script's answer.
///
/// The caller is either a background context or an extension document, and
/// the answer goes back to the context that asked.
enum PendingAnswer {
    Background {
        extension_id: String,
        request_id: String,
    },
    Document {
        document: Rc<extension_document::Document>,
        call: bridge::BridgeCall,
    },
}

pub struct BrowserWindow {
    pub window: gtk4::ApplicationWindow,
    pub model: RefCell<TabModel>,
    pub tab_strip: TabStrip,
    pub toolbar: Toolbar,
    pub status: Rc<StatusBar>,
    pub theme: Rc<ThemeManager>,
    pub content: gtk4::Box,
    pub bookmarks: BookmarksBar,
    pub bookmarks_bar: gtk4::Revealer,
    /// G5.2: the one-click install bar, shown on an add-on page of a store.
    pub store_bar: gtk4::Revealer,
    store_label: gtk4::Label,
    store_install: gtk4::Button,
    store_dismiss: gtk4::Button,
    /// What the bar offers right now, or `None` while it is hidden.
    store_offer: RefCell<Option<StoreTarget>>,
    /// The page whose offer the user dismissed, so refresh does not bring it
    /// back until another page loads.
    store_dismissed: RefCell<Option<String>>,
    /// G5.3: the page tools panel under the page: console messages and script
    /// errors of each tab.
    pub page_tools: PageTools,
    /// G6.1: the developer tools session of every tab. A tab has one while it
    /// is open; its requests and their numbers die with the tab.
    devtools: devtools::Sessions,
    /// G6.2: the `scripting.executeScript` calls that wait for the page's
    /// answer. The result is read back in a second step, keyed by tag.
    script_calls: RefCell<HashMap<String, bridge::BridgeCall>>,
    /// G7: who waits for each of those answers, so a background call is settled
    /// in its own context and not in a page.
    script_owners: RefCell<HashMap<String, extension_api::Caller>>,
    /// G8 M13: the document generation of each tab, so a frame list from an
    /// older document never injects into a new one.
    frame_generation: RefCell<HashMap<u64, u64>>,
    /// G8 M13: frame list queries that wait for an answer, keyed by tag.
    frame_queries: RefCell<HashMap<String, (u64, u64, RunAt)>>,
    frame_query_counter: Cell<u64>,
    /// G7.2: the Developer tools block patterns, kept apart from the extension
    /// network rules so one list never erases the other.
    devtools_blocks: RefCell<Vec<String>>,
    /// G7.2: what the page said under the pointer when the menu opened, so a
    /// picked row names the real link, image and selection.
    pending_menu_target: RefCell<Option<ClickTarget>>,
    /// G7.2: the one timer that waits for the earliest extension alarm.
    alarm_source: RefCell<Option<glib::SourceId>>,
    /// G8 Update 3: the one timer that stops idle service workers.
    worker_idle_source: RefCell<Option<glib::SourceId>>,
    /// G7.2: the extension keyboard shortcuts that work in this run.
    commands: RefCell<Vec<CommandBinding>>,
    /// G7: the open popup and options documents of the enabled extensions.
    documents: RefCell<Vec<Rc<extension_document::Document>>>,
    /// The number of the last document surface.
    document_counter: Cell<u64>,
    /// Where the engine of a document finds `foxium-host` and its profile.
    engine_dir: PathBuf,
    /// G6.4: the deliveries of a background message that still wait for the
    /// answer of a content script: delivery id -> (extension, request id).
    pending_messages: RefCell<HashMap<String, PendingAnswer>>,
    /// G6.4: the extensions that already heard `runtime.onStartup` in this run.
    session_started: RefCell<Vec<String>>,
    /// G6.4: the number of the last message delivery.
    message_counter: Cell<u64>,
    pub status_bar: gtk4::Revealer,
    pub page_host: gtk4::Box,
    /// The engine host. One host at a time; the slot enforces it.
    engine: Engine,
    /// True while the page, not the chrome, has the keyboard.
    page_focused: Cell<bool>,
    /// Keys whose press went to the page, so only those releases do. Stored as
    /// the mapped key name: GDK may report a press and its release under two
    /// different keyvals (Tab and ISO_Left_Tab).
    forwarded_keys: RefCell<input::Pressed>,
    /// When the last navigation was requested, for the G4.1 stage timings.
    nav_start: Cell<Option<std::time::Instant>>,
    /// True while the AltGr key is down, so brackets work on European layouts.
    alt_graph: Cell<bool>,
    crash: CrashPanel,
    /// The startup view, shown while no host window covers the page area.
    startup: StartupView,
    /// A crash never restarts on its own; only the user starts a new host.
    auto_started: Cell<bool>,
    /// Where the pointer is inside the page, in device pixels, or `None` when
    /// it is not over the page. A wheel event carries no position, so it uses
    /// this one; it is `None` as soon as the pointer leaves the page, so a
    /// wheel over the chrome is never sent to the page (G3.1).
    pointer_at: Cell<Option<(f64, f64)>>,

    // ------------------------------------------------------------- G4 stores
    /// The profile every store writes to.
    pub profile: Rc<Profile>,
    /// Settings, also the search engine and the theme source.
    pub settings: RefCell<Settings>,
    pub bookmark_store: Rc<RefCell<Bookmarks>>,
    pub history: Rc<RefCell<History>>,
    pub downloads: Rc<RefCell<Downloads>>,
    pub shortcuts: Rc<RefCell<Shortcuts>>,
    /// Page zoom per website, restored on every navigation.
    zoom_store: Rc<RefCell<Zoom>>,
    /// Page zoom per tab. A tab keeps its own value while it lives.
    tab_zoom: RefCell<HashMap<u32, f32>>,
    /// Sound preferences: browser-wide mute and muted websites.
    audio_store: Rc<RefCell<AudioPreferences>>,
    /// Generated update of the toolbar speaker, so it never looks like a click.
    mute_guard: Cell<bool>,
    /// The menu's sound switches, once the menu is built.
    menu_controls: RefCell<Option<Rc<menu::MenuControls>>>,
    /// True while the page, not the chrome, has the keyboard.
    /// G5: the installed extensions and their runtime state.
    pub extensions: Rc<Extensions>,
    /// The Foxium start page, shown in the page area while a tab has no page.
    newtab: NewTabView,
    /// Whether the engine surface is currently mapped.
    page_visible: Cell<bool>,
    /// A viewport sync is already scheduled on the GTK idle queue.
    viewport_pending: Cell<bool>,
    /// Generated notification for the star, so a refresh never saves a bookmark.
    star_guard: Cell<bool>,
    /// Cancel flag of every running download, by record id.
    download_cancels: RefCell<HashMap<u64, Arc<AtomicBool>>>,
    /// Progress of the download workers, read on the GTK loop.
    download_tx: async_channel::Sender<(u64, Progress)>,

    // ------------------------------------------------------------- G8.3
    /// The browser-owned permission records of this window. Extensions keep
    /// their own, at install time; the two never share a record.
    permissions: crate::permissions::Permissions,
    /// True while the page of [`BrowserWindow::fullscreen_tab`] holds the
    /// window's fullscreen state.
    fullscreen: Cell<bool>,
    /// The tab whose page is fullscreen. `0` while nothing is.
    fullscreen_tab: Cell<u64>,
    /// The header bar, so fullscreen can take it away and put it back.
    titlebar: gtk4::HeaderBar,
    /// G8.3: the parent X window the engine is attached to. A window manager
    /// can replace it when the window changes state, and the page then has to
    /// be attached again, not only resized.
    attached_parent: Cell<u64>,
    /// The permission prompt on screen, if one waits for the user.
    permission_prompt: RefCell<Option<PermissionPrompt>>,
    /// The requests that wait for the prompt on screen for the same origin and
    /// feature: one question answers all of them. The subject says which answer
    /// the request needs.
    permission_queue: RefCell<Vec<(u64, u64, PromptSubject)>>,
    /// G8.5: the GTK application, which owns the desktop notifications.
    application: gtk4::Application,
    /// G8.5: the desktop notification of each tab, so a closed tab takes its
    /// notification with it: tab id -> notification id.
    notifications: RefCell<HashMap<u64, String>>,
    /// G8.5: the number of the last notification, so each one has its own id.
    notification_counter: Cell<u64>,
    /// G8.5: the system location provider. It runs only while a document the
    /// user allowed waits for a position.
    geolocation: crate::geolocation::GeoClue,
    /// G8.5: the position requests that wait for the provider: request id -> tab.
    geo_requests: RefCell<HashMap<u64, u64>>,
    /// G8.5: the timer that answers a request the provider never answers.
    geo_timers: RefCell<HashMap<u64, glib::SourceId>>,
    /// G8.5: the running watches: watch id -> tab id.
    geo_watches: RefCell<HashMap<u64, u64>>,
}

/// One permission prompt that the user has not answered yet.
struct PermissionPrompt {
    window: gtk4::Window,
    origin: String,
    feature: String,
    remember: gtk4::CheckButton,
    /// The first request of the group; the rest wait in
    /// `permission_queue`.
    request_id: u64,
    tab_id: u64,
    subject: PromptSubject,
}

/// G8.4: the permission feature a `navigator.clipboard.readText()` needs.
const CLIPBOARD_READ: &str = "clipboard-read";

/// What one permission prompt answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptSubject {
    /// A permission a page asked Servo for (`navigator.permissions`).
    Permission,
    /// A clipboard read a page asked for (`navigator.clipboard.readText()`).
    Clipboard,
}

/// Builds the window and shows nothing yet. The caller calls `present()`.
pub fn build(
    app: &gtk4::Application,
    profile: Rc<Profile>,
    engine_dir: PathBuf,
) -> Rc<BrowserWindow> {
    // Every store is read once, here. A damaged file gives defaults plus a
    // notice; a newer file is left alone (see `store`).
    tracing::info!(profile = %profile.root().display(), "browser profile");
    let settings = Settings::load(&profile);
    let bookmarks = Bookmarks::load(&profile);
    let history = History::load(&profile);
    let downloads = Downloads::load(&profile);
    let shortcuts = Shortcuts::load(&profile);
    let zoom = Zoom::load(&profile);
    let audio = AudioPreferences::load(&profile);
    let extension_registry = Registry::load(&profile);
    let profile_for_extensions = profile.clone();
    let mut notices: Vec<Notice> = Vec::new();
    for notice in [
        settings.notice.clone(),
        bookmarks.notice.clone(),
        history.notice.clone(),
        downloads.notice.clone(),
        shortcuts.notice.clone(),
        zoom.notice.clone(),
        audio.notice.clone(),
        extension_registry.notice.clone(),
    ]
    .into_iter()
    .flatten()
    {
        tracing::warn!(message = %notice.message(), "profile notice");
        notices.push(notice);
    }

    let mut history = history.value;
    let mut settings = settings.value;

    // G5.2: with "Keep extensions after a restart" off, the saved list is not
    // loaded, so nothing from an earlier session runs again. The file stays on
    // disk: turning the switch on brings those extensions back.
    let extension_registry = if settings.keep_extensions {
        extension_registry.value
    } else {
        Registry::default()
    };
    let downloads = RefCell::new(downloads.value);
    let bookmark_store = RefCell::new(bookmarks.value);
    let shortcuts = RefCell::new(shortcuts.value);

    // The retention policy runs on every start, so a profile never grows past
    // it while the browser was closed.
    let pruned = history.prune(settings.history_days, settings.history_max, store::now());
    if pruned > 0 {
        tracing::info!(pruned, "history pruned at startup");
    }

    let window = gtk4::ApplicationWindow::builder()
        .application(app)
        .title("Foxium")
        .default_width(DEFAULT_WIDTH)
        .default_height(DEFAULT_HEIGHT)
        .build();
    window.set_size_request(MIN_WIDTH, MIN_HEIGHT);
    window.add_css_class("foxium-window");
    window.set_icon_name(Some(brand::ICON_NAME));

    let theme = Rc::new(ThemeManager::new());
    let settings_file = profile.root().join("settings.json");
    let env_theme = if settings_file.exists() {
        None
    } else {
        match std::env::var("FOXIUM_THEME").ok().as_deref() {
            Some("light") => Some(Theme::Light),
            Some("dark") => Some(Theme::Dark),
            Some("system") => Some(Theme::System),
            _ => None,
        }
    };
    let start_theme = env_theme.unwrap_or_else(|| theme_from_settings(&settings));
    theme.apply(start_theme, &window);
    apply_density(&window, settings.density);
    settings.theme = theme_choice(start_theme);

    // The tab strip lives in the GTK title bar, so the window manager moves and
    // resizes the window through GTK's own window controls.
    let header = gtk4::HeaderBar::new();
    header.add_css_class("foxium-headerbar");
    header.set_show_title_buttons(true);

    // The approved logo, transparent, straight from the embedded PNG.
    let mark = brand::logo(24);
    mark.add_css_class("brand");
    mark.set_tooltip_text(Some("Foxium"));
    header.pack_start(&mark);

    let tab_strip = TabStrip::new();
    header.set_title_widget(Some(&tab_strip.root));
    header.pack_end(&tab_strip.overflow);
    window.set_titlebar(Some(&header));

    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    content.add_css_class("content");
    window.set_child(Some(&content));

    let toolbar = Toolbar::new();
    content.append(&toolbar.root);

    let bookmarks = BookmarksBar::new();
    let bookmarks_bar = gtk4::Revealer::new();
    bookmarks_bar.set_transition_type(gtk4::RevealerTransitionType::SlideDown);
    bookmarks_bar.set_transition_duration(160);
    bookmarks_bar.set_child(Some(&bookmarks.root));
    bookmarks_bar.set_reveal_child(settings.show_bookmarks_bar);
    content.append(&bookmarks_bar);

    // G5.2: the install bar. It only appears on the add-on page of one of the
    // two stores, and installing from it is one click plus the manager's own
    // checks.
    let store_bar_root = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    store_bar_root.add_css_class("store-bar");
    let store_label = gtk4::Label::new(None);
    store_label.add_css_class("store-bar-label");
    store_label.set_xalign(0.0);
    store_label.set_hexpand(true);
    store_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    let store_install = gtk4::Button::with_label("Install");
    store_install.add_css_class("store-bar-install");
    let store_dismiss = gtk4::Button::with_label("Not now");
    store_dismiss.add_css_class("store-bar-dismiss");
    store_bar_root.append(&store_label);
    store_bar_root.append(&store_install);
    store_bar_root.append(&store_dismiss);
    let store_bar = gtk4::Revealer::new();
    store_bar.set_transition_type(gtk4::RevealerTransitionType::SlideDown);
    store_bar.set_transition_duration(160);
    store_bar.set_child(Some(&store_bar_root));
    store_bar.set_reveal_child(false);
    content.append(&store_bar);

    let page_host = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    page_host.add_css_class("page-host");
    page_host.set_vexpand(true);
    page_host.set_hexpand(true);

    // The page area holds the startup view or the crash panel. Both sit under
    // the engine window: the host window is an X child, so it covers them the
    // moment it maps. One child at a time is visible.
    let page_content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    page_content.set_vexpand(true);
    page_content.set_hexpand(true);

    let startup = StartupView::new();
    page_content.append(&startup.root);

    // The new-tab view is a sibling of the startup and crash views: exactly one
    // of the three is visible while the engine surface is hidden.
    let link: Rc<RefCell<Option<std::rc::Weak<BrowserWindow>>>> =
        Rc::new(RefCell::new(None));
    let newtab = NewTabView::new(NewTabActions {
        open: {
            let link = link.clone();
            Rc::new(move |url: String| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.navigate(&url);
                }
            })
        },
        add: {
            let link = link.clone();
            Rc::new(move |title: String, url: String| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.add_shortcut(&title, &url);
                }
            })
        },
        remove: {
            let link = link.clone();
            Rc::new(move |id: u64| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.remove_shortcut(id);
                }
            })
        },
    });
    page_content.append(&newtab.root);

    let crash = CrashPanel::new();
    page_content.append(&crash.root);

    page_host.append(&page_content);
    content.append(&page_host);

    // G5.4: the Developer tools panel sits under the page, above the status
    // bar. It is part of this window, so it cannot open off the screen.
    let page_tools = PageTools::new(PageToolsActions {
        dom: {
            let link = link.clone();
            Rc::new(move || {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.refresh_dom();
                }
            })
        },
        styles: {
            let link = link.clone();
            Rc::new(move |index: usize| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.inspect_styles(index);
                }
            })
        },
        edit: {
            let link = link.clone();
            Rc::new(move |edit: NodeEdit| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.apply_edit(edit);
                }
            })
        },
        css_edit: {
            let link = link.clone();
            Rc::new(move |edit: CssEdit| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.apply_css_edit(edit);
                }
            })
        },
        restyle: {
            let link = link.clone();
            Rc::new(move |index: usize| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.inspect_styles(index);
                }
            })
        },
        block: {
            let link = link.clone();
            Rc::new(move |patterns: Vec<String>| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.set_blocks(patterns);
                }
            })
        },
        storage: {
            let link = link.clone();
            Rc::new(move || {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.refresh_storage();
                }
            })
        },
        run: {
            let link = link.clone();
            Rc::new(move |code: String| {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.run_in_page(&code);
                }
            })
        },
        scripts: {
            let link = link.clone();
            Rc::new(move || {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.list_page_scripts();
                }
            })
        },
        clear: {
            let link = link.clone();
            Rc::new(move || {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.clear_page_log();
                }
            })
        },
        close: {
            let link = link.clone();
            Rc::new(move || {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.close_devtools();
                }
            })
        },
        took_focus: {
            let link = link.clone();
            Rc::new(move || {
                if let Some(window) = link.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    window.set_page_focus(false);
                }
            })
        },
    });
    content.append(&page_tools.root);

    let status = Rc::new(StatusBar::new());
    let status_bar = gtk4::Revealer::new();
    status_bar.set_child(Some(&status.root));
    status_bar.set_reveal_child(settings.show_status_bar);
    content.append(&status_bar);

    let (engine, engine_events) = Engine::new(engine::host_binary(), engine_dir.clone());
    // One channel for every download worker; messages carry the record id.
    let (download_tx, download_rx) = async_channel::unbounded::<(u64, Progress)>();
    // G8.5: the location provider reports on its own thread; this channel is
    // the only part that crosses, and the future below runs on the GTK loop.
    let (geo_events, geo_events_rx) = async_channel::unbounded::<crate::geolocation::GeoEvent>();

    let this = Rc::new(BrowserWindow {
        window,
        model: RefCell::new(TabModel::sample()),
        tab_strip,
        toolbar,
        status,
        theme,
        content,
        bookmarks,
        bookmarks_bar,
        store_bar,
        store_label,
        store_install,
        store_dismiss,
        store_offer: RefCell::new(None),
        store_dismissed: RefCell::new(None),
        page_tools,
        devtools: devtools::Sessions::default(),
        script_calls: RefCell::new(HashMap::new()),
        pending_messages: RefCell::new(HashMap::new()),
        session_started: RefCell::new(Vec::new()),
        message_counter: Cell::new(0),
        status_bar,
        page_host,
        engine,
        page_focused: Cell::new(false),
        forwarded_keys: RefCell::new(input::Pressed::default()),
        nav_start: Cell::new(None),
        alt_graph: Cell::new(false),
        crash,
        startup,
        auto_started: Cell::new(false),
        pointer_at: Cell::new(None),
        permissions: crate::permissions::Permissions::open(Some(profile.clone())),
        fullscreen: Cell::new(false),
        fullscreen_tab: Cell::new(0),
        attached_parent: Cell::new(0),
        titlebar: header.clone(),
        permission_prompt: RefCell::new(None),
        permission_queue: RefCell::new(Vec::new()),
        application: app.clone(),
        notifications: RefCell::new(HashMap::new()),
        notification_counter: Cell::new(0),
        geolocation: crate::geolocation::GeoClue::start(geo_events),
        geo_requests: RefCell::new(HashMap::new()),
        geo_timers: RefCell::new(HashMap::new()),
        geo_watches: RefCell::new(HashMap::new()),
        profile,
        settings: RefCell::new(settings),
        bookmark_store: Rc::new(bookmark_store),
        history: Rc::new(RefCell::new(history)),
        download_cancels: RefCell::new(HashMap::new()),
        script_owners: RefCell::new(HashMap::new()),
        frame_generation: RefCell::new(HashMap::new()),
        frame_queries: RefCell::new(HashMap::new()),
        frame_query_counter: Cell::new(0),
        devtools_blocks: RefCell::new(Vec::new()),
        pending_menu_target: RefCell::new(None),
        alarm_source: RefCell::new(None),
        worker_idle_source: RefCell::new(None),
        commands: RefCell::new(Vec::new()),
        documents: RefCell::new(Vec::new()),
        document_counter: Cell::new(0),
        engine_dir: engine_dir.clone(),
        download_tx,
        downloads: Rc::new(downloads),
        shortcuts: Rc::new(shortcuts),
        zoom_store: Rc::new(RefCell::new(zoom.value)),
        tab_zoom: RefCell::new(HashMap::new()),
        audio_store: Rc::new(RefCell::new(audio.value)),
        mute_guard: Cell::new(false),
        menu_controls: RefCell::new(None),
        extensions: Rc::new(Extensions::new(extension_registry, profile_for_extensions)),
        newtab,
        page_visible: Cell::new(false),
        viewport_pending: Cell::new(false),
        star_guard: Cell::new(false),
    });
    *link.borrow_mut() = Some(Rc::downgrade(&this));
    this.newtab.set_shortcuts(&this.shortcuts.borrow());
    this.extensions
        .set_persist(this.settings.borrow().keep_extensions);
    this.rebuild_bookmarks_bar();
    this.drain_downloads(download_rx);
    if let Some(first) = notices.first() {
        this.status.set_message(&first.message());
    }
    if let Some(homepage) = this.startup_url() {
        // The engine host starts a moment later; the URL is kept in the model
        // and restored when it attaches.
        let active = this.model.borrow().active().id;
        if let Some(tab) = this.model.borrow_mut().get_mut(active) {
            tab.url = homepage;
        }
    }

    let layout = PageLayout::new();
    {
        let weak = Rc::downgrade(&this);
        layout.set_callback(move |_, _| {
            if let Some(window) = weak.upgrade() {
                window.page_changed();
            }
        });
    }
    this.page_host.set_layout_manager(Some(layout.clone()));

    // Host events come from worker threads. The channel is the only Send part;
    // this future runs on the GTK main loop and owns the window access.
    {
        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            while let Ok(event) = engine_events.recv().await {
                let Some(window) = weak.upgrade() else { break };
                window.on_engine_event(event);
            }
        });
    }

    // G8.5: positions and provider failures arrive here, on the GTK loop, and
    // are answered to the engine from here.
    {
        let weak = Rc::downgrade(&this);
        glib::spawn_future_local(async move {
            while let Ok(event) = geo_events_rx.recv().await {
                let Some(window) = weak.upgrade() else { break };
                window.on_geo_event(event);
            }
        });
    }

    // G8.5: a click on a desktop notification focuses the tab that showed it.
    // The action is on the application, because that is what the notification
    // carries; a tab that is gone does nothing.
    {
        let action = gio::SimpleAction::new(
            "focus-tab",
            Some(u64::static_variant_type().as_ref()),
        );
        let weak = Rc::downgrade(&this);
        action.connect_activate(move |_, parameter| {
            let Some(tab_id) = parameter.and_then(|value| value.get::<u64>()) else {
                return;
            };
            if let Some(window) = weak.upgrade() {
                window.focus_tab_from_notification(tab_id);
            }
        });
        app.add_action(&action);
    }

    this.wire();
    this.refresh();
    this.start_extension_runtime();
    // G7.2: the extension chrome, its keys, its alarms and its network rules
    // start with the window. Each one reads live state, so a profile with no
    // extension pays nothing.
    this.refresh_extension_bar();
    this.refresh_extension_commands();
    this.schedule_alarms();
    this.sync_network_watch();
    this.apply_network_rules();
    this.log_metrics();
    this
}

impl BrowserWindow {
    /// The rectangle the engine host must cover. Stage G3 sends it.
    pub fn viewport(&self) -> Option<Viewport> {
        Viewport::from_widget(&self.page_host, &self.window)
    }

    // -------------------------------------------------------------- G4 data

    /// The URL the first tab should open at startup, when the user chose a
    /// homepage. `None` means the new-tab view.
    fn startup_url(&self) -> Option<String> {
        let settings = self.settings.borrow();
        if settings.startup != Startup::Homepage {
            return None;
        }
        settings.homepage_url().map(|url| url.to_string())
    }

    /// Applies and saves a settings change from the settings window.
    fn apply_settings(self: &Rc<Self>, settings: Settings) {
        let theme = theme_from_settings(&settings);
        self.theme.apply(theme, &self.window);
        apply_density(&self.window, settings.density);
        self.bookmarks_bar
            .set_reveal_child(settings.show_bookmarks_bar);
        self.status_bar.set_reveal_child(settings.show_status_bar);
        // G5.2: the switch decides whether extension changes reach the disk.
        self.extensions.set_persist(settings.keep_extensions);

        if let Err(error) = settings.save(&self.profile) {
            self.status
                .set_message(&format!("Could not save settings: {error}"));
        }
        *self.settings.borrow_mut() = settings;
    }

    /// Rebuilds the bookmarks bar from the store.
    fn rebuild_bookmarks_bar(self: &Rc<Self>) {
        let this = self.clone();
        let open: Rc<dyn Fn(String)> = Rc::new(move |url: String| this.navigate_to(&url));
        let this = self.clone();
        let manage: Rc<dyn Fn()> = Rc::new(move || this.open_bookmarks());
        self.bookmarks
            .rebuild(&self.bookmark_store.borrow(), &open, &manage);
    }

    /// Sets the star to the state of the active page without saving anything.
    fn refresh_star(self: &Rc<Self>) {
        let url = self.model.borrow().active().url.clone();
        let saved = !url.is_empty() && self.bookmark_store.borrow().bookmark_for(&url).is_some();
        self.star_guard.set(true);
        self.toolbar.star.set_active(saved);
        self.star_guard.set(false);
        self.toolbar.star.set_icon_name(if saved {
            "starred-symbolic"
        } else {
            "non-starred-symbolic"
        });
        self.toolbar.star.set_tooltip_text(Some(if saved {
            "Remove this bookmark (Ctrl+D)"
        } else {
            "Bookmark this page (Ctrl+D)"
        }));
    }

    /// Adds or removes a bookmark for the active page.
    fn toggle_bookmark(self: &Rc<Self>) {
        let (url, title) = {
            let model = self.model.borrow();
            let tab = model.active();
            (tab.url.clone(), tab.title.clone())
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            self.status
                .set_message("Only a web page can be bookmarked");
            self.refresh_star();
            return;
        }

        let outcome = self.bookmark_store.borrow_mut().toggle(&title, &url);
        let saved = self.bookmark_store.borrow().save(&self.profile);
        self.rebuild_bookmarks_bar();
        self.refresh_star();

        match (outcome, saved) {
            (_, Err(error)) => self
                .status
                .set_message(&format!("Could not save the bookmark: {error}")),
            (Toggle::Added(_), Ok(())) => self
                .status
                .set_message(&format!("Bookmarked {url} — Ctrl+D changes or removes it")),
            (Toggle::Removed, Ok(())) => self.status.set_message("Bookmark removed"),
        }
    }

    /// Saves a new shortcut tile and repaints the start page.
    fn add_shortcut(self: &Rc<Self>, title: &str, url: &str) {
        let mut url = url.trim().to_string();
        if !url.contains("://") {
            url = format!("https://{url}");
        }
        let title = if title.trim().is_empty() { url.clone() } else { title.trim().to_string() };
        self.shortcuts.borrow_mut().add(&title, &url);
        self.save_shortcuts();
        self.newtab.set_shortcuts(&self.shortcuts.borrow());
        self.status.set_message(&format!("Shortcut added: {title}"));
    }

    fn remove_shortcut(self: &Rc<Self>, id: u64) {
        if self.shortcuts.borrow_mut().remove(id) {
            self.save_shortcuts();
            self.newtab.set_shortcuts(&self.shortcuts.borrow());
            self.status.set_message("Shortcut removed");
        }
    }

    fn save_shortcuts(&self) {
        if let Err(error) = self.shortcuts.borrow().save(&self.profile) {
            self.status
                .set_message(&format!("Could not save shortcuts: {error}"));
        }
    }

    fn open_bookmarks(self: &Rc<Self>) {
        let this = self.clone();
        let changed: Rc<dyn Fn()> = Rc::new(move || {
            this.rebuild_bookmarks_bar();
            this.refresh_star();
        });
        let this = self.clone();
        let open: Rc<dyn Fn(String)> = Rc::new(move |url: String| this.navigate_to(&url));
        bookmarks_view::open(
            &self.window,
            self.bookmark_store.clone(),
            self.profile.clone(),
            bookmarks_view::Actions { changed, open },
        );
    }

    fn open_history(self: &Rc<Self>) {
        let open: Rc<dyn Fn(String)> = {
            let this = self.clone();
            Rc::new(move |url: String| this.navigate_to(&url))
        };
        let changed: Rc<dyn Fn()> = Rc::new(|| {});
        history_view::open(
            &self.window,
            self.history.clone(),
            self.profile.clone(),
            history_view::Actions { open, changed },
        );
    }

    fn open_downloads(self: &Rc<Self>) {
        let this = self.clone();
        let start: Rc<dyn Fn(String)> = Rc::new(move |url: String| {
            this.start_download(&url);
        });
        let this = self.clone();
        let cancel: Rc<dyn Fn(u64)> = Rc::new(move |id: u64| this.cancel_download(id));
        let show_in_folder: Rc<dyn Fn(String)> = Rc::new(|path: String| {
            let directory = std::path::Path::new(&path)
                .parent()
                .map(|parent| parent.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from(&path));
            match url::Url::from_file_path(&directory) {
                Ok(url) => {
                    let _ = gtk4::gio::AppInfo::launch_default_for_uri(
                        url.as_str(),
                        None::<&gtk4::gio::AppLaunchContext>,
                    );
                }
                Err(_) => tracing::warn!(%path, "the download folder cannot be opened"),
            }
        });
        let this = self.clone();
        let changed: Rc<dyn Fn()> = Rc::new(move || this.save_downloads());
        downloads_view::open(
            &self.window,
            self.downloads.clone(),
            self.profile.clone(),
            downloads_view::Actions {
                start,
                cancel,
                show_in_folder,
                changed,
            },
        );
    }

    // ------------------------------------------------------- G5 extensions

    /// Opens the Extension Manager.
    fn open_extensions(self: &Rc<Self>) {
        let changed: Rc<dyn Fn()> = {
            let this = self.clone();
            Rc::new(move || {
                this.close_documents_of_disabled();
                this.inject_all()
            })
        };
        let open_tabs: Rc<dyn Fn() -> usize> = {
            let this = self.clone();
            Rc::new(move || {
                this.model
                    .borrow()
                    .tabs()
                    .iter()
                    .filter(|tab| !tab.url.is_empty())
                    .count()
            })
        };
        let open_document: Rc<dyn Fn(String, bool) -> Result<(), String>> = {
            let this = self.clone();
            Rc::new(move |id: String, popup: bool| {
                let entry = this
                    .extensions
                    .get(&id)
                    .ok_or_else(|| "Foxium: unknown extension".to_string())?;
                if popup {
                    let path = extension_api::popup_document(&entry)
                        .ok_or_else(|| "Foxium: this extension has no popup".to_string())?;
                    this.open_extension_document(&entry, &path, true)
                } else {
                    this.open_options_document(&entry)
                }
            })
        };
        extensions_view::open(
            &self.window,
            self.extensions.clone(),
            extensions_view::Actions {
                changed,
                open_tabs,
                open_document,
            },
        );
    }

    // ------------------------------------------------- G6.4 extension runtime

    /// Starts the background contexts, once the window exists.
    ///
    /// The engine of the extension contexts belongs to the browser process and
    /// runs on this thread: the GTK main thread. If it cannot start, the
    /// browser still works; it just has no background contexts.
    fn start_extension_runtime(self: &Rc<Self>) {
        // G6.4.1: a context has a job queue, so a promise reaction runs instead
        // of crashing the process. See `docs/G6_4_1_RESULTS.md`.
        if !runtime::START_AT_BROWSER_START {
            return;
        }
        if let Err(problem) = crate::extensions::realm::start() {
            tracing::warn!(%problem, "no extension background context");
            return;
        }
        // G6.5: two warnings of earlier builds are no longer true, and an entry
        // keeps the warnings of its installation.
        if let Err(problem) = self.extensions.refresh_warnings() {
            tracing::warn!(%problem, "cannot update the stored extension warnings");
        }
        self.extensions.start_backgrounds();
        self.extension_tick();
    }

    /// One pass of the extension runtime: events, storage changes and the calls
    /// that the contexts made since the last pass.
    fn extension_tick(self: &Rc<Self>) {
        for (extension_id, event, payload) in self.extensions.take_events() {
            if self.extensions.wake_background(&extension_id) {
                if let Err(problem) = self
                    .extensions
                    .background_event(&extension_id, &event, &payload)
                {
                    self.extensions
                        .record_error(&format!("ext:{extension_id}"), &problem);
                }
            }
            // G6.5: a grant or a removal also reaches the content scripts of
            // the pages that already run this extension.
            if event.starts_with("permissions.") {
                let tag = format!("ext:{extension_id}");
                for tab_id in self.extensions.injected_tabs(&extension_id) {
                    let script = format!(
                        "window.__foxiumExtPermissionsChanged && window.__foxiumExtPermissionsChanged({}, {}, {});",
                        bridge::json_string(&extension_id),
                        bridge::json_string(&event),
                        bridge::json_string(&payload.to_string())
                    );
                    let _ = self.engine.evaluate_in_world(tab_id, &script, &tag, &extension_id);
                }
            }
        }
        // `runtime.onStartup`: once for each context of this browser run.
        for extension_id in self.extensions.background_ids() {
            if !self.extensions.is_background_running(&extension_id) {
                continue;
            }
            let first = {
                let mut done = self.session_started.borrow_mut();
                if done.iter().any(|seen| seen == &extension_id) {
                    false
                } else {
                    done.push(extension_id.clone());
                    true
                }
            };
            if first {
                let _ = self.extensions.background_event(
                    &extension_id,
                    "runtime.onStartup",
                    &serde_json::json!({}),
                );
            }
        }
        // `storage.onChanged` reaches the contexts and the pages of the
        // extension. A page that carries no content script is not touched.
        for (extension_id, area, changes) in self.extensions.take_storage_changes() {
            if self.extensions.wake_background(&extension_id) {
                let _ = self.extensions.background_event(
                    &extension_id,
                    "storage.onChanged",
                    &serde_json::json!({ "changes": changes, "area": area }),
                );
            }
            for tab_id in self.extensions.injected_tabs(&extension_id) {
                let script = format!(
                    "window.__foxiumExtStorageChanged && window.__foxiumExtStorageChanged({}, {}, {});",
                    bridge::json_string(&extension_id),
                    bridge::json_string(&changes.to_string()),
                    bridge::json_string(&area)
                );
                let _ = self.engine.evaluate_in_world(
                    tab_id,
                    &script,
                    &format!("ext:{extension_id}"),
                    &extension_id,
                );
            }
        }
        // The calls of the contexts. An answer can queue another call, so the
        // pass repeats; it is bounded, because a script cannot loop the browser
        // without end.
        for _ in 0..8 {
            let mut any = false;
            for extension_id in self.extensions.background_ids() {
                match self.extensions.background_step(&extension_id) {
                    Ok(calls) => {
                        for call in calls {
                            any = true;
                            self.handle_background_call(&extension_id, &call);
                        }
                    }
                    Err(problem) => {
                        self.extensions
                            .record_error(&format!("ext:{extension_id}"), &problem);
                        self.extensions.stop_background(&extension_id);
                    }
                }
            }
            if !any {
                break;
            }
        }
        // G6.5: a `permissions.request` that waits for the user. The call stays
        // open until the question is answered, so nothing is ever granted
        // without a click.
        for prompt in self.extensions.take_permission_prompts() {
            self.ask_permission(prompt);
        }
        self.schedule_worker_idle();
    }

    /// Shows one permission question and answers the call that asked.
    ///
    /// The text names every permission and says what it allows. "Allow" adds it
    /// to the registry; "Deny" answers the call with an error, as Chrome does.
    fn ask_permission(self: &Rc<Self>, prompt: crate::extension_host::PermissionPrompt) {
        use crate::extension_host::PromptTarget;
        let mut lines: Vec<String> = Vec::new();
        for name in &prompt.request.permissions {
            lines.push(format!(
                "• {name}: {}",
                crate::extensions::permissions::describe(name)
            ));
        }
        for origin in &prompt.request.origins {
            lines.push(format!(
                "• {origin}: {}",
                crate::extensions::permissions::describe_origin(origin)
            ));
        }
        let body = lines.join("\n");
        let window = self.clone();
        let question = prompt.clone();
        crate::views::extensions::ask_permission(
            &self.window,
            &format!("{} asks for more access", prompt.name),
            &body,
            move |allowed| {
                match window
                    .extensions
                    .settle_permission_prompt(&question, allowed)
                {
                    // A background call was answered already.
                    Ok(None) => {}
                    // A content script waits in its page.
                    Ok(Some(value)) => {
                        if let PromptTarget::Page { tab_id, call } = &question.target {
                            window.respond(*tab_id, call, true, value);
                        }
                    }
                    Err(problem) => {
                        let failure = serde_json::json!({ "message": problem });
                        if let PromptTarget::Page { tab_id, call } = &question.target {
                            window.respond(*tab_id, call, false, failure);
                        }
                    }
                }
                window.extension_tick();
            },
        );
    }

    /// One `chrome.*` call of a background context. The storage and permission
    /// calls were answered by [`crate::extension_host::Extensions::background_step`];
    /// the messaging calls end here.
    fn handle_background_call(self: &Rc<Self>, extension_id: &str, call: &runtime::Call) {
        let no_receiver = |message: &str| serde_json::json!({ "message": message });
        let missing = "Could not establish connection. Receiving end does not exist.";
        // G7: the services a background context may use answer through the same
        // dispatcher the page bridge uses.
        if extension_api::is_service_api(&call.api) {
            let Some(entry) = self.extensions.get(extension_id) else {
                let _ = self.extensions.background_answer(
                    extension_id,
                    &call.request_id,
                    false,
                    &no_receiver("Foxium: unknown extension"),
                );
                return;
            };
            match self.service_call(
                &entry,
                extension_api::Caller::Background,
                &call.api,
                &call.args,
                &call.request_id,
            ) {
                Some(Ok(extension_api::Reply::Value(value))) => {
                    let _ = self
                        .extensions
                        .background_answer(extension_id, &call.request_id, true, &value);
                }
                Some(Ok(extension_api::Reply::Later)) => {}
                Some(Err(message)) => {
                    let _ = self.extensions.background_answer(
                        extension_id,
                        &call.request_id,
                        false,
                        &no_receiver(&message),
                    );
                }
                None => {}
            }
            self.extension_tick();
            return;
        }
        match call.api.as_str() {
            "tabs.sendMessage" => {
                let tab_id = call.args.get(0).and_then(Value::as_u64).unwrap_or(0);
                let message = call.args.get(1).cloned().unwrap_or(Value::Null);
                let open = self
                    .model
                    .borrow()
                    .tabs()
                    .iter()
                    .any(|tab| u64::from(tab.id) == tab_id);
                // A tab without the content script of this extension has no
                // receiver, exactly as in Chrome.
                if !open || !self.extensions.has_injection(tab_id, extension_id) {
                    let _ = self.extensions.background_answer(
                        extension_id,
                        &call.request_id,
                        false,
                        &no_receiver(missing),
                    );
                    return;
                }
                let number = self.message_counter.get() + 1;
                self.message_counter.set(number);
                let delivery = format!("m{number}");
                self.pending_messages.borrow_mut().insert(
                    delivery.clone(),
                    PendingAnswer::Background {
                        extension_id: extension_id.to_string(),
                        request_id: call.request_id.clone(),
                    },
                );
                let sender = serde_json::json!({ "id": extension_id, "tab": Value::Null });
                let script = format!(
                    "window.__foxiumExtDeliver && window.__foxiumExtDeliver({}, {}, {}, {});",
                    bridge::json_string(extension_id),
                    bridge::json_string(&delivery),
                    bridge::json_string(
                        &serde_json::to_string(&message).unwrap_or_else(|_| "null".to_string())
                    ),
                    bridge::json_string(&sender.to_string())
                );
                if let Err(error) = self.engine.evaluate_in_world(
                    tab_id,
                    &script,
                    &format!("ext:{extension_id}"),
                    extension_id,
                ) {
                    self.pending_messages.borrow_mut().remove(&delivery);
                    let _ = self.extensions.background_answer(
                        extension_id,
                        &call.request_id,
                        false,
                        &no_receiver(&error.to_string()),
                    );
                }
            }
            // There is no page console in a background context, so its lines
            // come here: the terminal and the status bar.
            "console.log" | "console.warn" | "console.error" => {
                let line = call
                    .args
                    .get(0)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let name = self
                    .extensions
                    .get(extension_id)
                    .map(|entry| entry.name)
                    .unwrap_or_else(|| extension_id.to_string());
                let text: String = line.chars().take(300).collect();
                tracing::info!(extension = %name, "{text}");
                self.status.set_message(&format!("{name}: {text}"));
                let _ = self.extensions.background_answer(
                    extension_id,
                    &call.request_id,
                    true,
                    &Value::Null,
                );
            }
            "runtime.sendMessage" => {
                // A background context is the last receiver of its extension:
                // a message to itself has nowhere to go.
                let _ = self.extensions.background_answer(
                    extension_id,
                    &call.request_id,
                    false,
                    &no_receiver(missing),
                );
            }
            _ => {}
        }
    }

    /// Sends one tab event to the background contexts that listen to it.
    ///
    /// G6.5: the listeners answer the event at once, and every `chrome.*` call
    /// they make (a badge, a storage write) waits in the context's queue. The
    /// tick answers those calls, as it does after every other extension event.
    /// Since Update 4 a stopped service worker wakes for these events; a
    /// persistent MV2 context is already running and is not restarted.
    fn tabs_event(self: &Rc<Self>, event: &str, payload: &Value) {
        let ids: Vec<String> = self
            .extensions
            .all()
            .into_iter()
            .filter(|entry| entry.enabled && entry.compatible)
            .map(|entry| entry.id)
            .collect();
        for extension_id in ids {
            if self.extensions.wake_background(&extension_id) {
                let _ = self
                    .extensions
                    .background_event(&extension_id, event, payload);
            }
        }
        self.extension_tick();
    }

    /// Runs the content scripts of every enabled extension that matches the
    /// page of `tab_id` at `at`.
    fn inject_content_scripts(self: &Rc<Self>, tab_id: u64, at: RunAt) {
        if !self.engine.is_attached() {
            return;
        }
        let Some(url) = self
            .model
            .borrow()
            .tabs()
            .iter()
            .find(|tab| u64::from(tab.id) == tab_id)
            .map(|tab| tab.url.clone())
        else {
            return;
        };
        if url.is_empty() {
            return;
        }
        let injection = self.extensions.scripts_for(tab_id, &url, at);
        tracing::debug!(
            tab_id,
            %url,
            scripts = injection.scripts.len(),
            grants = injection.grants.len(),
            "content scripts for a document stage"
        );
        // The page needs the extension's own files (its page script, a style
        // sheet, a WebAssembly module). The engine serves them, because Servo
        // 0.8 cannot load a private scheme. The token is registered before the
        // script runs, so a script that injects at once finds its file.
        for grant in &injection.grants {
            if let Err(error) = self.engine.register_assets(
                grant.tab_id,
                &grant.token,
                &grant.directory,
                &grant.files,
            ) {
                tracing::warn!(tab_id, %error, "cannot publish an extension's files");
            }
        }
        for script in injection.scripts {
            let tag = format!("ext:{}", script.extension_id);
            let result = match script.world {
                crate::extensions::manifest::ScriptWorld::Main => {
                    self.engine.evaluate(tab_id, &script.body, &tag)
                }
                crate::extensions::manifest::ScriptWorld::Isolated => self
                    .engine
                    .evaluate_in_world(tab_id, &script.body, &tag, &script.extension_id),
            };
            if let Err(error) = result {
                self.extensions.record_error(&tag, &error.to_string());
            }
        }
        self.query_child_frames(tab_id, at);
        if at == RunAt::DocumentEnd {
            // A finished load also gives child frames their document_start
            // scripts; they were not there yet when the top frame started.
            self.query_child_frames(tab_id, RunAt::DocumentStart);
        }
    }

    /// G8 M13: asks the engine for the same-origin child frames of a tab, so
    /// `all_frames` content scripts can be injected into each one.
    fn query_child_frames(self: &Rc<Self>, tab_id: u64, at: RunAt) {
        if !self.engine.is_attached() {
            return;
        }
        let generation = *self.frame_generation.borrow().get(&tab_id).unwrap_or(&0);
        let stamp = self.frame_query_counter.get().wrapping_add(1);
        self.frame_query_counter.set(stamp);
        let tag = format!("frameq:{tab_id}:{generation}:{stamp}:{at:?}");
        self.frame_queries
            .borrow_mut()
            .insert(tag.clone(), (tab_id, generation, at));
        if let Err(error) = self.engine.inspect_frames(tab_id, "null", &tag, None, true, &[]) {
            self.frame_queries.borrow_mut().remove(&tag);
            tracing::debug!(tab_id, %error, "cannot ask for child frames");
        }
    }

    /// G8 M13: injects the `all_frames` scripts of one child frame at one
    /// stage, in the isolated world or in the page world.
    fn inject_child_frame(self: &Rc<Self>, tab_id: u64, frame_id: u64, url: &str, at: RunAt) {
        let injection = self.extensions.scripts_for_frame(tab_id, frame_id, url, at, true);
        for grant in &injection.grants {
            if let Err(error) = self.engine.register_assets(
                grant.tab_id,
                &grant.token,
                &grant.directory,
                &grant.files,
            ) {
                tracing::warn!(tab_id, %error, "cannot publish an extension's files");
            }
        }
        for script in injection.scripts {
            let tag = format!("extframe:{}", script.extension_id);
            let world = match script.world {
                crate::extensions::manifest::ScriptWorld::Main => None,
                crate::extensions::manifest::ScriptWorld::Isolated => {
                    Some(script.extension_id.as_str())
                }
            };
            if let Err(error) =
                self.engine
                    .inspect_frames(tab_id, &script.body, &tag, world, false, &[frame_id])
            {
                self.extensions
                    .record_error(&format!("ext:{}", script.extension_id), &error.to_string());
            }
        }
    }

    /// G8 M13: the engine listed the same-origin child frames of a tab.
    fn on_frame_list(self: &Rc<Self>, tag: &str, json: &str) {
        let Some((tab_id, generation, at)) = self.frame_queries.borrow_mut().remove(tag) else {
            return;
        };
        let current = *self.frame_generation.borrow().get(&tab_id).unwrap_or(&0);
        if current != generation {
            return;
        }
        let answer: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        let Some(entries) = answer.as_array() else {
            return;
        };
        for entry in entries {
            let frame_id = entry.get("frameId").and_then(Value::as_u64).unwrap_or(0);
            if frame_id == 0 {
                continue;
            }
            let url = entry.get("url").and_then(Value::as_str).unwrap_or("");
            if url.is_empty() {
                continue;
            }
            self.inject_child_frame(tab_id, frame_id, url, at);
        }
    }

    /// G8 M13: a child frame answered an injected script. An error is kept in
    /// the extension's error list, never hidden.
    fn on_frame_script_result(self: &Rc<Self>, tag: &str, json: &str) {
        let extension_id = tag
            .split_once(':')
            .map(|(_, rest)| rest.split(':').next().unwrap_or(rest))
            .unwrap_or(tag);
        let answer: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        match answer.as_array() {
            Some(entries) => {
                for entry in entries {
                    if let Some(error) = entry.get("error").and_then(Value::as_str) {
                        self.extensions
                            .record_error(&format!("ext:{extension_id}"), error);
                    }
                }
            }
            None if !json.trim().is_empty() => {
                self.extensions
                    .record_error(&format!("ext:{extension_id}"), json.trim());
            }
            None => {}
        }
    }

    /// Runs the content scripts again in every open page. The manager calls
    /// this after an extension is installed, enabled or reloaded.
    fn inject_all(self: &Rc<Self>) {
        self.extensions.forget_all();
        let tabs: Vec<u64> = self
            .model
            .borrow()
            .tabs()
            .iter()
            .filter(|tab| !tab.url.is_empty())
            .map(|tab| u64::from(tab.id))
            .collect();
        for tab_id in tabs {
            self.inject_content_scripts(tab_id, RunAt::DocumentEnd);
        }
        // An extension that was enabled holds `webRequest` from now on, and one
        // that was disabled no longer does.
        self.sync_network_watch();
        self.refresh_extension_bar();
        // An extension that was installed, enabled or reloaded gets its
        // background context, its events and its waiting calls here. A
        // context that is already running is kept: an unrelated extension's
        // change must not stop its worker or drop its state. The paths that
        // change one extension's own lifecycle (disable, reload, update,
        // remove) stop that extension before this runs.
        let ids: Vec<String> = self
            .extensions
            .all()
            .into_iter()
            .filter(|entry| entry.enabled && entry.compatible)
            .map(|entry| entry.id)
            .collect();
        for id in ids {
            if self.extensions.is_background_running(&id) {
                continue;
            }
            if let Err(problem) = self.extensions.start_background(&id) {
                tracing::warn!(extension = %id, %problem, "extension background did not start");
            }
        }
        // G7.2: and its toolbar button, its keys, its rules and its alarms.
        self.refresh_extension_bar();
        self.refresh_extension_commands();
        self.schedule_alarms();
        self.sync_network_watch();
        self.apply_network_rules();
        self.extension_tick();
    }

    /// One `chrome.*` call from a content script. It arrived as a page console
    /// line; this is where it is answered.
    fn on_bridge_url(self: &Rc<Self>, tab_id: u64, url: &str) {
        let Some(call) = bridge::parse_bridge_url(url) else {
            tracing::warn!(tab_id, %url, "unreadable extension bridge url");
            return;
        };
        let Some(entry) = self.extensions.get(&call.extension_id) else {
            self.respond(
                tab_id,
                &call,
                false,
                serde_json::json!({ "message": "Foxium: unknown extension" }),
            );
            return;
        };
        if !entry.enabled {
            self.respond(
                tab_id,
                &call,
                false,
                serde_json::json!({ "message": "Foxium: this extension is disabled" }),
            );
            return;
        }
        if call.api == "runtime.error" {
            let message = call
                .args
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the extension script failed");
            self.extensions
                .record_error(&format!("ext:{}", entry.id), message);
            self.respond(tab_id, &call, true, Value::Null);
            return;
        }
        // The capability token ties this call to the injection that produced it:
        // one extension, one tab, one origin, one document.
        let page_url = self
            .model
            .borrow()
            .tabs()
            .iter()
            .find(|tab| u64::from(tab.id) == tab_id)
            .map(|tab| tab.url.clone())
            .unwrap_or_default();
        if let Err(reason) = self
            .extensions
            .check_token(&call.token, &call.extension_id, tab_id, &page_url)
        {
            self.extensions.record_error(
                &format!("ext:{}", entry.id),
                &format!("refused a call to {}: {reason}", call.api),
            );
            self.respond(
                tab_id,
                &call,
                false,
                serde_json::json!({ "message": reason }),
            );
            return;
        }
        if !bridge::permitted(
            &call.api,
            &entry.effective_permissions(),
            self.extensions.has_action(&entry.id),
        ) {
            let needed = needed_permission(&call.api);
            self.respond(
                tab_id,
                &call,
                false,
                serde_json::json!({"message": format!("Foxium: the \"{needed}\" permission is required")}),
            );
            return;
        }
        let failed = |message: String| serde_json::json!({ "message": message });
        // G7: a browser service is answered by the one dispatcher, so a page and
        // a background context cannot disagree about what an API does.
        if extension_api::is_service_api(&call.api) {
            match self.service_call(
                &entry,
                extension_api::Caller::Tab(tab_id),
                &call.api,
                &call.args,
                &call.request_id,
            ) {
                Some(Ok(extension_api::Reply::Value(value))) => {
                    self.respond(tab_id, &call, true, value);
                }
                Some(Ok(extension_api::Reply::Later)) => {}
                Some(Err(message)) => self.respond(tab_id, &call, false, failed(message)),
                None => {}
            }
            self.extension_tick();
            return;
        }
        match call.api.as_str() {
            // G6.4: a content script talks to the background context of its
            // own extension. The answer of the listener goes back to the page.
            "runtime.sendMessage" => {
                let message = call.args.get(0).cloned().unwrap_or(Value::Null);
                if !self.extensions.wake_background(&entry.id) {
                    self.respond(
                        tab_id,
                        &call,
                        false,
                        failed(
                            "Could not establish connection. Receiving end does not exist."
                                .to_string(),
                        ),
                    );
                } else {
                    let sender = serde_json::json!({
                        "id": entry.id,
                        "url": page_url,
                        "tab": self.tab_value(tab_id).unwrap_or(Value::Null),
                    });
                    match self
                        .extensions
                        .deliver_to_background(&entry.id, &message, &sender)
                    {
                        Ok(Some(answer)) => self.respond(tab_id, &call, true, answer),
                        Ok(None) => self.respond(
                            tab_id,
                            &call,
                            false,
                            failed(
                                "Could not establish connection. Receiving end does not exist."
                                    .to_string(),
                            ),
                        ),
                        Err(problem) => self.respond(tab_id, &call, false, failed(problem)),
                    }
                }
                self.extension_tick();
            }
            // G6.4: the answer of a content script to a message of the
            // background. It settles the `tabs.sendMessage` of the context.
            "runtime.messageResult" => {
                let response = call
                    .args
                    .get("response")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let pending = self.pending_messages.borrow_mut().remove(&call.request_id);
                if let Some(pending) = pending {
                    let (ok, value) = if response.is_empty() {
                        (
                            false,
                            failed(
                                "Could not establish connection. Receiving end does not exist."
                                    .to_string(),
                            ),
                        )
                    } else {
                        (
                            true,
                            serde_json::from_str::<Value>(&response).unwrap_or(Value::Null),
                        )
                    };
                    match pending {
                        PendingAnswer::Background {
                            extension_id,
                            request_id,
                        } => {
                            let _ = self
                                .extensions
                                .background_answer(&extension_id, &request_id, ok, &value);
                        }
                        PendingAnswer::Document { document, call } => {
                            self.answer_document(&document, &call, ok, value);
                        }
                    }
                }
                self.extension_tick();
            }
            "runtime.id" => {
                let id = entry.id.clone();
                self.respond(tab_id, &call, true, Value::String(id));
            }
            "storage.local.get" => {
                let keys = call.args.get(0).cloned().unwrap_or(Value::Null);
                let value = self.extensions.storage_get(&entry.id, &keys);
                self.respond(tab_id, &call, true, value);
            }
            "storage.local.set" => {
                let items = call.args.get(0).cloned().unwrap_or(Value::Null);
                match self.extensions.storage_set(&entry.id, &items) {
                    Ok(()) => self.respond(tab_id, &call, true, Value::Null),
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "storage.local.remove" => {
                let keys = call.args.get(0).cloned().unwrap_or(Value::Null);
                match self.extensions.storage_remove(&entry.id, &keys) {
                    Ok(()) => self.respond(tab_id, &call, true, Value::Null),
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "storage.local.clear" => match self.extensions.storage_clear(&entry.id) {
                Ok(()) => self.respond(tab_id, &call, true, Value::Null),
                Err(message) => self.respond(tab_id, &call, false, failed(message)),
            },
            // `storage.sync` is the same store as `storage.local`: there is no
            // second browser to sync with, and a separate file would pretend
            // there is.
            "storage.sync.get" => {
                let keys = call.args.get(0).cloned().unwrap_or(Value::Null);
                let value = self.extensions.storage_get(&entry.id, &keys);
                self.respond(tab_id, &call, true, value);
            }
            "storage.sync.set" => {
                let items = call.args.get(0).cloned().unwrap_or(Value::Null);
                match self.extensions.storage_set(&entry.id, &items) {
                    Ok(()) => self.respond(tab_id, &call, true, Value::Null),
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "storage.sync.remove" => {
                let keys = call.args.get(0).cloned().unwrap_or(Value::Null);
                match self.extensions.storage_remove(&entry.id, &keys) {
                    Ok(()) => self.respond(tab_id, &call, true, Value::Null),
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "storage.sync.clear" => match self.extensions.storage_clear(&entry.id) {
                Ok(()) => self.respond(tab_id, &call, true, Value::Null),
                Err(message) => self.respond(tab_id, &call, false, failed(message)),
            },
            // `storage.session`: the same shape as `storage.local`, but the data
            // lives in memory and is gone after a restart.
            "storage.session.get" => {
                let keys = call.args.get(0).cloned().unwrap_or(Value::Null);
                let value = self.extensions.session_get(&entry.id, &keys);
                self.respond(tab_id, &call, true, value);
            }
            "storage.session.set" => {
                let items = call.args.get(0).cloned().unwrap_or(Value::Null);
                match self.extensions.session_set(&entry.id, &items) {
                    Ok(()) => self.respond(tab_id, &call, true, Value::Null),
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "storage.session.remove" => {
                let keys = call.args.get(0).cloned().unwrap_or(Value::Null);
                match self.extensions.session_remove(&entry.id, &keys) {
                    Ok(()) => self.respond(tab_id, &call, true, Value::Null),
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "storage.session.clear" => {
                self.extensions.session_clear(&entry.id);
                self.respond(tab_id, &call, true, Value::Null);
            }
            // `permissions`: what the manifest grants is what `contains`
            // answers. A grant the user has not given is never invented; a
            // request goes through the Extension Manager instead.
            "permissions.contains" => {
                let request = call.args.get(0).cloned().unwrap_or(Value::Null);
                match self.extensions.permissions_contain(&entry.id, &request) {
                    Ok(answer) => self.respond(tab_id, &call, true, Value::Bool(answer)),
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "permissions.getAll" => match self.extensions.permissions_get_all(&entry.id) {
                Ok(value) => self.respond(tab_id, &call, true, value),
                Err(message) => self.respond(tab_id, &call, false, failed(message)),
            },
            "permissions.request" => {
                let request = call.args.get(0).cloned().unwrap_or(Value::Null);
                let target = crate::extension_host::PromptTarget::Page {
                    tab_id,
                    call: call.clone(),
                };
                match self
                    .extensions
                    .request_permissions(&entry.id, target, &request)
                {
                    Ok(crate::extension_host::RequestOutcome::Granted) => {
                        self.respond(tab_id, &call, true, Value::Bool(true))
                    }
                    // The question waits for the user, so the promise of the
                    // page stays open until the user answers.
                    Ok(crate::extension_host::RequestOutcome::Ask) => {}
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "permissions.remove" => {
                let request = call.args.get(0).cloned().unwrap_or(Value::Null);
                match self.extensions.revoke_permissions(&entry.id, &request) {
                    Ok(_) => self.respond(tab_id, &call, true, Value::Bool(true)),
                    Err(message) => self.respond(tab_id, &call, false, failed(message)),
                }
            }
            "runtime.getPlatformInfo" => {
                self.respond(
                    tab_id,
                    &call,
                    true,
                    serde_json::json!({
                        "os": std::env::consts::OS,
                        "arch": std::env::consts::ARCH,
                    }),
                );
            }
            other => {
                self.respond(
                    tab_id,
                    &call,
                    false,
                    failed(format!("Foxium: {other} is not implemented")),
                );
            }
        }
    }

    /// The window id `windows.*` reports. Foxium has one window, so it is 1.
    fn window_id_value(&self) -> u64 {
        1
    }

    /// Shows one notification for an extension: the desktop notification when
    /// the application has one, and a line in the status bar either way.
    fn show_notification(self: &Rc<Self>, id: &str, title: &str, body: &str) {
        if let Some(app) = self.window.application() {
            let notification = gtk4::gio::Notification::new(title);
            notification.set_body(Some(body));
            app.send_notification(Some(id), &notification);
        }
        if body.is_empty() {
            self.status.set_message(title);
        } else {
            self.status.set_message(&format!("{title} — {body}"));
        }
    }

    /// Answers one bridge call in its page.
    fn respond(self: &Rc<Self>, tab_id: u64, call: &bridge::BridgeCall, ok: bool, value: Value) {
        let script = bridge::response_script(
            &call.extension_id,
            &call.token,
            &call.request_id,
            ok,
            &value,
        );
        let tag = format!("ext:{}", call.extension_id);
        if let Err(error) = self.engine.evaluate_in_world(
            tab_id,
            &script,
            &tag,
            &call.extension_id,
        ) {
            self.extensions.record_error(&tag, &error.to_string());
        }
    }

    /// The page answered a `scripting.executeScript` call: settle the promise
    /// in the tab that asked, with one value per targeted frame.
    fn on_script_result(self: &Rc<Self>, tab_id: u64, tag: &str, json: &str) {
        let Some(call) = self.script_calls.borrow_mut().remove(tag) else {
            tracing::debug!(%tag, "a script result no call waits for was dropped");
            return;
        };
        let owner = self.script_owners.borrow_mut().remove(tag);
        let answer: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        let mut results = Vec::new();
        let mut failure: Option<String> = None;
        match answer.as_array() {
            Some(entries) => {
                for entry in entries {
                    let frame_id = entry.get("frameId").and_then(Value::as_u64).unwrap_or(0);
                    if let Some(error) = entry.get("error").and_then(Value::as_str) {
                        failure.get_or_insert_with(|| {
                            format!("Foxium: the script failed in frame {frame_id}: {error}")
                        });
                        continue;
                    }
                    let Some(text) = entry.get("result").and_then(Value::as_str) else {
                        failure.get_or_insert_with(|| {
                            "Foxium: the script failed: the page gave no answer".into()
                        });
                        continue;
                    };
                    let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
                    if let Some(message) = parsed.get("message").and_then(Value::as_str) {
                        failure
                            .get_or_insert_with(|| format!("Foxium: the script failed: {message}"));
                        continue;
                    }
                    let value = parsed.get("value").cloned().unwrap_or(Value::Null);
                    results.push(serde_json::json!({
                        "frameId": frame_id,
                        "result": value,
                    }));
                }
            }
            None => {
                let message = if json.trim().is_empty() {
                    "the page gave no answer".to_string()
                } else {
                    json.trim().to_string()
                };
                failure = Some(format!("Foxium: the script failed: {message}"));
            }
        }
        let (ok, value) = match failure {
            Some(message) => (false, serde_json::json!({ "message": message })),
            None => (true, Value::Array(results)),
        };
        // G7: a background call is settled in its own context, never in a page.
        if owner == Some(extension_api::Caller::Background) {
            let _ = self
                .extensions
                .background_answer(&call.extension_id, &call.request_id, ok, &value);
            self.extension_tick();
            return;
        }
        self.respond(tab_id, &call, ok, value);
    }

    /// One tab as the `chrome.tabs` API describes it.
    fn tab_value(&self, tab_id: u64) -> Option<Value> {
        let model = self.model.borrow();
        let active = model.active().id;
        model.tabs().iter().enumerate().find_map(|(index, tab)| {
            (u64::from(tab.id) == tab_id).then(|| {
                serde_json::json!({
                    "id": tab.id,
                    "url": tab.url,
                    "title": tab.title,
                    "active": tab.id == active,
                    "windowId": 1,
                    "index": index,
                })
            })
        })
    }

    /// Every tab that matches `filter`, as `chrome.tabs.query` answers.
    fn query_tabs(&self, filter: &Value) -> Vec<Value> {
        let model = self.model.borrow();
        let active = model.active().id;
        let want_active = filter.get("active").and_then(Value::as_bool);
        let want_url = filter.get("url").and_then(Value::as_str);
        model
            .tabs()
            .iter()
            .enumerate()
            .filter(|(_, tab)| {
                if let Some(active_only) = want_active {
                    if active_only != (tab.id == active) {
                        return false;
                    }
                }
                if let Some(pattern) = want_url {
                    if tab.url.is_empty() {
                        return false;
                    }
                    let matches = if pattern.contains('*') {
                        crate::extensions::manifest::match_pattern(pattern, &tab.url)
                    } else {
                        tab.url.starts_with(pattern)
                    };
                    if !matches {
                        return false;
                    }
                }
                true
            })
            .map(|(index, tab)| {
                serde_json::json!({
                    "id": tab.id,
                    "url": tab.url,
                    "title": tab.title,
                    "active": tab.id == active,
                    "windowId": 1,
                    "index": index,
                })
            })
            .collect()
    }

    fn open_settings(self: &Rc<Self>) {
        let this = self.clone();
        let on_change: Rc<dyn Fn(Settings)> = Rc::new(move |settings| this.apply_settings(settings));
        let this = self.clone();
        let clear_history: Rc<dyn Fn() -> usize> = Rc::new(move || {
            let removed = this.history.borrow_mut().clear();
            if let Err(error) = this.history.borrow().save(&this.profile) {
                tracing::warn!(%error, "cannot save cleared history");
            }
            removed
        });
        let this = self.clone();
        let clear_downloads: Rc<dyn Fn() -> usize> = Rc::new(move || {
            let removed = this.downloads.borrow_mut().clear_finished();
            this.save_downloads();
            removed
        });
        settings_view::open(
            &self.window,
            self.settings.borrow().clone(),
            settings_view::Actions {
                on_change,
                clear_history,
                clear_downloads,
                manage_extensions: {
                    let this = self.clone();
                    Rc::new(move || this.open_extensions())
                },
            },
        );
    }

    /// Starts a real HTTP(S) download into the configured directory.
    ///
    /// Answers the record id so an extension can track it, or `None` when the
    /// download could not start.
    fn start_download(self: &Rc<Self>, url: &str) -> Option<u64> {
        if let Err(reason) = download::check_url(url) {
            self.status.set_message(&reason);
            return None;
        }
        let directory = self.settings.borrow().download_directory();
        if let Err(error) = std::fs::create_dir_all(&directory) {
            self.status.set_message(&format!(
                "Cannot use the download directory {}: {error}",
                directory.display()
            ));
            return None;
        }

        let name = download_store::name_from_url(url);
        let path = download_store::unique_path(&directory, &name);
        let shown_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        let id = self
            .downloads
            .borrow_mut()
            .add(&shown_name, url, &path.to_string_lossy());
        self.save_downloads();

        let cancel = Arc::new(AtomicBool::new(false));
        self.download_cancels.borrow_mut().insert(id, cancel.clone());
        download::start(id, url.to_string(), path.clone(), cancel, self.download_tx.clone());
        self.status
            .set_message(&format!("Downloading {} to {}", shown_name, directory.display()));
        Some(id)
    }

    fn cancel_download(self: &Rc<Self>, id: u64) {
        if let Some(flag) = self.download_cancels.borrow().get(&id) {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn save_downloads(&self) {
        if let Err(error) = self.downloads.borrow().save(&self.profile) {
            self.status
                .set_message(&format!("Could not save downloads: {error}"));
        }
    }

    /// Applies every progress message from the download workers on the GTK
    /// loop, so the store and the window are only touched here.
    fn drain_downloads(self: &Rc<Self>, receiver: async_channel::Receiver<(u64, Progress)>) {
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok((id, progress)) = receiver.recv().await {
                let Some(window) = weak.upgrade() else { break };
                window.on_download_progress(id, progress);
            }
        });
    }

    fn on_download_progress(self: &Rc<Self>, id: u64, progress: Progress) {
        {
            let mut store = self.downloads.borrow_mut();
            match progress {
                Progress::Total(total) => {
                    let received = store.get(id).map(|record| record.received).unwrap_or(0);
                    store.progress(id, received, total);
                }
                Progress::Received(received) => store.progress(id, received, None),
                Progress::Done => store.finish(id, download_store::State::Done, None),
                Progress::Cancelled => {
                    store.finish(id, download_store::State::Cancelled, None);
                }
                Progress::Failed(reason) => {
                    store.finish(id, download_store::State::Failed, Some(reason));
                }
            }
        }

        let finished = self
            .downloads
            .borrow()
            .get(id)
            .map(|record| record.state != download_store::State::Running)
            .unwrap_or(false);
        if finished {
            self.download_cancels.borrow_mut().remove(&id);
            self.save_downloads();
            if let Some(record) = self.downloads.borrow().get(id) {
                let message = match record.state {
                    download_store::State::Done => {
                        format!("Downloaded {} to {}", record.name, record.path)
                    }
                    download_store::State::Cancelled => {
                        format!("Download cancelled: {}", record.name)
                    }
                    download_store::State::Failed => format!(
                        "Download failed: {} — {}",
                        record.name,
                        record.error.as_deref().unwrap_or("the reason is unknown")
                    ),
                    download_store::State::Running => String::new(),
                };
                self.status.set_message(&message);
            }
        }
    }

    /// Records a finished load in history, if it is a real page.
    fn record_visit(self: &Rc<Self>, tab_id: u64) {
        let (url, title) = {
            let model = self.model.borrow();
            match model.tabs().iter().find(|tab| u64::from(tab.id) == tab_id) {
                Some(tab) => (tab.url.clone(), tab.title.clone()),
                None => return,
            }
        };
        if !history_store::is_visit(&url, &title) {
            return;
        }

        let (days, max) = {
            let settings = self.settings.borrow();
            (settings.history_days, settings.history_max)
        };
        let mut history = self.history.borrow_mut();
        history.record(&url, &title);
        history.prune(days, max, store::now());
        if let Err(error) = history.save(&self.profile) {
            tracing::warn!(%error, "cannot save history");
        }
    }

    /// Shows the new-tab view when the active tab has no page, and hides the
    /// engine surface while it is shown.
    fn update_page_view(self: &Rc<Self>) {
        let url = self.model.borrow().active().url.clone();
        let has_page = !url.trim().is_empty() && url != BLANK_PAGE;
        let crashed = self.crash.root.is_visible();
        let show_newtab = !has_page && !crashed && self.engine.is_attached();

        self.newtab.root.set_visible(show_newtab);
        if show_newtab {
            self.startup.hide();
        }

        let want_surface = !show_newtab;
        if self.engine.is_attached() && self.page_visible.get() != want_surface {
            if self.engine.set_page_visible(want_surface).is_ok() {
                self.page_visible.set(want_surface);
            }
        }
        tracing::debug!(
            has_page,
            show_newtab,
            surface = self.page_visible.get(),
            "page view"
        );
    }

    fn wire(self: &Rc<Self>) {
        let this = self.clone();
        self.toolbar.back.connect_clicked(move |_| {
            this.navigation_action(NavAction::Back);
        });

        let this = self.clone();
        self.toolbar.forward.connect_clicked(move |_| {
            this.navigation_action(NavAction::Forward);
        });

        let this = self.clone();
        self.toolbar.reload.connect_clicked(move |_| {
            this.navigation_action(NavAction::Reload);
        });

        let this = self.clone();
        self.toolbar.home.connect_clicked(move |_| this.go_home());

        let this = self.clone();
        self.toolbar.downloads.connect_clicked(move |_| this.open_downloads());

        let this = self.clone();
        self.toolbar.panel.connect_clicked(move |_| this.open_history());

        let this = self.clone();
        self.toolbar.star.connect_toggled(move |_| {
            // `refresh_star` sets the state too; the guard keeps that from
            // looking like a click and saving a bookmark twice.
            if this.star_guard.get() {
                return;
            }
            this.toggle_bookmark();
        });

        let this = self.clone();
        self.toolbar.mute.connect_toggled(move |_| {
            if this.mute_guard.get() {
                return;
            }
            let muted = this.toolbar.mute.is_active();
            this.set_site_muted(muted);
        });

        // Enter in the omnibox: a real navigation in the engine host.
        let this = self.clone();
        self.toolbar.entry.connect_activate(move |entry| {
            let text = entry.text().to_string();
            this.navigate(&text);
            this.set_page_focus(true);
        });

        // Escape in the omnibox puts the current address back, as a cancel.
        let cancel = gtk4::EventControllerKey::new();
        let this = self.clone();
        cancel.connect_key_pressed(move |_, key, _, _| {
            if key != gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            let url = this.model.borrow().active().url.clone();
            this.toolbar.entry.set_text(&display_url(&url));
            this.status.set_message("Address restored");
            glib::Propagation::Stop
        });
        self.toolbar.entry.add_controller(cancel);
        self.watch_omnibox_click();

        // Focus ring for the omnibox.
        let focus = gtk4::EventControllerFocus::new();
        let this = self.clone();
        focus.connect_enter(move |_| {
            this.toolbar.set_focused(true);
            // The address bar takes the keyboard back from the page.
            this.set_page_focus(false);
        });
        let this = self.clone();
        focus.connect_leave(move |_| this.toolbar.set_focused(false));
        self.toolbar.entry.add_controller(focus);

        // New tab button and the menu.
        let this = self.clone();
        self.tab_strip.add.connect_clicked(move |_| this.new_tab());

        let (site_muted, all_muted) = {
            let url = self.model.borrow().active().url.clone();
            let audio = self.audio_store.borrow();
            (audio.is_url_muted(&url), audio.mute_all)
        };
        let (popover, controls) = menu::build(&MenuContext {
            window: self.window.clone(),
            theme: self.theme.clone(),
            bookmarks_bar: self.bookmarks_bar.clone(),
            status_bar: self.status_bar.clone(),
            new_tab: Rc::new({
                let this = self.clone();
                move || this.new_tab()
            }),
            restart_engine: Rc::new({
                let this = self.clone();
                move || this.restart_engine()
            }),
            crash_engine: Rc::new({
                let this = self.clone();
                move || this.crash_engine()
            }),
            bookmarks: {
                let this = self.clone();
                Rc::new(move || this.open_bookmarks())
            },
            history: {
                let this = self.clone();
                Rc::new(move || this.open_history())
            },
            downloads: {
                let this = self.clone();
                Rc::new(move || this.open_downloads())
            },
            extensions: {
                let this = self.clone();
                Rc::new(move || this.open_extensions())
            },
            devtools: {
                let this = self.clone();
                Rc::new(move || this.open_devtools())
            },
            view_source: {
                let this = self.clone();
                Rc::new(move || this.view_source())
            },
            settings: {
                let this = self.clone();
                Rc::new(move || this.open_settings())
            },
            bookmark_page: {
                let this = self.clone();
                Rc::new(move || this.toggle_bookmark())
            },
            download_page: {
                let this = self.clone();
                Rc::new(move || {
                    let url = this.model.borrow().active().url.clone();
                    if url.starts_with("http://") || url.starts_with("https://") {
                        this.start_download(&url);
                    } else {
                        this.status.set_message("This tab has no page to download");
                    }
                })
            },
            theme_changed: {
                let this = self.clone();
                Rc::new(move |theme: Theme| {
                    let mut settings = this.settings.borrow().clone();
                    settings.theme = theme_choice(theme);
                    this.apply_settings(settings);
                })
            },
            set_sidebar: {
                let this = self.clone();
                Rc::new(move |bookmarks_bar: bool, status_bar: bool| {
                    let mut settings = this.settings.borrow().clone();
                    settings.show_bookmarks_bar = bookmarks_bar;
                    settings.show_status_bar = status_bar;
                    this.apply_settings(settings);
                })
            },
            site_muted,
            all_muted,
            set_site_muted: {
                let this = self.clone();
                Rc::new(move |muted: bool| this.set_site_muted(muted))
            },
            set_all_muted: {
                let this = self.clone();
                Rc::new(move |muted: bool| this.set_all_muted(muted))
            },
        });
        *self.menu_controls.borrow_mut() = Some(Rc::new(controls));
        self.toolbar.menu.set_popover(Some(&popover));

        let this = self.clone();
        self.crash.restart.connect_clicked(move |_| this.restart_engine());

        let this = self.clone();
        self.store_install
            .connect_clicked(move |_| this.install_from_store_bar());
        let this = self.clone();
        self.store_dismiss.connect_clicked(move |_| {
            let url = this.model.borrow().active().url.clone();
            if !url.is_empty() {
                *this.store_dismissed.borrow_mut() = Some(url);
            }
            this.hide_store_bar();
        });

        self.wire_keys();
        self.wire_pointer();

        // A click on the chrome takes the keyboard away from the page, so a
        // dead page can never keep the keys.
        let click = gtk4::GestureClick::new();
        let this = self.clone();
        click.connect_pressed(move |_, _, _, _| this.set_page_focus(false));
        self.toolbar.root.add_controller(click);

        let this = self.clone();
        self.window.connect_close_request(move |_| {
            tracing::info!("foxium window closing; stopping the engine host");
            // G8.3: a prompt has no page to answer any more.
            if let Some(prompt) = this.permission_prompt.borrow_mut().take() {
                prompt.window.close();
            }
            if let Some(source) = this.worker_idle_source.borrow_mut().take() {
                source.remove();
            }
            // G6.4: every extension context dies before the JavaScript engine
            // does. Dropping the engine with a context alive is a
            // use-after-free, and leaving the engine to the process exit leaves
            // SpiderMonkey's own locks taken.
            this.extensions.stop_backgrounds();
            crate::extensions::realm::shutdown();
            this.engine.stop();
            glib::Propagation::Proceed
        });

        // A scale change (GDK_SCALE, or a move to a monitor with another
        // density) keeps the size but changes the device pixels the page must
        // cover. The layout manager only reports size changes, so this is the
        // other half of the geometry sync.
        let this = self.clone();
        self.window.connect_notify_local(Some("scale-factor"), move |_, _| {
            this.page_changed();
        });
    }

    /// Pointer input over the page area goes to Servo over IPC.
    ///
    /// The page surface is an X child window of the host, but GTK holds the
    /// pointer grab on its toplevel, so the child never sees the pointer. The
    /// page box is still a GTK widget in the tree, so GTK delivers the events
    /// here and the app forwards them, exactly like keyboard input.
    fn wire_pointer(self: &Rc<Self>) {
        // The page surface is input-transparent (an empty XFixes input shape),
        // so GTK receives every pointer event over it. These controllers run in
        // the capture phase on the window, translate a point into the page box
        // and forward it to the engine over IPC.
        let motion = gtk4::EventControllerMotion::new();
        let this = self.clone();
        motion.connect_motion(move |_, x, y| {
            // The position is kept for the wheel even when the pointer is over
            // the chrome, as `None`, so a stale page point can never be used.
            let point = this.page_point(x, y);
            this.pointer_at.set(point);
            if let Some((x, y)) = point {
                tracing::debug!(x, y, "page motion");
                this.send_pointer_move(x, y);
            }
        });
        let this = self.clone();
        motion.connect_leave(move |_| {
            this.pointer_at.set(None);
        });
        motion.set_propagation_phase(gtk4::PropagationPhase::Capture);
        self.window.add_controller(motion);

        let click = gtk4::GestureClick::new();
        click.set_button(0);
        let this = self.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            if let Some((page_x, page_y)) = this.page_point(x, y) {
                this.pointer_at.set(Some((page_x, page_y)));
                // G5.4: the right button opens Foxium's own menu, so the page
                // never sees this click.
                if gesture.current_button() == 3 {
                    this.show_page_menu(page_x, page_y);
                    return;
                }
                this.set_page_focus(true);
                this.send_pointer_button(gesture.current_button(), true, page_x, page_y);
            } else {
                // A click on the chrome takes the keyboard away from the page,
                // so the address bar works with one click even when the page
                // had the keys, and a dead page can never keep them.
                this.set_page_focus(false);
            }
        });
        let this = self.clone();
        click.connect_released(move |gesture, _, x, y| {
            if let Some((x, y)) = this.page_point(x, y) {
                this.send_pointer_button(gesture.current_button(), false, x, y);
            }
        });
        click.set_propagation_phase(gtk4::PropagationPhase::Capture);
        self.window.add_controller(click);

        let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::BOTH_AXES);
        let this = self.clone();
        scroll.connect_scroll(move |controller, dx, dy| {
            let Some((x, y)) = this.pointer_at.get() else {
                // Over the chrome: the wheel belongs to the chrome. It must
                // never zoom a page that is not under the pointer.
                tracing::debug!("scroll without a page position");
                return glib::Propagation::Proceed;
            };
            if controller
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK)
            {
                // Ctrl + wheel is zoom (G4.20). The page must not scroll as
                // well, so the event stops here. GTK reports a turn towards the
                // user as a positive delta.
                if dy > 0.0 {
                    this.zoom_step(-1);
                } else if dy < 0.0 {
                    this.zoom_step(1);
                }
                return glib::Propagation::Stop;
            }
            tracing::debug!(x, y, dx, dy, "page wheel");
            this.send_pointer_wheel(x, y, dx, dy);
            glib::Propagation::Stop
        });
        scroll.set_propagation_phase(gtk4::PropagationPhase::Capture);
        self.window.add_controller(scroll);
    }

    /// A window point translated into the page box, in device pixels.
    ///
    /// `None` when the point is outside the page, so chrome clicks are never
    /// sent to a page.
    fn page_point(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        // While the start page covers the area there is no page to point at.
        if !self.page_visible.get() {
            return None;
        }
        let page = self.viewport()?;
        let bounds = self.page_host.compute_bounds(&self.window)?;
        page_point_in(
            (f64::from(bounds.x()), f64::from(bounds.y())),
            f64::from(page.width),
            f64::from(page.height),
            f64::from(self.window.scale_factor()),
            (x, y),
        )
    }

    fn send_pointer_move(&self, x: f64, y: f64) {
        if !self.engine.is_attached() {
            return;
        }
        let _ = self.engine.pointer_move(self.active_tab_id(), x, y);
    }

    fn send_pointer_button(&self, gtk_button: u32, pressed: bool, x: f64, y: f64) {
        if !self.engine.is_attached() {
            return;
        }
        // GDK's button numbers are the X11 numbers (1 left, 2 middle, 3 right).
        let button = gtk_button.max(1);
        tracing::debug!(button, pressed, x, y, "page button");
        let _ = self
            .engine
            .pointer_button(self.active_tab_id(), button, pressed, x, y);
    }

    fn send_pointer_wheel(&self, x: f64, y: f64, dx: f64, dy: f64) {
        if !self.engine.is_attached() {
            return;
        }
        // GTK reports wheel lines with `positive = down`; the protocol uses the
        // winit convention and the host turns lines into device pixels.
        let _ = self.engine.pointer_wheel(
            self.active_tab_id(),
            x,
            y,
            -dx,
            -dy,
            true,
        );
    }

    fn wire_keys(self: &Rc<Self>) {
        let keys = gtk4::EventControllerKey::new();
        let this = self.clone();

        keys.connect_key_pressed(move |_, key, _, state| {
            let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
            let alt = state.contains(gdk::ModifierType::ALT_MASK);

            // G8.3: Escape leaves fullscreen, before any other shortcut and
            // before the page sees the key. The page gets its own exit path, so
            // `fullscreenElement` and `fullscreenchange` stay true.
            if key == gdk::Key::Escape && !ctrl && this.fullscreen.get() {
                this.exit_page_fullscreen("Escape");
                return glib::Propagation::Stop;
            }

            if ctrl && key == gdk::Key::t {
                this.new_tab();
                return glib::Propagation::Stop;
            }
            if ctrl && (key == gdk::Key::_0 || key == gdk::Key::KP_0) {
                this.reset_zoom();
                return glib::Propagation::Stop;
            }
            if ctrl
                && (key == gdk::Key::plus
                    || key == gdk::Key::equal
                    || key == gdk::Key::KP_Add)
            {
                this.zoom_step(1);
                return glib::Propagation::Stop;
            }
            if ctrl && (key == gdk::Key::minus || key == gdk::Key::KP_Subtract) {
                this.zoom_step(-1);
                return glib::Propagation::Stop;
            }
            if ctrl && key == gdk::Key::w {
                this.close_active_tab();
                return glib::Propagation::Stop;
            }
            if ctrl && key == gdk::Key::q {
                this.window.close();
                return glib::Propagation::Stop;
            }
            if (ctrl && key == gdk::Key::l) || (alt && key == gdk::Key::d) || key == gdk::Key::F6 {
                this.focus_omnibox();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::F10 {
                this.toolbar.menu.popup();
                return glib::Propagation::Stop;
            }
            // G5.4: F12 shows the Developer tools panel, and hides it again,
            // the same way Chrome's key works.
            if key == gdk::Key::F12
                || (ctrl && shift && (key == gdk::Key::i || key == gdk::Key::I))
            {
                this.toggle_page_tools();
                return glib::Propagation::Stop;
            }
            // Not with Shift: Ctrl+Shift+U belongs to an extension command,
            // as it does in Firefox.
            if ctrl && !shift && (key == gdk::Key::u || key == gdk::Key::U) {
                this.view_source();
                return glib::Propagation::Stop;
            }
            if ctrl && key == gdk::Key::Tab {
                if shift {
                    this.previous_tab();
                } else {
                    this.next_tab();
                }
                return glib::Propagation::Stop;
            }
            if ctrl {
                if let Some(character) = key.to_unicode() {
                    if let Some(digit) = character.to_digit(10) {
                        if digit >= 1 {
                            this.activate_index(digit as usize - 1);
                            return glib::Propagation::Stop;
                        }
                    }
                }
            }
            if ctrl && key == gdk::Key::d {
                this.toggle_bookmark();
                return glib::Propagation::Stop;
            }
            if ctrl && shift && key.to_lower() == gdk::Key::o {
                this.open_bookmarks();
                return glib::Propagation::Stop;
            }
            if ctrl && key == gdk::Key::h {
                this.open_history();
                return glib::Propagation::Stop;
            }
            if ctrl && key == gdk::Key::j {
                this.open_downloads();
                return glib::Propagation::Stop;
            }
            if ctrl && key == gdk::Key::comma {
                this.open_settings();
                return glib::Propagation::Stop;
            }
            if alt && key == gdk::Key::Left {
                this.navigation_action(NavAction::Back);
                return glib::Propagation::Stop;
            }
            if alt && key == gdk::Key::Right {
                this.navigation_action(NavAction::Forward);
                return glib::Propagation::Stop;
            }
            if ctrl && key == gdk::Key::f {
                this.status
                    .set_message("Find in page arrives in G8 — nothing was opened");
                return glib::Propagation::Stop;
            }

            // G7.2: extension shortcuts run after every Foxium key above, so
            // an extension can never take Ctrl+L, Ctrl+W or F12.
            if this.run_extension_shortcut(key, ctrl, shift, alt) {
                return glib::Propagation::Stop;
            }

            // Nothing above matched: this is page input while the page has the
            // keyboard. Everything else stays with GTK.
            if this.forward_key(KeyState::Down, key, state) {
                return glib::Propagation::Stop;
            }

            glib::Propagation::Proceed
        });

        // Capture phase: a browser shortcut wins over the focused widget, the
        // same order as the routing table in `M2_INPUT_AND_HOST.md` §1.5.
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        self.window.add_controller(keys);

        // Key releases go to the page too, so it never sees a stuck key down.
        let releases = gtk4::EventControllerKey::new();
        let this = self.clone();
        releases.connect_key_released(move |_, key, _, state| {
            this.forward_key(KeyState::Up, key, state);
        });
        releases.set_propagation_phase(gtk4::PropagationPhase::Capture);
        self.window.add_controller(releases);
    }

    // -------------------------------------------------------- G5.2 store bar

    /// Shows the install bar when the active page is the add-on page of a
    /// store and that add-on is not installed yet.
    ///
    /// The bar is Foxium's own. The store page itself cannot ask a browser to
    /// install anything without that browser claiming to be Chrome or Firefox,
    /// and Foxium never makes that claim. So the bar offers exactly what the
    /// page already names, and the package still comes from the store's own
    /// download address.
    fn offer_store_install(&self, url: &str) {
        let Some(target) = extension_store::parse_url(url) else {
            self.hide_store_bar();
            return;
        };
        if self.store_dismissed.borrow().as_deref() == Some(url) {
            return;
        }
        let installed = self
            .extensions
            .all()
            .iter()
            .any(|entry| entry.upstream_id.as_deref() == Some(target.key.as_str()));
        if installed {
            self.hide_store_bar();
            return;
        }
        let label = format!("Install this add-on from the {}?", target.store.label());
        if self.store_label.text() != label.as_str() {
            self.store_label.set_text(&label);
        }
        *self.store_offer.borrow_mut() = Some(target);
        self.store_bar.set_reveal_child(true);
    }

    fn hide_store_bar(&self) {
        self.store_bar.set_reveal_child(false);
        *self.store_offer.borrow_mut() = None;
        self.store_install.set_sensitive(true);
    }

    /// The bar's Install button: the store's own download address, then the
    /// same verification and installation the manager uses.
    fn install_from_store_bar(self: &Rc<Self>) {
        let Some(target) = self.store_offer.borrow().clone() else {
            return;
        };
        let url = match target.store {
            Store::ChromeWebStore => extension_store::crx_url(&target.key),
            Store::FirefoxAddons => extension_store::xpi_url(&target.key),
        };
        self.store_install.set_sensitive(false);
        self.status
            .set_message(&format!("Downloading from the {}…", target.store.label()));

        let this = self.clone();
        let (sender, receiver) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let answer = extension_store::fetch(&url, MAX_PACKAGE_BYTES as usize);
            let _ = sender.send_blocking(answer);
        });
        glib::spawn_future_local(async move {
            let answer = receiver.recv().await.unwrap_or_else(|_| {
                Err("the download stopped before it answered".to_string())
            });
            let bytes = match answer {
                Ok(bytes) => bytes,
                Err(error) => {
                    this.store_install.set_sensitive(true);
                    this.status
                        .set_message(&format!("Could not download the package: {error}"));
                    return;
                }
            };
            match this
                .extensions
                .install_download(&bytes, target.store, &target.key)
            {
                Ok(message) => {
                    this.status.set_message(&message);
                    this.hide_store_bar();
                }
                Err(error) => {
                    this.store_install.set_sensitive(true);
                    this.status.set_message(&format!("Not installed: {error}"));
                }
            }
        });
    }

    // ------------------------------------------------------------ engine host

    /// Called by the layout manager when the page area changed size.
    ///
    /// One sync runs at a time and always reads the *current* geometry, so a
    /// drag that produces sixty configure events sends a handful of requests
    /// for the newest size instead of sixty requests for sizes that are already
    /// obsolete. Before this, each request blocked the GTK loop for a socket
    /// round trip while the host did a full paint, and a slow resize kept the
    /// page several seconds behind the window.
    fn page_changed(self: &Rc<Self>) {
        if self.viewport_pending.get() {
            return;
        }
        self.viewport_pending.set(true);
        let this = self.clone();
        glib::idle_add_local_once(move || {
            this.viewport_pending.set(false);
            this.sync_viewport();
        });
    }

    /// Starts the host once the page area has a size, or sends one resize.
    fn sync_viewport(self: &Rc<Self>) {
        let Some(request) = self.viewport_request() else {
            return;
        };

        if self.engine.is_attached() {
            // G8.3: a window manager can give the toplevel a new X window when
            // the window changes state (fullscreen). A resize would then fail
            // with an X error and the page would go black, so the host window is
            // attached again to the new parent.
            if request.parent_xid != self.attached_parent.get() {
                tracing::info!(
                    from = format!("{:#x}", self.attached_parent.get()),
                    to = format!("{:#x}", request.parent_xid),
                    "the page parent changed; attaching again"
                );
                self.attached_parent.set(request.parent_xid);
                if let Err(error) = self.engine.attach_viewport(request) {
                    tracing::warn!(%error, "cannot attach the page to its new parent");
                }
                return;
            }
            self.engine.set_viewport(request);
            return;
        }

        if self.auto_started.get() || matches!(self.engine.state(), HostState::Starting | HostState::Handshaking) {
            return;
        }
        self.auto_started.set(true);

        // The startup view is shown for a moment before the host window takes
        // the page area. Without it the identity is on screen for the ~130 ms
        // the host needs to attach, which nobody can see.
        let delay = startup_hold();
        if delay == 0 {
            self.start_engine(request);
            return;
        }
        let this = self.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            if let Some(request) = this.viewport_request() {
                this.start_engine(request);
            }
        });
    }

    /// The rectangle to send: page area in device pixels plus the X11 parent.
    fn viewport_request(&self) -> Option<ViewportRequest> {
        let viewport = self.viewport()?;
        let surface = self.window.surface()?;
        let x11 = surface.downcast::<gdk4_x11::X11Surface>().ok()?;
        Some(ViewportRequest {
            parent_xid: u64::from(x11.xid()),
            x: viewport.x,
            y: viewport.y,
            width: viewport.width,
            height: viewport.height,
            scale: viewport.scale,
            background: self.theme.page_background(),
        })
    }

    fn start_engine(self: &Rc<Self>, request: ViewportRequest) {
        self.attached_parent.set(request.parent_xid);
        match self.engine.start(request) {
            Ok(()) => {
                self.crash.root.set_visible(false);
                self.startup.show("Starting the engine host…");
                self.status.set_engine("starting", true);
                self.status.set_message("Starting the engine host…");
                self.note_slow_start();
            }
            Err(error) => {
                self.show_crash(&format!("the engine host did not start: {error}"));
            }
        }
    }

    /// After 8 s without an attached host, the startup view says so. It never
    /// invents progress and never restarts anything on its own.
    fn note_slow_start(self: &Rc<Self>) {
        let this = self.clone();
        glib::timeout_add_local_once(Duration::from_secs(8), move || {
            if this.engine.is_attached() || !this.startup.root.is_visible() {
                return;
            }
            this.startup
                .set_hint("The engine host is slow to start. It is still running.");
        });
    }

    /// Stops the old host, waits for it, then starts a new one.
    fn restart_engine(self: &Rc<Self>) {
        let Some(request) = self.viewport_request() else {
            self.status.set_message(
                "The page area has no size yet — resize the window, then restart the engine.",
            );
            return;
        };

        self.crash.root.set_visible(false);
        self.startup.show("Restarting the engine host…");
        self.auto_started.set(true);
        self.page_focused.set(false);
        self.status.set_engine("starting", true);
        self.status.set_message("Restarting the engine host…");

        self.attached_parent.set(request.parent_xid);
        match self.engine.restart(request) {
            Ok(()) => {
                tracing::info!("engine host restart requested");
                self.note_slow_start();
            }
            Err(error) => self.show_crash(&format!("cannot restart the engine host: {error}")),
        }
    }

    /// Kills the host without a clean stop. Debug and lifecycle checks only.
    fn crash_engine(self: &Rc<Self>) {
        if self.engine.pid().is_none() {
            self.status.set_message("No engine host is running.");
            return;
        }
        self.status.set_message("Killing the engine host (test)…");
        self.engine.crash_for_test();
    }

    fn on_engine_event(self: &Rc<Self>, event: SlotEvent) {
        self.engine.on_event(&event);

        match event {
            SlotEvent::Ready { pid, .. } => {
                self.page_focused.set(false);
                self.crash.root.set_visible(false);
                self.status.set_engine("attached", true);
                self.status
                    .set_message(&format!("Engine host attached (pid {pid})"));
                tracing::info!(pid, "engine host attached");
                // The startup view stays until a real frame arrives.
                self.startup.root.set_visible(true);
                self.startup.show("Starting the page…");
                self.page_visible.set(true);
                // G7.2: a new host starts with no rule and no request report.
                self.apply_network_rules();
                self.sync_network_watch();
                self.attach_tabs();
                self.update_page_view();
                // The attach carried the geometry from when the host was
                // started. A resize during the handshake, or a restore that
                // changed the window while the host was down, would leave the
                // page at that old rectangle; this sends the current one. The
                // dedupe makes it a no-op when nothing changed.
                self.sync_viewport();
                // A homepage at startup is navigated once the host is ready.
                if let Some(url) = self.startup_url() {
                    let empty = {
                        let model = self.model.borrow();
                        is_blank(&model.active().url)
                    };
                    if empty {
                        let id = self.active_tab_id() as u32;
                        if let Some(tab) = self.model.borrow_mut().get_mut(id) {
                            tab.url = url.clone();
                        }
                        self.navigate_to(&url);
                    }
                }
            }
            SlotEvent::FirstFrame { tab_id } => {
                if let Some(start) = self.nav_start.get() {
                    tracing::debug!(
                        stage = "first_frame",
                        ms = start.elapsed().as_millis() as u64,
                        tab_id,
                        "navigation stage"
                    );
                }
                if tab_id == self.active_tab_id() {
                    self.startup.hide();
                }
                self.set_loading(tab_id, false);
                self.status
                    .set_message("Page rendered — the first real frame is on screen");
            }
            SlotEvent::UrlChanged { tab_id, url } => {
                tracing::info!(tab_id, %url, active = self.active_tab_id(), "url changed");
                if let Some(tab) = self.model.borrow_mut().get_mut(tab_id as u32) {
                    tab.url = url.clone();
                }
                // G6.5: the background hears the new URL and status.
                self.tabs_event(
                    "tabs.onUpdated",
                    &serde_json::json!({ "tabId": tab_id, "changeInfo": { "url": url } }),
                );
                // The "Not now" of a store page belongs to that page only.
                if self.store_dismissed.borrow().as_deref() != Some(url.as_str()) {
                    *self.store_dismissed.borrow_mut() = None;
                }
                // A page of a site that has a saved zoom opens at it.
                self.apply_site_zoom(tab_id, &url);
                // A page of a muted site starts silent, including media that
                // the page creates during parsing.
                self.apply_site_audio(tab_id, &url);
                if tab_id == self.active_tab_id() {
                    self.refresh();
                }
            }
            SlotEvent::TitleChanged { tab_id, title } => {
                let title = title.unwrap_or_default();
                if let Some(tab) = self.model.borrow_mut().get_mut(tab_id as u32) {
                    if !title.trim().is_empty() {
                        tab.title = title.clone();
                    }
                }
                if !title.trim().is_empty() {
                    self.tabs_event(
                        "tabs.onUpdated",
                        &serde_json::json!({ "tabId": tab_id, "changeInfo": { "title": title } }),
                    );
                }
                self.refresh();
            }
            SlotEvent::LoadStatus { tab_id, status } => {
                if let Some(start) = self.nav_start.get() {
                    tracing::debug!(
                        stage = ?status,
                        ms = start.elapsed().as_millis() as u64,
                        tab_id,
                        "navigation stage"
                    );
                }
                // G8.3: a new document in the fullscreen tab ends the old
                // document's fullscreen state.
                if status == LoadState::Started
                    && self.fullscreen.get()
                    && tab_id == self.fullscreen_tab.get()
                {
                    self.exit_page_fullscreen("the page navigated");
                }
                let (loading, message) = match status {
                    LoadState::Started => (true, "Loading…".to_string()),
                    LoadState::HeadParsed => (true, "Rendering…".to_string()),
                    // Servo reports `Complete` for its own error pages too, and
                    // it has no error callback, so the status line states the
                    // fact (the load ended) and never claims success. The page
                    // itself shows what came back.
                    LoadState::Complete => {
                        // A finished load is the moment a visit becomes real.
                        self.record_visit(tab_id);
                        (false, "Loading finished".to_string())
                    }
                    LoadState::Stopped => (false, "Load stopped".to_string()),
                };
                self.set_loading(tab_id, loading);
                let tab_url = self
                    .model
                    .borrow()
                    .tabs()
                    .iter()
                    .find(|tab| u64::from(tab.id) == tab_id)
                    .map(|tab| tab.url.clone())
                    .unwrap_or_default();
                self.apply_site_audio(tab_id, &tab_url);
                self.status.set_message(&message);
                // G6.5: the loading state of a tab, as `tabs.onUpdated` reports
                // it in Chrome and Firefox.
                let phase = match status {
                    LoadState::Started | LoadState::HeadParsed => Some("loading"),
                    LoadState::Complete => Some("complete"),
                    LoadState::Stopped => None,
                };
                if let Some(phase) = phase {
                    self.tabs_event(
                        "tabs.onUpdated",
                        &serde_json::json!({ "tabId": tab_id, "changeInfo": { "status": phase } }),
                    );
                }
                // A load that ends is the last chance to put the page on
                // screen. See `load_follow_up` for why this is a paint and
                // never a resize.
                if load_follow_up(status) == LoadFollowUp::Repaint {
                    self.repaint_page(tab_id);
                }
                // A new page has a new tree: the panel follows it while open.
                if status == LoadState::Complete
                    && tab_id == self.active_tab_id()
                    && self.page_tools.is_open()
                {
                    self.refresh_dom();
                }
                // G5: content scripts enter with the document. `Started` marks a
                // new document, `HeadParsed` is the first honest moment for
                // `document_start`, and `Complete` carries the rest (Servo 0.8
                // has no idle callback, so `document_idle` runs here too).
                match status {
                    LoadState::Started => {
                        let generation = self.frame_generation.borrow().get(&tab_id).copied().unwrap_or(0);
                        self.frame_generation.borrow_mut().insert(tab_id, generation.wrapping_add(1));
                        self.extensions.forget_tab(tab_id);
                        // G5.3: a new document starts with an empty panel.
                        self.page_tools.clear(tab_id);
                    }
                    LoadState::HeadParsed => {
                        // A reload does not always report `Started`: a toolbar
                        // reload reported only `HeadParsed` and `Complete`, so
                        // the old document's bookkeeping outlived the page and
                        // an extension never ran again. A new document starts
                        // here, for every load. Each run stage is remembered
                        // separately, so a second forget costs nothing.
                        let generation = self.frame_generation.borrow().get(&tab_id).copied().unwrap_or(0);
                        self.frame_generation.borrow_mut().insert(tab_id, generation.wrapping_add(1));
                        self.extensions.forget_tab(tab_id);
                        self.inject_content_scripts(tab_id, RunAt::DocumentStart)
                    }
                    LoadState::Complete => {
                        self.inject_content_scripts(tab_id, RunAt::DocumentEnd);
                        self.inject_content_scripts(tab_id, RunAt::DocumentIdle);
                    }
                    LoadState::Stopped => {}
                }
            }
            SlotEvent::ScriptError {
                tab_id,
                tag,
                message,
            } => {
                tracing::warn!(tab_id, %tag, %message, "extension script failed");
                self.extensions.record_error(&tag, &message);
            }
            SlotEvent::Console {
                tab_id,
                level,
                message,
            } => {
                // G5: a content script's `chrome.*` call travels as one
                // console line. It is a call, not output, so it is answered
                // here and never reaches the panel.
                if let Some(url) = bridge::console_call(&message) {
                    self.on_bridge_url(tab_id, &url);
                    return;
                }
                // G7.2: the page said what is under the pointer, so the menu
                // can name the real link, image and selection.
                if let Some(json) = page_menu::target(&message) {
                    let value: Value = serde_json::from_str(json).unwrap_or(Value::Null);
                    self.show_page_menu_at(ClickTarget::from_json(&value));
                    return;
                }
                // G5.4: a row of the page menu reports itself the same way.
                if let Some(command) = page_menu::command(&message) {
                    let command = command.to_string();
                    self.run_page_menu_item(&command);
                    return;
                }
                tracing::debug!(tab_id, %level, %message, "page console");
                self.page_tools.append(tab_id, &level, &message);
            }
            SlotEvent::Inspect {
                tab_id,
                tag: answer,
                json,
            } => {
                // G6.2: the value of a `scripting.executeScript` call. It is
                // answered for its own tab, not only for the one on show.
                if answer.starts_with("scriptres:") {
                    self.on_script_result(tab_id, &answer, &json);
                    return;
                }
                if answer.starts_with("frameq:") {
                    self.on_frame_list(&answer, &json);
                    return;
                }
                if answer.starts_with("extframe:") || answer.starts_with("extcss:") {
                    self.on_frame_script_result(&answer, &json);
                    return;
                }
                if tab_id != self.active_tab_id() {
                    return;
                }
                // G6.1: only an answer whose tag names a waiting request of
                // this tab is used. Anything else is dropped.
                let Some(method) = self.devtools.take(tab_id, &answer) else {
                    tracing::debug!(tab_id, "an answer no request waits for was dropped");
                    return;
                };
                match method {
                    Method::DomTree => self.page_tools.set_dom(&json),
                    Method::Styles => self.page_tools.set_styles(&json),
                    Method::Storage => self.page_tools.set_storage(&json),
                    Method::Edit => {
                        // A change, or the highlight. The page answers a style
                        // change with what it holds now, so a change it refused is
                        // shown as refused, never as done.
                        let answer = json.trim();
                        if let Some(outcome) = page_tools::css_answer(answer) {
                            match outcome {
                                page_tools::CssOutcome::Problem(problem) => self.page_tools.note(
                                    tab_id,
                                    &format!("the page did not make the style change: {problem}"),
                                ),
                                // A change the page took clears an older reason,
                                // so a fixed declaration does not keep it.
                                page_tools::CssOutcome::Done => self.page_tools.clear_note(tab_id),
                            }
                            return;
                        }
                        // A page that refused the change says so here, so the
                        // panel never claims it.
                        if answer.starts_with("refused") || answer.starts_with("no element") {
                            self.page_tools
                                .note(tab_id, &format!("the page did not take the change: {answer}"));
                        }
                    }
                    other => tracing::warn!(
                        method = other.name(),
                        "an answer with no frontend yet"
                    ),
                }
            }
            // G6: one web request of the page, for the Network view. The view
            // exists only while the panel is open; the engine is told to stop
            // reporting when it closes.
            SlotEvent::Request {
                tab_id,
                request_id,
                method,
                url,
                destination,
                main_frame,
                redirect,
                referrer,
                headers,
                blocked,
                at,
            } => {
                // G8 M7: the request id comes from Servo's request, the same
                // one the response of this request carries.
                self.deliver_web_request(
                    &request_id,
                    tab_id,
                    &method,
                    &url,
                    &destination,
                    &referrer,
                    &headers,
                );
                self.page_tools.add_request(
                    tab_id,
                    RequestRow {
                        method,
                        url,
                        destination,
                        main_frame,
                        redirect,
                        referrer,
                        headers,
                        blocked,
                        at,
                        request_id,
                        response: None,
                    },
                );
            }
            SlotEvent::PageFocus(focused) => {
                self.set_page_focus(focused);
            }
            SlotEvent::HostLog { level, message } => {
                tracing::debug!(%level, %message, "engine host log");
                self.status.set_message(&message);
            }
            SlotEvent::Exited { pid, reason } => {
                tracing::warn!(pid, %reason, "the engine host stopped");
                self.page_visible.set(false);
                self.show_crash(&reason);
            }
            SlotEvent::History {
                tab_id,
                can_go_back,
                can_go_forward,
            } => {
                if tab_id == self.active_tab_id() {
                    self.toolbar.back.set_sensitive(can_go_back);
                    self.toolbar.forward.set_sensitive(can_go_forward);
                }
            }
            SlotEvent::Html { tab_id, html } => {
                // G5.4: the page's own file, as the engine read it.
                if tab_id == self.active_tab_id() {
                    page_tools::open_text_window(&self.window, "Page source", &html);
                }
            }
            // G8.6: what Servo's network stack saw for one load. The status is
            // the real one: an HTTP 404 is a response, a refused connection is
            // not.
            SlotEvent::Response {
                tab_id,
                request_id,
                finished,
                method,
                url,
                destination,
                main_frame,
                redirects,
                status,
                status_text,
                url_list,
                headers,
                from_cache,
                aborted,
                error,
                redirect_url,
                at,
            } => {
                let _ = redirects;
                self.page_tools.add_response(
                    tab_id,
                    &request_id,
                    &method,
                    &url,
                    &destination,
                    main_frame,
                    page_tools::ResponseFacts {
                        status,
                        status_text: status_text.clone(),
                        headers: headers.clone(),
                        url_list: url_list.clone(),
                        finished,
                        from_cache,
                        aborted,
                        error: error.clone(),
                        at,
                    },
                );
                // G8 M7: one final event per logical request. A failure or an
                // abort wins; a followed redirect is not a completion; only a
                // final HTTP response fires `onCompleted`.
                if finished {
                    match web_request::outcome(
                        redirect_url.as_deref(),
                        error.as_deref(),
                        aborted,
                    ) {
                        web_request::Outcome::Redirect => {
                            if let Some(redirect_url) = redirect_url.as_deref() {
                                self.deliver_web_redirect(
                                    tab_id,
                                    &request_id,
                                    &method,
                                    &url,
                                    &destination,
                                    status,
                                    &headers,
                                    redirect_url,
                                );
                            }
                        }
                        web_request::Outcome::Error => {
                            self.deliver_web_error(
                                tab_id,
                                &request_id,
                                &method,
                                &url,
                                &destination,
                                error.as_deref(),
                                aborted,
                            );
                        }
                        web_request::Outcome::Completed => {
                            self.deliver_web_response(
                                tab_id,
                                &request_id,
                                &method,
                                &url,
                                &destination,
                                status,
                                &headers,
                                from_cache,
                            );
                        }
                    }
                }
            }
            // G8.3: the page entered or left fullscreen.
            SlotEvent::Fullscreen {
                tab_id,
                is_fullscreen,
            } => {
                if is_fullscreen {
                    if tab_id != self.active_tab_id() {
                        // A page that is not on screen cannot take the window.
                        tracing::info!(tab_id, "a background tab asked for fullscreen");
                        let _ = self.engine.exit_fullscreen(tab_id);
                    } else {
                        self.fullscreen.set(true);
                        self.fullscreen_tab.set(tab_id);
                        self.titlebar.set_visible(false);
                        self.toolbar.root.set_visible(false);
                        self.tab_strip.root.set_visible(false);
                        self.bookmarks_bar.set_visible(false);
                        self.status_bar.set_visible(false);
                        self.window.fullscreen();
                        if !self.window.is_fullscreen() {
                            tracing::warn!(tab_id, "the window manager did not enter fullscreen");
                            self.status
                                .set_message("The window manager did not enter fullscreen.");
                            let _ = self.engine.exit_fullscreen(tab_id);
                        }
                        self.sync_viewport();
                    }
                } else if self.fullscreen.get() && tab_id == self.fullscreen_tab.get() {
                    self.leave_page_fullscreen();
                }
            }
            // G8.3: a page asks for a permission. The stored decision answers
            // it, or the prompt does; the page's script thread waits.
            SlotEvent::Permission {
                tab_id,
                request_id,
                origin,
                feature,
            } => {
                self.on_permission_request(tab_id, request_id, &origin, &feature);
            }
            // G8.4: the page wants the system clipboard.
            SlotEvent::ClipboardRead {
                tab_id,
                request_id,
                origin,
                user_paste,
            } => {
                self.on_clipboard_read(tab_id, request_id, &origin, user_paste);
            }
            SlotEvent::ClipboardWrite { tab_id, text } => {
                if let Some(display) = gdk::Display::default() {
                    display.clipboard().set_text(&text);
                }
                tracing::debug!(tab_id, chars = text.chars().count(), "clipboard write");
                self.status.set_message(&format!(
                    "The page wrote {} characters to the clipboard",
                    text.chars().count()
                ));
            }
            SlotEvent::ClipboardClear { tab_id } => {
                if let Some(display) = gdk::Display::default() {
                    display.clipboard().set_text("");
                }
                tracing::debug!(tab_id, "clipboard clear");
            }
            // G8.5: the page showed a notification. Servo checked the
            // permission already, so this is a page the user allowed.
            SlotEvent::Notification {
                tab_id,
                origin,
                title,
                body,
                tag,
            } => {
                self.on_page_notification(tab_id, &origin, &title, &body, &tag);
            }
            // G8.5: one position, or a watch, of a page the user allowed.
            SlotEvent::GeolocationRequest {
                tab_id,
                request_id,
                origin,
                high_accuracy,
            } => {
                self.on_geolocation_request(tab_id, request_id, &origin, high_accuracy);
            }
            SlotEvent::GeolocationWatchStart {
                tab_id,
                watch_id,
                origin,
                high_accuracy,
            } => {
                self.on_geolocation_watch_start(tab_id, watch_id, &origin, high_accuracy);
            }
            SlotEvent::GeolocationWatchStop { tab_id, watch_id } => {
                self.geo_watches.borrow_mut().remove(&watch_id);
                if let Some(timer) = self.geo_timers.borrow_mut().remove(&watch_id) {
                    timer.remove();
                }
                if self.geo_watches.borrow().is_empty() && self.geo_requests.borrow().is_empty() {
                    self.geolocation.idle();
                }
                tracing::debug!(tab_id, watch_id, "geolocation watch stopped");
            }
            SlotEvent::PageCrashed { tab_id, reason } => {
                tracing::warn!(tab_id, %reason, "the page stopped");
                self.show_crash(&format!("The page stopped: {reason}"));
            }
        }
    }
}

// =====================================================================
// G8.6 recovery: the tail of this file was lost and is rebuilt here from
// the G4-16 known-good source, the call sites and the tests. The methods
// below are the ones the rest of the file calls.
// =====================================================================

impl BrowserWindow {
    fn show_crash(self: &Rc<Self>, reason: &str) {
        self.crash.reason.set_text(reason);
        self.forwarded_keys.borrow_mut().clear();
        self.startup.hide();
        // One surface at a time: the crash view replaces the start page too.
        self.newtab.root.set_visible(false);
        self.crash.root.set_visible(true);
        self.status.set_engine("crashed", false);
        self.status.set_message(&format!(
            "Engine host stopped: {reason}. Use Restart engine to start a new host."
        ));
    }

    fn set_page_focus(self: &Rc<Self>, focused: bool) {
        if self.page_focused.get() == focused {
            return;
        }
        self.page_focused.set(focused);
        if !focused {
            // No half events: a press that never gets its release stays out of
            // the page.
            self.forwarded_keys.borrow_mut().clear();
        }
        if self.engine.is_attached() {
            let _ = self.engine.send_page_focus(self.active_tab_id(), focused);
            if focused {
                let _ = self.engine.pointer_move(self.active_tab_id(), 0.0, 0.0);
            }
        }
    }

    fn forward_key(&self, phase: KeyState, key: gdk::Key, state: gdk::ModifierType) -> bool {
        if !self.page_focused.get() {
            return false;
        }
        if !self.engine.is_attached() {
            // The host is gone: never swallow a key for a dead page.
            self.page_focused.set(false);
            self.forwarded_keys.borrow_mut().clear();
            return false;
        }

        let stroke = input::map(key);

        // A repeat is a press of a key that is still down. A release only goes
        // out for a key that went down, so the page never sees a stuck key.
        let repeat = if phase == KeyState::Up {
            if !self.forwarded_keys.borrow_mut().release(&stroke) {
                return false;
            }
            false
        } else {
            self.forwarded_keys.borrow_mut().press(&stroke)
        };

        // Shift stays a modifier; Ctrl and Alt suppress typing.
        if stroke.code == "AltRight" && stroke.key == "AltGraph" {
            self.alt_graph.set(phase == KeyState::Down);
        }
        let text = input::page_text(&stroke, state);
        match self.engine.send_key(
            self.active_tab_id(),
            phase,
            &stroke.key,
            &stroke.code,
            input::modifier_bits(state, self.alt_graph.get()),
            repeat,
            text,
        ) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "cannot send a key to the host");
                self.page_focused.set(false);
                self.forwarded_keys.borrow_mut().clear();
                false
            }
        }
    }

    fn attach_tabs(self: &Rc<Self>) {
        let tabs: Vec<(u64, String)> = self
            .model
            .borrow()
            .tabs()
            .iter()
            .map(|tab| (u64::from(tab.id), tab.url.clone()))
            .collect();
        let active = self.active_tab_id();
        tracing::info!(?tabs, active, "attaching pages to the host");

        // A tab that is restored with its page starts a navigation now, so the
        // stage timings cover it like a typed address.
        if tabs.iter().any(|(_, url)| !url.is_empty()) {
            self.nav_start.set(Some(std::time::Instant::now()));
        }
        // Every tab gets its own WebView with the page it had. Creating with
        // the URL avoids the race against the WebView's initial about:blank.
        for (tab_id, url) in &tabs {
            let url = if url.is_empty() { None } else { Some(url.as_str()) };
            if let Err(error) = self.engine.create_tab(*tab_id, url) {
                tracing::warn!(tab_id, %error, "cannot create the page");
            }
        }
        if let Err(error) = self.engine.activate_tab(active) {
            tracing::warn!(tab_id = active, %error, "cannot activate the page");
        }
        // A new tab, a closed tab and a restored host all change which tab the
        // panel describes.
        self.page_tools.show_tab(active);
        self.sync_all_audio();
    }

    fn active_tab_id(&self) -> u64 {
        u64::from(self.model.borrow().active().id)
    }

    fn navigate(self: &Rc<Self>, input: &str) {
        match navigation::resolve(input) {
            Target::Url(url) => self.navigate_to(&url),
            Target::Search(query) => {
                // The settings choose the engine; the default is DuckDuckGo.
                let url = self.settings.borrow().search_url(&query);
                self.status.set_message(&format!("Searching for “{query}”"));
                self.navigate_to(&url);
            }
            Target::Refused(reason) => {
                self.toolbar.set_security_from_url("");
                self.status.set_message(&reason);
            }
        }
    }

    fn navigate_to(self: &Rc<Self>, url: &str) {
        if !self.engine.is_attached() {
            self.status
                .set_message("The engine host is not attached yet — try again in a moment");
            return;
        }
        let tab_id = self.active_tab_id();
        match self.engine.navigate(tab_id, url) {
            Ok(()) => {
                self.nav_start.set(Some(std::time::Instant::now()));
                // The tab remembers what was asked for, so a host restart can
                // restore it even if Servo never got as far as a URL change.
                if let Some(tab) = self.model.borrow_mut().get_mut(tab_id as u32) {
                    tab.url = url.to_string();
                }
                self.status.set_message(&format!("Loading {url}…"));
                self.toolbar.entry.set_text(&display_url(url));
                self.toolbar.set_security_from_url(url);
                self.toolbar.set_site(url);
                self.set_loading(tab_id, true);
                // A page is on its way: the start page gives the area back.
                self.update_page_view();
            }
            Err(error) => self
                .status
                .set_message(&format!("Cannot navigate to {url}: {error}")),
        }
    }

    fn navigation_action(self: &Rc<Self>, action: NavAction) {
        if !self.engine.is_attached() {
            self.status.set_message("The engine host is not attached");
            return;
        }
        let tab_id = self.active_tab_id();
        if let Err(error) = self.engine.navigation(tab_id, action) {
            self.status
                .set_message(&format!("The host refused the action: {error}"));
        }
    }

    fn set_loading(self: &Rc<Self>, tab_id: u64, loading: bool) {
        let active = tab_id == self.active_tab_id();
        if let Some(tab) = self.model.borrow_mut().get_mut(tab_id as u32) {
            tab.loading = loading;
        }
        if active {
            self.refresh();
        } else {
            self.tab_strip_rebuild();
        }
    }

    fn refresh(self: &Rc<Self>) {
        let model = self.model.borrow();

        let this = self.clone();
        let select: Rc<dyn Fn(u32)> = Rc::new(move |id| this.select_tab(id));
        let this = self.clone();
        let close: Rc<dyn Fn(u32)> = Rc::new(move |id| this.close_tab(id));

        self.tab_strip.rebuild(&model, &select, &close);

        let active = model.active();
        // A tab with no page shows an empty address bar, never `about:blank`.
        let url = if is_blank(&active.url) {
            String::new()
        } else {
            display_url(&active.url)
        };
        if !self.toolbar.entry.has_focus() {
            self.toolbar.entry.set_text(&url);
        }
        self.toolbar.set_security_from_url(&active.url);
        self.toolbar.set_site(&active.url);
        self.status.set_link(&url);
        self.window
            .set_title(Some(&format!("{} — Foxium", active.title)));
        let page_url = active.url.clone();
        drop(model);

        self.refresh_star();
        self.refresh_audio();
        // G5.2: a store page that names an add-on this browser does not have
        // offers the install bar. The bar is Foxium's own; the page cannot ask.
        self.offer_store_install(&page_url);
        self.update_page_view();
    }

    fn go_home(self: &Rc<Self>) {
        match self.settings.borrow().homepage_url().map(|url| url.to_string()) {
            Some(url) => self.navigate_to(&url),
            None => {
                let id = self.active_tab_id() as u32;
                if let Some(tab) = self.model.borrow_mut().get_mut(id) {
                    tab.url = String::new();
                    tab.title = "New Tab".into();
                }
                self.refresh();
                self.focus_omnibox();
                self.status.set_message("New tab");
            }
        }
    }

    fn new_tab(self: &Rc<Self>) {
        let id = self.model.borrow_mut().add();
        {
            // The new tab shows the Foxium start page: no URL, empty address
            // bar, and the keyboard in it.
            let mut model = self.model.borrow_mut();
            if let Some(tab) = model.get_mut(id) {
                tab.url = String::new();
                tab.title = "New Tab".into();
            }
        }
        if self.engine.is_attached() {
            if let Err(error) = self.engine.create_tab(u64::from(id), None) {
                tracing::warn!(%error, "cannot create a page for the new tab");
            }
            let _ = self.engine.activate_tab(u64::from(id));
            self.apply_site_audio(u64::from(id), "");
        }
        // G6.5: a real tab action reaches `tabs.onCreated` and `onActivated`.
        let window_id = self.window_id_value();
        let index = self.model.borrow().tabs().len().saturating_sub(1);
        self.tabs_event(
            "tabs.onCreated",
            &serde_json::json!({
                "id": u64::from(id),
                "windowId": window_id,
                "index": index,
                "active": true,
                "url": "",
                "title": "New Tab",
            }),
        );
        self.tabs_event(
            "tabs.onActivated",
            &serde_json::json!({ "tabId": u64::from(id), "windowId": window_id }),
        );
        // The panel and the action bar belong to the tab on screen.
        self.page_tools.show_tab(u64::from(id));
        self.refresh_extension_bar();
        self.refresh();
        self.focus_omnibox();
        self.status.set_message("New tab");
    }

    fn close_tab(self: &Rc<Self>, id: u32) {
        let tab = u64::from(id);
        // G8.3: closing the fullscreen tab leaves fullscreen first, through the
        // page's own `exitFullscreen`.
        if self.fullscreen.get() && tab == self.fullscreen_tab.get() {
            self.exit_page_fullscreen("the tab was closed");
        }
        // G8.5: a closed tab takes its notification with it.
        if let Some(notification) = self.notifications.borrow_mut().remove(&tab) {
            if let Some(app) = self.window.application() {
                app.withdraw_notification(&notification);
            }
        }
        // G8.5: the position requests and watches of the closed tab end here.
        self.geo_requests.borrow_mut().retain(|_, owner| *owner != tab);
        self.geo_watches.borrow_mut().retain(|_, owner| *owner != tab);
        if self.geo_requests.borrow().is_empty() && self.geo_watches.borrow().is_empty() {
            self.geolocation.idle();
        }
        // G6.1/G5/G5.3: its developer tools session, its injected scripts and
        // its panel rows die with the tab.
        self.devtools.close(tab);
        self.extensions.forget_tab(tab);
        self.frame_generation.borrow_mut().remove(&tab);
        self.frame_queries.borrow_mut().retain(|_, (owner, _, _)| *owner != tab);
        self.page_tools.clear(tab);
        // G4.20: the tab's own zoom entry goes with it.
        self.tab_zoom.borrow_mut().remove(&id);
        let before: Vec<u32> = self.model.borrow().tabs().iter().map(|tab| tab.id).collect();
        self.model.borrow_mut().close(id);
        let after: Vec<u32> = self.model.borrow().tabs().iter().map(|tab| tab.id).collect();

        if self.engine.is_attached() {
            // Closing the last tab replaces it with an empty one; the host must
            // follow both the removal and the replacement.
            for gone in before.iter().filter(|id| !after.contains(id)) {
                let _ = self.engine.close_tab(u64::from(*gone));
            }
            for added in after.iter().filter(|id| !before.contains(id)) {
                let _ = self.engine.create_tab(u64::from(*added), None);
            }
            let _ = self.engine.activate_tab(self.active_tab_id());
        }
        // G6.5: `tabs.onRemoved` names the tab that is gone, not the one on
        // screen now, and says that its window still lives.
        self.tabs_event(
            "tabs.onRemoved",
            &serde_json::json!({
                "tabId": u64::from(id),
                "windowId": self.window_id_value(),
                "isWindowClosing": false,
            }),
        );
        // The panel follows the tab that is on screen now.
        self.page_tools.show_tab(self.active_tab_id());
        self.refresh();
    }

    fn close_active_tab(self: &Rc<Self>) {
        let id = self.model.borrow().active().id;
        self.close_tab(id);
    }

    fn select_tab(self: &Rc<Self>, id: u32) {
        self.model.borrow_mut().activate(id);
        self.activate_in_host();
        // G6.5: the active tab changed by the user, not by a new tab.
        self.tabs_event(
            "tabs.onActivated",
            &serde_json::json!({
                "tabId": u64::from(id),
                "windowId": self.window_id_value(),
            }),
        );
        self.refresh();
    }

    fn next_tab(self: &Rc<Self>) {
        self.model.borrow_mut().next();
        self.activate_in_host();
        self.refresh();
    }

    fn previous_tab(self: &Rc<Self>) {
        self.model.borrow_mut().previous();
        self.activate_in_host();
        self.refresh();
    }

    fn activate_index(self: &Rc<Self>, index: usize) {
        self.model.borrow_mut().activate_index(index);
        self.activate_in_host();
        self.refresh();
    }

    fn tab_strip_rebuild(self: &Rc<Self>) {
        let this = self.clone();
        let select: Rc<dyn Fn(u32)> = Rc::new(move |id| this.select_tab(id));
        let this = self.clone();
        let close: Rc<dyn Fn(u32)> = Rc::new(move |id| this.close_tab(id));
        self.tab_strip.rebuild(&self.model.borrow(), &select, &close);
    }

    fn focus_omnibox(self: &Rc<Self>) {
        // A click on the page gives the page the keyboard, and GTK focus may
        // already be in the entry, so no focus-enter signal would arrive. Take
        // the keyboard back explicitly, or the typed text goes to the page.
        self.set_page_focus(false);
        self.toolbar.entry.grab_focus();
        self.toolbar.entry.select_region(0, -1);
    }

    fn watch_omnibox_click(self: &Rc<Self>) {
        let click = gtk4::GestureClick::new();
        let this = self.clone();
        click.connect_pressed(move |_, _, _, _| this.set_page_focus(false));
        // Capture phase: the entry handles a press itself, so a bubble-phase
        // gesture would never hear it.
        click.set_propagation_phase(gtk4::PropagationPhase::Capture);
        self.toolbar.entry.add_controller(click);
    }

    fn log_metrics(self: &Rc<Self>) {
        let this = self.clone();
        glib::timeout_add_local_once(Duration::from_millis(600), move || {
            let surface = this.window.surface();
            tracing::info!(
                window_width = this.window.width(),
                window_height = this.window.height(),
                allocated_width = this.window.allocated_width(),
                allocated_height = this.window.allocated_height(),
                surface_width = surface.as_ref().map(gdk::Surface::width),
                surface_height = surface.as_ref().map(gdk::Surface::height),
                content_x = this.content.compute_bounds(&this.window).map(|b| b.x()),
                content_y = this.content.compute_bounds(&this.window).map(|b| b.y()),
                page_x = this.page_host.compute_bounds(&this.window).map(|b| b.x()),
                page_y = this.page_host.compute_bounds(&this.window).map(|b| b.y()),
                "geometry probe"
            );

            let header = this.window.titlebar().map_or(0, |bar| bar.allocated_height());
            let toolbar = this.toolbar.root.allocated_height();
            let bookmarks = this.bookmarks_bar.allocated_height();
            let status = this.status_bar.allocated_height();
            let page = this.page_host.allocated_height();
            let scale = this.window.scale_factor();

            tracing::info!(
                header,
                toolbar,
                bookmarks,
                status,
                page,
                scale,
                "chrome metrics (logical px)"
            );

            match this.viewport() {
                Some(viewport) => tracing::info!(
                    x = viewport.x,
                    y = viewport.y,
                    width = viewport.width,
                    height = viewport.height,
                    scale = viewport.scale,
                    "page viewport rectangle for G3 (device px)"
                ),
                None => tracing::warn!("page viewport rectangle is not available yet"),
            }
        });
    }
}

fn startup_hold() -> u64 {
    std::env::var("FOXIUM_STARTUP_HOLD_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(450)
}

fn theme_from_settings(settings: &Settings) -> Theme {
    match settings.theme {
        ThemeChoice::Dark => Theme::Dark,
        ThemeChoice::Light => Theme::Light,
        ThemeChoice::System => Theme::System,
    }
}

fn theme_choice(theme: Theme) -> ThemeChoice {
    match theme {
        Theme::Dark => ThemeChoice::Dark,
        Theme::Light => ThemeChoice::Light,
        Theme::System => ThemeChoice::System,
    }
}

fn apply_density(window: &gtk4::ApplicationWindow, density: Density) {
    window.remove_css_class("dense");
    if density == Density::Compact {
        window.add_css_class("dense");
    }
}

fn is_blank(url: &str) -> bool {
    let url = url.trim();
    url.is_empty() || url == BLANK_PAGE
}

fn page_point_in(
    origin: (f64, f64),
    width: f64,
    height: f64,
    scale: f64,
    point: (f64, f64),
) -> Option<(f64, f64)> {
    if !(scale > 0.0) {
        return None;
    }
    let (px, py) = (
        (point.0 - origin.0) * scale,
        (point.1 - origin.1) * scale,
    );
    if px < 0.0 || py < 0.0 || px >= width || py >= height {
        return None;
    }
    Some((px, py))
}

struct StartupView {
    root: gtk4::Box,
    status: gtk4::Label,
    hint: gtk4::Label,
}

impl StartupView {
    fn new() -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        root.add_css_class("startup");
        root.set_halign(gtk4::Align::Center);
        root.set_valign(gtk4::Align::Center);
        root.set_vexpand(true);

        let logo = brand::logo(96);
        logo.set_halign(gtk4::Align::Center);
        logo.set_margin_bottom(6);

        let title = widgets::label("Foxium", "startup-title");
        title.set_halign(gtk4::Align::Center);

        let sub = widgets::label("An independent browser for Linux", "startup-sub");
        sub.set_halign(gtk4::Align::Center);

        let spinner = gtk4::Spinner::new();
        spinner.add_css_class("startup-spinner");
        spinner.set_halign(gtk4::Align::Center);
        spinner.set_margin_top(10);
        spinner.set_spinning(true);

        let status = widgets::label("Starting Foxium…", "startup-status");
        status.set_halign(gtk4::Align::Center);

        let hint = widgets::label("", "startup-hint");
        hint.set_halign(gtk4::Align::Center);
        hint.set_visible(false);

        root.append(&logo);
        root.append(&title);
        root.append(&sub);
        root.append(&spinner);
        root.append(&status);
        root.append(&hint);

        Self { root, status, hint }
    }

    /// Shows the view with `text` as the status line.
    fn show(&self, text: &str) {
        self.status.set_text(text);
        self.status.remove_css_class("error");
        self.hint.set_visible(false);
        self.root.set_visible(true);
    }

    fn hide(&self) {
        self.root.set_visible(false);
    }

    /// A second line, for a slow host. It never claims progress.
    fn set_hint(&self, text: &str) {
        self.hint.set_text(text);
        self.hint.set_visible(!text.is_empty());
    }
}

struct CrashPanel {
    root: gtk4::Box,
    reason: gtk4::Label,
    restart: gtk4::Button,
}

impl CrashPanel {
    fn new() -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        root.add_css_class("crash-panel");
        root.set_halign(gtk4::Align::Center);
        root.set_valign(gtk4::Align::Center);
        // The only visible child of the page box, so it owns the whole page
        // area and the box centres it.
        root.set_vexpand(true);
        root.set_visible(false);

        let logo = brand::logo(64);
        logo.set_halign(gtk4::Align::Center);
        logo.set_margin_bottom(4);

        let title = widgets::label("Engine host stopped", "crash-title");
        title.set_halign(gtk4::Align::Center);

        let reason = widgets::label("", "crash-reason");
        reason.set_halign(gtk4::Align::Center);
        reason.set_wrap(true);
        reason.set_max_width_chars(56);

        let restart = gtk4::Button::with_label("Restart engine");
        restart.add_css_class("crash-restart");
        restart.set_halign(gtk4::Align::Center);
        restart.set_margin_top(6);

        let note = widgets::label(
            "The page area stays empty until a new host attaches. Keys stay with the browser, not with a dead page.",
            "crash-note",
        );
        note.set_halign(gtk4::Align::Center);

        root.append(&logo);
        root.append(&title);
        root.append(&reason);
        root.append(&restart);
        root.append(&note);

        Self {
            root,
            reason,
            restart,
        }
    }
}

impl BrowserWindow {
    /// True when `tab` is one of this window's tabs.
    fn tab_exists(&self, tab: u64) -> bool {
        self.model
            .borrow()
            .tabs()
            .iter()
            .any(|known| u64::from(known.id) == tab)
    }

    /// Moves one tab to `index`. `false` when there is no such tab.
    fn move_tab(self: &Rc<Self>, id: u64, index: usize) -> bool {
        let moved = self.model.borrow_mut().move_tab(id as u32, index);
        if moved {
            self.tab_strip_rebuild();
            self.refresh();
        }
        moved
    }

    /// Tells the host which tab is on screen, then follows it with the chrome.
    fn activate_in_host(self: &Rc<Self>) {
        let tab = self.active_tab_id();
        if self.engine.is_attached() {
            if let Err(error) = self.engine.activate_tab(tab) {
                tracing::warn!(%error, "the tab did not become active in the engine");
            }
        }
        self.sync_viewport();
        // The panel and the action bar belong to one tab, so both follow it.
        self.page_tools.show_tab(tab);
        self.refresh_extension_bar();
    }

    /// Presents the picture the engine already has. Never a resize: a resize
    /// clears the window and waits for a new frame.
    fn repaint_page(&self, tab_id: u64) {
        if let Err(error) = self.engine.repaint(tab_id) {
            tracing::warn!(%error, tab_id, "the page could not be presented again");
        }
    }

    /// Opens a page at the zoom the user saved for its site.
    fn apply_site_zoom(self: &Rc<Self>, tab_id: u64, url: &str) {
        let Some(origin) = zoom::origin_of(url) else {
            return;
        };
        let factor = self.zoom_store.borrow().factor(&origin).unwrap_or(1.0);
        self.tab_zoom.borrow_mut().insert(tab_id as u32, factor);
        if let Err(error) = self.engine.set_zoom(tab_id, factor) {
            tracing::warn!(%error, tab_id, "the saved zoom did not reach the page");
        }
    }

    /// Shows the mute state of the page on screen in the toolbar and the menu.
    fn refresh_audio(self: &Rc<Self>) {
        let url = self.model.borrow().active().url.clone();
        let (muted, mute_all, has_site) = {
            let audio = self.audio_store.borrow();
            (
                audio.is_url_muted(&url),
                audio.mute_all,
                audio::site_key(&url).is_some(),
            )
        };
        self.mute_guard.set(true);
        self.toolbar.mute.set_active(muted);
        self.mute_guard.set(false);
        self.toolbar.mute.set_sensitive(has_site);
        self.toolbar.mute.set_icon_name(if muted {
            "audio-volume-muted-symbolic"
        } else {
            "audio-volume-high-symbolic"
        });
        self.toolbar.mute.set_tooltip_text(Some(if muted {
            "Unmute this website"
        } else {
            "Mute this website"
        }));
        if let Some(controls) = self.menu_controls.borrow().as_ref() {
            controls.set_site_muted(muted);
            controls.set_all_muted(mute_all);
        }
    }

    /// Mutes or unmutes one website. The choice applies to every open tab of
    /// that website and to that website in later sessions.
    fn set_site_muted(self: &Rc<Self>, muted: bool) {
        let url = self.model.borrow().active().url.clone();
        let Some(site) = audio::site_key(&url) else {
            self.status.set_message("This page has no website to mute");
            self.refresh_audio();
            return;
        };
        if self.audio_store.borrow().mute_all && !muted {
            self.status
                .set_message("All sound is muted — turn it off in the menu first");
            self.refresh_audio();
            return;
        }
        let save_error = {
            let mut audio = self.audio_store.borrow_mut();
            audio.set_site_muted(&site, muted);
            audio.save(&self.profile).err()
        };
        if let Some(error) = save_error {
            tracing::warn!(%error, "the sound preference of the site was not saved");
        }
        if self.engine.is_attached() {
            if let Err(error) = self.engine.set_site_muted(&site, muted) {
                tracing::warn!(%error, %site, "the site mute did not reach the engine");
            }
        }
        self.sync_all_audio();
        self.status.set_message(&format!(
            "{} {site}",
            if muted {
                "Muted sound on"
            } else {
                "Sound is on for"
            }
        ));
    }

    /// Mutes or unmutes all sound in Foxium. The system sound is never changed.
    fn set_all_muted(self: &Rc<Self>, muted: bool) {
        if self.audio_store.borrow().mute_all == muted {
            self.refresh_audio();
            return;
        }
        let save_error = {
            let mut audio = self.audio_store.borrow_mut();
            audio.mute_all = muted;
            audio.save(&self.profile).err()
        };
        if let Some(error) = save_error {
            tracing::warn!(%error, "the browser sound preference was not saved");
        }
        if self.engine.is_attached() {
            if let Err(error) = self.engine.set_all_muted(muted) {
                tracing::warn!(%error, "the browser mute did not reach the engine");
                self.status
                    .set_message(&format!("Could not change the sound: {error}"));
                self.refresh_audio();
                return;
            }
        }
        self.refresh_audio();
        self.status.set_message(if muted {
            "All sound in Foxium is muted"
        } else {
            "All sound in Foxium is on"
        });
    }

    /// Sends the saved mute state to the engine: first the browser-wide switch,
    /// then the site choice of every open tab. A host restart starts with a
    /// fresh backend, so this runs on every attach and after every change.
    fn sync_all_audio(self: &Rc<Self>) {
        self.refresh_audio();
        if !self.engine.is_attached() {
            return;
        }
        let tabs: Vec<(u64, String)> = self
            .model
            .borrow()
            .tabs()
            .iter()
            .map(|tab| (u64::from(tab.id), tab.url.clone()))
            .collect();
        let (mute_all, muted_sites, site_mutes) = {
            let audio = self.audio_store.borrow();
            (
                audio.mute_all,
                audio.muted_sites().iter().cloned().collect::<Vec<_>>(),
                tabs.iter()
                    .map(|(_, url)| audio.is_url_site_muted(url))
                    .collect::<Vec<_>>(),
            )
        };
        if let Err(error) = self.engine.set_all_muted(mute_all) {
            tracing::warn!(%error, "the browser mute did not reach the engine");
        }
        // A restarted host has a fresh backend. Give it every saved muted site
        // so its first media frame is already silent.
        for site in muted_sites {
            if let Err(error) = self.engine.set_site_muted(&site, true) {
                tracing::warn!(%error, %site, "the saved site mute did not reach the engine");
            }
        }
        for ((tab_id, _), muted) in tabs.into_iter().zip(site_mutes) {
            if let Err(error) = self.engine.set_muted(tab_id, muted) {
                tracing::debug!(tab_id, %error, "cannot set the mute state of the tab");
            }
        }
    }

    /// Applies the saved site mute of `url` to one tab.
    fn apply_site_audio(self: &Rc<Self>, tab_id: u64, url: &str) {
        if !self.engine.is_attached() {
            return;
        }
        let muted = self.audio_store.borrow().is_url_site_muted(url);
        if let Err(error) = self.engine.set_muted(tab_id, muted) {
            tracing::debug!(tab_id, %error, "cannot set the mute state of the tab");
        }
    }

    /// One step up or down the zoom list.
    fn zoom_step(self: &Rc<Self>, delta: i32) {
        let tab = self.active_tab_id();
        let current = self
            .tab_zoom
            .borrow()
            .get(&(tab as u32))
            .copied()
            .unwrap_or(1.0);
        let index = ZOOM_STEPS
            .iter()
            .position(|step| (*step - current).abs() < 0.001)
            .unwrap_or(5);
        let next = (index as i32 + delta).clamp(0, ZOOM_STEPS.len() as i32 - 1) as usize;
        self.set_zoom(ZOOM_STEPS[next]);
    }

    /// Back to 100 %.
    fn reset_zoom(self: &Rc<Self>) {
        self.set_zoom(1.0);
    }

    /// Sets the zoom of the tab on screen and remembers it for the site.
    fn set_zoom(self: &Rc<Self>, factor: f32) {
        let tab = self.active_tab_id();
        self.tab_zoom.borrow_mut().insert(tab as u32, factor);
        if let Err(error) = self.engine.set_zoom(tab, factor) {
            self.status
                .set_message(&format!("The zoom did not change: {error}"));
            return;
        }
        let url = self.model.borrow().active().url.clone();
        if let Some(origin) = zoom::origin_of(&url) {
            let mut store = self.zoom_store.borrow_mut();
            store.set(&origin, factor);
            if let Err(error) = store.save(&self.profile) {
                tracing::warn!(%error, "the zoom of the site was not saved");
            }
        }
        self.status
            .set_message(&format!("Zoom {} %", (factor * 100.0).round() as i64));
    }

    /// Takes the window out of fullscreen and puts the chrome back.
    fn leave_page_fullscreen(self: &Rc<Self>) {
        self.fullscreen.set(false);
        self.fullscreen_tab.set(0);
        self.titlebar.set_visible(true);
        self.toolbar.root.set_visible(true);
        self.tab_strip.root.set_visible(true);
        let settings = self.settings.borrow();
        self.bookmarks_bar.set_visible(settings.show_bookmarks_bar);
        self.status_bar.set_visible(settings.show_status_bar);
        drop(settings);
        self.window.unfullscreen();
        self.sync_viewport();
    }

    /// Asks the page to leave fullscreen through its own `exitFullscreen`, so
    /// `fullscreenElement` and `fullscreenchange` stay true.
    fn exit_page_fullscreen(self: &Rc<Self>, reason: &str) {
        let tab = self.fullscreen_tab.get();
        tracing::info!(tab_id = tab, %reason, "leaving fullscreen");
        if tab != 0 {
            if let Err(error) = self.engine.exit_fullscreen(tab) {
                tracing::warn!(%error, tab_id = tab, "the page did not leave fullscreen");
            }
        }
        self.leave_page_fullscreen();
    }

    /// A click on a desktop notification shows the tab that showed it.
    fn focus_tab_from_notification(self: &Rc<Self>, tab_id: u64) {
        if !self.tab_exists(tab_id) {
            tracing::debug!(tab_id, "a notification of a closed tab was clicked");
            return;
        }
        self.select_tab(tab_id as u32);
        self.window.present();
    }

    // ------------------------------------------------------- G8.5 geolocation

    /// One position, or a provider failure, from the location thread.
    fn on_geo_event(self: &Rc<Self>, event: crate::geolocation::GeoEvent) {
        use crate::geolocation::GeoEvent;
        match event {
            GeoEvent::Position(position) => {
                let requests: Vec<u64> = self.geo_requests.borrow().keys().copied().collect();
                for request_id in requests {
                    if let Some(timer) = self.geo_timers.borrow_mut().remove(&request_id) {
                        timer.remove();
                    }
                    self.geo_requests.borrow_mut().remove(&request_id);
                    if let Err(error) = self.engine.geolocation_answer(request_id, Some(position)) {
                        tracing::warn!(%error, request_id, "the position did not reach the page");
                    }
                }
                let watches: Vec<u64> = self.geo_watches.borrow().keys().copied().collect();
                for watch_id in watches {
                    if let Err(error) = self.engine.geolocation_update(watch_id, Some(position)) {
                        tracing::warn!(%error, watch_id, "the position update did not reach the page");
                    }
                }
                if self.geo_requests.borrow().is_empty() && self.geo_watches.borrow().is_empty() {
                    self.geolocation.idle();
                }
            }
            GeoEvent::Unavailable(reason) => {
                tracing::warn!(%reason, "the location provider has no position");
                let requests: Vec<u64> = self.geo_requests.borrow().keys().copied().collect();
                for request_id in requests {
                    if let Some(timer) = self.geo_timers.borrow_mut().remove(&request_id) {
                        timer.remove();
                    }
                    self.geo_requests.borrow_mut().remove(&request_id);
                    let _ = self.engine.geolocation_answer(request_id, None);
                }
                let watches: Vec<u64> = self.geo_watches.borrow().keys().copied().collect();
                for watch_id in watches {
                    let _ = self.engine.geolocation_update(watch_id, None);
                }
                if self.geo_requests.borrow().is_empty() && self.geo_watches.borrow().is_empty() {
                    self.geolocation.idle();
                }
                self.status.set_message(&format!("No position: {reason}"));
            }
        }
    }

    /// The stored grant decides; the provider is never asked for an origin the
    /// user did not allow.
    fn geolocation_allowed(&self, origin: &str) -> bool {
        self.permissions
            .lookup(origin, "geolocation")
            .map(|decision| decision.is_granted())
            .unwrap_or(false)
    }

    fn on_geolocation_request(
        self: &Rc<Self>,
        tab_id: u64,
        request_id: u64,
        origin: &str,
        high_accuracy: bool,
    ) {
        if !self.geolocation_allowed(origin) {
            tracing::info!(tab_id, request_id, %origin, "geolocation refused: no grant");
            let _ = self.engine.geolocation_answer(request_id, None);
            return;
        }
        tracing::info!(tab_id, request_id, %origin, high_accuracy, "geolocation requested");
        self.geo_requests.borrow_mut().insert(request_id, tab_id);
        self.geolocation.needed();
        // A provider that starts but never answers would leave the page
        // waiting forever, so the app answers `None` after 20 s.
        let this = self.clone();
        let timer = glib::timeout_add_seconds_local_once(20, move || {
            if this.geo_requests.borrow_mut().remove(&request_id).is_some() {
                this.geo_timers.borrow_mut().remove(&request_id);
                let _ = this.engine.geolocation_answer(request_id, None);
                this.status
                    .set_message("No position arrived within 20 seconds.");
                if this.geo_requests.borrow().is_empty() && this.geo_watches.borrow().is_empty() {
                    this.geolocation.idle();
                }
            }
        });
        self.geo_timers.borrow_mut().insert(request_id, timer);
    }

    fn on_geolocation_watch_start(
        self: &Rc<Self>,
        tab_id: u64,
        watch_id: u64,
        origin: &str,
        high_accuracy: bool,
    ) {
        if !self.geolocation_allowed(origin) {
            tracing::info!(tab_id, watch_id, %origin, "geolocation watch refused: no grant");
            let _ = self.engine.geolocation_update(watch_id, None);
            return;
        }
        tracing::info!(tab_id, watch_id, %origin, high_accuracy, "geolocation watch started");
        self.geo_watches.borrow_mut().insert(watch_id, tab_id);
        self.geolocation.needed();
    }

    // ------------------------------------------------------ G8.5 notification

    fn on_page_notification(
        self: &Rc<Self>,
        tab_id: u64,
        origin: &str,
        title: &str,
        body: &str,
        tag: &str,
    ) {
        let number = self.notification_counter.get() + 1;
        self.notification_counter.set(number);
        let id = format!("foxium-{tab_id}-{number}");
        if let Some(app) = self.window.application() {
            use gtk4::glib::variant::ToVariant;
            let notification = gio::Notification::new(title);
            let text = if body.is_empty() {
                origin.to_string()
            } else {
                format!("{body}\n{origin}")
            };
            notification.set_body(Some(&text));
            notification.set_default_action_and_target_value(
                "app.focus-tab",
                Some(&tab_id.to_variant()),
            );
            app.send_notification(Some(&id), &notification);
        }
        // A closed tab takes its notification with it.
        self.notifications.borrow_mut().insert(tab_id, id);
        tracing::info!(tab_id, %origin, %tag, "page notification shown");
        if body.is_empty() {
            self.status.set_message(&format!("{title} — {origin}"));
        } else {
            self.status.set_message(&format!("{title} — {body}"));
        }
    }

    // --------------------------------------------------------- G8.3 permission

    fn on_permission_request(
        self: &Rc<Self>,
        tab_id: u64,
        request_id: u64,
        origin: &str,
        feature: &str,
    ) {
        use crate::permissions::{Permissions, Policy};
        if Permissions::policy(feature) == Policy::Refuse {
            tracing::info!(tab_id, request_id, %origin, %feature, "permission refused by policy");
            let _ = self.engine.permission_decision(request_id, false);
            self.status.set_message(&format!(
                "{origin} asked for {feature}; Foxium cannot provide it."
            ));
            return;
        }
        if let Some(decision) = self.permissions.lookup(origin, feature) {
            tracing::debug!(tab_id, request_id, %origin, %feature, "permission answered from the store");
            let _ = self.engine.permission_decision(request_id, decision.is_granted());
            return;
        }
        self.show_permission_prompt(
            tab_id,
            request_id,
            origin,
            feature,
            PromptSubject::Permission,
        );
    }

    /// Shows the question, or queues the request behind the one on screen for
    /// the same origin and feature: one question answers all of them.
    fn show_permission_prompt(
        self: &Rc<Self>,
        tab_id: u64,
        request_id: u64,
        origin: &str,
        feature: &str,
        subject: PromptSubject,
    ) {
        if let Some(open) = self.permission_prompt.borrow().as_ref() {
            if open.origin == origin && open.feature == feature {
                self.permission_queue
                    .borrow_mut()
                    .push((request_id, tab_id, subject));
                return;
            }
        }
        let window = gtk4::Window::new();
        window.set_title(Some("Permission"));
        window.set_transient_for(Some(&self.window));
        window.set_modal(true);
        window.set_default_size(460, -1);

        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        body.set_margin_top(16);
        body.set_margin_bottom(16);
        body.set_margin_start(16);
        body.set_margin_end(16);
        let title = gtk4::Label::new(Some(&format!("{origin} asks for {feature}")));
        title.set_wrap(true);
        title.set_xalign(0.0);
        title.add_css_class("permission-title");
        let explain = gtk4::Label::new(Some(crate::permissions::Permissions::explanation(feature)));
        explain.set_wrap(true);
        explain.set_xalign(0.0);
        let remember = gtk4::CheckButton::with_label("Remember this decision");
        remember.set_active(true);
        let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        buttons.set_halign(gtk4::Align::End);
        let block = gtk4::Button::with_label("Block");
        let allow = gtk4::Button::with_label("Allow");
        allow.add_css_class("suggested-action");
        buttons.append(&block);
        buttons.append(&allow);
        body.append(&title);
        body.append(&explain);
        body.append(&remember);
        body.append(&buttons);
        window.set_child(Some(&body));

        *self.permission_prompt.borrow_mut() = Some(PermissionPrompt {
            window: window.clone(),
            origin: origin.to_string(),
            feature: feature.to_string(),
            remember: remember.clone(),
            request_id,
            tab_id,
            subject,
        });

        let this = self.clone();
        allow.connect_clicked(move |_| this.answer_prompt(true));
        let this = self.clone();
        block.connect_clicked(move |_| this.answer_prompt(false));
        let this = self.clone();
        window.connect_close_request(move |_| {
            // A closed prompt is a refusal, never a silent grant.
            this.answer_prompt(false);
            glib::Propagation::Proceed
        });
        window.present();
    }

    /// Answers the prompt on screen, then the requests that waited behind it.
    fn answer_prompt(self: &Rc<Self>, allow: bool) {
        use crate::permissions::Scope;
        let Some(prompt) = self.permission_prompt.borrow_mut().take() else {
            return;
        };
        let scope = if prompt.remember.is_active() {
            Scope::Persistent
        } else {
            Scope::Session
        };
        self.permissions
            .remember(&prompt.origin, &prompt.feature, allow, scope);
        self.answer_subject(prompt.request_id, prompt.subject, allow);
        prompt.window.close();

        let queued: Vec<(u64, u64, PromptSubject)> = {
            let mut queue = self.permission_queue.borrow_mut();
            let (same, rest): (Vec<_>, Vec<_>) = queue
                .drain(..)
                .partition(|(_, _, subject)| *subject == prompt.subject);
            *queue = rest;
            same
        };
        for (request_id, _tab_id, subject) in queued {
            self.answer_subject(request_id, subject, allow);
        }
    }

    /// Sends one answer to the page that waits for it.
    fn answer_subject(self: &Rc<Self>, request_id: u64, subject: PromptSubject, allow: bool) {
        match subject {
            PromptSubject::Permission => {
                let _ = self.engine.permission_decision(request_id, allow);
            }
            PromptSubject::Clipboard => {
                if allow {
                    self.read_clipboard(request_id);
                } else {
                    let _ = self.engine.clipboard_answer(request_id, None);
                }
            }
        }
    }

    // ---------------------------------------------------------- G8.4 clipboard

    fn on_clipboard_read(
        self: &Rc<Self>,
        tab_id: u64,
        request_id: u64,
        origin: &str,
        user_paste: bool,
    ) {
        // A paste is the user's own gesture: no prompt.
        if user_paste {
            tracing::debug!(tab_id, request_id, "clipboard read for a paste");
            self.read_clipboard(request_id);
            return;
        }
        match self.permissions.lookup(origin, CLIPBOARD_READ) {
            Some(decision) if decision.is_granted() => self.read_clipboard(request_id),
            Some(_) => {
                tracing::info!(tab_id, request_id, %origin, "clipboard read refused: stored denial");
                let _ = self.engine.clipboard_answer(request_id, None);
            }
            None => self.show_permission_prompt(
                tab_id,
                request_id,
                origin,
                CLIPBOARD_READ,
                PromptSubject::Clipboard,
            ),
        }
    }

    /// Reads the real desktop clipboard and answers the waiting page.
    fn read_clipboard(self: &Rc<Self>, request_id: u64) {
        let Some(display) = gdk::Display::default() else {
            let _ = self.engine.clipboard_answer(request_id, None);
            return;
        };
        let this = self.clone();
        display
            .clipboard()
            .read_text_async(None::<&gio::Cancellable>, move |result| {
                let text = match result {
                    Ok(Some(text)) => Some(text.to_string()),
                    Ok(None) => Some(String::new()),
                    Err(error) => {
                        tracing::warn!(%error, "the clipboard read failed");
                        None
                    }
                };
                let _ = this.engine.clipboard_answer(request_id, text);
            });
    }

    // ------------------------------------------------------------ G5.4 devtools

    fn open_devtools(self: &Rc<Self>) {
        self.page_tools.set_open(true);
        self.page_tools.show_tab(self.active_tab_id());
        self.sync_network_watch();
        self.refresh_dom();
    }

    fn close_devtools(self: &Rc<Self>) {
        self.page_tools.set_open(false);
        self.sync_network_watch();
    }

    fn toggle_page_tools(self: &Rc<Self>) {
        if self.page_tools.is_open() {
            self.close_devtools();
        } else {
            self.open_devtools();
        }
    }

    /// Asks the page for one answer, through the tab's own session. The tag is
    /// the session's, so an answer for another tab or another request is
    /// dropped.
    fn devtools_request(&self, method: Method, script: String) {
        let tab = self.active_tab_id();
        match self.devtools.start(tab, method) {
            Ok(request) => {
                if let Err(error) = self.engine.inspect(tab, &script, &request.tag) {
                    self.status
                        .set_message(&format!("The page did not answer: {error}"));
                }
            }
            Err(error) => self
                .status
                .set_message(&format!("The developer tools cannot ask: {error}")),
        }
    }

    fn refresh_dom(self: &Rc<Self>) {
        self.devtools_request(Method::DomTree, DOM_TREE_SCRIPT.to_string());
    }

    fn refresh_storage(self: &Rc<Self>) {
        self.devtools_request(Method::Storage, STORAGE_SCRIPT.to_string());
    }

    fn inspect_styles(self: &Rc<Self>, index: usize) {
        self.devtools_request(Method::Styles, style_script(index));
        // G6.1: the row the tree selected is marked on the page, so the user
        // sees which node the styles belong to. A page that has no node for
        // the index draws nothing.
        let tab = self.active_tab_id();
        if let Err(error) = self.engine.evaluate(tab, &highlight_script(index), "page-tools:highlight") {
            tracing::debug!(%error, "the page could not mark the selected node");
        }
    }

    fn apply_edit(self: &Rc<Self>, edit: NodeEdit) {
        self.devtools_request(Method::Edit, edit_script(&edit));
    }

    fn apply_css_edit(self: &Rc<Self>, edit: CssEdit) {
        let index = self.page_tools.selected_index();
        self.devtools_request(Method::Edit, css_edit_script(&edit, index));
    }

    /// Runs the Console's text in the page. The page's own output comes back as
    /// console lines, so nothing is invented here.
    fn run_in_page(self: &Rc<Self>, code: &str) {
        let tab = self.active_tab_id();
        let tag = format!("page-tools:{}", store::now());
        if let Err(error) = self.engine.evaluate(tab, code, &tag) {
            self.status
                .set_message(&format!("The page did not run the script: {error}"));
        }
    }

    fn list_page_scripts(self: &Rc<Self>) {
        let tab = self.active_tab_id();
        if let Err(error) = self
            .engine
            .evaluate(tab, LIST_SCRIPTS_SCRIPT, "page-tools:scripts")
        {
            self.status
                .set_message(&format!("The page did not list its scripts: {error}"));
        }
    }

    fn clear_page_log(self: &Rc<Self>) {
        self.page_tools.clear(self.active_tab_id());
    }

    /// Ctrl+U: the page's own file, fetched again and shown in its own window.
    fn view_source(self: &Rc<Self>) {
        let url = self.model.borrow().active().url.clone();
        match page_tools::fetch_source(&url) {
            Ok(text) => page_tools::open_text_window(
                &self.window,
                &format!("Source of {url}"),
                &text,
            ),
            Err(reason) => self.status.set_message(&format!("No source: {reason}")),
        }
    }

    // ------------------------------------------------------------ G7.2 page menu

    /// A right-click inside the page. The page says what is under the pointer
    /// first, so the menu can name the real link, image and selection.
    fn show_page_menu(self: &Rc<Self>, x: f64, y: f64) {
        let tab = self.active_tab_id();
        let script = page_menu::target_script(x, y);
        if let Err(error) = self.engine.evaluate(tab, &script, "page-menu:target") {
            tracing::warn!(%error, "the page menu cannot ask the page");
            self.show_page_menu_at(ClickTarget {
                x,
                y,
                ..ClickTarget::default()
            });
        }
    }

    /// Draws the menu at the click, with the rows of the extensions that apply.
    fn show_page_menu_at(self: &Rc<Self>, target: ClickTarget) {
        *self.pending_menu_target.borrow_mut() = Some(target.clone());
        let rows: Vec<page_menu::MenuRow> = self
            .extensions
            .menu_items()
            .iter()
            .filter(|item| item.applies(&target))
            .map(|item| page_menu::MenuRow {
                id: format!("{}:{}", item.extension_id, item.id),
                title: item.title.clone(),
                enabled: item.enabled,
            })
            .collect();
        let script = page_menu::script(target.x, target.y, &rows);
        let tab = self.active_tab_id();
        if let Err(error) = self.engine.evaluate(tab, &script, "page-menu") {
            tracing::warn!(%error, "the page menu cannot be drawn");
        }
    }

    /// A picked row, as the page reported it.
    fn run_page_menu_item(self: &Rc<Self>, command: &str) {
        if let Some(rest) = command.strip_prefix("ext:") {
            if let Some((extension_id, item_id)) = rest.split_once(':') {
                self.on_menu_click(extension_id, item_id);
            }
            return;
        }
        match command {
            "back" => self.navigation_action(NavAction::Back),
            "forward" => self.navigation_action(NavAction::Forward),
            "reload" => self.navigation_action(NavAction::Reload),
            "source" => self.view_source(),
            "devtools" => self.open_devtools(),
            other => tracing::debug!(%other, "a page menu row with no action"),
        }
    }

    /// One extension menu item: `contextMenus.onClicked` reaches the background
    /// and the content scripts, with the real target of the click.
    fn on_menu_click(self: &Rc<Self>, extension_id: &str, item_id: &str) {
        let Some(item) = self.extensions.menu_item(extension_id, item_id) else {
            return;
        };
        let target = self
            .pending_menu_target
            .borrow()
            .clone()
            .unwrap_or_default();
        let info = serde_json::json!({
            "menuItemId": item.id,
            "parentMenuItemId": item.parent,
            "pageUrl": target.page_url,
            "linkUrl": target.link_url,
            "srcUrl": target.src_url,
            "selectionText": target.selection,
            "editable": target.editable,
            "frameId": 0,
        });
        self.deliver_extension_event(extension_id, "contextMenus.onClicked", &info);
    }

    /// The menu is built when the user right-clicks and reads the live list, so
    /// a new or changed item is there at the next click. Nothing is cached.
    fn refresh_page_menu_entries(&self) {}

    // ------------------------------------------------------- G7.2 extension chrome

    fn refresh_extension_bar(self: &Rc<Self>) {
        let buttons = self.extensions.action_buttons();
        let tab = self.active_tab_id();
        let this = self.clone();
        let on_click: Rc<dyn Fn(String)> = Rc::new(move |extension_id: String| {
            this.on_action_click(&extension_id);
        });
        self.toolbar.extensions.update(&buttons, tab, on_click);
    }

    /// A toolbar button: its popup, or the click event.
    ///
    /// G7.2: a button that declares a popup opens it, and Chrome sends no click
    /// event in that case. A `page_action` button reports
    /// `pageAction.onClicked`, not `action.onClicked`.
    fn on_action_click(self: &Rc<Self>, extension_id: &str) {
        let Some(entry) = self.extensions.get(extension_id) else {
            return;
        };
        let button = self.extensions.action_button(&entry.id);
        match action_click(button.as_ref()) {
            ActionClick::Popup(path) => {
                if let Err(error) = self.open_extension_document(&entry, &path, true) {
                    self.status
                        .set_message(&format!("The popup did not open: {error}"));
                }
            }
            ActionClick::Event(event) => {
                let tab = self.active_tab_id();
                let info = serde_json::json!({ "tabId": tab });
                self.deliver_extension_event(&entry.id, event, &info);
            }
        }
    }

    /// Binds the shortcuts the manifests suggest, except the ones this build
    /// cannot bind. A collision with a Foxium key never wins: the browser keys
    /// run first.
    fn refresh_extension_commands(self: &Rc<Self>) {
        let mut bindings: Vec<CommandBinding> = Vec::new();
        for entry in self.extensions.all() {
            if !entry.enabled {
                continue;
            }
            let Ok(manifest) = manifest::read_from(std::path::Path::new(&entry.directory)) else {
                continue;
            };
            for (name, command) in &manifest.commands {
                let Some(text) = command.suggested_key.as_deref() else {
                    continue;
                };
                let Some((ctrl, shift, alt, key)) = parse_command_key(text) else {
                    tracing::warn!(
                        extension = %entry.id,
                        command = %name,
                        %text,
                        "a shortcut this build cannot bind"
                    );
                    continue;
                };
                bindings.push(CommandBinding {
                    extension_id: entry.id.clone(),
                    command: name.clone(),
                    ctrl,
                    shift,
                    alt,
                    key,
                    opens_action: command.opens_action,
                });
            }
        }
        *self.commands.borrow_mut() = bindings;
    }

    /// Runs the extension shortcut that matches the key, if one does.
    fn run_extension_shortcut(
        self: &Rc<Self>,
        key: gdk::Key,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) -> bool {
        let found = self
            .commands
            .borrow()
            .iter()
            .find(|binding| {
                // The manifest writes `Ctrl+Shift+Y`; the event carries the
                // shifted key, so both sides are compared in lowercase.
                binding.key == key.to_lower()
                    && binding.ctrl == ctrl
                    && binding.shift == shift
                    && binding.alt == alt
            })
            .cloned();
        let Some(binding) = found else {
            return false;
        };
        // `_execute_action` is a click of the toolbar button: the popup opens,
        // or the click event is sent, exactly as a click does.
        if binding.opens_action {
            self.on_action_click(&binding.extension_id);
            return true;
        }
        let info = serde_json::json!({
            "command": binding.command,
            "tabId": self.active_tab_id(),
        });
        self.deliver_extension_event(&binding.extension_id, "commands.onCommand", &info);
        true
    }

    /// G8 Update 3: one short timer while service workers run. A worker that
    /// takes no call, message or event for 30 seconds stops, as in Chrome;
    /// the next event wakes it without firing install and activate again.
    fn schedule_worker_idle(self: &Rc<Self>) {
        if self.worker_idle_source.borrow().is_some()
            || !self.extensions.has_running_service_workers()
        {
            return;
        }
        let this = self.clone();
        let source = glib::timeout_add_seconds_local_once(1, move || {
            this.worker_idle_source.borrow_mut().take();
            let stopped = this
                .extensions
                .stop_idle_backgrounds(crate::extensions::runtime::SERVICE_WORKER_IDLE);
            if !stopped.is_empty() {
                tracing::debug!(?stopped, "service workers stopped after idle");
            }
            this.extension_tick();
        });
        *self.worker_idle_source.borrow_mut() = Some(source);
    }

    /// One timer for the earliest alarm of every extension.
    fn schedule_alarms(self: &Rc<Self>) {
        if let Some(source) = self.alarm_source.borrow_mut().take() {
            source.remove();
        }
        let Some(next) = self.extensions.next_alarm_time() else {
            return;
        };
        let now = store::now_ms();
        let seconds = ((next - now).max(0) / 1000) as u32 + 1;
        let this = self.clone();
        let source = glib::timeout_add_seconds_local_once(seconds, move || {
            this.alarm_source.borrow_mut().take();
            for (extension_id, alarm) in this.extensions.take_due_alarms(store::now_ms()) {
                let info = alarm.to_json();
                this.deliver_extension_event(&extension_id, "alarms.onAlarm", &info);
            }
            this.extension_tick();
            this.schedule_alarms();
        });
        *self.alarm_source.borrow_mut() = Some(source);
    }

    /// Sends one extension event to the background context and to the content
    /// scripts of the pages that already run the extension.
    fn deliver_extension_event(self: &Rc<Self>, extension_id: &str, event: &str, info: &Value) {
        if self.extensions.wake_background(extension_id) {
            if let Err(problem) = self.extensions.background_event(extension_id, event, info) {
                self.extensions
                    .record_error(&format!("ext:{extension_id}"), &problem);
            }
        }
        let json = info.to_string();
        for tab_id in self.extensions.injected_tabs(extension_id) {
            let script = format!(
                "window.__foxiumExtEvent && window.__foxiumExtEvent({}, {}, {});",
                bridge::json_string(extension_id),
                bridge::json_string(event),
                bridge::json_string(&json)
            );
            let _ = self.engine.evaluate_in_world(
                tab_id,
                &script,
                &format!("ext:{extension_id}"),
                extension_id,
            );
        }
        self.extension_tick();
    }

    /// G8 M7: sends one `webRequest` event to every enabled extension that
    /// holds `webRequest` and a host permission for the address.
    fn deliver_web_info(self: &Rc<Self>, event: &str, url: &str, info: &serde_json::Value) {
        for entry in self.extensions.all() {
            if !web_request::listens(
                entry.enabled,
                &entry.permissions,
                &entry.host_permissions,
                url,
            ) {
                continue;
            }
            self.deliver_extension_event(&entry.id, event, info);
        }
    }

    /// G8 M7: one network hop, for `webRequest.onBeforeRequest`. The request
    /// id is Servo's request id, the same one the final event carries.
    #[allow(clippy::too_many_arguments)]
    fn deliver_web_request(
        self: &Rc<Self>,
        request_id: &str,
        tab_id: u64,
        method: &str,
        url: &str,
        destination: &str,
        referrer: &str,
        headers: &[(String, String)],
    ) {
        let info = web_request::before_request_info(
            request_id,
            tab_id,
            method,
            url,
            destination,
            referrer,
            headers,
            store::now(),
        );
        self.deliver_web_info("webRequest.onBeforeRequest", url, &info);
    }

    /// G8 M7: a redirect hop the network stack follows.
    #[allow(clippy::too_many_arguments)]
    fn deliver_web_redirect(
        self: &Rc<Self>,
        tab_id: u64,
        request_id: &str,
        method: &str,
        url: &str,
        destination: &str,
        status: Option<u16>,
        headers: &[(String, String)],
        redirect_url: &str,
    ) {
        let Some(status) = status else {
            return;
        };
        let info = web_request::redirect_info(
            request_id,
            tab_id,
            method,
            url,
            destination,
            status,
            headers,
            redirect_url,
            store::now(),
        );
        self.deliver_web_info("webRequest.onBeforeRedirect", url, &info);
    }

    /// G8 M7: the final HTTP response of one request, for
    /// `webRequest.onCompleted`. An HTTP 404 or 500 is a completion; a failed,
    /// aborted or blocked load uses `onErrorOccurred` instead.
    #[allow(clippy::too_many_arguments)]
    fn deliver_web_response(
        self: &Rc<Self>,
        tab_id: u64,
        request_id: &str,
        method: &str,
        url: &str,
        destination: &str,
        status: Option<u16>,
        headers: &[(String, String)],
        from_cache: bool,
    ) {
        let Some(status) = status else {
            return;
        };
        let info = web_request::completed_info(
            request_id,
            tab_id,
            method,
            url,
            destination,
            status,
            headers,
            from_cache,
            store::now(),
        );
        self.deliver_web_info("webRequest.onCompleted", url, &info);
    }

    /// G8 M7: a failed, aborted or blocked request, for
    /// `webRequest.onErrorOccurred`. It is the only final event of the request.
    #[allow(clippy::too_many_arguments)]
    fn deliver_web_error(
        self: &Rc<Self>,
        tab_id: u64,
        request_id: &str,
        method: &str,
        url: &str,
        destination: &str,
        error: Option<&str>,
        aborted: bool,
    ) {
        let text = error.unwrap_or(if aborted {
            "net::ERR_ABORTED"
        } else {
            "net::ERR_FAILED"
        });
        let info = web_request::error_info(
            request_id,
            tab_id,
            method,
            url,
            destination,
            text,
            store::now(),
        );
        self.deliver_web_info("webRequest.onErrorOccurred", url, &info);
    }

    /// G7.2: the address patterns the Network view blocks, plus the extension
    /// rules. One list reaches the engine, so one never erases the other.
    fn apply_network_rules(&self) {
        let mut patterns = self.extensions.compiled_network_rules();
        patterns.extend(self.devtools_blocks.borrow().iter().cloned());
        if let Err(error) = self.engine.set_blocks(&patterns) {
            tracing::warn!(%error, "the network rules did not reach the engine");
        }
    }

    /// The request report runs while the Network view is open, and while an
    /// enabled extension holds `webRequest`.
    ///
    /// G8.6: `webRequest.onCompleted` comes from the same observer as the
    /// Network view, so an extension that listens must not need the panel to be
    /// open. Nothing runs when neither is true, so a browser with no panel and
    /// no such extension observes nothing.
    fn sync_network_watch(&self) {
        let wanted = self.extensions.all().iter().any(|entry| {
            entry.enabled && entry.permissions.iter().any(|held| held == "webRequest")
        });
        let on = web_request::network_watch_needed(self.page_tools.is_open(), wanted);
        if let Err(error) = self.engine.watch_network(on) {
            tracing::warn!(%error, "the request report did not change");
        }
    }

    /// The Network view's own block list.
    fn set_blocks(&self, patterns: Vec<String>) {
        *self.devtools_blocks.borrow_mut() = patterns;
        self.apply_network_rules();
    }
}

/// What a finished load still needs from the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadFollowUp {
    /// Nothing: the page is on screen already.
    Nothing,
    /// Present the picture the engine has, without a resize.
    Repaint,
}

/// A load that ends is the last chance to put the page on screen. It is a
/// paint and never a resize: a rectangle clears the window and waits for a new
/// frame, which a finished page never sends.
fn load_follow_up(status: LoadState) -> LoadFollowUp {
    match status {
        LoadState::Complete | LoadState::Stopped => LoadFollowUp::Repaint,
        LoadState::Started | LoadState::HeadParsed => LoadFollowUp::Nothing,
    }
}

/// The permission an extension API needs, for the message that refuses it.
pub(crate) fn needed_permission(api: &str) -> &'static str {
    if api.starts_with("storage.") {
        "storage"
    } else if api.starts_with("tabs.") {
        "tabs"
    } else if api.starts_with("scripting.") {
        "scripting"
    } else if api.starts_with("notifications.") {
        "notifications"
    } else if api.starts_with("action.") || api.starts_with("pageAction.") {
        "action"
    } else if api.starts_with("contextMenus.") || api.starts_with("menus.") {
        "contextMenus"
    } else if api.starts_with("alarms.") {
        "alarms"
    } else if api.starts_with("declarativeNetRequest.") {
        "declarativeNetRequest"
    } else if api.starts_with("history.") {
        "history"
    } else if api.starts_with("bookmarks.") {
        "bookmarks"
    } else if api.starts_with("downloads.") {
        "downloads"
    } else {
        "unknown"
    }
}

/// G8 M13: reads `allFrames` and `frameIds` (or MV2 `frameId`) from an
/// injection's target. Returns `(all_frames, frame_ids)`.
pub(super) fn frame_target(details: &Value, scripting_api: bool) -> Result<(bool, Vec<u64>), String> {
    let target = if scripting_api {
        details.get("target")
    } else {
        Some(details)
    };
    let all_frames = target
        .and_then(|target| target.get("allFrames"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut frame_ids = Vec::new();
    if let Some(list) = target.and_then(|target| target.get("frameIds")) {
        let Some(items) = list.as_array() else {
            return Err("Foxium: frameIds must be an array of numbers".into());
        };
        for item in items {
            let Some(id) = item.as_u64() else {
                return Err("Foxium: frameIds must be an array of numbers".into());
            };
            if !frame_ids.contains(&id) {
                frame_ids.push(id);
            }
        }
    }
    if !scripting_api
        && let Some(id) = details.get("frameId").and_then(Value::as_u64)
        && !frame_ids.contains(&id)
    {
        frame_ids.push(id);
    }
    if all_frames && !frame_ids.is_empty() {
        return Err("Foxium: allFrames and frameIds cannot be combined".into());
    }
    Ok((all_frames, frame_ids))
}

/// The code a `scripting.executeScript` call runs: `code`, `func`, or the
/// files of the package, in order.
fn scripting_code(
    entry: &crate::extensions::InstalledExtension,
    details: &Value,
) -> Result<String, String> {
    if let Some(code) = details.get("code").and_then(Value::as_str) {
        return Ok(code.to_string());
    }
    if let Some(func) = details.get("func").and_then(Value::as_str) {
        return Ok(format!("({func})()"));
    }
    let files = details
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| "Foxium: scripting.executeScript needs code, func or files".to_string())?;
    let mut out = String::new();
    for file in files {
        let path = file
            .as_str()
            .ok_or_else(|| "Foxium: a file name must be text".to_string())?;
        if !manifest::path_is_safe(path) {
            return Err(format!("Foxium: {path} is not a file inside the extension"));
        }
        let full = std::path::Path::new(&entry.directory).join(path);
        let text = std::fs::read_to_string(&full)
            .map_err(|error| format!("Foxium: cannot read {path}: {error}"))?;
        out.push_str(&text);
        out.push('\n');
    }
    Ok(out)
}

/// The style sheet a `scripting.insertCSS` call inserts: `css`, or the files of
/// the package, in order.
fn scripting_css(
    entry: &crate::extensions::InstalledExtension,
    details: &Value,
) -> Result<String, String> {
    if let Some(css) = details.get("css").and_then(Value::as_str) {
        return Ok(css.to_string());
    }
    let files = details
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| "Foxium: scripting.insertCSS needs css or files".to_string())?;
    let mut out = String::new();
    for file in files {
        let path = file
            .as_str()
            .ok_or_else(|| "Foxium: a file name must be text".to_string())?;
        if !manifest::path_is_safe(path) {
            return Err(format!("Foxium: {path} is not a file inside the extension"));
        }
        let full = std::path::Path::new(&entry.directory).join(path);
        let text = std::fs::read_to_string(&full)
            .map_err(|error| format!("Foxium: cannot read {path}: {error}"))?;
        out.push_str(&text);
        out.push('\n');
    }
    Ok(out)
}

/// The script that inserts or removes one style sheet of an extension. The
/// element carries the extension id, so a removal never touches another one.
fn scripting_css_script(id: &str, css: &str, insert: bool) -> String {
    let element = bridge::json_string(&format!("__foxium_ext_css_{id}"));
    if insert {
        format!(
            "(function () {{ var old = document.getElementById({element}); if (old) old.remove(); \
             var style = document.createElement('style'); style.id = {element}; \
             style.textContent = {css}; (document.head || document.documentElement).appendChild(style); \
             return 'ok'; }})()",
            css = bridge::json_string(css)
        )
    } else {
        format!(
            "(function () {{ var old = document.getElementById({element}); if (old) old.remove(); \
             return 'ok'; }})()"
        )
    }
}

/// The script that runs `code` and answers with its value as JSON, so the
/// waiting `scripting.executeScript` call can be settled with it.
fn scripting_result_script(code: &str) -> String {
    format!(
        r#"(function () {{
  try {{
    var value = (function () {{
{code}
    }})();
    if (value && typeof value.then === 'function') {{
      return JSON.stringify({{ message: 'the script returned a promise; Foxium cannot wait for it' }});
    }}
    return JSON.stringify({{ value: value === undefined ? null : value }});
  }} catch (error) {{
    return JSON.stringify({{ message: String(error) }});
  }}
}})()"#
    )
}

#[cfg(test)]
mod command_key_tests {
    use super::{frame_target, parse_command_key};
    use gtk4::gdk;

    #[test]
    fn a_shifted_letter_matches_the_key_an_event_carries() {
        // G7.2: `_execute_action` with Ctrl+Shift+Y opened the popup. The key
        // event carries `y` with Shift held, so the parsed key must be `y`.
        let (ctrl, shift, alt, key) = parse_command_key("Ctrl+Shift+Y").expect("a bindable key");
        assert!(ctrl && shift && !alt);
        assert_eq!(key, gdk::Key::y);
    }

    #[test]
    fn frame_targets_accept_all_frames_or_ids_but_not_both() {
        let scripting = serde_json::json!({
            "target": { "tabId": 1, "frameIds": [3, 3, 5] }
        });
        assert_eq!(frame_target(&scripting, true), Ok((false, vec![3, 5])));
        let all = serde_json::json!({ "target": { "tabId": 1, "allFrames": true } });
        assert_eq!(frame_target(&all, true), Ok((true, Vec::new())));
        let both = serde_json::json!({
            "target": { "tabId": 1, "allFrames": true, "frameIds": [3] }
        });
        assert!(frame_target(&both, true).is_err());
        let bad = serde_json::json!({ "target": { "tabId": 1, "frameIds": ["3"] } });
        assert!(frame_target(&bad, true).is_err());
        let tabs = serde_json::json!({ "frameId": 4 });
        assert_eq!(frame_target(&tabs, false), Ok((false, vec![4])));
    }

    #[test]
    fn a_plain_letter_is_the_same_key() {
        let (ctrl, shift, _, key) = parse_command_key("Ctrl+Y").expect("a bindable key");
        assert!(ctrl && !shift);
        assert_eq!(key, gdk::Key::y);
    }

    #[test]
    fn media_and_named_keys_keep_their_name() {
        assert_eq!(
            parse_command_key("Alt+Left").map(|(c, s, a, key)| (c, s, a, key)),
            Some((false, false, true, gdk::Key::Left))
        );
        // A name GDK does not know is refused, never bound to another key.
        assert!(parse_command_key("Ctrl+NoSuchKey").is_none());
        assert!(parse_command_key("Ctrl+").is_none());
    }
}

#[cfg(test)]
mod action_click_tests {
    use super::{ActionClick, action_click};
    use crate::extension_host::{ActionButton, ActionState};

    fn button(popup: Option<&str>, page_action: bool) -> ActionButton {
        ActionButton {
            extension_id: "aaaa".into(),
            name: "Test".into(),
            icon: None,
            state: ActionState {
                popup: popup.map(str::to_string),
                page_action,
                ..ActionState::default()
            },
        }
    }

    #[test]
    fn a_button_with_a_popup_opens_it_and_sends_no_event() {
        assert_eq!(
            action_click(Some(&button(Some("popup.html"), false))),
            ActionClick::Popup("popup.html".into())
        );
    }

    #[test]
    fn a_page_action_reports_its_own_event() {
        assert_eq!(
            action_click(Some(&button(None, true))),
            ActionClick::Event("pageAction.onClicked")
        );
    }

    #[test]
    fn a_plain_action_reports_the_action_event() {
        assert_eq!(
            action_click(Some(&button(None, false))),
            ActionClick::Event("action.onClicked")
        );
        assert_eq!(action_click(None), ActionClick::Event("action.onClicked"));
    }

    #[test]
    fn an_empty_popup_path_is_not_a_popup() {
        assert_eq!(
            action_click(Some(&button(Some(""), false))),
            ActionClick::Event("action.onClicked")
        );
    }
}

#[cfg(test)]
mod pointer_tests {
    use super::page_point_in;

    // The measured page box inside the window: chrome ends at logical y = 124,
    // the page is 1280 x 674 device pixels at scale 1.
    const ORIGIN: (f64, f64) = (0.0, 124.0);
    const WIDTH: f64 = 1280.0;
    const HEIGHT: f64 = 674.0;

    #[test]
    fn a_point_in_the_page_is_page_local_at_scale_one() {
        assert_eq!(
            page_point_in(ORIGIN, WIDTH, HEIGHT, 1.0, (130.0, 212.0)),
            Some((130.0, 88.0))
        );
    }

    #[test]
    fn a_point_in_the_page_is_doubled_at_scale_two() {
        // GTK reports logical points, so a device point of 284, 418 arrives as
        // 142, 209 and the page box is 1920 x 874 device pixels.
        assert_eq!(
            page_point_in(ORIGIN, 1920.0, 874.0, 2.0, (142.0, 209.0)),
            Some((284.0, 170.0))
        );
    }

    #[test]
    fn the_page_origin_is_inside_and_the_edge_is_outside() {
        assert_eq!(page_point_in(ORIGIN, WIDTH, HEIGHT, 1.0, (0.0, 124.0)), Some((0.0, 0.0)));
        assert_eq!(page_point_in(ORIGIN, WIDTH, HEIGHT, 1.0, (-0.1, 124.0)), None);
        assert_eq!(page_point_in(ORIGIN, WIDTH, HEIGHT, 1.0, (1280.0, 200.0)), None);
        assert_eq!(page_point_in(ORIGIN, WIDTH, HEIGHT, 1.0, (100.0, 798.0)), None);
    }

    #[test]
    fn a_chrome_point_is_never_a_page_point() {
        // A toolbar click at y = 69 stays with GTK.
        assert_eq!(page_point_in(ORIGIN, WIDTH, HEIGHT, 1.0, (29.0, 69.0)), None);
        assert_eq!(page_point_in(ORIGIN, WIDTH, HEIGHT, 1.0, (640.0, 118.0)), None);
    }
}
