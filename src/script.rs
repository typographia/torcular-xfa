//! Bounded XFA script execution seam.
//!
//! The crate does not link a JavaScript engine.  This module extracts the
//! template's event scripts, builds a self-contained program exposing the XFA
//! field surface (`rawValue`, `formattedValue`, `xfa.form`, `xfa.host`), and
//! runs JavaScript through a host-supplied [`XfaScriptHost`].  Hosts can adapt
//! the existing `torcular-js` provider (including the QuickJS sandbox) or any
//! isolated realm.
//!
//! JavaScript scripts are recognised by `contentType="application/x-javascript"`
//! (or any `javascript` content type).  FormCalc scripts run in the bounded
//! Rust interpreter in `formcalc` without a JS host; finance/date/time/clock
//! functions are built in, and `Get`/`Post`/`Put` go through the explicit
//! [`XfaScriptHost::formcalc_host_call`] policy (the default rejects them and
//! no network I/O exists in this crate).  Repeated-subform template events are
//! expanded per concrete indexed SOM instance so one instance never clobbers a
//! sibling.  Execution is bounded by [`MAX_XFA_SCRIPTS`], [`MAX_XFA_FIELDS`],
//! [`MAX_XFA_SCRIPT_BYTES`], [`MAX_XFA_PROGRAM_BYTES`] and
//! [`MAX_XFA_CALCULATE_PASSES`]; the host owns memory, stack and wall-clock
//! limits exactly as for AcroForm actions.
//!
//! Mutations are returned as SOM-path updates.  Apply them to layout with
//! [`XfaForm::with_updates`] (`crate::XfaForm::with_updates`).  Trigger
//! activities are explicit APIs; rendering never executes scripts implicitly.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::formcalc;
use crate::layout::{node_is_repeatable_subform, parse_xml, resolve_value, unescape, El};
use crate::script_runtime;
use crate::som::{
    canonicalize_path, canonicalize_path_scoped, parse_som_path, unindexed_path, PathEntry,
};
use crate::{XfaFieldValue, XfaForm, XfaFormCalcClock, XfaInstanceUpdate};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptKind {
    JavaScript,
    FormCalc,
    Unsupported,
}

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

    /// Parses an activity name (case-insensitive, camelCase or snake_case).
    pub fn from_name(name: &str) -> Option<Self> {
        let key: String = name
            .trim()
            .chars()
            .filter(|character| *character != '_' && *character != '-' && *character != ' ')
            .collect::<String>()
            .to_ascii_lowercase();
        match key.as_str() {
            "initialize" | "initialise" => Some(Self::Initialize),
            "formready" => Some(Self::FormReady),
            "ready" => Some(Self::Ready),
            "calculate" => Some(Self::Calculate),
            "validate" | "validation" => Some(Self::Validate),
            "click" => Some(Self::Click),
            "mouseenter" | "hoverenter" | "hover" => Some(Self::MouseEnter),
            "mouseexit" | "hoverexit" => Some(Self::MouseExit),
            "change" => Some(Self::Change),
            _ => None,
        }
    }

    fn from_tag(tag: &str) -> Option<Self> {
        Self::from_name(tag)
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

    /// Optional policy hook for FormCalc `Get`/`Post`/`Put`.  The default
    /// rejects the call explicitly: this crate never performs network I/O.
    /// A host that wants to provide bounded offline data can override this
    /// and return a string; calls and argument bytes are capped by the
    /// interpreter.
    fn formcalc_host_call(
        &mut self,
        function: &str,
        args: &[String],
    ) -> Result<String, XfaScriptError> {
        let _ = args;
        Err(XfaScriptError::Host(format!(
            "FormCalc {function} is disabled: no network access is available in the sandbox"
        )))
    }

    /// Clock reading used by FormCalc `Date()` and `Time()`.  Override for a
    /// deterministic clock; the default reads UTC on native targets and uses
    /// a fixed 1970-01-01 epoch on wasm.
    fn formcalc_clock(&mut self) -> XfaFormCalcClock {
        crate::formcalc_builtins::default_clock()
    }

    /// Local timezone offset in minutes east of UTC for FormCalc date/time
    /// builtins (`Date()`, `Time()`, `Num2Time`, `Time2Num`, and zone labels).
    /// The default is `0` (UTC).  Values outside `-840..=840` (UTC-14:00 to
    /// UTC+14:00) are rejected when a FormCalc script runs.
    fn formcalc_timezone_offset_minutes(&mut self) -> i32 {
        0
    }
}

impl<F> XfaScriptHost for F
where
    F: FnMut(&XfaScriptRequest<'_>) -> Result<String, XfaScriptError>,
{
    fn eval(&mut self, request: &XfaScriptRequest<'_>) -> Result<String, XfaScriptError> {
        (self)(request)
    }
}

impl XfaScriptHost for () {
    fn eval(&mut self, _request: &XfaScriptRequest<'_>) -> Result<String, XfaScriptError> {
        Err(XfaScriptError::Host(
            "no JavaScript host configured".to_string(),
        ))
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
    /// Runtime repeated-subform instance count changes in SOM-path order.
    pub instance_updates: Vec<XfaInstanceUpdate>,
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
pub(crate) struct NodeInfo {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) kind: String,
    pub(crate) is_field: bool,
    pub(crate) value: String,
    pub(crate) default_value: String,
}

#[derive(Clone, Debug)]
struct ScriptSpec {
    activity: XfaScriptActivity,
    target_path: String,
    target_name: String,
    target_is_field: bool,
    source: String,
    kind: ScriptKind,
    content_type: String,
}

impl XfaForm {
    /// Runs the common load lifecycle: node `initialize`, document
    /// `formReady`, then `calculate` (fixpoint-bounded).
    pub fn run_load_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_scripts_filtered(
            &[
                XfaScriptActivity::Initialize,
                XfaScriptActivity::FormReady,
                XfaScriptActivity::Calculate,
            ],
            None,
            host,
        )
    }

    /// Runs the requested XFA JavaScript/FormCalc activities in order.  A
    /// requested `Calculate` activity iterates up to
    /// [`MAX_XFA_CALCULATE_PASSES`] until the field snapshot stops changing.
    /// FormCalc scripts run in the bounded Rust interpreter; unsupported
    /// FormCalc and host failures are recorded in [`XfaScriptOutcome::skipped`]
    /// and do not abort the remaining scripts.
    pub fn run_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        activities: &[XfaScriptActivity],
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_scripts_filtered(activities, None, host)
    }

    /// Runs one explicit event activity for one field/subform target (full SOM
    /// path, unique suffix or unique leaf name).  Validation, click and hover
    /// events are never executed implicitly during render.
    pub fn run_trigger_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        activity: XfaScriptActivity,
        target_path: &str,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_scripts_filtered(&[activity], Some(target_path), host)
    }

    /// Alias for [`Self::run_trigger_scripts`].
    pub fn run_field_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        activity: XfaScriptActivity,
        target_path: &str,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_trigger_scripts(activity, target_path, host)
    }

    pub fn run_validate_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        target_path: &str,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_trigger_scripts(XfaScriptActivity::Validate, target_path, host)
    }

    pub fn run_validation_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        target_path: &str,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_validate_scripts(target_path, host)
    }

    pub fn run_click_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        target_path: &str,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_trigger_scripts(XfaScriptActivity::Click, target_path, host)
    }

    pub fn run_mouse_enter_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        target_path: &str,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_trigger_scripts(XfaScriptActivity::MouseEnter, target_path, host)
    }

    pub fn run_mouse_exit_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        target_path: &str,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_trigger_scripts(XfaScriptActivity::MouseExit, target_path, host)
    }

    pub fn run_hover_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        target_path: &str,
        entering: bool,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        let activity = if entering {
            XfaScriptActivity::MouseEnter
        } else {
            XfaScriptActivity::MouseExit
        };
        self.run_trigger_scripts(activity, target_path, host)
    }

    pub fn run_change_scripts<H: XfaScriptHost + ?Sized>(
        &self,
        target_path: &str,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        self.run_trigger_scripts(XfaScriptActivity::Change, target_path, host)
    }

    fn run_scripts_filtered<H: XfaScriptHost + ?Sized>(
        &self,
        activities: &[XfaScriptActivity],
        target_filter: Option<&str>,
        host: &mut H,
    ) -> Result<XfaScriptOutcome, XfaScriptError> {
        let (nodes, scripts, entries, repeatable_paths) = self.collect_scripts()?;
        let mut instances: BTreeMap<String, usize> = BTreeMap::new();
        for (key, count) in &self.runtime_instances {
            if let Some(canonical) =
                canonicalize_path(key, &entries, "", &repeatable_paths)
            {
                if repeatable_paths.contains(&unindexed_path(&canonical)) {
                    instances.insert(canonical, (*count).min(256));
                }
            }
        }
        let initial_instances = instances.clone();
        let defaults: BTreeMap<String, String> = nodes
            .iter()
            .map(|node| (node.path.clone(), node.default_value.clone()))
            .collect();
        let mut state: BTreeMap<String, String> = nodes
            .iter()
            .map(|node| (node.path.clone(), node.value.clone()))
            .collect();
        let mut outcome = XfaScriptOutcome::default();
        let mut updates: BTreeMap<String, String> = BTreeMap::new();
        let mut skipped_seen: BTreeSet<(String, String, String)> = BTreeSet::new();
        let mut formcalc_functions = formcalc::FunctionTable::default();
        for script in &scripts {
            if script.kind == ScriptKind::FormCalc {
                let _ = formcalc_functions.preload_source(&script.source);
            }
        }
        let filter = target_filter.map(|raw| {
            let canonical = canonicalize_path(raw, &entries, "", &repeatable_paths);
            (raw.trim().to_string(), canonical)
        });

        for activity in activities {
            if *activity == XfaScriptActivity::Calculate {
                let mut passes = 0usize;
                loop {
                    let before = state.clone();
                    let mut ran_any = false;
                    for script in scripts.iter().filter(|script| {
                        script.activity == *activity && script_matches(script, filter.as_ref())
                    }) {
                        let changed = execute_script(
                            script,
                            &nodes,
                            &defaults,
                            &entries,
                            &repeatable_paths,
                            &mut state,
                            &mut updates,
                            &mut instances,
                            &mut outcome,
                            &mut skipped_seen,
                            host,
                            &mut formcalc_functions,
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
            for script in scripts.iter().filter(|script| {
                script.activity == *activity && script_matches(script, filter.as_ref())
            }) {
                execute_script(
                    script,
                    &nodes,
                    &defaults,
                    &entries,
                    &repeatable_paths,
                    &mut state,
                    &mut updates,
                    &mut instances,
                    &mut outcome,
                    &mut skipped_seen,
                    host,
                    &mut formcalc_functions,
                )?;
            }
        }

        outcome.updates = updates
            .into_iter()
            .map(|(path, value)| XfaFieldValue { path, value })
            .collect();
        outcome.instance_updates = instances
            .into_iter()
            .filter(|(path, count)| initial_instances.get(path) != Some(count))
            .map(|(path, count)| XfaInstanceUpdate { path, count })
            .collect();
        Ok(outcome)
    }

    fn collect_scripts(
        &self,
    ) -> Result<
        (
            Vec<NodeInfo>,
            Vec<ScriptSpec>,
            Vec<PathEntry>,
            BTreeSet<String>,
        ),
        XfaScriptError,
    > {
        let template = self
            .packet("template")
            .ok_or_else(|| XfaScriptError::Malformed("no template packet".to_string()))?;
        let root =
            parse_xml(template).map_err(|error| XfaScriptError::Malformed(error.to_string()))?;
        let dataset_values = self.field_values();
        let mut nodes = Vec::new();
        let mut script_specs = Vec::new();
        let mut seen_paths = BTreeSet::new();
        let mut repeatable_paths = BTreeSet::new();
        walk_template(
            self,
            &root,
            "",
            "",
            &dataset_values,
            &mut nodes,
            &mut seen_paths,
            &mut repeatable_paths,
            &mut script_specs,
        )?;
        let entries: Vec<PathEntry> = nodes
            .iter()
            .map(|node| PathEntry::new(node.path.clone(), node.name.clone()))
            .collect();
        script_runtime::expand_repeated_instances(self, &root, &mut nodes, &mut seen_paths)?;
        script_specs = expand_repeated_scripts(script_specs, &nodes, &repeatable_paths);
        let mut leaf_counts: BTreeMap<String, usize> = BTreeMap::new();
        for node in &nodes {
            *leaf_counts.entry(node.name.clone()).or_default() += 1;
        }
        for node in &mut nodes {
            if node.is_field && !node.path.contains('[') {
                node.value = initial_field_value(
                    self,
                    &node.path,
                    &node.name,
                    &node.default_value,
                    &dataset_values,
                    &entries,
                    &repeatable_paths,
                    &leaf_counts,
                );
            }
        }
        Ok((nodes, script_specs, entries, repeatable_paths))
    }
}

fn expand_repeated_scripts(
    scripts: Vec<ScriptSpec>,
    nodes: &[NodeInfo],
    repeatable_paths: &BTreeSet<String>,
) -> Vec<ScriptSpec> {
    let mut indexed_targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for node in nodes {
        if node.path.contains('[') {
            indexed_targets
                .entry(unindexed_path(&node.path))
                .or_default()
                .push(node.path.clone());
        }
    }
    let mut out = Vec::with_capacity(scripts.len());
    for script in scripts {
        if let Some(instances) = indexed_targets.get(&script.target_path) {
            for target_path in instances {
                out.push(ScriptSpec {
                    target_path: target_path.clone(),
                    ..script.clone()
                });
            }
            continue;
        }
        let repeated = repeatable_paths.iter().any(|prefix| {
            script.target_path == *prefix || script.target_path.starts_with(&format!("{prefix}."))
        });
        if !repeated {
            out.push(script);
        }
    }
    out
}

fn script_matches(script: &ScriptSpec, filter: Option<&(String, Option<String>)>) -> bool {
    let Some((raw, canonical)) = filter else {
        return true;
    };
    if raw.is_empty() {
        return true;
    }
    if let Some(canonical) = canonical {
        if canonical.contains('[') {
            if script.target_path == *canonical {
                return true;
            }
            let prefix = format!("{canonical}.");
            if script.target_path.starts_with(&prefix) {
                return true;
            }
        } else {
            if script.target_path == *canonical {
                return true;
            }
            let prefix = format!("{canonical}.");
            if script.target_path.starts_with(&prefix) {
                return true;
            }
            let unindexed = unindexed_path(&script.target_path);
            if unindexed == *canonical || unindexed.starts_with(&prefix) {
                return true;
            }
        }
    }
    let trimmed = raw.trim_matches('.');
    script.target_path == trimmed
        || script.target_path.ends_with(&format!(".{trimmed}"))
        || script.target_name == trimmed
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
    repeatable_paths: &mut BTreeSet<String>,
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
    if node.name == "subform"
        && !own_name.is_empty()
        && !path.is_empty()
        && node_is_repeatable_subform(node)
    {
        repeatable_paths.insert(path.clone());
    }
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
            let default_value = resolve_value(node).unwrap_or_default();
            let value = if is_field {
                initial_field_value(
                    form,
                    &path,
                    own_name,
                    &default_value,
                    dataset_values,
                    &[],
                    &BTreeSet::new(),
                    &BTreeMap::new(),
                )
            } else {
                default_value.clone()
            };
            nodes.push(NodeInfo {
                name: own_name.to_string(),
                path: path.clone(),
                kind: node.name.clone(),
                is_field,
                value,
                default_value,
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
                let source = unescape(&script.all_text());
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
                let content_type = script.attr("contentType").unwrap_or("").trim().to_string();
                let lower = content_type.to_ascii_lowercase();
                let kind = if lower.contains("javascript") {
                    ScriptKind::JavaScript
                } else if lower.is_empty() || lower.contains("formcalc") {
                    ScriptKind::FormCalc
                } else {
                    ScriptKind::Unsupported
                };
                scripts.push(ScriptSpec {
                    activity,
                    target_path: path.clone(),
                    target_name: display_name.to_string(),
                    target_is_field: is_field,
                    source,
                    kind,
                    content_type,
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
            repeatable_paths,
            scripts,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn initial_field_value(
    form: &XfaForm,
    path: &str,
    name: &str,
    default_value: &str,
    dataset_values: &[XfaFieldValue],
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    leaf_counts: &BTreeMap<String, usize>,
) -> String {
    if let Some(value) = lookup_overlay(
        &form.runtime_values,
        path,
        name,
        entries,
        repeatable_paths,
        leaf_counts,
    ) {
        return value;
    }
    if let Some(value) = lookup_values(
        dataset_values,
        path,
        name,
        entries,
        repeatable_paths,
        leaf_counts,
    ) {
        return value;
    }
    default_value.to_string()
}

fn lookup_overlay(
    map: &BTreeMap<String, String>,
    path: &str,
    name: &str,
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    leaf_counts: &BTreeMap<String, usize>,
) -> Option<String> {
    if let Some(value) = map.get(path) {
        return Some(value.clone());
    }
    if leaf_counts.get(name) == Some(&1) {
        if let Some(value) = map.get(name) {
            return Some(value.clone());
        }
    }
    let mut best: Option<(&str, &str)> = None;
    for (key, value) in map {
        let Some(canonical) = canonicalize_path(key, entries, path, repeatable_paths) else {
            continue;
        };
        if unindexed_path(&canonical) != path {
            continue;
        }
        let replace = best.is_none_or(|(best_key, _)| {
            key.len() < best_key.len() || (key.len() == best_key.len() && key.as_str() < best_key)
        });
        if replace {
            best = Some((key.as_str(), value.as_str()));
        }
    }
    best.map(|(_, value)| value.to_string())
}

fn lookup_values(
    values: &[XfaFieldValue],
    path: &str,
    name: &str,
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    leaf_counts: &BTreeMap<String, usize>,
) -> Option<String> {
    if let Some(value) = values.iter().find(|value| value.path == path) {
        return Some(value.value.clone());
    }
    if leaf_counts.get(name) == Some(&1) {
        if let Some(value) = values.iter().find(|value| value.path == name) {
            return Some(value.value.clone());
        }
    }
    let mut best: Option<&XfaFieldValue> = None;
    for value in values {
        let Some(canonical) = canonicalize_path(&value.path, entries, path, repeatable_paths)
        else {
            continue;
        };
        if unindexed_path(&canonical) != path {
            continue;
        }
        let replace = best.is_none_or(|current| {
            value.path.len() < current.path.len()
                || (value.path.len() == current.path.len()
                    && value.path.as_str() < current.path.as_str())
        });
        if replace {
            best = Some(value);
        }
    }
    best.map(|value| value.value.clone())
}

fn record_skip(
    outcome: &mut XfaScriptOutcome,
    skipped_seen: &mut BTreeSet<(String, String, String)>,
    script: &ScriptSpec,
    reason: String,
) {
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
}

fn apply_reset(
    state: &mut BTreeMap<String, String>,
    defaults: &BTreeMap<String, String>,
    nodes: &[NodeInfo],
    updates: &mut BTreeMap<String, String>,
) {
    state.clear();
    state.extend(
        defaults
            .iter()
            .map(|(path, value)| (path.clone(), value.clone())),
    );
    updates.clear();
    for node in nodes {
        if node.kind == "field" || node.kind == "draw" {
            updates.insert(node.path.clone(), node.default_value.clone());
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn execute_script<H: XfaScriptHost + ?Sized>(
    script: &ScriptSpec,
    nodes: &[NodeInfo],
    defaults: &BTreeMap<String, String>,
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    state: &mut BTreeMap<String, String>,
    updates: &mut BTreeMap<String, String>,
    instances: &mut BTreeMap<String, usize>,
    outcome: &mut XfaScriptOutcome,
    skipped_seen: &mut BTreeSet<(String, String, String)>,
    host: &mut H,
    formcalc_functions: &mut formcalc::FunctionTable,
) -> Result<bool, XfaScriptError> {
    if script.kind == ScriptKind::Unsupported {
        record_skip(
            outcome,
            skipped_seen,
            script,
            format!("unsupported script contentType {:?}", script.content_type),
        );
        return Ok(false);
    }
    if script.kind == ScriptKind::FormCalc {
        let before = state.clone();
        let mut script_writes: BTreeMap<String, String> = BTreeMap::new();
        let clock = host.formcalc_clock();
        let timezone_offset_minutes = host.formcalc_timezone_offset_minutes();
        let calculated = {
            let mut host_call = |function: &str, args: &[String]| -> Result<String, String> {
                host.formcalc_host_call(function, args)
                    .map_err(|error| error.to_string())
            };
            formcalc::evaluate_with_timezone_and_functions(
                &script.source,
                entries,
                repeatable_paths,
                &script.target_path,
                state,
                &mut script_writes,
                defaults,
                clock,
                timezone_offset_minutes,
                &mut host_call,
                formcalc_functions,
            )
        };
        let calculated = match calculated {
            Ok(calculated) => calculated,
            Err(reason) => {
                *state = before;
                record_skip(outcome, skipped_seen, script, format!("FormCalc: {reason}"));
                return Ok(false);
            }
        };
        if calculated.reset_data {
            outcome.reset_data = true;
            apply_reset(state, defaults, nodes, updates);
        }
        if script.activity == XfaScriptActivity::Calculate
            && script.target_is_field
            && !script_writes.contains_key(&script.target_path)
        {
            if let Some(result) = calculated.result {
                state.insert(script.target_path.clone(), result.clone());
                script_writes.insert(script.target_path.clone(), result);
            }
        }
        for (path, value) in script_writes {
            state.insert(path.clone(), value.clone());
            updates.insert(path, value);
        }
        outcome.executed.push(XfaScriptExecution {
            activity: script.activity.as_str().to_string(),
            field_path: script.target_path.clone(),
            field_name: script.target_name.clone(),
            script_bytes: script.source.len(),
        });
        return Ok(state != &before);
    }
    let capture_result = script.activity == XfaScriptActivity::Calculate;
    let program = build_program(
        nodes,
        state,
        defaults,
        entries,
        repeatable_paths,
        instances,
        script,
        capture_result,
    )?;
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
            record_skip(
                outcome,
                skipped_seen,
                script,
                format!("host error: {error}"),
            );
            return Ok(false);
        }
    };
    let (parsed_updates, parsed_instances, reset) = match parse_host_output(&output) {
        Ok(parsed) => parsed,
        Err(error) => {
            record_skip(
                outcome,
                skipped_seen,
                script,
                format!("invalid host result: {error}"),
            );
            return Ok(false);
        }
    };
    let before = state.clone();
    if reset {
        outcome.reset_data = true;
        apply_reset(state, defaults, nodes, updates);
    }
    for (raw_path, value) in parsed_updates {
        let Some(path) =
            canonicalize_path_scoped(&raw_path, entries, &script.target_path, repeatable_paths)
        else {
            record_skip(
                outcome,
                skipped_seen,
                script,
                format!("unresolved update path {raw_path:?}"),
            );
            continue;
        };
        state.insert(path.clone(), value.clone());
        updates.insert(path, value);
    }
    for (raw_path, count) in parsed_instances {
        let Some(path) =
            canonicalize_path(&raw_path, entries, &script.target_path, repeatable_paths)
        else {
            record_skip(
                outcome,
                skipped_seen,
                script,
                format!("unresolved instance path {raw_path:?}"),
            );
            continue;
        };
        if path.ends_with(']') || !repeatable_paths.contains(&unindexed_path(&path)) {
            record_skip(
                outcome,
                skipped_seen,
                script,
                format!("instance path {raw_path:?} is not a repeatable subform"),
            );
            continue;
        }
        instances.insert(path, count.min(256));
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
    defaults: &BTreeMap<String, String>,
    entries: &[PathEntry],
    repeatable_paths: &BTreeSet<String>,
    runtime_instances: &BTreeMap<String, usize>,
    script: &ScriptSpec,
    capture_result: bool,
) -> Result<String, XfaScriptError> {
    let mut program = String::with_capacity(script.source.len() + 8192);
    program.push_str(script_runtime::JS_RUNTIME_PRELUDE);
    program.push_str(
        "var __xfa_global = (typeof globalThis !== \"undefined\") ? globalThis : this;\n",
    );
    for (path, value) in state {
        program.push_str("__xfa_state[");
        program.push_str(&js_string_literal(path));
        program.push_str("] = ");
        program.push_str(&js_string_literal(value));
        program.push_str(";\n");
    }
    for (path, value) in defaults {
        program.push_str("__xfa_defaults[");
        program.push_str(&js_string_literal(path));
        program.push_str("] = ");
        program.push_str(&js_string_literal(value));
        program.push_str(";\n");
    }
    program.push_str(&script_runtime::js_metadata(entries, repeatable_paths));

    let mut leaf_counts: BTreeMap<String, usize> = BTreeMap::new();
    for node in nodes.iter().filter(|node| !node.path.contains('[')) {
        *leaf_counts.entry(node.name.clone()).or_default() += 1;
    }
    let mut repeat_counts: BTreeMap<String, usize> = BTreeMap::new();
    for node in nodes {
        if let Ok(segments) = parse_som_path(&node.path) {
            let mut prefix = String::new();
            for segment in segments {
                let base = if prefix.is_empty() {
                    segment.name.clone()
                } else {
                    format!("{prefix}.{}", segment.name)
                };
                if let Some(index) = segment.index {
                    if repeatable_paths.contains(&unindexed_path(&base)) {
                        let entry = repeat_counts.entry(base.clone()).or_default();
                        *entry = (*entry).max(index.saturating_add(1));
                    }
                    prefix = format!("{base}[{index}]");
                } else {
                    prefix = base;
                }
            }
        }
    }
    for (path, count) in runtime_instances {
        if !path.ends_with(']') && repeatable_paths.contains(&unindexed_path(path)) {
            repeat_counts.insert(path.clone(), (*count).min(256));
        }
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
        program.push_str(";\n__xfa_attach_som(xfa.form, ");
        program.push_str(&js_string_literal(&node.path));
        program.push_str(", ");
        program.push_str(&var);
        program.push_str(");\n");
        if !node.path.contains('[')
            && leaf_counts.get(node.name.as_str()) == Some(&1)
            && !matches!(node.name.as_str(), "xfa" | "event" | "page")
        {
            program.push_str("__xfa_global[");
            program.push_str(&js_string_literal(&node.name));
            program.push_str("] = ");
            program.push_str(&var);
            program.push_str(";\n");
        }
    }
    for (path, count) in repeat_counts {
        program.push_str("__xfa_init_instances(");
        program.push_str(&js_string_literal(&path));
        program.push_str(", ");
        program.push_str(&count.to_string());
        program.push_str(");\n");
    }

    program.push_str("var __xfa_source = ");
    program.push_str(&js_string_literal(&script.source));
    program.push_str(";\nvar __xfa_target = __xfa_nodes[");
    program.push_str(&js_string_literal(&script.target_path));
    program.push_str("] || null;\n");
    program.push_str(
        "if (__xfa_target) { xfa.event.target = __xfa_target; xfa.event.fullText = __xfa_get(__xfa_target.path); xfa.event.prevText = xfa.event.fullText; }\n",
    );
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
for (var __xfa_ipath in __xfa_instance_writes) {
  if (Object.prototype.hasOwnProperty.call(__xfa_instance_writes, __xfa_ipath)) {
    __xfa_lines.push("i=" + encodeURIComponent(__xfa_ipath) + "=" + __xfa_instance_writes[__xfa_ipath]);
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

fn parse_host_output(
    output: &str,
) -> Result<(Vec<(String, String)>, Vec<(String, usize)>, bool), String> {
    let mut lines = output.lines();
    if lines.next().map(str::trim) != Some(RESULT_PREFIX) {
        return Err("missing TJSX1 result header".to_string());
    }
    let mut updates = Vec::new();
    let mut instances = Vec::new();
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
        } else if let Some(rest) = line.strip_prefix("i=") {
            let Some((raw_path, raw_count)) = rest.split_once('=') else {
                return Err("malformed instance line".to_string());
            };
            let path = percent_decode(raw_path);
            let count = raw_count
                .trim()
                .parse::<usize>()
                .map_err(|_| "malformed instance count".to_string())?;
            total += path.len();
            if path.len() > MAX_XFA_VALUE_BYTES || total > MAX_XFA_VALUE_BYTES * 4 {
                return Err("result value too large".to_string());
            }
            instances.push((path, count.min(256)));
        }
    }
    Ok((updates, instances, reset))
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
            runtime_instances: BTreeMap::new(),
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
            assert!(request.program.contains("getLocale: function"));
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
        assert_eq!(outcome.executed.len(), 6);
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.executed[1].activity, "initialize");
        assert_eq!(outcome.executed[1].field_name, "B");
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
        assert_eq!(outcome.executed.len(), 1);
        assert_eq!(outcome.executed[0].activity, "validate");
        assert!(outcome.skipped.is_empty());
        assert_eq!(outcome.value_for("B"), None);

        let mut host = |_request: &XfaScriptRequest<'_>| Ok("TJSX1\nreset=0\nu=B=9\n".to_string());
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut host)
            .unwrap();
        assert_eq!(outcome.value_for("B"), Some("9"));
    }

    const FORMCALC_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1">
            <contentArea x="0" y="0" w="400pt" h="400pt"/>
            <medium short="400pt" long="400pt"/>
          </pageArea>
        </pageSet>
        <subform name="body" x="0" y="0" w="400pt" h="400pt">
          <field name="A" x="10pt" y="10pt" w="100pt" h="20pt">
            <ui><textEdit/></ui><font typeface="Helvetica"/>
            <value><text>1</text></value>
          </field>
          <field name="B" x="10pt" y="40pt" w="100pt" h="20pt">
            <ui><textEdit/></ui><font typeface="Helvetica"/>
            <value><text>2</text></value>
          </field>
          <field name="C" x="10pt" y="70pt" w="100pt" h="20pt">
            <ui><textEdit/></ui><font typeface="Helvetica"/>
            <value><text>0</text></value>
            <calculate>
              <script contentType="application/x-formcalc">if (A.rawValue &gt; 0 and B.rawValue = 2) then this.rawValue = (A.rawValue + B.rawValue) * 2 else this.rawValue = 0 endif</script>
            </calculate>
          </field>
          <field name="D" x="10pt" y="100pt" w="100pt" h="20pt">
            <ui><textEdit/></ui><font typeface="Helvetica"/>
            <value><text>0</text></value>
            <calculate>
              <script>A.rawValue - B.rawValue</script>
            </calculate>
          </field>
          <draw name="Label" x="10pt" y="130pt" w="150pt" h="20pt">
            <font typeface="Helvetica"/>
            <value><text>old label</text></value>
          </draw>
          <field name="Trigger" x="10pt" y="160pt" w="150pt" h="20pt">
            <ui><textEdit/></ui><font typeface="Helvetica"/>
            <value><text>old</text></value>
            <event activity="click">
              <script contentType="application/x-formcalc">this.rawValue = "clicked" Label.rawValue = "label " &amp; A.rawValue</script>
            </event>
            <event activity="mouseEnter">
              <script>this.rawValue = "enter"</script>
            </event>
            <event activity="mouseExit">
              <script>this.rawValue = "exit"</script>
            </event>
            <event activity="validate">
              <script>B.rawValue = "valid"</script>
            </event>
          </field>
          <field name="Bad" x="10pt" y="190pt" w="150pt" h="20pt">
            <ui><textEdit/></ui><font typeface="Helvetica"/>
            <value><text>bad</text></value>
            <validate><script>UnsupportedFn(1, 2)</script></validate>
          </field>
          <field name="Reset" x="10pt" y="220pt" w="150pt" h="20pt">
            <ui><textEdit/></ui><font typeface="Helvetica"/>
            <value><text>reset</text></value>
            <event activity="click">
              <script>A.rawValue = "temp"
xfa.host.resetData()</script>
            </event>
          </field>
        </subform>
      </subform>
    </template>"#;

    fn formcalc_form() -> XfaForm {
        XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: FORMCALC_TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        }
    }

    fn layout_texts(form: &XfaForm) -> Vec<String> {
        let page = layout_page_with_options(
            form,
            1,
            1,
            &crate::layout::ApproxMeasure,
            false,
            true,
            false,
        )
        .unwrap();
        page.items
            .iter()
            .filter_map(|item| item.text.as_ref().map(|run| run.text.clone()))
            .collect()
    }

    #[test]
    fn formcalc_subset_runs_without_a_js_host_and_updates_layout() {
        let form = formcalc_form();
        let mut host = |_request: &XfaScriptRequest<'_>| -> Result<String, XfaScriptError> {
            panic!("FormCalc must not call the JavaScript host")
        };
        let outcome = form.run_load_scripts(&mut host).unwrap();
        assert_eq!(outcome.value_for("C"), Some("6"));
        assert_eq!(outcome.value_for("D"), Some("-1"));
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert!(outcome
            .executed
            .iter()
            .all(|run| run.activity == "calculate"));
        let scripted = form.with_updates(&outcome.updates);
        let texts = layout_texts(&scripted);
        assert!(texts.contains(&"6".to_string()), "{texts:?}");
        assert!(texts.contains(&"-1".to_string()), "{texts:?}");
    }

    #[test]
    fn formcalc_functions_are_shared_across_event_scripts() {
        let form = XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
                  <subform name="form1" layout="tb">
                    <field name="Fn" x="10pt" y="10pt" w="100pt" h="20pt">
                      <ui><textEdit/></ui><font typeface="Helvetica"/>
                      <event activity="formReady">
                        <script contentType="application/x-formcalc">func triple(x) do return x * 3 endfunc</script>
                      </event>
                    </field>
                    <field name="E" x="10pt" y="40pt" w="100pt" h="20pt">
                      <ui><textEdit/></ui><font typeface="Helvetica"/>
                      <value><text>0</text></value>
                      <calculate>
                        <script contentType="application/x-formcalc">triple(2)</script>
                      </calculate>
                    </field>
                  </subform>
                </template>"#
                    .to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let mut host = |_request: &XfaScriptRequest<'_>| -> Result<String, XfaScriptError> {
            panic!("FormCalc must not call the JavaScript host")
        };
        let outcome = form.run_load_scripts(&mut host).unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(outcome.value_for("E"), Some("6"));
        let calculate = form
            .run_trigger_scripts(XfaScriptActivity::Calculate, "E", &mut host)
            .unwrap();
        assert!(calculate.skipped.is_empty(), "{:?}", calculate.skipped);
        assert_eq!(calculate.value_for("E"), Some("6"));
    }

    #[test]
    fn explicit_trigger_activities_target_one_field_and_formcalc_writes_controls() {
        let form = formcalc_form();
        let outcome = form
            .run_click_scripts("form1.body.Trigger", &mut ())
            .unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(outcome.value_for("Trigger"), Some("clicked"));
        assert_eq!(outcome.value_for("Label"), Some("label 1"));
        let scripted = form.with_updates(&outcome.updates);
        let texts = layout_texts(&scripted);
        assert!(texts.contains(&"clicked".to_string()), "{texts:?}");
        assert!(texts.contains(&"label 1".to_string()), "{texts:?}");
        assert!(texts.contains(&"reset".to_string()), "{texts:?}");

        let enter = form.run_mouse_enter_scripts("Trigger", &mut ()).unwrap();
        assert_eq!(enter.value_for("Trigger"), Some("enter"));
        let exit = form
            .run_hover_scripts("form1.body.Trigger", false, &mut ())
            .unwrap();
        assert_eq!(exit.value_for("Trigger"), Some("exit"));

        let validate = form
            .run_validate_scripts("form1.body.Trigger", &mut ())
            .unwrap();
        assert_eq!(validate.value_for("B"), Some("valid"));
        assert_eq!(validate.value_for("Trigger"), None);

        let bad = form
            .run_validate_scripts("form1.body.Bad", &mut ())
            .unwrap();
        assert!(bad.executed.is_empty());
        assert!(bad.updates.is_empty());
        assert_eq!(bad.skipped.len(), 1);
        assert!(bad.skipped[0].reason.contains("FormCalc"));
        assert!(bad.skipped[0]
            .reason
            .contains("unsupported function UnsupportedFn"));
    }

    #[test]
    fn formcalc_reset_data_restores_template_defaults_over_runtime_values() {
        let form = formcalc_form().with_field_values([
            ("form1.body.A".to_string(), "runtime A".to_string()),
            ("form1.body.Trigger".to_string(), "runtime T".to_string()),
        ]);
        let outcome = form.run_click_scripts("Reset", &mut ()).unwrap();
        assert!(outcome.reset_data);
        assert_eq!(outcome.value_for("A"), Some("1"));
        assert_eq!(outcome.value_for("Trigger"), Some("old"));
        assert_eq!(outcome.value_for("Label"), Some("old label"));
        let reset = form.with_updates(&outcome.updates);
        let texts = layout_texts(&reset);
        assert!(texts.contains(&"1".to_string()), "{texts:?}");
        assert!(texts.contains(&"old".to_string()), "{texts:?}");
        assert!(!texts.contains(&"runtime A".to_string()), "{texts:?}");
        assert!(!texts.contains(&"runtime T".to_string()), "{texts:?}");
        assert!(!texts.contains(&"temp".to_string()), "{texts:?}");
    }

    #[test]
    fn js_trigger_executes_only_the_requested_activity_for_the_target() {
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <field name="A" x="10pt" y="10pt" w="200pt" h="20pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>old</text></value>
                <validate><script contentType="application/x-javascript">this.rawValue = "validated";</script></validate>
                <event activity="click"><script contentType="application/x-javascript">this.rawValue = "clicked";</script></event>
              </field>
              <field name="B" x="10pt" y="40pt" w="200pt" h="20pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>old B</text></value>
                <event activity="click"><script contentType="application/x-javascript">this.rawValue = "B clicked";</script></event>
              </field>
            </subform>
          </subform>
        </template>"#;
        let form = XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let seen = std::cell::RefCell::new(Vec::new());
        let mut host = |request: &XfaScriptRequest<'_>| {
            seen.borrow_mut()
                .push((request.activity, request.field_path.to_string()));
            Ok("TJSX1\nreset=0\nu=no.such.node=ignored\n".to_string())
        };
        let outcome = form
            .run_validate_scripts("form1.body.A", &mut host)
            .unwrap();
        assert_eq!(
            *seen.borrow(),
            vec![(XfaScriptActivity::Validate, "form1.body.A".to_string())]
        );
        assert!(outcome
            .skipped
            .iter()
            .any(|skip| skip.reason.contains("unresolved update path")));

        let outcome = form.run_click_scripts("form1.body.B", &mut host).unwrap();
        assert_eq!(seen.borrow().len(), 2);
        assert_eq!(
            seen.borrow()[1],
            (XfaScriptActivity::Click, "form1.body.B".to_string())
        );
        assert_eq!(outcome.value_for("B"), None);
    }

    #[test]
    fn repeated_instances_expand_and_formcalc_aggregates_across_them() {
        const AGGREGATE_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <subform name="Items" layout="tb" x="0" y="0" w="400pt">
                <occur initial="2" max="-1"/>
                <field name="V" x="10pt" y="0pt" w="100pt" h="20pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>2</text></value>
                </field>
              </subform>
              <field name="Total" x="10pt" y="60pt" w="100pt" h="20pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>0</text></value>
                <calculate>
                  <script contentType="application/x-formcalc">this.rawValue = Sum(Items[*].V)</script>
                </calculate>
              </field>
            </subform>
          </subform>
        </template>"#;
        let form = XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: AGGREGATE_TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let outcome = form.run_load_scripts(&mut ()).unwrap();
        assert_eq!(outcome.value_for("Total"), Some("4"));
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);

        const JS_TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <subform name="Items" layout="tb" x="0" y="0" w="400pt">
                <occur initial="2" max="-1"/>
                <field name="V" x="10pt" y="0pt" w="100pt" h="20pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>old</text></value>
                  <event activity="validate">
                    <script contentType="application/x-javascript">xfa.resolveNode("Items[1].V").rawValue = "second";</script>
                  </event>
                </field>
              </subform>
              <field name="Go" x="10pt" y="60pt" w="100pt" h="20pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>go</text></value>
                <event activity="click">
                  <script contentType="application/x-javascript">this.rawValue = "x";</script>
                </event>
              </field>
            </subform>
          </subform>
        </template>"#;
        let form = XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: JS_TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let mut seen = Vec::new();
        let mut host = |request: &XfaScriptRequest<'_>| {
            seen.push(request.program.to_string());
            Ok("TJSX1\nreset=0\nu=form1.body.Items[1].V=second\n".to_string())
        };
        let outcome = form
            .run_validate_scripts("form1.body.Items.V", &mut host)
            .unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(outcome.value_for("Items[1].V"), Some("second"));
        let program = &seen[0];
        assert!(program.contains("__xfa_resolve_node"), "{program}");
        assert!(program.contains("form1.body.Items[1].V"), "{program}");
        assert!(program.contains("__xfa_attach_som"), "{program}");
        assert!(program.contains("\"form1.body.Items.V\""), "{program}");
    }

    #[test]
    fn repeated_field_som_update_targets_one_instance() {
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <subform name="Items" layout="tb" x="0" y="0" w="400pt">
                <occur initial="2" max="-1"/>
                <field name="V" x="10pt" y="0pt" w="100pt" h="20pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>old</text></value>
                  <event activity="initialize">
                    <script contentType="application/x-javascript">this.rawValue = "x";</script>
                  </event>
                </field>
              </subform>
            </subform>
          </subform>
        </template>"#;
        let form = XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let mut seen = Vec::new();
        let mut host = |request: &XfaScriptRequest<'_>| {
            seen.push(request.field_path.to_string());
            let value = match request.field_path {
                "form1.body.Items[0].V" => "first",
                "form1.body.Items[1].V" => "second",
                other => panic!("unexpected repeated instance path {other}"),
            };
            Ok(format!(
                "TJSX1\nreset=0\nu={}={value}\n",
                request.field_path
            ))
        };
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut host)
            .unwrap();
        assert_eq!(
            seen,
            vec![
                "form1.body.Items[0].V".to_string(),
                "form1.body.Items[1].V".to_string(),
            ]
        );
        assert!(outcome
            .updates
            .iter()
            .any(|update| update.path == "form1.body.Items[0].V" && update.value == "first"));
        assert!(outcome
            .updates
            .iter()
            .any(|update| update.path == "form1.body.Items[1].V" && update.value == "second"));
        let scripted = form.with_updates(&outcome.updates);
        let texts = layout_texts(&scripted);
        assert!(texts.contains(&"first".to_string()), "{texts:?}");
        assert!(texts.contains(&"second".to_string()), "{texts:?}");
        assert!(!texts.contains(&"old".to_string()), "{texts:?}");
    }

    #[test]
    fn repeated_formcalc_scripts_update_each_instance_without_clobbering() {
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <subform name="Items" layout="tb" x="0" y="0" w="400pt">
                <occur initial="2" max="-1"/>
                <field name="V" x="10pt" y="0pt" w="100pt" h="20pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>old V</text></value>
                  <event activity="change">
                    <script contentType="application/x-formcalc">this.rawValue = "changed"</script>
                  </event>
                </field>
                <field name="Label" x="10pt" y="20pt" w="100pt" h="20pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>old label</text></value>
                  <calculate>
                    <script contentType="application/x-formcalc">this.rawValue = Concat("label-", V.rawValue)</script>
                  </calculate>
                </field>
              </subform>
            </subform>
          </subform>
        </template>"#;
        const DATASETS: &str = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/">
          <xfa:data><form1><body>
            <Items><V>one</V></Items>
            <Items><V>two</V></Items>
          </body></form1></xfa:data>
        </xfa:datasets>"#;
        let form = XfaForm {
            packets: vec![
                XfaPacket {
                    name: "template".to_string(),
                    data: TEMPLATE.to_string(),
                },
                XfaPacket {
                    name: "datasets".to_string(),
                    data: DATASETS.to_string(),
                },
            ],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let outcome = form.run_load_scripts(&mut ()).unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert!(outcome.updates.iter().any(
            |update| update.path == "form1.body.Items[0].Label" && update.value == "label-one"
        ));
        assert!(outcome.updates.iter().any(
            |update| update.path == "form1.body.Items[1].Label" && update.value == "label-two"
        ));
        assert!(!outcome
            .updates
            .iter()
            .any(|update| update.path == "form1.body.Items.Label"));
        let bound_texts = |form: &XfaForm| -> Vec<String> {
            let page = layout_page_with_options(
                form,
                1,
                1,
                &crate::layout::ApproxMeasure,
                true,
                true,
                false,
            )
            .unwrap();
            page.items
                .iter()
                .filter_map(|item| item.text.as_ref().map(|run| run.text.clone()))
                .collect()
        };
        let scripted = form.with_updates(&outcome.updates);
        let texts = bound_texts(&scripted);
        for expected in ["one", "two", "label-one", "label-two"] {
            assert!(
                texts.contains(&expected.to_string()),
                "missing {expected}: {texts:?}"
            );
        }
        assert!(!texts.contains(&"old label".to_string()), "{texts:?}");

        let changed = form
            .run_change_scripts("form1.body.Items[1].V", &mut ())
            .unwrap();
        assert!(changed.skipped.is_empty(), "{:?}", changed.skipped);
        assert_eq!(changed.value_for("form1.body.Items[1].V"), Some("changed"));
        assert!(changed
            .updates
            .iter()
            .all(|update| update.path != "form1.body.Items[0].V"));
        let scripted = form.with_updates(&changed.updates);
        let texts = bound_texts(&scripted);
        assert!(texts.contains(&"one".to_string()), "{texts:?}");
        assert!(texts.contains(&"changed".to_string()), "{texts:?}");
        assert!(!texts.contains(&"two".to_string()), "{texts:?}");
    }

    #[test]
    fn instance_manager_updates_repeat_count_and_layout() {
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <subform name="Items" layout="tb" x="0" y="0" w="400pt">
                <occur max="-1"/>
                <field name="V" x="10pt" y="0pt" w="100pt" h="20pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>x</text></value>
                </field>
              </subform>
              <field name="Go" x="10pt" y="60pt" w="100pt" h="20pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>go</text></value>
                <event activity="click">
                  <script contentType="application/x-javascript">this.instanceManager.addInstance(2);</script>
                </event>
              </field>
            </subform>
          </subform>
        </template>"#;
        let form = XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let mut seen = Vec::new();
        let mut host = |request: &XfaScriptRequest<'_>| {
            seen.push(request.program.to_string());
            Ok("TJSX1\nreset=0\ni=form1.body.Items=3\n".to_string())
        };
        let outcome = form.run_click_scripts("Go", &mut host).unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(
            outcome.instance_updates,
            vec![XfaInstanceUpdate {
                path: "form1.body.Items".to_string(),
                count: 3,
            }]
        );
        let program = &seen[0];
        assert!(program.contains("instanceManager"), "{program}");
        assert!(program.contains("__xfa_init_instances(\"form1.body.Items\", 1)"));
        let repeated_form = form.with_instance_updates(&outcome.instance_updates);
        let texts = layout_texts(&repeated_form);
        assert_eq!(texts.iter().filter(|text| *text == "x").count(), 3);
        assert_eq!(repeated_form.runtime_instances().get("form1.body.Items"), Some(&3));
        let next = repeated_form.run_click_scripts("Go", &mut |_: &XfaScriptRequest<'_>| {
            Ok("TJSX1\nreset=0\ni=form1.body.Items=1\n".to_string())
        }).unwrap();
        assert_eq!(
            next.instance_updates,
            vec![XfaInstanceUpdate {
                path: "form1.body.Items".to_string(),
                count: 1,
            }]
        );
        let shrunk = repeated_form.with_instance_updates(&next.instance_updates);
        assert_eq!(layout_texts(&shrunk).iter().filter(|text| *text == "x").count(), 1);
    }

    #[test]
    fn nested_instance_manager_updates_only_its_outer_instance() {
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <subform name="Outer" layout="tb" x="0" y="0" w="400pt">
                <occur initial="1" max="-1"/>
                <field name="V" x="10pt" y="0pt" w="100pt" h="20pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>outer</text></value>
                </field>
                <subform name="Inner" layout="tb" x="10pt" y="20pt" w="300pt">
                  <occur initial="1" max="-1"/>
                  <field name="W" x="0pt" y="0pt" w="100pt" h="20pt">
                    <ui><textEdit/></ui><font typeface="Helvetica"/>
                    <value><text>inner</text></value>
                  </field>
                  <event activity="click">
                    <script contentType="application/x-javascript">this.instanceManager.addInstance(1);</script>
                  </event>
                </subform>
              </subform>
            </subform>
          </subform>
        </template>"#;
        let form = XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let mut seen = Vec::new();
        let mut host = |request: &XfaScriptRequest<'_>| {
            seen.push(request.program.to_string());
            Ok("TJSX1\nreset=0\ni=form1.body.Outer[0].Inner=2\n".to_string())
        };
        let outcome = form
            .run_click_scripts("form1.body.Outer[0].Inner[0]", &mut host)
            .unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(
            outcome.instance_updates,
            vec![XfaInstanceUpdate {
                path: "form1.body.Outer[0].Inner".to_string(),
                count: 2,
            }]
        );
        assert!(seen[0].contains("\"form1.body.Outer[0].Inner\", 1"));
        let scripted = form.with_instance_updates(&outcome.instance_updates);
        let texts = layout_texts(&scripted);
        assert_eq!(texts.iter().filter(|text| *text == "inner").count(), 2);
        assert_eq!(texts.iter().filter(|text| *text == "outer").count(), 1);
    }

    #[test]
    fn invalid_instance_updates_are_skipped() {
        let form = form();
        let mut host = |_request: &XfaScriptRequest<'_>| {
            Ok("TJSX1\nreset=0\ni=form1.body.A=2\ni=form1.body.Items[0]=2\ni=nope=2\n"
                .to_string())
        };
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut host)
            .unwrap();
        assert!(outcome.instance_updates.is_empty());
        assert!(outcome
            .skipped
            .iter()
            .any(|skip| skip.reason.contains("not a repeatable subform")));
    }

    #[test]
    fn formcalc_clock_and_network_follow_the_script_host_policy() {
        struct PolicyHost {
            clock: XfaFormCalcClock,
            timezone_offset_minutes: i32,
            calls: Vec<(String, Vec<String>)>,
        }
        impl XfaScriptHost for PolicyHost {
            fn eval(&mut self, _request: &XfaScriptRequest<'_>) -> Result<String, XfaScriptError> {
                Err(XfaScriptError::Host("unexpected JS eval".to_string()))
            }
            fn formcalc_host_call(
                &mut self,
                function: &str,
                args: &[String],
            ) -> Result<String, XfaScriptError> {
                self.calls.push((function.to_string(), args.to_vec()));
                Ok(format!("{function}:{}", args.join(",")))
            }
            fn formcalc_clock(&mut self) -> XfaFormCalcClock {
                self.clock
            }
            fn formcalc_timezone_offset_minutes(&mut self) -> i32 {
                self.timezone_offset_minutes
            }
        }
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <field name="A" x="10pt" y="10pt" w="200pt" h="20pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>old A</text></value>
                <event activity="initialize">
                  <script contentType="application/x-formcalc">this.rawValue = Concat(Date(), ":", Time(), ":", Get("http://example.invalid/x"))</script>
                </event>
              </field>
              <field name="B" x="10pt" y="40pt" w="200pt" h="20pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>old B</text></value>
                <event activity="initialize">
                  <script contentType="application/x-formcalc">this.rawValue = Date()</script>
                </event>
              </field>
            </subform>
          </subform>
        </template>"#;
        let form = XfaForm {
            packets: vec![XfaPacket {
                name: "template".to_string(),
                data: TEMPLATE.to_string(),
            }],
            named_images: BTreeMap::new(),
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        };
        let mut host = PolicyHost {
            clock: XfaFormCalcClock {
                date_serial: 35139,
                time_millis: 3_600_001,
            },
            timezone_offset_minutes: 0,
            calls: Vec::new(),
        };
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut host)
            .unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(
            outcome.value_for("A"),
            Some("35139:3600001:Get:http://example.invalid/x")
        );
        assert_eq!(outcome.value_for("B"), Some("35139"));
        assert_eq!(
            host.calls,
            vec![(
                "Get".to_string(),
                vec!["http://example.invalid/x".to_string()]
            )]
        );

        let mut zoned = PolicyHost {
            clock: XfaFormCalcClock {
                date_serial: 35139,
                time_millis: 23 * 3_600_000 + 30 * 60_000,
            },
            timezone_offset_minutes: 90,
            calls: Vec::new(),
        };
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut zoned)
            .unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(
            outcome.value_for("A"),
            Some("35140:3600000:Get:http://example.invalid/x")
        );
        assert_eq!(outcome.value_for("B"), Some("35140"));

        let mut malformed = PolicyHost {
            clock: XfaFormCalcClock {
                date_serial: 35139,
                time_millis: 0,
            },
            timezone_offset_minutes: 1441,
            calls: Vec::new(),
        };
        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut malformed)
            .unwrap();
        assert!(outcome.updates.is_empty());
        assert_eq!(outcome.skipped.len(), 2);
        assert!(outcome
            .skipped
            .iter()
            .all(|skip| skip.reason.contains("timezone offset")));

        let outcome = form
            .run_scripts(&[XfaScriptActivity::Initialize], &mut ())
            .unwrap();
        assert!(outcome
            .skipped
            .iter()
            .any(|skip| skip.reason.contains("no network access")));
        assert!(outcome
            .updates
            .iter()
            .any(|update| update.path == "form1.body.B"
                && update.value.parse::<i64>().is_ok_and(|value| value >= 1)));
    }
}
