//! Pure CDP Accessibility Tree pruning, Set-of-Mark element grounding, and keyboard
//! mapping helpers for `deepseek-browser` (ADR-0051).

use std::collections::{HashMap, HashSet};

use deepseek_protocol::generated::deepseek::browser::v1::{
    AccessibilityNode, AnnotatedElement, ViewportBox,
};
use serde_json::Value;

pub const DEFAULT_AX_MAX_NODES: usize = 250;
pub const MAX_AX_NODES: usize = 1_000;
pub const DEFAULT_AX_MAX_DEPTH: u32 = 10;
pub const MAX_AX_DEPTH: u32 = 24;
pub const DEFAULT_SOM_MAX_ELEMENTS: usize = 120;
pub const MAX_SOM_ELEMENTS: usize = 400;

/// Stored target binding for a `ref_id` (`e1`, `e2`, ...) within a browser session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefTarget {
    pub backend_dom_node_id: i64,
    pub selector: String,
    pub bounds: Option<ViewportBox>,
}

/// Interactive and landmark semantic roles preserved when pruning a raw CDP AX tree.
fn is_meaningful_role(role: &str) -> bool {
    matches!(
        role,
        "RootWebArea"
            | "button"
            | "link"
            | "textbox"
            | "searchbox"
            | "combobox"
            | "checkbox"
            | "radio"
            | "switch"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "option"
            | "tab"
            | "tabpanel"
            | "slider"
            | "spinbutton"
            | "heading"
            | "StaticText"
            | "img"
            | "list"
            | "listitem"
            | "table"
            | "row"
            | "cell"
            | "columnheader"
            | "rowheader"
            | "form"
            | "main"
            | "navigation"
            | "dialog"
            | "alert"
            | "status"
            | "region"
            | "article"
            | "banner"
            | "contentinfo"
    )
}

fn ax_string(field: Option<&Value>) -> String {
    match field {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Object(map)) => match map.get("value") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        },
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn ax_bool_prop(props: Option<&Vec<Value>>, prop_name: &str) -> bool {
    let Some(items) = props else {
        return false;
    };
    for prop in items {
        if prop.get("name").and_then(Value::as_str) == Some(prop_name) {
            if let Some(val) = prop.get("value").and_then(|v| v.get("value")) {
                return val.as_bool().unwrap_or(false);
            }
        }
    }
    false
}

/// Prunes raw CDP `Accessibility.getFullAXTree` output into compact, ref-bound nodes.
pub fn parse_cdp_ax_tree(
    raw: &Value,
    max_nodes: usize,
    max_depth: u32,
) -> (Vec<AccessibilityNode>, HashMap<String, RefTarget>, bool) {
    let cap_nodes = if max_nodes == 0 {
        DEFAULT_AX_MAX_NODES
    } else {
        max_nodes.min(MAX_AX_NODES)
    };
    let cap_depth = if max_depth == 0 {
        DEFAULT_AX_MAX_DEPTH
    } else {
        max_depth.min(MAX_AX_DEPTH)
    };

    let Some(items) = raw.get("nodes").and_then(Value::as_array) else {
        return (Vec::new(), HashMap::new(), false);
    };
    if items.is_empty() {
        return (Vec::new(), HashMap::new(), false);
    }

    let mut by_id: HashMap<String, &Value> = HashMap::with_capacity(items.len());
    let mut order: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let id = ax_string(item.get("nodeId"));
        if !id.is_empty() {
            by_id.insert(id.clone(), item);
            order.push(id);
        }
    }

    // Compute parent-child depths via DFS from the root (first node in CDP output).
    let mut visited: HashSet<String> = HashSet::new();
    let mut stack: Vec<(String, u32)> = vec![(order[0].clone(), 0)];
    let mut ordered_nodes: Vec<(&Value, u32)> = Vec::new();
    let mut truncated = false;

    while let Some((node_id, depth)) = stack.pop() {
        if !visited.insert(node_id.clone()) {
            continue;
        }
        let Some(raw_node) = by_id.get(&node_id).copied() else {
            continue;
        };
        let ignored = raw_node
            .get("ignored")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let role = ax_string(raw_node.get("role"));
        let name = ax_string(raw_node.get("name"));
        let value = ax_string(raw_node.get("value"));
        let has_content = is_meaningful_role(&role) || !name.is_empty() || !value.is_empty();
        let empty_static_text = role == "StaticText" && name.is_empty();
        let keep = !ignored && has_content && !empty_static_text;

        let next_depth = if keep {
            if ordered_nodes.len() < cap_nodes {
                ordered_nodes.push((raw_node, depth));
            } else {
                truncated = true;
                break;
            }
            depth.saturating_add(1)
        } else {
            depth
        };

        if next_depth <= cap_depth {
            if let Some(children) = raw_node.get("childIds").and_then(Value::as_array) {
                for child in children.iter().rev() {
                    let cid = ax_string(Some(child));
                    if !cid.is_empty() {
                        stack.push((cid, next_depth));
                    }
                }
            }
        } else if raw_node
            .get("childIds")
            .and_then(Value::as_array)
            .is_some_and(|c| !c.is_empty())
        {
            truncated = true;
        }
    }

    // Assign deterministic ref IDs (e1, e2, ...) and link children.
    let mut id_to_ref: HashMap<String, String> = HashMap::with_capacity(ordered_nodes.len());
    for (idx, (raw_node, _)) in ordered_nodes.iter().enumerate() {
        let nid = ax_string(raw_node.get("nodeId"));
        id_to_ref.insert(nid, format!("e{}", idx + 1));
    }

    let mut out_nodes = Vec::with_capacity(ordered_nodes.len());
    let mut refs = HashMap::new();
    for (idx, (raw_node, depth)) in ordered_nodes.into_iter().enumerate() {
        let ref_id = format!("e{}", idx + 1);
        let role = ax_string(raw_node.get("role"));
        let name = ax_string(raw_node.get("name"));
        let value = ax_string(raw_node.get("value"));
        let description = ax_string(raw_node.get("description"));
        let backend_dom_node_id = raw_node
            .get("backendDOMNodeId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let props = raw_node.get("properties").and_then(Value::as_array);
        let focusable = ax_bool_prop(props, "focusable");
        let focused = ax_bool_prop(props, "focused");
        let disabled = ax_bool_prop(props, "disabled");
        let child_refs: Vec<String> = raw_node
            .get("childIds")
            .and_then(Value::as_array)
            .map(|children| {
                children
                    .iter()
                    .filter_map(|child| id_to_ref.get(&ax_string(Some(child))).cloned())
                    .collect()
            })
            .unwrap_or_default();

        if backend_dom_node_id > 0 {
            refs.insert(
                ref_id.clone(),
                RefTarget {
                    backend_dom_node_id,
                    selector: String::new(),
                    bounds: None,
                },
            );
        }

        out_nodes.push(AccessibilityNode {
            ref_id,
            role,
            name,
            value,
            description,
            backend_dom_node_id,
            focusable,
            focused,
            disabled,
            bounds: None,
            child_refs,
            depth,
        });
    }

    (out_nodes, refs, truncated)
}

/// DOM script that enumerates visible interactive elements, assigns deterministic
/// Set-of-Mark IDs (`1..=N`), and returns viewport dimensions + element descriptors.
pub fn som_extract_script(max_elements: usize) -> String {
    let cap = if max_elements == 0 {
        DEFAULT_SOM_MAX_ELEMENTS
    } else {
        max_elements.min(MAX_SOM_ELEMENTS)
    };
    format!(
        r#"(() => {{
  const query = 'a[href], button, input, select, textarea, [role="button"], [role="link"], [role="textbox"], [role="checkbox"], [role="radio"], [role="menuitem"], [role="tab"], [tabindex]:not([tabindex="-1"])';
  const nodes = Array.from(document.querySelectorAll(query));
  const vw = window.innerWidth || 1280;
  const vh = window.innerHeight || 720;
  const cssEscape = (s) => String(s).replace(/([ #;?%&,.+*~':"!^$[\]()=>|\/@])/g, '\\$1');
  const buildSelector = (el) => {{
    if (el.id) return '#' + cssEscape(el.id);
    const parts = [];
    let cur = el;
    let guard = 0;
    while (cur && cur.nodeType === 1 && guard < 6) {{
      let part = cur.tagName.toLowerCase();
      if (cur.id) {{
        parts.unshift('#' + cssEscape(cur.id));
        break;
      }}
      const parent = cur.parentElement;
      if (parent) {{
        const same = Array.from(parent.children).filter(c => c.tagName === cur.tagName);
        if (same.length > 1) {{
          part += ':nth-of-type(' + (same.indexOf(cur) + 1) + ')';
        }}
      }}
      parts.unshift(part);
      cur = parent;
      guard++;
    }}
    return parts.join(' > ');
  }};
  const elements = [];
  let mark = 1;
  for (const el of nodes) {{
    if (elements.length >= {cap}) break;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity || '1') === 0) continue;
    const rect = el.getBoundingClientRect();
    if (rect.width < 2 || rect.height < 2) continue;
    if (rect.bottom < 0 || rect.right < 0 || rect.top > vh || rect.left > vw) continue;
    const tag = el.tagName.toLowerCase();
    const role = (el.getAttribute('role') || (tag === 'a' ? 'link' : tag === 'button' ? 'button' : tag === 'select' ? 'combobox' : tag === 'textarea' ? 'textbox' : tag === 'input' ? (el.type || 'textbox') : 'generic')).toLowerCase();
    const labelText = (el.getAttribute('aria-label') || el.innerText || el.value || el.getAttribute('placeholder') || el.getAttribute('title') || '').trim().slice(0, 120);
    elements.push({{
      markId: mark,
      refId: 'e' + mark,
      tag,
      role,
      name: labelText,
      selector: buildSelector(el),
      href: tag === 'a' ? (el.href || '') : '',
      inputType: tag === 'input' ? (el.type || 'text') : '',
      x: Math.round(rect.left),
      y: Math.round(rect.top),
      width: Math.round(rect.width),
      height: Math.round(rect.height),
      interactive: !el.disabled
    }});
    mark++;
  }}
  return {{ viewportWidth: vw, viewportHeight: vh, elements }};
}})()"#
    )
}

/// Injects a temporary, non-interactive Set-of-Mark badge overlay for screenshot capture.
pub fn som_install_overlay_script(elements: &[AnnotatedElement]) -> String {
    let boxes: Vec<Value> = elements
        .iter()
        .filter_map(|el| {
            let b = el.bounds.as_ref()?;
            Some(serde_json::json!({
                "m": el.mark_id,
                "x": b.x,
                "y": b.y,
                "w": b.width,
                "h": b.height,
            }))
        })
        .collect();
    let encoded = serde_json::to_string(&boxes).unwrap_or_else(|_| "[]".to_string());
    format!(
        r#"(() => {{
  const prev = document.getElementById('__deepseek_som_overlay__');
  if (prev) prev.remove();
  const root = document.createElement('div');
  root.id = '__deepseek_som_overlay__';
  root.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;';
  const items = {encoded};
  for (const item of items) {{
    const box = document.createElement('div');
    box.style.cssText = 'position:fixed;box-sizing:border-box;border:2px solid #e11d48;background:rgba(225,29,72,0.08);left:' + item.x + 'px;top:' + item.y + 'px;width:' + item.w + 'px;height:' + item.h + 'px;';
    const badge = document.createElement('span');
    badge.textContent = String(item.m);
    badge.style.cssText = 'position:absolute;left:-2px;top:-16px;background:#e11d48;color:#fff;font:700 11px/14px monospace;padding:1px 4px;border-radius:2px;';
    box.appendChild(badge);
    root.appendChild(box);
  }}
  (document.body || document.documentElement).appendChild(root);
  return items.length;
}})()"#
    )
}

pub const SOM_REMOVE_OVERLAY_SCRIPT: &str = "(() => { const el = document.getElementById('__deepseek_som_overlay__'); if (el) { el.remove(); return true; } return false; })()";

/// Parses the JSON returned by `som_extract_script` into protobuf `AnnotatedElement`s
/// and session `RefTarget` bindings.
pub fn parse_som_extraction(
    value: &Value,
) -> (i32, i32, Vec<AnnotatedElement>, HashMap<String, RefTarget>) {
    let vw = value
        .get("viewportWidth")
        .and_then(Value::as_i64)
        .unwrap_or(1280) as i32;
    let vh = value
        .get("viewportHeight")
        .and_then(Value::as_i64)
        .unwrap_or(720) as i32;
    let mut elements = Vec::new();
    let mut refs = HashMap::new();
    if let Some(items) = value.get("elements").and_then(Value::as_array) {
        for item in items {
            let mark_id = item.get("markId").and_then(Value::as_u64).unwrap_or(0) as u32;
            let ref_id = item
                .get("refId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if mark_id == 0 || ref_id.is_empty() {
                continue;
            }
            let selector = item
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let bounds = ViewportBox {
                x: item.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
                y: item.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
                width: item.get("width").and_then(Value::as_i64).unwrap_or(0) as i32,
                height: item.get("height").and_then(Value::as_i64).unwrap_or(0) as i32,
            };
            refs.insert(
                ref_id.clone(),
                RefTarget {
                    backend_dom_node_id: 0,
                    selector: selector.clone(),
                    bounds: Some(bounds),
                },
            );
            elements.push(AnnotatedElement {
                mark_id,
                ref_id,
                tag: item
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                role: item
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                selector,
                href: item
                    .get("href")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                input_type: item
                    .get("inputType")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                bounds: Some(bounds),
                interactive: item
                    .get("interactive")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            });
        }
    }
    (vw, vh, elements, refs)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpKeySpec {
    pub key: String,
    pub code: String,
    pub vk_code: i32,
    pub text: Option<String>,
}

/// Maps key names and printable characters to CDP `Input.dispatchKeyEvent` parameters.
pub fn resolve_cdp_key(raw: &str) -> Option<CdpKeySpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let spec = match trimmed {
        "Enter" | "Return" => CdpKeySpec {
            key: "Enter".into(),
            code: "Enter".into(),
            vk_code: 13,
            text: Some("\r".into()),
        },
        "Tab" => CdpKeySpec {
            key: "Tab".into(),
            code: "Tab".into(),
            vk_code: 9,
            text: None,
        },
        "Escape" | "Esc" => CdpKeySpec {
            key: "Escape".into(),
            code: "Escape".into(),
            vk_code: 27,
            text: None,
        },
        "Backspace" => CdpKeySpec {
            key: "Backspace".into(),
            code: "Backspace".into(),
            vk_code: 8,
            text: None,
        },
        "Delete" => CdpKeySpec {
            key: "Delete".into(),
            code: "Delete".into(),
            vk_code: 46,
            text: None,
        },
        "Space" | " " => CdpKeySpec {
            key: " ".into(),
            code: "Space".into(),
            vk_code: 32,
            text: Some(" ".into()),
        },
        "ArrowUp" => CdpKeySpec {
            key: "ArrowUp".into(),
            code: "ArrowUp".into(),
            vk_code: 38,
            text: None,
        },
        "ArrowDown" => CdpKeySpec {
            key: "ArrowDown".into(),
            code: "ArrowDown".into(),
            vk_code: 40,
            text: None,
        },
        "ArrowLeft" => CdpKeySpec {
            key: "ArrowLeft".into(),
            code: "ArrowLeft".into(),
            vk_code: 37,
            text: None,
        },
        "ArrowRight" => CdpKeySpec {
            key: "ArrowRight".into(),
            code: "ArrowRight".into(),
            vk_code: 39,
            text: None,
        },
        "Home" => CdpKeySpec {
            key: "Home".into(),
            code: "Home".into(),
            vk_code: 36,
            text: None,
        },
        "End" => CdpKeySpec {
            key: "End".into(),
            code: "End".into(),
            vk_code: 35,
            text: None,
        },
        "PageUp" => CdpKeySpec {
            key: "PageUp".into(),
            code: "PageUp".into(),
            vk_code: 33,
            text: None,
        },
        "PageDown" => CdpKeySpec {
            key: "PageDown".into(),
            code: "PageDown".into(),
            vk_code: 34,
            text: None,
        },
        single if single.chars().count() == 1 => {
            let ch = single.chars().next().unwrap();
            let vk = ch.to_ascii_uppercase() as i32;
            let code = if ch.is_ascii_alphabetic() {
                format!("Key{}", ch.to_ascii_uppercase())
            } else if ch.is_ascii_digit() {
                format!("Digit{ch}")
            } else {
                String::new()
            };
            CdpKeySpec {
                key: single.to_string(),
                code,
                vk_code: vk,
                text: Some(single.to_string()),
            }
        }
        _ => return None,
    };
    Some(spec)
}

/// CDP `Input.dispatchKeyEvent` modifier bitmask: Alt=1, Ctrl=2, Meta=4, Shift=8.
pub fn cdp_modifier_mask(ctrl: bool, alt: bool, shift: bool, meta: bool) -> u32 {
    let mut mask = 0u32;
    if alt {
        mask |= 1;
    }
    if ctrl {
        mask |= 2;
    }
    if meta {
        mask |= 4;
    }
    if shift {
        mask |= 8;
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prunes_ignored_ax_nodes_and_assigns_stable_refs() {
        let raw = json!({
            "nodes": [
                {
                    "nodeId": "1",
                    "ignored": false,
                    "role": {"value": "RootWebArea"},
                    "name": {"value": "Demo Page"},
                    "childIds": ["2", "3"]
                },
                {
                    "nodeId": "2",
                    "ignored": true,
                    "role": {"value": "generic"},
                    "childIds": ["4"]
                },
                {
                    "nodeId": "4",
                    "ignored": false,
                    "role": {"value": "button"},
                    "name": {"value": "Run Tests"},
                    "backendDOMNodeId": 42,
                    "properties": [
                        {"name": "focusable", "value": {"value": true}}
                    ]
                },
                {
                    "nodeId": "3",
                    "ignored": false,
                    "role": {"value": "textbox"},
                    "name": {"value": "Email"},
                    "value": {"value": "a@b.com"},
                    "backendDOMNodeId": 43
                }
            ]
        });
        let (nodes, refs, truncated) = parse_cdp_ax_tree(&raw, 50, 8);
        assert!(!truncated);
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[0].ref_id, "e1");
        assert_eq!(nodes[0].role, "RootWebArea");
        assert_eq!(nodes[1].ref_id, "e2");
        assert_eq!(nodes[1].role, "button");
        assert_eq!(nodes[1].name, "Run Tests");
        assert!(nodes[1].focusable);
        assert_eq!(nodes[2].ref_id, "e3");
        assert_eq!(nodes[2].value, "a@b.com");
        assert_eq!(refs.get("e2").unwrap().backend_dom_node_id, 42);
        assert_eq!(refs.get("e3").unwrap().backend_dom_node_id, 43);
    }

    #[test]
    fn parses_som_extraction_and_builds_overlay_scripts() {
        let raw = json!({
            "viewportWidth": 1280,
            "viewportHeight": 720,
            "elements": [
                {
                    "markId": 1,
                    "refId": "e1",
                    "tag": "button",
                    "role": "button",
                    "name": "Submit",
                    "selector": "#submit-btn",
                    "href": "",
                    "inputType": "",
                    "x": 100,
                    "y": 200,
                    "width": 90,
                    "height": 34,
                    "interactive": true
                }
            ]
        });
        let (vw, vh, elements, refs) = parse_som_extraction(&raw);
        assert_eq!((vw, vh), (1280, 720));
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].mark_id, 1);
        assert_eq!(refs.get("e1").unwrap().selector, "#submit-btn");
        let overlay = som_install_overlay_script(&elements);
        assert!(overlay.contains("__deepseek_som_overlay__"));
        assert!(SOM_REMOVE_OVERLAY_SCRIPT.contains("__deepseek_som_overlay__"));
    }

    #[test]
    fn resolves_named_and_printable_keys_and_modifier_masks() {
        assert_eq!(resolve_cdp_key("Enter").unwrap().vk_code, 13);
        assert_eq!(resolve_cdp_key("Escape").unwrap().vk_code, 27);
        assert_eq!(resolve_cdp_key("a").unwrap().code, "KeyA");
        assert_eq!(resolve_cdp_key("5").unwrap().code, "Digit5");
        assert!(resolve_cdp_key("UnknownMegaKey").is_none());
        assert_eq!(cdp_modifier_mask(true, false, true, false), 10);
    }
}
