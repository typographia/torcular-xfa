//! Bounded XFA JavaScript execution seam.
//!
//! The crate does not link a JavaScript engine.  This module extracts the
//! template's event scripts, builds a self-contained program exposing the XFA
//! field surface (`rawValue`, `formattedValue`, `xfa.form`, `xfa.host`), and
//! runs it through a host-supplied [`XfaScriptHost`].  Hosts can adapt the
//! existing `torcular-js` provider (including the QuickJS sandbox) or any
//! isolated realm.
//!
//! JavaScript scripts are recognised by `contentType="application/x-javascript"`
//! (or any `javascript` content type).  FormCalc scripts are reported as
//! skipped: this slice does not interpret FormCalc.  Execution is bounded by
//! [`MAX_XFA_SCRIPTS`], [`MAX_XFA_FIELDS`], [`MAX_XFA_SCRIPT_BYTES`],
//! [`MAX_XFA_PROGRAM_BYTES`] and [`MAX_XFA_CALCULATE_PASSES`]; the host owns
//! memory, stack and wall-clock limits exactly as for AcroForm actions.
//!
//! Mutations are returned as SOM-path updates.  Apply them to layout with
//! [`XfaForm::with_updates`] (`crate::XfaForm::with_updates`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::layout::{parse_xml, resolve_value, El};
use crate::{XfaFieldValue, XfaForm};

/// Longest single XFA script accepted (bytes).
pub const MAX_XFA_SCRIPT_BYTES: usize = 256 * 1024;
/// Longest generated program accepted (bytes).
pub const MAX_XFA_PROGRAM_BYTES: usize = 512 * 1024;
/// Maximum number of scripts collected from one template.
pub const MAX_XFA_SCRIPTS: usize = 256;
/// Maximum number of named template nodes exposed to scripts.
pub const MAX_XFA_FIELDS: usize = 2048;
/// Maximum calculate-event passes per run (bounded fixpoint).
pub const MAX_XFA_CALCULATE_PASSES: usize = 4;
/// Longest single field value accepted from a host result (bytes).
pub const MAX_XFA_VALUE_BYTES: usize = 256 * 1024;

const RESULT_PREFIX: &str = "TJSX1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XfaScriptError {
    Malformed(String),
    ScriptTooLarge {
        activity: &'static str,
        field: String,
        size: usize,
        limit: usize,
    },
    ProgramTooLarge {
        size: usize,
        limit: usize,
    },
    TooManyScripts {
        limit: usize,
    },
    TooManyFields {
        limit: usize,
    },
    Host(String),
}

impl fmt::Display for XfaScriptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(message) => write!(formatter, "malformed XFA script input: {message}"),
            Self::ScriptTooLarge {
                activity,
                field,
                size,
                limit,
            } => write!(
                formatter,
                "XFA {activity} script for {field:?} is {size} bytes, limit is {limit}"
            ),
            Self::ProgramTooLarge { size, limit } => {
                write!(
                    formatter,
                    "XFA script program is {size} bytes, limit is {limit}"
                )
            }
            Self::TooManyScripts { limit } => {
                write!(formatter, "XFA template has more than {limit} scripts")
            }
            Self::TooManyFields { limit } => {
                write!(formatter, "XFA template has more than {limit} fields/nodes")
            }
            Self::Host(message) => write!(formatter, "XFA script host error: {message}"),
        }
    }
}

impl std::error::Error for XfaScriptError {}

/// XFA lifecycle activities this slice can select.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum XfaScriptActivity {
    Initialize,
    FormReady,
    Ready,
    Calculate,
    Validate,
    Click,
    MouseEnter,
    MouseExit,
    Change,
}

impl XfaScriptActivity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::FormReady => "formReady",
            Self::Ready => "ready",
            Self::Calculate => "calculate",
            Self::Validate => "validate",
            Self::Click => "click",
            Self::MouseEnter => "mouseEnter",
            Self::MouseExit => "mouseExit",
            Self::Change => "change",
        }
    }

    fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "initialize" => Some(Self::Initialize),
            "formReady" => Some(Self::FormReady),
            "ready" => Some(Self::Ready),
            "calculate" => Some(Self::Calculate),
            "validate" => Some(Self::Validate),
            "click" => Some(Self::Click),
            "mouseEnter" => Some(Self::MouseEnter),
            "mouseExit" => Some(Self::MouseExit),
            "change" => Some(Self::Change),
            _ => None,
        }
    }
}

/// One program handed to the host.  `program` is self-contained; the host
/// must evaluate it in an isolated realm and return its string completion
/// value.
pub struct XfaScriptRequest<'a> {
    pub program: &'a str,
    pub activity: XfaScriptActivity,
    pub field_name: &'a str,
    pub field_path: &'a str,
    pub script_bytes: usize,
}

/// Host execution seam.  `eval` receives the generated program and returns
/// the completion string (the `TJSX1` update protocol).  A closure with the
/// same signature also implements the trait.
pub trait XfaScriptHost {
    fn eval(&mut self, request: &XfaScriptRequest<'_>) -> Result<String, XfaScriptError>;
}

impl<F> XfaScriptHost for F
where
    F: FnMut(&XfaScriptRequest<'_>) -> Result<String, XfaScriptError>,
{
    fn eval(&mut self, request: &XfaScriptRequest<'_>) -> Result<String, XfaScriptError> {
        (self)(request)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XfaScriptExecution {
    pub activity: String,
    pub field_path: String,
    pub field_name: String,
    pub script_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XfaScriptSkip {
    pub activity: String,
    pub field_path: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XfaScriptOutcome {
    /// Final field/node updates in SOM-path order.
    pub updates: Vec<XfaFieldValue>,
    /// Script evaluations that completed, in execution order.
    pub executed: Vec<XfaScriptExecution>,
    /// Scripts that were not executed (FormCalc, host/runtime errors).
    pub skipped: Vec<XfaScriptSkip>,
    /// True when a script called `xfa.host.resetData()`.
    pub reset_data: bool,
}

impl XfaScriptOutcome {
    pub fn value_for(&self, name: &str) -> Option<&str> {
        if let Some(update) = self.updates.iter().find(|update| update.path == name) {
            return Some(update.value.as_str());
        }
        let suffix = format!(".{name}");
        self.updates
            .iter()
            .filter(|update| update.path.ends_with(&suffix))
            .min_by_key(|update| update.path.len())
            .map(|update| update.value.as_str())
    }
}

#[derive(Clone, Debug)]
struct NodeInfo {
    name: String,
    path: String,
    kind: String,
    is_field: bool,
    value: String,
}

#[derive(Clone, Debug)]
struct ScriptSpec {
    activity: XfaScriptActivity,
    target_path: String,
    target_name: String,
    source: String,
    is_javascript: bool,
}

impl XfaForm {
    /// Runs the common load lifecycle: node `initialize`, document
    /// `formReady`, then `calculate` (fixpoint-bounded).
    pub fn run_load_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_scripts(
            &[
                XfaScriptActivity::Initialize,
                XfaScriptActivity::FormReady,
                XfaScriptActivity::Calculate,
            ],
            host,
        )
    }

    /// Runs the requested XFA JavaScript activities in order.  A requested
    /// `Calculate` activity iterates up to [`MAX_XFA_CALCULATE_PASSES`] until
    /// the field snapshot stops changing.  FormCalc scripts and host failures
    /// are recorded in [`XfaScriptOutcome::skipped`] and do not abort the
    /// remaining scripts.
    pub fn run_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        activities: &[XfaScriptActivity],
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        let (nodes, scripts) = self.collect_scripts()?;
        let mut state: BTreeMap<String, String> = nodes
            .iter()
            .map(|node| (node.path.clone(), node.value.clone()))
            .collect();
        let mut canonical: BTreeMap<String, String> = BTreeMap::new();
        let mut leaf_counts: BTreeMap<String, usize> = BTreeMap::new();
        for node in &nodes {
            canonical.insert(node.path.clone(), node.path.clone());
            *leaf_counts.entry(node.name.clone()).or_default() += 1;
        }
        for node in &nodes {
            if leaf_counts.get(&node.name) == Some(&1) {
                canonical.insert(node.name.clone(), node.path.clone());
            }
        }
        let mut outcome = XfaScriptOutcome::default();
        let mut updates: BTreeMap<String, String> = BTreeMap::new();
        let mut skipped_seen: BTreeSet<(String, String, String)> = BTreeSet::new();

        for activity in activities {
            if *activity == XfaScriptActivity::Calculate {
                let mut passes = 0usize;
                loop {
                    let before = state.clone();
                    let mut ran_any = false;
                    for script in scripts.iter().filter(|script| script.activity == *activity) {
                        let changed = execute_script(
                            script,
                            &nodes,
                            &canonical,
                            &mut state,
                            &mut updates,
                            &mut outcome,
                            &mut skipped_seen,
                            host,
                        )?;
                        ran_any |= changed;
                    }
                    passes += 1;
                    if !ran_any || *activity != XfaScriptActivity::Calculate || state == before {
                        break;
                    }
                    if passes >= MAX_XFA_CALCULATE_PASSES {
                        break;
                    }
                }
                continue;
            }
            for script in scripts.iter().filter(|script| script.activity == *activity) {
                execute_script(
                    script,
                    &nodes,
                    &canonical,
                    &mut state,
                    &mut updates,
                    &mut outcome,
                    &mut skipped_seen,
                    host,
                )?;
            }
        }

        outcome.updates = updates
            .into_iter()
            .map(|(path, value)| XfaFieldValue { path, value })
            .collect();
        Ok(outcome)
    }

    fn collect_scripts(&self) -> Result<(Vec<NodeInfo>, Vec<ScriptSpec>), XfaScriptError> {
        let template = self
            .packet("template")
            .ok_or_else(|| XfaScriptError::Malformed("no template packet".to_string()))?;
        let root =
            parse_xml(template).map_err(|error| XfaScriptError::Malformed(error.to_string()))?;
        let dataset_values = self.field_values();
        let mut nodes = Vec::new();
        let mut script_specs = Vec::new();
        let mut seen_paths = BTreeSet::new();
        walk_template(
            self,
            &root,
            "",
            "",
            &dataset_values,
            &mut nodes,
            &mut seen_paths,
            &mut script_specs,
        )?;
        Ok((nodes, script_specs))
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_template(
    form: &XfaForm,
    node: &El,
    parent_path: &str,
    parent_name: &str,
    dataset_values: &[XfaFieldValue],
    nodes: &mut Vec<NodeInfo>,
    seen_paths: &mut BTreeSet<String>,
    scripts: &mut Vec<ScriptSpec>,
) -> Result<(), XfaScriptError> {
    let own_name = node.attr("name").map(str::trim).unwrap_or("");
    let path = if own_name.is_empty() {
        parent_path.to_string()
    } else if parent_path.is_empty() {
        own_name.to_string()
    } else {
        format!("{parent_path}.{own_name}")
    };
    let display_name = if own_name.is_empty() {
        parent_name
    } else {
        own_name
    };
    let is_field = node.name == "field";
    if !own_name.is_empty()
        && matches!(
            node.name.as_str(),
            "field" | "draw" | "subform" | "exclGroup"
        )
    {
        if nodes.len() >= MAX_XFA_FIELDS {
            return Err(XfaScriptError::TooManyFields {
                limit: MAX_XFA_FIELDS,
            });
        }
        if seen_paths.insert(path.clone()) {
            let value = if is_field {
                initial_field_value(form, &path, own_name, node, dataset_values)
            } else {
                resolve_value(node).unwrap_or_default()
            };
            nodes.push(NodeInfo {
                name: own_name.to_string(),
                path: path.clone(),
                kind: node.name.clone(),
                is_field,
                value,
            });
        }
    }

    for child in &node.children {
        let activity = if child.name == "event" {
            child.attr("activity").and_then(XfaScriptActivity::from_tag)
        } else {
            XfaScriptActivity::from_tag(child.name.as_str())
        };
        if let Some(activity) = activity {
            for script in child.kids("script") {
                if scripts.len() >= MAX_XFA_SCRIPTS {
                    return Err(XfaScriptError::TooManyScripts {
                        limit: MAX_XFA_SCRIPTS,
                    });
                }
                let source = script.all_text();
                let source = source.trim().to_string();
                if source.is_empty() {
                    continue;
                }
                if source.len() > MAX_XFA_SCRIPT_BYTES {
                    return Err(XfaScriptError::ScriptTooLarge {
                        activity: activity.as_str(),
                        field: display_name.to_string(),
                        size: source.len(),
                        limit: MAX_XFA_SCRIPT_BYTES,
                    });
                }
                let content_type = script.attr("contentType").unwrap_or("");
                let is_javascript = content_type.to_ascii_lowercase().contains("javascript");
                scripts.push(ScriptSpec {
                    activity,
                    target_path: path.clone(),
                    target_name: display_name.to_string(),
                    source,
                    is_javascript,
                });
            }
        }
        walk_template(
            form,
            child,
            &path,
            display_name,
            dataset_values,
            nodes,
            seen_paths,
            scripts,
        )?;
    }
    Ok(())
}

fn initial_field_value(
    form: &XfaForm,
    path: &str,
    name: &str,
    node: &El,
    dataset_values: &[XfaFieldValue],
) -> String {
    if let Some(value) = lookup_overlay(&form.runtime_values, path, name) {
        return value;
    }
    if let Some(value) = lookup_values(dataset_values, path, name) {
        return value;
    }
    resolve_value(node).unwrap_or_default()
}

fn lookup_overlay(map: &BTreeMap<String, String>, path: &str, name: &str) -> Option<String> {
    if let Some(value) = map.get(path) {
        return Some(value.clone());
    }
    if let Some(value) = map.get(name) {
        return Some(value.clone());
    }
    let suffix = format!(".{name}");
    map.iter()
        .filter(|(key, _)| key.ends_with(&suffix))
        .min_by_key(|(key, _)| key.len())
        .map(|(_, value)| value.clone())
}

fn lookup_values(values: &[XfaFieldValue], path: &str, name: &str) -> Option<String> {
    if let Some(value) = values.iter().find(|value| value.path == path) {
        return Some(value.value.clone());
    }
    if let Some(value) = values.iter().find(|value| value.path == name) {
        return Some(value.value.clone());
    }
    let suffix = format!(".{name}");
    values
        .iter()
        .filter(|value| value.path.ends_with(&suffix))
        .min_by_key(|value| value.path.len())
        .map(|value| value.value.clone())
}

#[allow(clippy::too_many_arguments)]
fn execute_script<H: XfaScriptHost + ?Sized>(
    script: &ScriptSpec,
    nodes: &[NodeInfo],
    canonical: &BTreeMap<String, String>,
    state: &mut BTreeMap<String, String>,
    updates: &mut BTreeMap<String, String>,
    outcome: &mut XfaScriptOutcome,
    skipped_seen: &mut BTreeSet<(String, String, String)>,
    host: &mut H,
) -> Result<bool, XfaScriptError> {
    let mut skip = |reason: String| {
        let key = (
            script.activity.as_str().to_string(),
            script.target_path.clone(),
            reason.clone(),
        );
        if skipped_seen.insert(key) {
            outcome.skipped.push(XfaScriptSkip {
                activity: script.activity.as_str().to_string(),
                field_path: script.target_path.clone(),
                reason,
            });
        }
    };
    if !script.is_javascript {
        skip("FormCalc script is not executed (JavaScript only)".to_string());
        return Ok(false);
    }
    let capture_result = script.activity == XfaScriptActivity::Calculate;
    let program = build_program(nodes, state, script, capture_result)?;
    let request = XfaScriptRequest {
        program: &program,
        activity: script.activity,
        field_name: &script.target_name,
        field_path: &script.target_path,
        script_bytes: script.source.len(),
    };
    let output = match host.eval(&request) {
        Ok(output) => output,
        Err(error) => {
            skip(format!("host error: {error}"));
            return Ok(false);
        }
    };
    let (parsed_updates, reset) = match parse_host_output(&output) {
        Ok(parsed) => parsed,
        Err(error) => {
            skip(format!("invalid host result: {error}"));
            return Ok(false);
        }
    };
    let before = state.clone();
    if reset {
        outcome.reset_data = true;
    }
    for (raw_path, value) in parsed_updates {
        let path = canonical.get(&raw_path).cloned().unwrap_or(raw_path);
        state.insert(path.clone(), value.clone());
        updates.insert(path, value);
    }
    outcome.executed.push(XfaScriptExecution {
        activity: script.activity.as_str().to_string(),
        field_path: script.target_path.clone(),
        field_name: script.target_name.clone(),
        script_bytes: script.source.len(),
    });
    Ok(state != &before)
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
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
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

fn build_program(
    nodes: &[NodeInfo],
    state: &BTreeMap<String, String>,
    script: &ScriptSpec,
    capture_result: bool,
) -> Result<String, XfaScriptError> {
    let mut program = String::with_capacity(script.source.len() + 4096);
    program.push_str("var __xfa_state = Object.create(null);\n");
    for (path, value) in state {
        program.push_str("__xfa_state[");
        program.push_str(&js_string_literal(path));
        program.push_str("] = ");
        program.push_str(&js_string_literal(value));
        program.push_str(";\n");
    }
    program.push_str(
        r#"var __xfa_writes = Object.create(null);
var __xfa_reset = false;
var __xfa_nodes = Object.create(null);
var __xfa_global = (typeof globalThis !== "undefined") ? globalThis : this;
function __xfa_get(path) {
  var value = __xfa_state[path];
  return value === undefined || value === null ? "" : value;
}
function __xfa_set(path, value) {
  var text = (value === null || value === undefined) ? "" : String(value);
  __xfa_state[path] = text;
  __xfa_writes[path] = text;
}
function __xfa_make(path, name, kind, is_field) {
  var object = { name: name, path: path, kind: kind, isField: is_field, count: 1 };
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
  object.resolveNode = function () { return {}; };
  object.addInstance = function () {};
  object.removeInstance = function () { return 0; };
  return object;
}
function __xfa_attach(root, parts, object) {
  var current = root;
  for (var index = 0; index < parts.length - 1; index++) {
    var key = parts[index];
    if (current[key] === undefined) { current[key] = {}; }
    current = current[key];
  }
  if (parts.length > 0) { current[parts[parts.length - 1]] = object; }
}
var xfa = {
  host: {
    resetData: function () {
      __xfa_reset = true;
      __xfa_writes = Object.create(null);
    },
    messageBox: function () {},
    beep: function () {}
  },
  resolveNode: function (path) { return __xfa_nodes[path] || {}; },
  form: {}
};
"#,
    );

    let mut leaf_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for node in nodes {
        *leaf_counts.entry(node.name.as_str()).or_default() += 1;
    }
    for (index, node) in nodes.iter().enumerate() {
        let var = format!("__xfa_n{index}");
        program.push_str("var ");
        program.push_str(&var);
        program.push_str(" = __xfa_make(");
        program.push_str(&js_string_literal(&node.path));
        program.push_str(", ");
        program.push_str(&js_string_literal(&node.name));
        program.push_str(", ");
        program.push_str(&js_string_literal(&node.kind));
        program.push_str(if node.is_field {
            ", true);\n"
        } else {
            ", false);\n"
        });
        program.push_str("__xfa_nodes[");
        program.push_str(&js_string_literal(&node.path));
        program.push_str("] = ");
        program.push_str(&var);
        program.push_str(";\n__xfa_attach(xfa.form, [");
        for (segment_index, segment) in node.path.split('.').enumerate() {
            if segment_index > 0 {
                program.push_str(", ");
            }
            program.push_str(&js_string_literal(segment));
        }
        program.push_str("], ");
        program.push_str(&var);
        program.push_str(");\n");
        if leaf_counts.get(node.name.as_str()) == Some(&1)
            && !matches!(node.name.as_str(), "xfa" | "event" | "page")
        {
            program.push_str("__xfa_global[");
            program.push_str(&js_string_literal(&node.name));
            program.push_str("] = ");
            program.push_str(&var);
            program.push_str(";\n");
        }
    }

    program.push_str("var __xfa_source = ");
    program.push_str(&js_string_literal(&script.source));
    program.push_str(";\nvar __xfa_target = __xfa_nodes[");
    program.push_str(&js_string_literal(&script.target_path));
    program.push_str("] || null;\n");
    program.push_str(
        "var __xfa_result = (function () { return eval(__xfa_source); }).call(__xfa_target);\n",
    );
    if capture_result {
        program.push_str(
            r#"if (__xfa_result !== undefined && __xfa_result !== null &&
    typeof __xfa_result !== "object" && typeof __xfa_result !== "function" &&
    __xfa_target && __xfa_target.isField && __xfa_writes[__xfa_target.path] === undefined) {
  __xfa_set(__xfa_target.path, __xfa_result);
}
"#,
        );
    }
    program.push_str(
        r#"var __xfa_lines = ["TJSX1", __xfa_reset ? "reset=1" : "reset=0"];
for (var __xfa_path in __xfa_writes) {
  if (Object.prototype.hasOwnProperty.call(__xfa_writes, __xfa_path)) {
    __xfa_lines.push("u=" + encodeURIComponent(__xfa_path) + "=" + encodeURIComponent(__xfa_writes[__xfa_path]));
  }
}
__xfa_lines.join("\n");
"#,
    );
    if program.len() > MAX_XFA_PROGRAM_BYTES {
        return Err(XfaScriptError::ProgramTooLarge {
            size: program.len(),
            limit: MAX_XFA_PROGRAM_BYTES,
        });
    }
    Ok(program)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
            {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_host_output(output: &str) -> Result<(Vec<(String, String)>, bool), String> {
    let mut lines = output.lines();
    if lines.next().map(str::trim) != Some(RESULT_PREFIX) {
        return Err("missing TJSX1 result header".to_string());
    }
    let mut updates = Vec::new();
    let mut reset = false;
    let mut total = 0usize;
    for line in lines {
        if let Some(flag) = line.strip_prefix("reset=") {
            reset = flag.trim() == "1";
        } else if let Some(rest) = line.strip_prefix("u=") {
            let Some((raw_path, raw_value)) = rest.split_once('=') else {
                return Err("malformed update line".to_string());
            };
            let path = percent_decode(raw_path);
            let value = percent_decode(raw_value);
            total += path.len() + value.len();
            if value.len() > MAX_XFA_VALUE_BYTES || total > MAX_XFA_VALUE_BYTES * 4 {
                return Err("result value too large".to_string());
            }
            updates.push((path, value));
        }
    }
    Ok((updates, reset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::layout_page_with_options;
    use crate::{XfaPacket, XfaScriptActivity};

    const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0" y="0" w="400pt" h="400pt"/>
            <medium short="400pt" long="400pt"/>
          </pageArea>
        </pageSet>
        <subform name="body" x="0" y="0" w="400pt" h="400pt">
          <field name="A" x="10pt" y="10pt" w="100pt" h="20pt">
            <ui><textEdit/></ui>
            <font typeface="Helvetica"/>
            <value><text>old A</text></value>
            <event activity="initialize">
              <script contentType="application/x-javascript">A.rawValue = "from init";</script>
            </event>
          </field>
          <field name="B" x="10pt" y="40pt" w="100pt" h="20pt">
            <ui><textEdit/></ui>
            <font typeface="Helvetica"/>
            <value><text>2</text></value>
            <event activity="initialize">
              <script>HasValue(A)</script>
            </event>
          </field>
          <field name="C" x="10pt" y="70pt" w="100pt" h="20pt">
            <ui><textEdit/></ui>
            <font typeface="Helvetica"/>
            <value><text>old C</text></value>
            <calculate>
              <script contentType="application/x-javascript">Number(A.rawValue.length) + Number(B.rawValue);</script>
            </calculate>
            <validate>
              <script>HasValue(A)</script>
            </validate>
          </field>
        </subform>
      </subform>
    </template>"#;

    fn form() -> XfaForm {
        XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
        }
    }

    #[test]
    fn load_lifecycle_runs_initialize_then_bounded_calculate() {
        let form = form();
        let mut seen_activities = Vec::new();
        let mut calculate_calls = 0usize;
        let mut host = |request: &XfaScriptRequest<'_>| {
            seen_activities.push(request.activity);
            assert!(request.program.contains("xfa.form"));
            assert!(request.program.contains("rawValue"));
            match request.activity {
                XfaScriptActivity::Initialize => {
                    Ok("TJSX1\nreset=0\nu=form1.body.A=from%20init\n".to_string())
                }
                XfaScriptActivity::Calculate => {
                    calculate_calls += 1;
                    Ok(format!(
                        "TJSX1\nreset=0\nu=form1.body.C=sum%20{calculate_calls}\n"
                    ))
                }
                _ => Ok("TJSX1\nreset=0\n".to_string()),
            }
        };
        let outcome = form.run_load_scripts(&mut host).unwrap();
        assert_eq!(
            seen_activities,
            vec![
                XfaScriptActivity::Initialize,
                XfaScriptActivity::Calculate,
                XfaScriptActivity::Calculate,
                XfaScriptActivity::Calculate,
                XfaScriptActivity::Calculate,
            ]
        );
        assert_eq!(outcome.value_for("A"), Some("from init"));
        assert_eq!(outcome.value_for("C"), Some("sum 4"));
        assert_eq!(outcome.executed.len(), 5);
        assert_eq!(outcome.skipped.len(), 1);
        assert!(outcome.skipped[0].reason.contains("FormCalc"));
    }

    #[test]
    fn script_updates_are_visible_in_the_layout_page() {
        let form = form();
        let mut host = |request: &XfaScriptRequest<'_>| {
            let body = if request.activity == XfaScriptActivity::Initialize {
                "u=form1.body.A=scripted"
            } else {
                "u=form1.body.C=42"
            };
            Ok(format!("TJSX1\nreset=0\n{body}\n"))
        };
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut host)
            .unwrap();
        let scripted = form.with_updates(&outcome.updates);
        let page = layout_page_with_options(
            &scripted,
            1,
            1,
            &crate::layout::ApproxMeasure,
            false,
            true,
            false,
        )
        .unwrap();
        let texts: Vec<&str> = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref().map(|text| text.text.as_str()))
            .collect();
        assert!(texts.contains(&"scripted"), "{texts:?}");
        assert!(!texts.contains(&"old A"), "{texts:?}");
    }

    #[test]
    fn calculate_stops_when_state_is_stable() {
        let form = form();
        let mut calls = 0usize;
        let mut host = |request: &XfaScriptRequest<'_>| {
            calls += 1;
            if request.activity == XfaScriptActivity::Calculate {
                Ok("TJSX1\nreset=0\nu=form1.body.C=stable\n".to_string())
            } else {
                Ok("TJSX1\nreset=0\n".to_string())
            }
        };
        let outcome = form.run_load_scripts(&mut host).unwrap();
        assert_eq!(calls, 3);
        assert_eq!(outcome.value_for("C"), Some("stable"));
    }

    #[test]
    fn reset_host_call_and_host_errors_are_recorded() {
        let form = form();
        let mut calls = 0usize;
        let mut host = |request: &XfaScriptRequest<'_>| {
            calls += 1;
            if request.activity == XfaScriptActivity::Initialize {
                Err(XfaScriptError::Host("boom".to_string()))
            } else {
                Ok("TJSX1\nreset=1\n".to_string())
            }
        };
        let outcome = form
            .run_scripts(
                &[XfaScriptActivity::Initialize, XfaScriptActivity::Calculate],
                &mut host,
            )
            .unwrap();
        assert_eq!(calls, 2);
        assert!(outcome.reset_data);
        assert!(outcome
            .skipped
            .iter()
            .any(|skip| skip.reason.contains("boom")));
    }

    #[test]
    fn passed_activity_filters_and_update_lookup() {
        let form = form();
        let mut host =
            |_request: &XfaScriptRequest<'_>| Ok("TJSX1\nreset=0\nu=form1.body.B=9\n".to_string());
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Validate], &mut host)
            .unwrap();
        assert!(outcome.executed.is_empty());
        assert!(outcome
            .skipped
            .iter()
            .any(|skip| skip.activity == "validate" && skip.reason.contains("FormCalc")));
        assert_eq!(outcome.value_for("B"), None);

        let mut host = |_request: &XfaScriptRequest<'_>| Ok("TJSX1\nreset=0\nu=B=9\n".to_string());
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut host)
            .unwrap();
        assert_eq!(outcome.value_for("B"), Some("9"));
    }
}
