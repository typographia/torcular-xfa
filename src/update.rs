//! Script/UI value write-back into the `/XFA` packets.
//!
//! A script outcome is a list of SOM-path values (`XfaFieldValue`).  Saving
//! them persists the values in the document itself: existing `datasets`
//! leaves are rewritten (including repeated siblings addressed with `[n]`),
//! and matching template field/draw `<value>` defaults are updated so a
//! renderer that does not bind datasets still sees the script-derived value.

use std::collections::{BTreeMap, BTreeSet};

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use quick_xml::XmlVersion;

use crate::{
    catalog_acroform_id, decode_stream, encode_packet_stream, escape_xml_text, locate_packet,
    locate_packet_named, packet_stream, rewrite_dataset_values_som, split_xdp_ranges,
    store_packet_stream, DatasetEdit, DatasetRewrite, DatasetSkip, FieldUpdateWrite, PacketSlot,
    XfaError, XfaFieldValue,
};

fn local_name(event: &BytesStart<'_>) -> String {
    event.local_name().into_inner().to_string()
}

fn raw_name(event: &BytesStart<'_>) -> String {
    event.name().as_ref().to_string()
}

fn attr(event: &BytesStart<'_>, wanted: &str) -> Option<String> {
    event
        .attributes()
        .flatten()
        .find(|attribute| attribute.key.local_name().into_inner() == wanted)
        .and_then(|attribute| {
            attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .ok()
                .map(|value| value.into_owned())
        })
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}.{name}")
    }
}

#[derive(Default)]
struct TemplateFrame {
    path: String,
    /// Update value when this node is a field/draw/exclGroup target.
    target: Option<String>,
    had_value: bool,
    is_value: bool,
    value_open_end: usize,
    value_written: bool,
    /// Content start when this frame is a value child being captured.
    capture_target: Option<String>,
    content_start: usize,
}

#[derive(Default)]
struct TemplateRewrite {
    xml: String,
    applied: Vec<XfaFieldValue>,
    skipped: Vec<DatasetSkip>,
}

fn rewrite_template_values(xml: &str, updates: &[XfaFieldValue]) -> TemplateRewrite {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for update in updates {
        if !update.path.contains('[') && !update.path.trim().is_empty() {
            map.entry(update.path.trim().to_string())
                .or_insert_with(|| update.value.clone());
        }
    }
    if map.is_empty() {
        return TemplateRewrite {
            xml: xml.to_string(),
            ..TemplateRewrite::default()
        };
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<TemplateFrame> = Vec::new();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut applied: BTreeMap<String, String> = BTreeMap::new();
    let mut skipped: Vec<DatasetSkip> = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let element = local_name(&event);
                let open_end = reader.buffer_position() as usize;
                let parent_is_target = stack.last().is_some_and(|frame| {
                    frame.target.is_some() && !frame.is_value && !frame.had_value
                });
                if parent_is_target && element == "value" {
                    let target = stack
                        .last()
                        .and_then(|frame| frame.target.clone())
                        .unwrap_or_default();
                    if let Some(parent) = stack.last_mut() {
                        parent.had_value = true;
                    }
                    stack.push(TemplateFrame {
                        path: stack
                            .last()
                            .map(|frame| frame.path.clone())
                            .unwrap_or_default(),
                        target: Some(target),
                        had_value: false,
                        is_value: true,
                        value_open_end: open_end,
                        value_written: false,
                        capture_target: None,
                        content_start: open_end,
                    });
                    continue;
                }
                let parent_is_value = stack
                    .last()
                    .is_some_and(|frame| frame.is_value && !frame.value_written);
                if parent_is_value
                    && matches!(
                        element.as_str(),
                        "text"
                            | "date"
                            | "time"
                            | "dateTime"
                            | "integer"
                            | "float"
                            | "decimal"
                            | "boolean"
                            | "exData"
                            | "exCode"
                    )
                {
                    let target = stack
                        .last()
                        .and_then(|frame| frame.target.clone())
                        .unwrap_or_default();
                    if let Some(parent) = stack.last_mut() {
                        parent.value_written = true;
                    }
                    stack.push(TemplateFrame {
                        path: stack
                            .last()
                            .map(|frame| frame.path.clone())
                            .unwrap_or_default(),
                        target: None,
                        had_value: false,
                        is_value: false,
                        value_open_end: open_end,
                        value_written: false,
                        capture_target: Some(target),
                        content_start: open_end,
                    });
                    continue;
                }
                let parent_path = stack.last().map(|frame| frame.path.as_str()).unwrap_or("");
                let named =
                    if matches!(element.as_str(), "field" | "draw" | "subform" | "exclGroup") {
                        attr(&event, "name")
                            .map(|value| value.trim().to_string())
                            .filter(|value| !value.is_empty())
                    } else {
                        None
                    };
                let path = match named {
                    Some(name) => join_path(parent_path, &name),
                    None => parent_path.to_string(),
                };
                let target = if matches!(element.as_str(), "field" | "draw" | "exclGroup") {
                    map.get(&path).cloned()
                } else {
                    None
                };
                stack.push(TemplateFrame {
                    path,
                    target,
                    had_value: false,
                    is_value: false,
                    value_open_end: 0,
                    value_written: false,
                    capture_target: None,
                    content_start: 0,
                });
            }
            Ok(Event::Empty(event)) => {
                let element = local_name(&event);
                let end = reader.buffer_position() as usize;
                let tag_start = xml[..end].rfind('<').unwrap_or(end);
                let tag = &xml[tag_start..end];
                let raw = raw_name(&event);
                let parent_is_target = stack.last().is_some_and(|frame| {
                    frame.target.is_some() && !frame.is_value && !frame.had_value
                });
                if parent_is_target && element == "value" {
                    let value = stack
                        .last()
                        .and_then(|frame| frame.target.clone())
                        .unwrap_or_default();
                    let old = stack
                        .last()
                        .map(|frame| frame.path.clone())
                        .unwrap_or_default();
                    if let Some(parent) = stack.last_mut() {
                        parent.had_value = true;
                    }
                    let open = tag.strip_suffix("/>").unwrap_or(tag).trim_end();
                    replacements.push((
                        tag_start,
                        end,
                        format!("{open}><text>{}</text></{raw}>", escape_xml_text(&value)),
                    ));
                    applied.entry(old).or_insert_with(String::new);
                    continue;
                }
                let parent_is_value = stack
                    .last()
                    .is_some_and(|frame| frame.is_value && !frame.value_written);
                if parent_is_value
                    && matches!(
                        element.as_str(),
                        "text"
                            | "date"
                            | "time"
                            | "dateTime"
                            | "integer"
                            | "float"
                            | "decimal"
                            | "boolean"
                            | "exData"
                            | "exCode"
                    )
                {
                    let target = stack
                        .last()
                        .and_then(|frame| frame.target.clone())
                        .unwrap_or_default();
                    if let Some(parent) = stack.last_mut() {
                        parent.value_written = true;
                    }
                    if let Some(parent) = stack.last() {
                        let old_path = parent.path.clone();
                        replacements.push((
                            tag_start,
                            end,
                            format!("<{raw}>{}</{raw}>", escape_xml_text(&target)),
                        ));
                        applied.entry(old_path).or_insert_with(String::new);
                    }
                    continue;
                }
                if matches!(element.as_str(), "field" | "draw" | "exclGroup") {
                    let parent_path = stack.last().map(|frame| frame.path.as_str()).unwrap_or("");
                    if let Some(name) = attr(&event, "name")
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                    {
                        let path = join_path(parent_path, &name);
                        if let Some(value) = map.get(&path) {
                            let open = tag.strip_suffix("/>").unwrap_or(tag).trim_end();
                            replacements.push((
                                tag_start,
                                end,
                                format!(
                                    "{open}><value><text>{}</text></value></{raw}>",
                                    escape_xml_text(value)
                                ),
                            ));
                            applied.entry(path).or_insert_with(String::new);
                        }
                    }
                }
            }
            Ok(Event::End(_)) => {
                let Some(frame) = stack.pop() else {
                    break;
                };
                let end = reader.buffer_position() as usize;
                let close_start = xml[..end].rfind('<').unwrap_or(end);
                if let Some(value) = frame.capture_target {
                    let old = xml[frame.content_start.min(close_start)..close_start]
                        .trim()
                        .to_string();
                    replacements.push((
                        frame.content_start.min(close_start),
                        close_start,
                        escape_xml_text(&value),
                    ));
                    applied
                        .entry(frame.path)
                        .and_modify(|existing| {
                            if existing.is_empty() {
                                *existing = old.clone();
                            }
                        })
                        .or_insert(old);
                    continue;
                }
                if frame.is_value {
                    if !frame.value_written {
                        let old = xml[frame.value_open_end.min(close_start)..close_start]
                            .trim()
                            .to_string();
                        // Strip mixed markup conservatively: the template
                        // default is replaced by one text value.
                        if old.contains('<') && !old.is_empty() {
                            skipped.push(DatasetSkip {
                                path: frame.path,
                                reason: "mixed content".to_string(),
                            });
                        } else {
                            let value = frame.target.unwrap_or_default();
                            replacements.push((
                                frame.value_open_end.min(close_start),
                                close_start,
                                format!("<text>{}</text>", escape_xml_text(&value)),
                            ));
                            applied
                                .entry(frame.path)
                                .and_modify(|existing| {
                                    if existing.is_empty() {
                                        *existing = old.clone();
                                    }
                                })
                                .or_insert(old);
                        }
                    }
                    continue;
                }
                if let Some(value) = frame.target.as_deref() {
                    if !frame.had_value {
                        replacements.push((
                            close_start,
                            close_start,
                            format!("<value><text>{}</text></value>", escape_xml_text(value)),
                        ));
                        applied.entry(frame.path).or_insert_with(String::new);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                skipped.push(DatasetSkip {
                    path: "<template>".to_string(),
                    reason: format!("xml parse error: {error}"),
                });
                break;
            }
            _ => {}
        }
    }
    let mut out = xml.to_string();
    replacements.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (start, end, text) in replacements {
        if start <= end && end <= out.len() {
            out.replace_range(start..end, &text);
        }
    }
    let applied = applied
        .into_iter()
        .map(|(path, value)| {
            let old = value;
            XfaFieldValue { path, value: old }
        })
        .collect();
    TemplateRewrite {
        xml: out,
        applied,
        skipped,
    }
}

enum XfdfFrame {
    Field {
        full_path: String,
        had_value: bool,
    },
    Value {
        target_path: Option<String>,
        content_start: usize,
    },
    Other,
}

fn rewrite_xfdf_values(xml: &str, updates: &[XfaFieldValue]) -> TemplateRewrite {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for update in updates {
        let key = update.path.trim().to_string();
        if !key.is_empty() {
            map.entry(key).or_insert_with(|| update.value.clone());
        }
    }
    if map.is_empty() {
        return TemplateRewrite {
            xml: xml.to_string(),
            ..TemplateRewrite::default()
        };
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<XfdfFrame> = Vec::new();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut applied: BTreeMap<String, String> = BTreeMap::new();
    let mut skipped = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let element = local_name(&event);
                let open_end = reader.buffer_position() as usize;
                if element == "field" {
                    let name = attr(&event, "name").unwrap_or_default();
                    let parent_path = stack
                        .iter()
                        .rev()
                        .find_map(|frame| match frame {
                            XfdfFrame::Field { full_path, .. } => Some(full_path.as_str()),
                            _ => None,
                        })
                        .unwrap_or("");
                    let full_path = if parent_path.is_empty() {
                        name.trim().to_string()
                    } else if name.trim().is_empty() {
                        parent_path.to_string()
                    } else {
                        format!("{parent_path}.{}", name.trim())
                    };
                    for frame in stack.iter_mut().rev() {
                        if let XfdfFrame::Field { had_value, .. } = frame {
                            *had_value = true;
                            break;
                        }
                    }
                    stack.push(XfdfFrame::Field {
                        full_path,
                        had_value: false,
                    });
                } else if element == "value" {
                    let field_path = stack
                        .iter()
                        .rev()
                        .find_map(|frame| match frame {
                            XfdfFrame::Field { full_path, .. } => Some(full_path.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    for frame in stack.iter_mut().rev() {
                        if let XfdfFrame::Field { had_value, .. } = frame {
                            *had_value = true;
                            break;
                        }
                    }
                    let target = map.get(&field_path).cloned();
                    let target_path = target.as_ref().map(|_| field_path);
                    stack.push(XfdfFrame::Value {
                        target_path,
                        content_start: open_end,
                    });
                } else {
                    stack.push(XfdfFrame::Other);
                }
            }
            Ok(Event::Empty(event)) => {
                let element = local_name(&event);
                let end = reader.buffer_position() as usize;
                let tag_start = xml[..end].rfind('<').unwrap_or(end);
                let tag = &xml[tag_start..end];
                let raw = raw_name(&event);
                if element == "value" {
                    let field_path = stack
                        .iter()
                        .rev()
                        .find_map(|frame| match frame {
                            XfdfFrame::Field { full_path, .. } => Some(full_path.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    if let Some(value) = map.get(&field_path) {
                        let open = tag.strip_suffix("/>").unwrap_or(tag).trim_end();
                        replacements.push((
                            tag_start,
                            end,
                            format!("{open}>{}</{raw}>", escape_xml_text(value)),
                        ));
                        applied.entry(field_path).or_insert_with(String::new);
                    }
                } else if element == "field" {
                    let name = attr(&event, "name").unwrap_or_default();
                    let parent_path = stack
                        .iter()
                        .rev()
                        .find_map(|frame| match frame {
                            XfdfFrame::Field { full_path, .. } => Some(full_path.as_str()),
                            _ => None,
                        })
                        .unwrap_or("");
                    let full_path = if parent_path.is_empty() {
                        name.trim().to_string()
                    } else if name.trim().is_empty() {
                        parent_path.to_string()
                    } else {
                        format!("{parent_path}.{}", name.trim())
                    };
                    if let Some(value) = map.get(&full_path) {
                        let open = tag.strip_suffix("/>").unwrap_or(tag).trim_end();
                        replacements.push((
                            tag_start,
                            end,
                            format!("{open}><value>{}</value></{raw}>", escape_xml_text(value)),
                        ));
                        applied.entry(full_path).or_insert_with(String::new);
                    }
                }
            }
            Ok(Event::End(_)) => {
                let end = reader.buffer_position() as usize;
                let close_start = xml[..end].rfind('<').unwrap_or(end);
                match stack.pop() {
                    Some(XfdfFrame::Value {
                        target_path: Some(path),
                        content_start,
                    }) => {
                        let old = xml[content_start.min(close_start)..close_start]
                            .trim()
                            .to_string();
                        if old.contains('<') {
                            skipped.push(DatasetSkip {
                                path: path,
                                reason: "mixed content".to_string(),
                            });
                        } else {
                            let value = map.get(&path).cloned().unwrap_or_default();
                            replacements.push((
                                content_start.min(close_start),
                                close_start,
                                escape_xml_text(&value),
                            ));
                            applied
                                .entry(path)
                                .and_modify(|existing| {
                                    if existing.is_empty() {
                                        *existing = old.clone();
                                    }
                                })
                                .or_insert(old);
                        }
                    }
                    Some(XfdfFrame::Field {
                        full_path,
                        had_value: false,
                    }) => {
                        if let Some(value) = map.get(&full_path) {
                            replacements.push((
                                close_start,
                                close_start,
                                format!("<value>{}</value>", escape_xml_text(value)),
                            ));
                            applied.entry(full_path).or_insert_with(String::new);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                skipped.push(DatasetSkip {
                    path: "<xfdf>".to_string(),
                    reason: format!("xml parse error: {error}"),
                });
                break;
            }
            _ => {}
        }
    }
    let mut out = xml.to_string();
    replacements.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (start, end, text) in replacements {
        if start <= end && end <= out.len() {
            out.replace_range(start..end, &text);
        }
    }
    TemplateRewrite {
        xml: out,
        applied: applied
            .into_iter()
            .map(|(path, value)| XfaFieldValue { path, value })
            .collect(),
        skipped,
    }
}

fn encode_and_store(
    document: &mut torcular_syntax::Document,
    slot: &PacketSlot,
    acroform_id: torcular_syntax::ObjectId,
    stream: &torcular_syntax::Stream,
    xml: &str,
    packet: &str,
) -> Result<(), String> {
    let encoded = encode_packet_stream(stream, xml)?;
    store_packet_stream(document, slot, acroform_id, encoded)
        .map_err(|error| format!("{packet} packet: {error}"))
}

/// Applies script/UI field updates to the document's `/XFA` packets.
///
/// Existing dataset leaves are updated first (including repeated siblings
/// named `[n]`); matching template field/draw `<value>` defaults are then
/// updated for unindexed paths so a non-dataset render also sees the value.
/// Returns `Ok(None)` when the document has no `/XFA` entry.
pub fn write_field_updates(
    document: &mut torcular_syntax::Document,
    updates: &[XfaFieldValue],
) -> Result<Option<FieldUpdateWrite>, XfaError> {
    if updates.is_empty() {
        return Ok(None);
    }
    let max_value = crate::script::MAX_XFA_VALUE_BYTES;
    let max_paths = crate::script::MAX_XFA_FIELDS;
    let mut input_skips = Vec::new();
    let mut bounded = Vec::new();
    for (index, update) in updates.iter().enumerate() {
        if update.value.len() > max_value {
            input_skips.push(DatasetSkip {
                path: update.path.clone(),
                reason: format!("value exceeds {max_value} bytes"),
            });
            continue;
        }
        if index >= max_paths {
            input_skips.push(DatasetSkip {
                path: update.path.clone(),
                reason: format!("more than {max_paths} updates"),
            });
            continue;
        }
        bounded.push(update.clone());
    }
    let updates = bounded.as_slice();
    if updates.is_empty() {
        return Ok(Some(FieldUpdateWrite {
            skipped: input_skips,
            ..FieldUpdateWrite::default()
        }));
    }
    let Some(acroform_id) = catalog_acroform_id(document) else {
        return Ok(None);
    };
    let has_xfa = document
        .get_dictionary(acroform_id)
        .map(|dict| dict.has(b"XFA"))
        .unwrap_or(false);
    if !has_xfa {
        return Ok(None);
    }
    let mut report = FieldUpdateWrite::default();
    let mut dataset_skips: Vec<DatasetSkip> = Vec::new();
    let mut dataset_unmatched: Vec<String> = Vec::new();
    let mut template_skips: Vec<DatasetSkip> = Vec::new();

    let edits: Vec<DatasetEdit> = updates
        .iter()
        .map(|update| DatasetEdit {
            path: update.path.clone(),
            value: update.value.clone(),
        })
        .collect();

    if let Some(slot) = locate_packet(document, acroform_id)? {
        let (is_xdp, rewrite, stream) = {
            let stream = packet_stream(document, &slot, acroform_id)?;
            let xml = decode_stream(stream, "datasets")?;
            let is_xdp = matches!(slot, PacketSlot::XdpObject(_) | PacketSlot::XdpDirect);
            if !is_xdp && xml.contains("<xfdf") {
                let xfdf = rewrite_xfdf_values(&xml, updates);
                let mut unmatched: Vec<String> = Vec::new();
                for update in updates {
                    if !xfdf.applied.iter().any(|value| value.path == update.path)
                        && !xfdf.skipped.iter().any(|skip| skip.path == update.path)
                    {
                        unmatched.push(update.path.clone());
                    }
                }
                let rewrite = DatasetRewrite {
                    xml: xfdf.xml,
                    applied: xfdf.applied,
                    unmatched,
                    skipped: xfdf.skipped,
                };
                (false, rewrite, stream.clone())
            } else if is_xdp {
                if let Some((_, start, end)) = split_xdp_ranges(&xml)
                    .into_iter()
                    .find(|(name, _, _)| name.eq_ignore_ascii_case("datasets"))
                {
                    let packet = rewrite_dataset_values_som(&xml[start..end], &edits);
                    let mut out = String::with_capacity(xml.len() + packet.xml.len());
                    out.push_str(&xml[..start]);
                    out.push_str(&packet.xml);
                    out.push_str(&xml[end..]);
                    let rewrite = DatasetRewrite { xml: out, ..packet };
                    (true, rewrite, stream.clone())
                } else {
                    let mut rewrite = DatasetRewrite::default();
                    rewrite
                        .unmatched
                        .extend(updates.iter().map(|u| u.path.clone()));
                    (true, rewrite, stream.clone())
                }
            } else {
                let rewrite = rewrite_dataset_values_som(&xml, &edits);
                (false, rewrite, stream.clone())
            }
        };
        dataset_skips.extend(rewrite.skipped.clone());
        dataset_unmatched = rewrite.unmatched.clone();
        if !rewrite.applied.is_empty() {
            match encode_and_store(
                document,
                &slot,
                acroform_id,
                &stream,
                &rewrite.xml,
                "datasets",
            ) {
                Ok(()) => report.datasets = rewrite.applied,
                Err(reason) => {
                    for applied in &rewrite.applied {
                        dataset_skips.push(DatasetSkip {
                            path: applied.path.clone(),
                            reason: reason.clone(),
                        });
                    }
                    let _ = is_xdp;
                }
            }
        }
    } else {
        dataset_unmatched.extend(updates.iter().map(|update| update.path.clone()));
    }

    if let Some(slot) = locate_packet_named(document, acroform_id, &["template"])? {
        let (rewrite, stream) = {
            let stream = packet_stream(document, &slot, acroform_id)?;
            let xml = decode_stream(stream, "template")?;
            let is_xdp = matches!(slot, PacketSlot::XdpObject(_) | PacketSlot::XdpDirect);
            let rewrite = if is_xdp {
                match split_xdp_ranges(&xml)
                    .into_iter()
                    .find(|(name, _, _)| name.eq_ignore_ascii_case("template"))
                {
                    Some((_, start, end)) => {
                        let packet = rewrite_template_values(&xml[start..end], updates);
                        let mut out = String::with_capacity(xml.len() + packet.xml.len());
                        out.push_str(&xml[..start]);
                        out.push_str(&packet.xml);
                        out.push_str(&xml[end..]);
                        TemplateRewrite {
                            xml: out,
                            applied: packet.applied,
                            skipped: packet.skipped,
                        }
                    }
                    None => TemplateRewrite {
                        xml: xml.clone(),
                        ..TemplateRewrite::default()
                    },
                }
            } else {
                rewrite_template_values(&xml, updates)
            };
            (rewrite, stream.clone())
        };
        template_skips.extend(rewrite.skipped);
        if !rewrite.applied.is_empty() {
            match encode_and_store(
                document,
                &slot,
                acroform_id,
                &stream,
                &rewrite.xml,
                "template",
            ) {
                Ok(()) => report.template = rewrite.applied,
                Err(reason) => {
                    for applied in &rewrite.applied {
                        template_skips.push(DatasetSkip {
                            path: applied.path.clone(),
                            reason: reason.clone(),
                        });
                    }
                }
            }
        }
    }

    let dataset_paths: BTreeSet<&str> = report
        .datasets
        .iter()
        .map(|value| value.path.as_str())
        .collect();
    let template_paths: BTreeSet<&str> = report
        .template
        .iter()
        .map(|value| value.path.as_str())
        .collect();
    let skip_paths: BTreeSet<&str> = dataset_skips
        .iter()
        .chain(template_skips.iter())
        .map(|skip| skip.path.as_str())
        .collect();
    let mut seen = BTreeSet::new();
    for update in updates {
        if !seen.insert(update.path.as_str()) {
            continue;
        }
        if dataset_paths.contains(update.path.as_str())
            || template_paths.contains(update.path.as_str())
        {
            let old = report
                .datasets
                .iter()
                .find(|value| value.path == update.path)
                .or_else(|| {
                    report
                        .template
                        .iter()
                        .find(|value| value.path == update.path)
                })
                .map(|value| value.value.clone())
                .unwrap_or_default();
            report.applied.push(XfaFieldValue {
                path: update.path.clone(),
                value: old,
            });
        } else if !skip_paths.contains(update.path.as_str()) {
            report.unmatched.push(update.path.clone());
        }
    }
    report.skipped = input_skips;
    report.skipped.extend(dataset_skips);
    report.skipped.extend(template_skips);
    let _ = dataset_unmatched;
    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rewrite_dataset_values, DatasetEdit, XfaForm};
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    fn packet_stream(data: &str) -> Object {
        Object::Stream(Stream::new(dictionary! {}, data.as_bytes().to_vec()))
    }

    fn document_with(template: &str, datasets: Option<&str>) -> Document {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let mut xfa = vec![
            Object::string_literal(b"template".to_vec()),
            packet_stream(template),
        ];
        if let Some(datasets) = datasets {
            xfa.push(Object::string_literal(b"datasets".to_vec()));
            xfa.push(packet_stream(datasets));
        }
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(xfa),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        document
    }

    const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <subform name="body">
          <field name="A"><value><text>old A</text></value></field>
          <field name="B"><value><text/></value></field>
          <field name="C"/>
          <subform name="Items" layout="tb">
            <occur initial="2" max="-1"/>
            <field name="V"><value><text>old V</text></value></field>
          </subform>
        </subform>
      </subform>
    </template>"#;

    const DATASETS: &str = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/">
      <xfa:data><form1>
        <A>dataset old</A>
        <Items><V>one</V></Items>
        <Items><V>two</V></Items>
      </form1></xfa:data>
    </xfa:datasets>"#;

    #[test]
    fn field_updates_rewrite_template_defaults_without_datasets() {
        let mut document = document_with(TEMPLATE, None);
        let report = write_field_updates(
            &mut document,
            &[
                XfaFieldValue {
                    path: "form1.body.A".to_string(),
                    value: "new A".to_string(),
                },
                XfaFieldValue {
                    path: "form1.body.B".to_string(),
                    value: "new B".to_string(),
                },
                XfaFieldValue {
                    path: "form1.body.C".to_string(),
                    value: "new C".to_string(),
                },
                XfaFieldValue {
                    path: "form1.body.Missing".to_string(),
                    value: "ignored".to_string(),
                },
            ],
        )
        .unwrap()
        .expect("xfa document");
        assert_eq!(report.template.len(), 3);
        assert_eq!(report.datasets.len(), 0);
        assert_eq!(report.unmatched, vec!["form1.body.Missing".to_string()]);
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        let template = form.packet("template").unwrap();
        assert!(
            template.contains("<value><text>new A</text></value>"),
            "{template}"
        );
        assert!(template.contains("<text>new B</text>"), "{template}");
        assert!(
            template.contains("<field name=\"C\"><value><text>new C</text></value></field>"),
            "{template}"
        );
        assert!(!template.contains("old A"), "{template}");
    }

    #[test]
    fn field_updates_rewrite_datasets_including_repeated_instances() {
        let mut document = document_with(TEMPLATE, Some(DATASETS));
        let report = write_field_updates(
            &mut document,
            &[
                XfaFieldValue {
                    path: "form1.body.A".to_string(),
                    value: "new A".to_string(),
                },
                XfaFieldValue {
                    path: "form1.body.Items[1].V".to_string(),
                    value: "second".to_string(),
                },
            ],
        )
        .unwrap()
        .expect("xfa document");
        assert_eq!(report.applied.len(), 2);
        assert_eq!(report.datasets.len(), 2);
        assert_eq!(report.template.len(), 1);
        assert_eq!(report.template[0].path, "form1.body.A");
        assert!(report.unmatched.is_empty(), "{:?}", report.unmatched);
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        let datasets = form.packet("datasets").unwrap();
        assert!(datasets.contains("<A>new A</A>"), "{datasets}");
        assert!(datasets.contains("<V>one</V>"), "{datasets}");
        assert!(datasets.contains("<V>second</V>"), "{datasets}");
        assert!(!datasets.contains("<V>two</V>"), "{datasets}");
        let template = form.packet("template").unwrap();
        assert!(
            template.contains("<value><text>new A</text></value>"),
            "{template}"
        );
        assert!(
            template.contains("<value><text>old V</text></value>"),
            "{template}"
        );
    }

    #[test]
    fn rewrite_dataset_values_addresses_one_repeated_sibling() {
        let xml = "<xfa:datasets><xfa:data><form1><Items><V>one</V></Items><Items><V>two</V></Items></form1></xfa:data></xfa:datasets>";
        let out = rewrite_dataset_values(
            xml,
            &[DatasetEdit {
                path: "form1.Items[1].V".to_string(),
                value: "TWO".to_string(),
            }],
        );
        assert_eq!(out.applied.len(), 1);
        assert_eq!(out.applied[0].value, "two");
        assert!(out.xml.contains("<V>one</V>"));
        assert!(out.xml.contains("<V>TWO</V>"));
        assert!(!out.xml.contains("<V>two</V>"));
    }

    #[test]
    fn field_updates_rewrite_a_single_xdp_stream() {
        let xdp = concat!(
            "<xdp:xdp xmlns:xdp=\"http://ns.adobe.com/xdp/\">",
            "<template xmlns=\"http://www.xfa.org/schema/xfa-template/3.3/\"><subform name=\"form1\"><field name=\"A\"><value><text>old</text></value></field></subform></template>",
            "<datasets xmlns=\"http://www.xfa.org/schema/xfa-data/1.0/\"><xfa:data xmlns:xfa=\"http://www.xfa.org/schema/xfa-data/1.0/\"><form1><A>data old</A></form1></xfa:data></datasets>",
            "</xdp:xdp>"
        );
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let xdp_id = document.add_object(Stream::new(dictionary! {}, xdp.as_bytes().to_vec()));
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Reference(xdp_id),
        });
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "AcroForm" => Object::Reference(acroform_id),
        });
        document.trailer.set("Root", catalog_id);
        let report = write_field_updates(
            &mut document,
            &[XfaFieldValue {
                path: "form1.A".to_string(),
                value: "new".to_string(),
            }],
        )
        .unwrap()
        .expect("xfa document");
        assert_eq!(report.datasets.len(), 1);
        assert_eq!(report.template.len(), 1);
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert!(form
            .packet("template")
            .unwrap()
            .contains("<text>new</text>"));
        assert!(form.packet("datasets").unwrap().contains("<A>new</A>"));
    }

    #[test]
    fn field_updates_rewrite_an_xfdf_data_packet() {
        let template = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/"><subform name="form1"><field name="A"><value><text>old</text></value></field></subform></template>"#;
        let xfdf = r#"<xfdf xmlns="http://ns.adobe.com/xfdf/"><fields><field name="form1"><field name="A"><value>data old</value></field><field name="Empty"/></field></fields></xfdf>"#;
        let mut document = document_with(template, None);
        // Replace the datasets packet with the XFDF `data` alias.
        let catalog = document.catalog().unwrap();
        let acroform_id = match catalog.get(b"AcroForm").unwrap() {
            Object::Reference(id) => *id,
            _ => unreachable!(),
        };
        let xfdf_stream = packet_stream(xfdf);
        document.get_dictionary_mut(acroform_id).unwrap().set(
            "XFA",
            Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                packet_stream(template),
                Object::string_literal(b"data".to_vec()),
                xfdf_stream,
            ]),
        );
        let report = write_field_updates(
            &mut document,
            &[
                XfaFieldValue {
                    path: "form1.A".to_string(),
                    value: "new A".to_string(),
                },
                XfaFieldValue {
                    path: "form1.Empty".to_string(),
                    value: "new Empty".to_string(),
                },
            ],
        )
        .unwrap()
        .expect("xfa document");
        assert_eq!(report.datasets.len(), 2);
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        let data = form.packet("data").unwrap();
        assert!(data.contains("<value>new A</value>"), "{data}");
        assert!(
            data.contains("<field name=\"Empty\"><value>new Empty</value></field>"),
            "{data}"
        );
    }

    #[test]
    fn field_updates_return_none_without_xfa() {
        let mut document = Document::new();
        assert!(write_field_updates(
            &mut document,
            &[XfaFieldValue {
                path: "form1.A".to_string(),
                value: "x".to_string(),
            }],
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn repeated_instance_script_updates_write_back_each_sibling_and_render() {
        const TEMPLATE: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet><pageArea name="Page1"><contentArea x="0" y="0" w="400pt" h="400pt"/><medium short="400pt" long="400pt"/></pageArea></pageSet>
            <subform name="body" x="0" y="0" w="400pt" h="400pt">
              <subform name="Items" layout="tb" x="0" y="0" w="400pt">
                <occur initial="2" max="-1"/>
                <field name="V" x="10pt" y="0pt" w="100pt" h="20pt">
                  <ui><textEdit/></ui><font typeface="Helvetica"/>
                  <value><text>old V</text></value>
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
            <Items><V>one</V><Label>old label</Label></Items>
            <Items><V>two</V><Label>old label</Label></Items>
          </body></form1></xfa:data>
        </xfa:datasets>"#;
        let mut document = document_with(TEMPLATE, Some(DATASETS));
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        let outcome = form.run_load_scripts(&mut ()).unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        let report = write_field_updates(&mut document, &outcome.updates)
            .unwrap()
            .expect("xfa document");
        assert_eq!(report.datasets.len(), 2);
        assert!(report.unmatched.is_empty(), "{:?}", report.unmatched);
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        let datasets = form.packet("datasets").unwrap();
        assert!(datasets.contains("<V>one</V>"), "{datasets}");
        assert!(datasets.contains("<V>two</V>"), "{datasets}");
        assert!(datasets.contains("<Label>label-one</Label>"), "{datasets}");
        assert!(datasets.contains("<Label>label-two</Label>"), "{datasets}");
        assert!(!datasets.contains("<Label>old label</Label>"), "{datasets}");
        let page = crate::layout::layout_page_with_options(
            &form,
            1,
            1,
            &crate::layout::ApproxMeasure,
            true,
            true,
            false,
        )
        .unwrap();
        let texts: Vec<String> = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref().map(|run| run.text.clone()))
            .collect();
        for expected in ["one", "two", "label-one", "label-two"] {
            assert!(
                texts.contains(&expected.to_string()),
                "missing {expected}: {texts:?}"
            );
        }
        assert!(!texts.contains(&"old label".to_string()), "{texts:?}");
    }
}
