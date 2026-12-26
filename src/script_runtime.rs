//! XFA script SOM expansion and the generated JavaScript runtime prelude.
//!
//! Repeated subforms are materialised as indexed SOM nodes (`Items[0].V`,
//! `Items[1].V`) so FormCalc aggregates, JS `xfa.form` access and
//! `resolveNode` all address one instance deterministically.  The JavaScript
//! helpers implement the same canonicalisation rules as `som.rs`.

use std::collections::BTreeSet;

use crate::layout::{node_is_repeatable_subform, resolve_value, subform_occurrence_bounds, El};
use crate::script::{NodeInfo, XfaScriptError, MAX_XFA_FIELDS};
use crate::som::PathEntry;
use crate::{XfaDatasetNode, XfaForm};

pub(crate) const MAX_XFA_REPEAT_INSTANCES: usize = 256;

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}.{name}")
    }
}

fn bind_scope<'a>(scope: Option<&'a XfaDatasetNode>, name: &str) -> Option<&'a XfaDatasetNode> {
    let scope = scope?;
    if scope.name == name {
        return Some(scope);
    }
    if let Some(child) = scope.children.iter().find(|child| child.name == name) {
        return Some(child);
    }
    // Data packets often omit a non-repeating wrapper subform; keep the
    // current scope so a repeated child below it still binds.
    Some(scope)
}

fn add_node(
    nodes: &mut Vec<NodeInfo>,
    seen: &mut BTreeSet<String>,
    path: String,
    name: String,
    kind: String,
    is_field: bool,
    value: String,
    default_value: String,
) -> Result<(), XfaScriptError> {
    if path.is_empty() || !seen.insert(path.clone()) {
        return Ok(());
    }
    if nodes.len() >= MAX_XFA_FIELDS {
        return Err(XfaScriptError::TooManyFields {
            limit: MAX_XFA_FIELDS,
        });
    }
    nodes.push(NodeInfo {
        name,
        path,
        kind,
        is_field,
        value,
        default_value,
    });
    Ok(())
}

fn expand_node(
    form: &XfaForm,
    node: &El,
    parent_base: &str,
    parent_indexed: Option<&str>,
    scope: Option<&XfaDatasetNode>,
    inside_indexed: bool,
    nodes: &mut Vec<NodeInfo>,
    seen: &mut BTreeSet<String>,
) -> Result<(), XfaScriptError> {
    let own_name = node.attr("name").map(str::trim).unwrap_or("");
    let base_path = if own_name.is_empty() {
        parent_base.to_string()
    } else {
        join_path(parent_base, own_name)
    };

    if node.name == "subform" && !own_name.is_empty() && node_is_repeatable_subform(node) {
        let (min, max, initial) = subform_occurrence_bounds(node).unwrap_or((1, None, 1));
        let data_nodes: Vec<&XfaDatasetNode> = match scope {
            Some(current) if current.name == own_name => vec![current],
            Some(current) => current
                .children
                .iter()
                .filter(|child| child.name == own_name)
                .collect(),
            None => Vec::new(),
        };
        let mut count = if data_nodes.is_empty() {
            initial
        } else {
            data_nodes.len()
        };
        if !data_nodes.is_empty() {
            if let Some(limit) = max {
                count = count.min(limit);
            }
        }
        count = count.max(min).min(MAX_XFA_REPEAT_INSTANCES);
        let indexed_base = match parent_indexed {
            Some(parent) => join_path(parent, own_name),
            None => base_path.clone(),
        };
        for index in 0..count {
            let indexed_path = format!("{indexed_base}[{index}]");
            add_node(
                nodes,
                seen,
                indexed_path.clone(),
                own_name.to_string(),
                "subform".to_string(),
                false,
                String::new(),
                String::new(),
            )?;
            let instance_scope = data_nodes.get(index).copied();
            for child in &node.children {
                expand_node(
                    form,
                    child,
                    &base_path,
                    Some(&indexed_path),
                    instance_scope,
                    true,
                    nodes,
                    seen,
                )?;
            }
        }
        return Ok(());
    }

    let next_scope = if node.name == "subform" || node.name == "exclGroup" {
        bind_scope(scope, own_name)
    } else {
        scope
    };
    let indexed_path = if inside_indexed && !own_name.is_empty() {
        let path = match parent_indexed {
            Some(parent) => join_path(parent, own_name),
            None => base_path.clone(),
        };
        if matches!(
            node.name.as_str(),
            "field" | "draw" | "subform" | "exclGroup"
        ) {
            let default_value = resolve_value(node).unwrap_or_default();
            let value = if node.name == "field" {
                scope
                    .and_then(|current| {
                        current.children.iter().find(|child| child.name == own_name)
                    })
                    .map(|child| child.all_text().trim().to_string())
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| default_value.clone())
            } else {
                default_value.clone()
            };
            add_node(
                nodes,
                seen,
                path.clone(),
                own_name.to_string(),
                node.name.clone(),
                node.name == "field",
                value,
                default_value,
            )?;
        }
        Some(path)
    } else {
        parent_indexed.map(str::to_string)
    };
    for child in &node.children {
        expand_node(
            form,
            child,
            &base_path,
            indexed_path.as_deref(),
            next_scope,
            inside_indexed || indexed_path.is_some(),
            nodes,
            seen,
        )?;
    }
    Ok(())
}

/// Adds indexed nodes for every repeated subform instance below the template
/// root without duplicating the template-level scripts.
pub(crate) fn expand_repeated_instances(
    form: &XfaForm,
    template: &El,
    nodes: &mut Vec<NodeInfo>,
    seen: &mut BTreeSet<String>,
) -> Result<(), XfaScriptError> {
    let dataset_tree = form.dataset_tree();
    let scope = dataset_tree.as_ref();
    for child in &template.children {
        expand_node(form, child, "", None, scope, false, nodes, seen)?;
    }
    Ok(())
}

/// JavaScript prelude shared by generated XFA scripts.  It exposes
/// `xfa.form`, `xfa.resolveNode`, node-level `resolveNode`, repeated-instance
/// properties and the TJSX1 update protocol.
pub(crate) const JS_RUNTIME_PRELUDE: &str = r#"
var __xfa_state = Object.create(null);
var __xfa_defaults = Object.create(null);
var __xfa_writes = Object.create(null);
var __xfa_instances = Object.create(null);
var __xfa_instance_writes = Object.create(null);
var __xfa_reset = false;
var __xfa_nodes = Object.create(null);
var __xfa_entries = [];
var __xfa_repeatable = [];
function __xfa_restore_defaults() {
  __xfa_state = Object.create(null);
  for (var key in __xfa_defaults) {
    if (Object.prototype.hasOwnProperty.call(__xfa_defaults, key)) {
      __xfa_state[key] = __xfa_defaults[key];
    }
  }
}
function __xfa_get(path) {
  var value = __xfa_state[path];
  return value === undefined || value === null ? "" : value;
}
function __xfa_set(path, value) {
  var text = (value === null || value === undefined) ? "" : String(value);
  __xfa_state[path] = text;
  __xfa_writes[path] = text;
}
function __xfa_parse_path(raw) {
  if (raw === null || raw === undefined) return null;
  var text = String(raw).replace(/^\s+|\s+$/g, "");
  if (!text) return null;
  var parts = text.split(".");
  var out = [];
  for (var i = 0; i < parts.length; i++) {
    var part = parts[i];
    if (!part) return null;
    var bracket = part.indexOf("[");
    var name = part;
    var index = null;
    if (bracket >= 0) {
      if (part.charAt(part.length - 1) !== "]") return null;
      name = part.slice(0, bracket);
      var inner = part.slice(bracket + 1, part.length - 1);
      if (!/^[0-9]+$/.test(inner)) return null;
      index = parseInt(inner, 10);
    }
    if (!name || /[\s\[\]]/.test(name)) return null;
    out.push([name, index]);
  }
  return out;
}
function __xfa_format_path(parts) {
  var out = [];
  for (var i = 0; i < parts.length; i++) {
    var item = parts[i];
    out.push(item[1] === null ? item[0] : (item[0] + "[" + item[1] + "]"));
  }
  return out.join(".");
}
function __xfa_attach_som(root, raw, object) {
  var parts = __xfa_parse_path(raw);
  if (!parts) return;
  var current = root;
  for (var i = 0; i < parts.length; i++) {
    var key = parts[i][0];
    var index = parts[i][1];
    if (i === parts.length - 1) {
      if (index === null) {
        current[key] = object;
      } else {
        if (current[key] === undefined || current[key] === null ||
            typeof current[key] !== "object") current[key] = {};
        current[key][index] = object;
      }
    } else {
      if (current[key] === undefined || current[key] === null ||
          typeof current[key] !== "object") current[key] = {};
      current = current[key];
      if (index !== null) {
        if (current[index] === undefined || current[index] === null ||
            typeof current[index] !== "object") current[index] = {};
        current = current[index];
      }
    }
  }
}
function __xfa_instance_unindexed(path) {
  return String(path).replace(/\[[0-9]+\]/g, "");
}
function __xfa_instance_base(path) {
  return String(path).replace(/\[[0-9]+\]$/, "");
}
function __xfa_init_instances(path, count) {
  __xfa_instances[path] = count;
}
function __xfa_instance_count(path) {
  var base = __xfa_instance_base(path);
  var value = __xfa_instances[base];
  if (value === undefined) value = __xfa_instances[__xfa_instance_unindexed(base)];
  if (value === undefined) value = 1;
  return (typeof value === "number" && value >= 0) ? value : 1;
}
function __xfa_set_instances(path, count) {
  var base = __xfa_instance_base(path);
  if (!__xfa_is_repeatable(__xfa_instance_unindexed(base))) return false;
  var value = Number(count);
  if (!isFinite(value)) return false;
  value = Math.floor(value);
  if (value < 0) value = 0;
  if (value > 256) value = 256;
  if (__xfa_instance_count(base) !== value) {
    __xfa_instances[base] = value;
    __xfa_instance_writes[base] = value;
  }
  return true;
}
function __xfa_add_instances(path, count) {
  var base = __xfa_instance_base(path);
  if (!__xfa_is_repeatable(__xfa_instance_unindexed(base))) return __xfa_instance_count(base);
  var delta = Number(count === undefined || count === null ? 1 : count);
  if (!isFinite(delta) || delta < 0) return __xfa_instance_count(base);
  var next = Math.min(256, __xfa_instance_count(base) + Math.floor(delta));
  __xfa_set_instances(base, next);
  return __xfa_instance_count(base);
}
function __xfa_remove_instances(path, count) {
  var base = __xfa_instance_base(path);
  if (!__xfa_is_repeatable(__xfa_instance_unindexed(base))) return __xfa_instance_count(base);
  var delta = Number(count === undefined || count === null ? 1 : count);
  if (!isFinite(delta) || delta < 0) return __xfa_instance_count(base);
  var next = Math.max(0, __xfa_instance_count(base) - Math.floor(delta));
  __xfa_set_instances(base, next);
  return __xfa_instance_count(base);
}
function __xfa_make(path, name, kind, is_field) {
  var object = { name: name, path: path, somExpression: path, kind: kind, isField: is_field };
  Object.defineProperty(object, "count", {
    enumerable: true,
    get: function () { return __xfa_instance_count(path); }
  });
  Object.defineProperty(object, "length", {
    enumerable: true,
    get: function () { return __xfa_instance_count(path); }
  });
  Object.defineProperty(object, "rawValue", {
    enumerable: true,
    get: function () { return __xfa_get(path); },
    set: function (value) { __xfa_set(path, value); }
  });
  Object.defineProperty(object, "formattedValue", {
    enumerable: true,
    get: function () { return __xfa_get(path); },
    set: function (value) { __xfa_set(path, value); }
  });
  Object.defineProperty(object, "value", {
    enumerable: true,
    get: function () { return __xfa_get(path); },
    set: function (value) { __xfa_set(path, value); }
  });
  Object.defineProperty(object, "isNull", {
    enumerable: true,
    get: function () { return __xfa_get(path) === ""; }
  });
  object.resolveNode = function (raw) { return __xfa_resolve_node(raw, path); };
  var instance_manager = {
    get count() { return __xfa_instance_count(path); },
    set count(value) { __xfa_set_instances(path, value); },
    get length() { return __xfa_instance_count(path); },
    addInstance: function (count) { return __xfa_add_instances(path, count); },
    removeInstance: function (count) { return __xfa_remove_instances(path, count); },
    setInstances: function (count) { return __xfa_set_instances(path, count); }
  };
  object.instanceManager = instance_manager;
  object.addInstance = function (count) { return __xfa_add_instances(path, count); };
  object.removeInstance = function (count) { return __xfa_remove_instances(path, count); };
  object.setInstances = function (count) { return __xfa_set_instances(path, count); };
  return object;
}
function __xfa_is_repeatable(path) {
  for (var i = 0; i < __xfa_repeatable.length; i++) {
    if (__xfa_repeatable[i] === path) return true;
  }
  return false;
}
function __xfa_is_property(name) {
  return name === "rawValue" || name === "formattedValue" ||
         name === "value" || name === "isNull";
}
function __xfa_apply_indices(templatePath, parts, basePath) {
  var template = templatePath.split(".");
  var indices = [];
  var t;
  for (t = 0; t < template.length; t++) indices.push(null);
  var baseParts = __xfa_parse_path(basePath || "");
  if (baseParts) {
    var baseNames = [];
    for (t = 0; t < baseParts.length; t++) baseNames.push(baseParts[t][0]);
    var basePrefix = "";
    for (t = 0; t < baseParts.length && t < template.length; t++) {
      basePrefix = basePrefix ? (basePrefix + "." + template[t]) : template[t];
      if (basePrefix !== baseNames.slice(0, t + 1).join(".")) break;
      if (baseParts[t][1] !== null && __xfa_is_repeatable(basePrefix)) {
        indices[t] = baseParts[t][1];
      }
    }
  }
  var offset = template.length - parts.length;
  for (var i = 0; i < parts.length; i++) {
    if (parts[i][1] === null) continue;
    var target = offset + i;
    if (target < 0 || target >= template.length) continue;
    var prefix = template.slice(0, target + 1).join(".");
    if (!__xfa_is_repeatable(prefix)) {
      var found = -1;
      for (var earlier = target - 1; earlier >= 0; earlier--) {
        if (__xfa_is_repeatable(template.slice(0, earlier + 1).join("."))) {
          found = earlier;
          break;
        }
      }
      if (found >= 0) target = found;
    }
    indices[target] = parts[i][1];
  }
  var out = [];
  for (t = 0; t < template.length; t++) out.push([template[t], indices[t]]);
  return __xfa_format_path(out);
}
function __xfa_resolve_node(raw, basePath) {
  var parts = __xfa_parse_path(raw);
  if (!parts) return null;
  if (parts.length >= 2 && parts[0][0] === "xfa" && parts[1][0] === "form") {
    parts = parts.slice(2);
    basePath = "";
  }
  if (!parts.length) return null;
  var baseParts = basePath ? __xfa_parse_path(basePath) : null;
  var first = parts[0][0];
  if (first === "this" || first === "$" || first === "parent" || first === "$parent") {
    var base = baseParts ? baseParts.slice() : [];
    if (first === "parent" || first === "$parent") {
      base.pop();
      parts = parts.slice(1);
    } else {
      parts = parts.slice(1);
      while (parts.length && (parts[0][0] === "parent" || parts[0][0] === "$parent")) {
        base.pop();
        parts = parts.slice(1);
      }
    }
    while (parts.length && __xfa_is_property(parts[parts.length - 1][0])) {
      parts = parts.slice(0, parts.length - 1);
    }
    if (!parts.length) {
      if (!base.length) return null;
      var canonical = __xfa_format_path(base);
      return __xfa_nodes[canonical] || __xfa_nodes[base.map(function (p) { return p[0]; }).join(".")] || null;
    }
    parts = base.concat(parts);
  }
  while (parts.length && __xfa_is_property(parts[parts.length - 1][0])) {
    parts = parts.slice(0, parts.length - 1);
  }
  if (!parts.length) return null;
  var names = [];
  for (var i = 0; i < parts.length; i++) names.push(parts[i][0]);
  var match = null;
  if (names.length === 1) {
    var name = names[0];
    if (baseParts && baseParts.length) {
      var siblings = [];
      var parentName = baseParts.slice(0, -1).map(function (p) { return p[0]; }).join(".");
      for (var e = 0; e < __xfa_entries.length; e++) {
        if (__xfa_entries[e][1] === name && __xfa_entries[e][2] === parentName) siblings.push(__xfa_entries[e]);
      }
      if (siblings.length === 1) match = siblings[0];
      if (!match && parentName === "") {
        var rootChildren = [];
        var baseName = baseParts.map(function (p) { return p[0]; }).join(".");
        for (var c = 0; c < __xfa_entries.length; c++) {
          if (__xfa_entries[c][1] === name && __xfa_entries[c][2] === baseName) rootChildren.push(__xfa_entries[c]);
        }
        if (rootChildren.length === 1) match = rootChildren[0];
      }
    }
    if (!match) {
      var globals = [];
      for (var g = 0; g < __xfa_entries.length; g++) {
        if (__xfa_entries[g][1] === name) globals.push(__xfa_entries[g]);
      }
      var distinct = [];
      for (var d = 0; d < globals.length; d++) {
        if (distinct.indexOf(globals[d][0]) < 0) distinct.push(globals[d][0]);
      }
      if (distinct.length === 1) match = globals[0];
    }
  } else {
    var full = names.join(".");
    for (var x = 0; x < __xfa_entries.length; x++) {
      if (__xfa_entries[x][0] === full) { match = __xfa_entries[x]; break; }
    }
    if (!match) {
      var suffixMatches = [];
      for (var s = 0; s < __xfa_entries.length; s++) {
        var templateNames = __xfa_entries[s][0].split(".");
        if (templateNames.length < names.length) continue;
        var tail = templateNames.slice(templateNames.length - names.length);
        var same = true;
        for (var n = 0; n < names.length; n++) {
          if (tail[n] !== names[n]) { same = false; break; }
        }
        if (same) suffixMatches.push(__xfa_entries[s]);
      }
      var distinctSuffix = [];
      for (var q = 0; q < suffixMatches.length; q++) {
        if (distinctSuffix.indexOf(suffixMatches[q][0]) < 0) distinctSuffix.push(suffixMatches[q][0]);
      }
      if (distinctSuffix.length === 1) match = suffixMatches[0];
    }
  }
  if (!match) return null;
  var canonicalPath = __xfa_apply_indices(match[0], parts, basePath);
  if (__xfa_nodes[canonicalPath]) return __xfa_nodes[canonicalPath];
  if (__xfa_nodes[match[0]]) return __xfa_nodes[match[0]];
  return null;
}
var xfa = {
  host: {
    language: "en",
    version: "4.0",
    resetData: function () {
      __xfa_reset = true;
      __xfa_restore_defaults();
      __xfa_writes = Object.create(null);
    },
    messageBox: function () { return 1; },
    beep: function () {},
    getLocale: function () { return "en-US"; },
    setLocale: function (locale) {
      if (typeof locale === "string" && locale.length > 0) {
        this.language = locale.split(/[-_]/)[0];
      }
    },
    setFocus: function (target) { if (target) { xfa.event.target = target; } },
    getFocus: function () { return xfa.event.target; },
    openList: function () {},
    closeList: function () {},
    exportData: function () { return false; },
    importData: function () { return false; },
    print: function () { return true; },
    submitData: function () { return false; }
  },
  event: {
    change: "",
    fullText: "",
    prevText: "",
    selStart: 0,
    selEnd: 0,
    target: null
  },
  resolveNode: function (path) { return __xfa_resolve_node(path, ""); },
  form: {}
};
"#;

/// Emits the canonical template entries and repeatable paths for the JS
/// runtime.
pub(crate) fn js_metadata(entries: &[PathEntry], repeatable: &BTreeSet<String>) -> String {
    let mut out = String::from("__xfa_entries = [");
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push('[');
        out.push_str(&js_string_literal(&entry.path));
        out.push_str(", ");
        out.push_str(&js_string_literal(&entry.name));
        out.push_str(", ");
        out.push_str(&js_string_literal(&entry.parent_path));
        out.push(']');
    }
    out.push_str("];\n__xfa_repeatable = [");
    for (index, path) in repeatable.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&js_string_literal(path));
    }
    out.push_str("];\n");
    out
}

fn js_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}
