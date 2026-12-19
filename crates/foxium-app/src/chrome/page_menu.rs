//! G5.4: the menu a right-click inside the page shows.
//!
//! Foxium draws it, not the page. It is not a GTK popup either: the engine's
//! window takes every press over the page, so a GTK popover there is painted
//! but never gets a click. The menu is one small DOM tree at the pointer, in
//! the colors of the browser, and a picked row comes back to the browser as one
//! console line (`__foxium_menu__` + the action name). The host already carries
//! console lines, so no new channel is needed.
//!
//! G7.2 adds two things, in the same channel:
//!
//! - [`target_script`] asks the page what is under the pointer: the link, the
//!   image, the selection and whether the field is editable. The answer comes
//!   back as `__foxium_menu_target__` + JSON, so a menu row can name a real
//!   `linkUrl`, `srcUrl` or `selectionText`.
//! - [`script`] takes rows from the extensions that asked for a menu item. A
//!   picked extension row comes back as `ext:<extension id>:<item id>`.

use serde_json::json;

/// The marker a picked row sends back.
pub const MARKER: &str = "__foxium_menu__";
/// The marker the page uses to describe what is under the pointer.
pub const TARGET_MARKER: &str = "__foxium_menu_target__";

/// One row of the menu. `id` is the action name the browser gets back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuRow {
    pub id: String,
    pub title: String,
    pub enabled: bool,
}

/// The page script that describes the right-click at `x`, `y`.
///
/// It answers with the page address, the closest link and media element, the
/// selected text and whether the field takes text. It is read-only.
pub fn target_script(x: f64, y: f64) -> String {
    format!(
        r##"(function () {{
  var out = {{ pageUrl: String(location.href), linkUrl: '', srcUrl: '',
               selection: '', editable: false, x: {x:.0}, y: {y:.0} }};
  var el = null;
  try {{ el = document.elementFromPoint({x:.0}, {y:.0}); }} catch (error) {{}}
  if (el && el.closest) {{
    var link = el.closest('a[href]');
    if (link) {{ out.linkUrl = String(link.href || ''); }}
    var media = el.closest('img,video,audio');
    if (media) {{ out.srcUrl = String(media.currentSrc || media.src || ''); }}
    out.editable = !!el.closest('input,textarea,[contenteditable="true"]');
  }}
  try {{
    var selection = window.getSelection ? String(window.getSelection()) : '';
    if (selection) {{ out.selection = selection.slice(0, 2000); }}
  }} catch (error) {{}}
  console.log('{marker}' + JSON.stringify(out));
  return 'target';
}})()"##,
        marker = TARGET_MARKER
    )
}

/// The JSON text of a target answer, when the console line is one.
pub fn target(message: &str) -> Option<&str> {
    message.strip_prefix(TARGET_MARKER)
}

/// The page script that shows the menu at the pointer, in page pixels.
///
/// The menu is clamped to the page, so it is never off the screen. A press
/// outside it, a pick, Escape, or a page load removes it.
pub fn script(x: f64, y: f64, extensions: &[MenuRow]) -> String {
    let mut rows: Vec<serde_json::Value> = [
        ("Back", "back"),
        ("Forward", "forward"),
        ("Reload", "reload"),
    ]
    .iter()
    .map(|(title, id)| json!({ "title": title, "id": id, "enabled": true }))
    .collect();
    rows.push(serde_json::Value::Null);
    rows.push(json!({ "title": "View source", "id": "source", "enabled": true }));
    rows.push(json!({ "title": "Inspect element", "id": "devtools", "enabled": true }));
    if !extensions.is_empty() {
        rows.push(serde_json::Value::Null);
        for row in extensions {
            rows.push(json!({
                "title": row.title,
                "id": format!("ext:{}", row.id),
                "enabled": row.enabled,
            }));
        }
    }
    // `</` cannot close the element of a document that embeds this script, so
    // a title can never end it. The escape is valid JSON.
    let rows = serde_json::to_string(&rows)
        .unwrap_or_else(|_| "[]".into())
        .replace("</", "<\\/");
    format!(
        r##"(function () {{
  var old = document.getElementById('__foxium_menu__');
  if (old) old.remove();
  var rows = {rows};
  var menu = document.createElement('div');
  menu.id = '__foxium_menu__';
  menu.setAttribute('role', 'menu');
  var left = Math.max(4, Math.min({x:.0}, window.innerWidth - 246));
  var top = Math.max(4, Math.min({y:.0}, window.innerHeight - 236));
  menu.style.cssText = 'position:fixed;z-index:2147483647;left:' + left + 'px;top:' + top +
    'px;min-width:230px;padding:4px 0;margin:0;background:#292a2d;color:#e8eaed;' +
    'font:13px system-ui,sans-serif;border:1px solid #4d4f52;border-radius:6px;' +
    'box-shadow:0 10px 30px rgba(0,0,0,0.55);user-select:none';
  function close() {{
    menu.remove();
    document.removeEventListener('mousedown', outside, true);
    document.removeEventListener('keydown', onkey, true);
  }}
  function outside(event) {{
    if (!menu.contains(event.target)) close();
  }}
  function onkey(event) {{
    if (event.key === 'Escape') close();
  }}
  rows.forEach(function (row) {{
    if (!row) {{
      var line = document.createElement('div');
      line.style.cssText = 'height:1px;margin:4px 0;background:#4d4f52';
      menu.appendChild(line);
      return;
    }}
    var item = document.createElement('div');
    item.textContent = row.title;
    item.style.cssText = 'padding:7px 14px;cursor:default;border-radius:4px;margin:0 4px'
      + (row.enabled ? '' : ';opacity:0.45');
    item.onmouseenter = function () {{ if (row.enabled) item.style.background = '#3c4043'; }};
    item.onmouseleave = function () {{ item.style.background = 'transparent'; }};
    item.onmousedown = function (event) {{
      event.preventDefault();
      event.stopPropagation();
      if (!row.enabled) return;
      console.log('{marker}' + row.id);
      close();
    }};
    menu.appendChild(item);
  }});
  document.documentElement.appendChild(menu);
  document.addEventListener('mousedown', outside, true);
  document.addEventListener('keydown', onkey, true);
  return 'menu';
}})()"##,
        marker = MARKER
    )
}

/// The row a console line carries, if the line is a page menu pick.
pub fn command(message: &str) -> Option<&str> {
    message.strip_prefix(MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_menu_carries_the_rows_of_the_browser_and_its_extensions() {
        let menu = script(
            10.0,
            20.0,
            &[MenuRow {
                id: "0123456789abcdef0123456789abcdef:item-1".into(),
                title: "Search \"this\" text".into(),
                enabled: true,
            }],
        );
        assert!(menu.contains("__foxium_menu__"));
        assert!(menu.contains("ext:0123456789abcdef0123456789abcdef:item-1"));
        assert!(menu.contains("Search \\\"this\\\" text"));
        // A title cannot end the script.
        let bad = script(
            0.0,
            0.0,
            &[MenuRow {
                id: "x".into(),
                title: "</script><script>alert(1)</script>".into(),
                enabled: true,
            }],
        );
        assert!(!bad.contains("</script>"));
    }

    #[test]
    fn a_target_answer_is_only_read_from_its_own_line() {
        assert_eq!(target("__foxium_menu_target__{\"x\":1}"), Some("{\"x\":1}"));
        assert_eq!(target("hello"), None);
        assert_eq!(command("__foxium_menu__back"), Some("back"));
    }
}
