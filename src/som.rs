//! XFA SOM path parsing and resolution shared by script execution and layout.
//!
//! A template path is the dot-separated chain of named nodes (`form1.body.A`).
//! Runtime values may arrive with repeated-instance indices (`Items[1].A` or
//! `Items.A[1]`), as a full/suffix path, or as a bare unique leaf name.  This
//! module maps all of those forms to one canonical indexed template path and
//! rejects ambiguous paths instead of letting a leaf name overwrite unrelated
//! same-named fields.

use std::collections::BTreeSet;

/// Maximum segments accepted in one SOM path / reference.
pub(crate) const MAX_SOM_SEGMENTS: usize = 64;
/// Maximum repeated-instance index accepted.
pub(crate) const MAX_SOM_INDEX: usize = 1_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathSegment {
    pub name: String,
    pub index: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathEntry {
    /// Canonical template path without indices (`form1.body.A`).
    pub path: String,
    pub parent_path: String,
    pub name: String,
}

impl PathEntry {
    pub(crate) fn new(path: String, name: String) -> Self {
        let parent_path = path
            .rsplit_once('.')
            .map(|(parent, _)| parent.to_string())
            .unwrap_or_default();
        Self {
            path,
            parent_path,
            name,
        }
    }
}

/// Parses one SOM path into named segments with optional `[n]` indices.
pub(crate) fn parse_som_path(raw: &str) -> Result<Vec<PathSegment>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty SOM path".to_string());
    }
    let mut segments = Vec::new();
    for part in raw.split('.') {
        if part.is_empty() {
            return Err(format!("malformed SOM path {raw:?}"));
        }
        let (name, index) = match part.find('[') {
            Some(open) => {
                if !part.ends_with(']') {
                    return Err(format!("malformed SOM index in {raw:?}"));
                }
                let inner = &part[open + 1..part.len() - 1];
                if inner.trim().is_empty() {
                    return Err(format!("empty SOM index in {raw:?}"));
                }
                let index: usize = inner
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid SOM index in {raw:?}"))?;
                if index > MAX_SOM_INDEX {
                    return Err(format!("SOM index exceeds {MAX_SOM_INDEX} in {raw:?}"));
                }
                let name = &part[..open];
                if name.is_empty() {
                    return Err(format!("empty SOM segment name in {raw:?}"));
                }
                (name, Some(index))
            }
            None => (part, None),
        };
        if name.contains(']') || name.chars().any(char::is_whitespace) {
            return Err(format!("malformed SOM segment in {raw:?}"));
        }
        segments.push(PathSegment {
            name: name.to_string(),
            index,
        });
        if segments.len() > MAX_SOM_SEGMENTS {
            return Err(format!(
                "SOM path has more than {MAX_SOM_SEGMENTS} segments"
            ));
        }
    }
    Ok(segments)
}

/// Formats parsed segments back to a canonical SOM path.
pub(crate) fn format_som_path(segments: &[PathSegment]) -> String {
    let mut out = String::new();
    for (position, segment) in segments.iter().enumerate() {
        if position > 0 {
            out.push('.');
        }
        out.push_str(&segment.name);
        if let Some(index) = segment.index {
            out.push('[');
            out.push_str(&index.to_string());
            out.push(']');
        }
    }
    out
}

fn template_names(path: &str) -> Vec<&str> {
    path.split('.')
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn target_parent(target_path: &str) -> String {
    target_path
        .rsplit_once('.')
        .map(|(parent, _)| parent.to_string())
        .unwrap_or_default()
}

fn strip_properties(segments: &mut Vec<PathSegment>) {
    while segments.len() > 1 {
        let last = segments.last().map(|segment| segment.name.as_str());
        if matches!(
            last,
            Some("rawValue" | "formattedValue" | "value" | "isNull")
        ) {
            segments.pop();
        } else {
            break;
        }
    }
}

/// Resolves one reference or update path against the template entries.
///
/// Accepts `xfa.form.` prefixes, `this`/`parent`/`$` chains relative to
/// `target_path`, full or suffix template paths, and a bare name when it is
/// unique among the target's siblings (or among the whole template).  Any
/// index on a non-repeated node is moved to its nearest repeated ancestor
/// (`Items.A[1]` -> `Items[1].A`).
pub(crate) fn canonicalize_path(
    raw: &str,
    entries: &[PathEntry],
    target_path: &str,
    repeatable_paths: &BTreeSet<String>,
) -> Option<String> {
    let mut segments = parse_som_path(raw).ok()?;
    strip_properties(&mut segments);
    if segments.is_empty() {
        return None;
    }
    if segments.len() >= 2 && segments[0].name == "xfa" && segments[1].name == "form" {
        segments.drain(..2);
        if segments.is_empty() {
            return None;
        }
    }

    let first = segments[0].name.as_str();
    let target = strip_indices_path(target_path);
    if matches!(first, "this" | "$" | "parent" | "$parent") {
        let mut base: Vec<PathSegment> = template_names(&target)
            .into_iter()
            .map(|name| PathSegment {
                name: name.to_string(),
                index: None,
            })
            .collect();
        if matches!(first, "parent" | "$parent") {
            base.pop();
            segments.remove(0);
        } else {
            segments.remove(0);
            while !segments.is_empty() && matches!(segments[0].name.as_str(), "parent" | "$parent")
            {
                base.pop();
                segments.remove(0);
            }
        }
        if segments.is_empty() {
            return (!base.is_empty()).then(|| format_som_path(&base));
        }
        base.extend(segments);
        return finalize_segments(base, entries, Some(&target), repeatable_paths);
    }

    finalize_segments(segments, entries, Some(&target), repeatable_paths)
}

/// Like [`canonicalize_path`], but a relative or sibling reference inside an
/// indexed repeated instance inherits that instance's indices when the caller
/// did not write an explicit `[n]`.  With `target_path =
/// "form1.Items[1].V"`, `parent.W` resolves to `form1.Items[1].W` instead of
/// the unindexed template path.
pub(crate) fn canonicalize_path_scoped(
    raw: &str,
    entries: &[PathEntry],
    target_path: &str,
    repeatable_paths: &BTreeSet<String>,
) -> Option<String> {
    let canonical = canonicalize_path(raw, entries, target_path, repeatable_paths)?;
    if target_path.is_empty() || repeatable_paths.is_empty() {
        return Some(canonical);
    }
    let target = parse_som_path(target_path).ok()?;
    let inherited = repeatable_indices(&target, repeatable_paths);
    if inherited.is_empty() {
        return Some(canonical);
    }
    let mut segments = parse_som_path(&canonical).ok()?;
    let mut prefix = String::new();
    for segment in &mut segments {
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(&segment.name);
        if segment.index.is_none() {
            if let Some(index) = inherited.get(&prefix) {
                segment.index = Some(*index);
            }
        }
    }
    Some(format_som_path(&segments))
}

fn repeatable_indices(
    segments: &[PathSegment],
    repeatable_paths: &BTreeSet<String>,
) -> std::collections::BTreeMap<String, usize> {
    let mut out = std::collections::BTreeMap::new();
    let mut prefix = String::new();
    for segment in segments {
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(&segment.name);
        if let (true, Some(index)) = (repeatable_paths.contains(&prefix), segment.index) {
            out.insert(prefix.clone(), index);
        }
    }
    out
}

fn strip_indices_path(path: &str) -> String {
    parse_som_path(path)
        .map(|segments| {
            segments
                .into_iter()
                .map(|segment| segment.name)
                .collect::<Vec<_>>()
                .join(".")
        })
        .unwrap_or_else(|_| path.to_string())
}

fn finalize_segments(
    segments: Vec<PathSegment>,
    entries: &[PathEntry],
    target_path: Option<&str>,
    repeatable_paths: &BTreeSet<String>,
) -> Option<String> {
    if segments.is_empty() {
        return None;
    }
    let names: Vec<&str> = segments
        .iter()
        .map(|segment| segment.name.as_str())
        .collect();
    let matched = if names.len() == 1 {
        let name = names[0];
        let mut candidate: Option<&PathEntry> = None;
        if let Some(target_path) = target_path.filter(|path| !path.is_empty()) {
            let parent = target_parent(target_path);
            let siblings: Vec<&PathEntry> = entries
                .iter()
                .filter(|entry| entry.parent_path == parent && entry.name == name)
                .collect();
            if siblings.len() == 1 {
                candidate = Some(siblings[0]);
            } else if siblings.is_empty() {
                let children: Vec<&PathEntry> = entries
                    .iter()
                    .filter(|entry| entry.parent_path == target_path && entry.name == name)
                    .collect();
                if children.len() == 1 {
                    candidate = Some(children[0]);
                }
            }
        }
        if candidate.is_none() {
            let global: Vec<&PathEntry> =
                entries.iter().filter(|entry| entry.name == name).collect();
            let distinct: BTreeSet<&str> = global.iter().map(|entry| entry.path.as_str()).collect();
            if distinct.len() == 1 {
                candidate = global.first().copied();
            }
        }
        candidate?
    } else {
        let full = names.join(".");
        if let Some(entry) = entries.iter().find(|entry| entry.path == full) {
            entry
        } else {
            let suffix_matches: Vec<&PathEntry> = entries
                .iter()
                .filter(|entry| {
                    let template = template_names(&entry.path);
                    template.len() >= names.len()
                        && template[template.len() - names.len()..] == names[..]
                })
                .collect();
            let distinct: BTreeSet<&str> = suffix_matches
                .iter()
                .map(|entry| entry.path.as_str())
                .collect();
            if distinct.len() != 1 {
                return None;
            }
            suffix_matches.first().copied()?
        }
    };
    Some(apply_indices(
        matched.path.as_str(),
        &segments,
        repeatable_paths,
    ))
}

fn apply_indices(
    template_path: &str,
    segments: &[PathSegment],
    repeatable_paths: &BTreeSet<String>,
) -> String {
    let template = template_names(template_path);
    let mut indices: Vec<Option<usize>> = vec![None; template.len()];
    let offset = template.len().saturating_sub(segments.len());
    for (position, segment) in segments.iter().enumerate() {
        let Some(index) = segment.index else {
            continue;
        };
        let mut target = (offset + position).min(template.len().saturating_sub(1));
        let prefix = template[..=target].join(".");
        if !repeatable_paths.contains(&prefix) {
            let mut found = None;
            for earlier in (0..target).rev() {
                if repeatable_paths.contains(&template[..=earlier].join(".")) {
                    found = Some(earlier);
                    break;
                }
            }
            if let Some(earlier) = found {
                target = earlier;
            }
        }
        indices[target] = Some(index);
    }
    let mut out = String::new();
    for (position, name) in template.iter().enumerate() {
        if position > 0 {
            out.push('.');
        }
        out.push_str(name);
        if let Some(index) = indices[position] {
            out.push('[');
            out.push_str(&index.to_string());
            out.push(']');
        }
    }
    out
}

/// Returns the unindexed template path of a canonical indexed path.
pub(crate) fn unindexed_path(path: &str) -> String {
    strip_indices_path(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<PathEntry> {
        vec![
            PathEntry::new("form1".to_string(), "form1".to_string()),
            PathEntry::new("form1.body".to_string(), "body".to_string()),
            PathEntry::new("form1.body.A".to_string(), "A".to_string()),
            PathEntry::new("form1.body.Items".to_string(), "Items".to_string()),
            PathEntry::new("form1.body.Items.A".to_string(), "A".to_string()),
            PathEntry::new("form1.body.other".to_string(), "other".to_string()),
            PathEntry::new("form1.other".to_string(), "other".to_string()),
            PathEntry::new("form1.other.A".to_string(), "A".to_string()),
        ]
    }

    #[test]
    fn indexed_paths_map_to_the_repeat_container() {
        let entries = entries();
        let repeats = BTreeSet::from(["form1.body.Items".to_string()]);
        assert_eq!(
            canonicalize_path("Items[1].A", &entries, "form1.body.A", &repeats).as_deref(),
            Some("form1.body.Items[1].A")
        );
        assert_eq!(
            canonicalize_path("Items.A[1]", &entries, "form1.body.A", &repeats).as_deref(),
            Some("form1.body.Items[1].A")
        );
        assert_eq!(
            canonicalize_path("form1.body.Items[0].A", &entries, "", &repeats).as_deref(),
            Some("form1.body.Items[0].A")
        );
    }

    #[test]
    fn sibling_and_parent_refs_resolve_against_the_target() {
        let entries = entries();
        let repeats = BTreeSet::new();
        assert_eq!(
            canonicalize_path("A.rawValue", &entries, "form1.body.A", &repeats).as_deref(),
            Some("form1.body.A")
        );
        assert_eq!(
            canonicalize_path("this.parent.other", &entries, "form1.body.A", &repeats).as_deref(),
            Some("form1.body.other")
        );
        assert_eq!(
            canonicalize_path(
                "this.parent.parent.other",
                &entries,
                "form1.body.A",
                &repeats
            )
            .as_deref(),
            Some("form1.other")
        );
        assert_eq!(
            canonicalize_path("parent.A", &entries, "form1.body.A", &repeats).as_deref(),
            Some("form1.body.A")
        );
    }

    #[test]
    fn ambiguous_leaf_names_are_rejected() {
        let entries = entries();
        let repeats = BTreeSet::new();
        assert_eq!(
            canonicalize_path("A", &entries, "form1.body.A", &repeats).as_deref(),
            Some("form1.body.A")
        );
        assert_eq!(
            canonicalize_path("A", &entries, "form1.other.A", &repeats).as_deref(),
            Some("form1.other.A")
        );
        assert_eq!(
            canonicalize_path("form1.other.A", &entries, "", &repeats).as_deref(),
            Some("form1.other.A")
        );
    }

    #[test]
    fn scoped_paths_inherit_the_target_instance_index() {
        let entries = entries();
        let repeats = BTreeSet::from(["form1.body.Items".to_string()]);
        assert_eq!(
            canonicalize_path_scoped("this.parent.A", &entries, "form1.body.Items[1].A", &repeats)
                .as_deref(),
            Some("form1.body.Items[1].A")
        );
        assert_eq!(
            canonicalize_path_scoped("parent.A", &entries, "form1.body.Items[1].A", &repeats)
                .as_deref(),
            Some("form1.body.Items[1].A")
        );
        assert_eq!(
            canonicalize_path_scoped("Items[2].A", &entries, "form1.body.Items[1].A", &repeats)
                .as_deref(),
            Some("form1.body.Items[2].A")
        );
        assert_eq!(
            canonicalize_path_scoped("this", &entries, "form1.body.Items[1].A", &repeats)
                .as_deref(),
            Some("form1.body.Items[1].A")
        );
        assert_eq!(
            canonicalize_path_scoped(
                "form1.body.other",
                &entries,
                "form1.body.Items[1].A",
                &repeats
            )
            .as_deref(),
            Some("form1.body.other")
        );
    }
}
