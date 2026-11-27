//! XFA static-packet reading (R7).
//!
//! This crate is the read-only first slice of XFA support: it finds the
//! `/XFA` entry in the AcroForm, decodes either representation (an array of
//! name/stream pairs or a single XDP stream), splits a single XDP stream into
//! its top-level packets, and exposes static data values.
//!
//! The `layout` module turns the `template` packet into page-space boxes and
//! single-line text runs for the absolute-positioned subset the checked-in
//! corpus uses: page areas, fields, draws, captions, margins, borders and
//! values.  It does not execute FormCalc/JavaScript, format locale values,
//! generate barcodes or lay out tables; those cases are reported as warnings.
//! Painting the result into `LayoutPage`/`DisplayList` is still a separate
//! step, so rendering keeps using the AcroForm widget appearances for now.
//! A document that carries only XFA and no widget appearances reports no page
//! marks, and that is a recorded scope boundary rather than a silent failure.
//!
//! Scope (2026-11-08, extended 2026-11-27): packet container, packet lookup,
//! XDP splitting, `datasets`/XFDF value extraction, `dynamicRender`
//! classification, and absolute-position template layout.

use std::fmt;

pub mod layout;

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use torcular_syntax::{Dictionary, Document, Object, Stream};

/// Maximum decoded size of one XFA packet (bytes).
pub const MAX_PACKET_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of packets kept from one document.
pub const MAX_PACKETS: usize = 64;
/// Maximum accumulated packet bytes kept from one document.
pub const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// Top-level XDP packet names (XFA 3.3 §4.2 plus the `data` alias seen in
/// Acrobat-produced files).
const PACKET_NAMES: &[&str] = &[
    "preamble",
    "config",
    "template",
    "datasets",
    "data",
    "localeSet",
    "connectionSet",
    "xdc",
    "xfdf",
    "postamble",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XfaError {
    /// The `/XFA` entry exists but has an unexpected shape.
    Malformed(String),
    /// One packet exceeded [`MAX_PACKET_BYTES`].
    PacketTooLarge { name: String, limit: usize },
    /// The document declares more than [`MAX_PACKETS`] packets.
    TooManyPackets { limit: usize },
    /// Accumulated packet data exceeded [`MAX_TOTAL_BYTES`].
    TooMuchData { limit: usize },
}

impl fmt::Display for XfaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(message) => write!(formatter, "malformed XFA data: {message}"),
            Self::PacketTooLarge { name, limit } => {
                write!(formatter, "XFA packet {name:?} exceeds {limit} bytes")
            }
            Self::TooManyPackets { limit } => {
                write!(formatter, "XFA document has more than {limit} packets")
            }
            Self::TooMuchData { limit } => {
                write!(formatter, "XFA packets exceed {limit} bytes in total")
            }
        }
    }
}

impl std::error::Error for XfaError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XfaPacket {
    /// Packet name (`template`, `datasets`, `config`, …).
    pub name: String,
    /// Packet XML, including its wrapper element.
    pub data: String,
}

/// Static one-value entry from the `datasets` or XFDF packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XfaFieldValue {
    /// Dot-separated element path (`form1.address.city`) for XFA datasets, or
    /// the nested `name` attributes for XFDF.
    pub path: String,
    pub value: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XfaKind {
    /// `dynamicRender` is `forbidden` or absent.
    Static,
    /// `dynamicRender` is `required`.
    Dynamic,
    /// The config packet is missing or has no `dynamicRender`.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XfaForm {
    packets: Vec<XfaPacket>,
}

impl XfaForm {
    /// Reads the AcroForm `/XFA` entry.
    ///
    /// `Ok(None)` means the document has no AcroForm or no `/XFA`; a present
    /// but malformed `/XFA` is an error so callers can report it instead of
    /// silently rendering an empty page.
    pub fn from_document(document: &Document) -> Result<Option<Self>, XfaError> {
        let Ok(catalog) = document.catalog() else {
            return Ok(None);
        };
        let Ok(acroform) = catalog.get_deref(b"AcroForm", document) else {
            return Ok(None);
        };
        let Object::Dictionary(acroform) = acroform else {
            return Ok(None);
        };
        let Ok(xfa) = acroform.get_deref(b"XFA", document) else {
            return Ok(None);
        };
        let packets = match xfa {
            Object::Stream(stream) => {
                let data = decode_stream(stream, "xdp")?;
                let split = split_xdp(&data);
                if split.is_empty() {
                    vec![XfaPacket {
                        name: "xdp".to_string(),
                        data,
                    }]
                } else {
                    split
                }
            }
            Object::Array(items) => packet_pairs(document, items)?,
            other => {
                return Err(XfaError::Malformed(format!(
                    "/XFA has unexpected type {}",
                    object_type(other)
                )))
            }
        };
        Ok(Some(Self { packets }))
    }

    pub fn packet_names(&self) -> impl Iterator<Item = &str> {
        self.packets.iter().map(|packet| packet.name.as_str())
    }

    pub fn packets(&self) -> &[XfaPacket] {
        &self.packets
    }

    pub fn packet(&self, name: &str) -> Option<&str> {
        self.packets
            .iter()
            .find(|packet| packet.name.eq_ignore_ascii_case(name))
            .map(|packet| packet.data.as_str())
    }

    /// Static field values from the `datasets` packet, falling back to the
    /// `data` packet when it carries XFDF.
    pub fn field_values(&self) -> Vec<XfaFieldValue> {
        let Some(xml) = self
            .packet("datasets")
            .or_else(|| self.packet("data"))
            .or_else(|| {
                self.packets
                    .iter()
                    .find(|packet| packet.data.contains("<xfa:data"))
                    .map(|packet| packet.data.as_str())
            })
        else {
            return Vec::new();
        };
        if xml.contains("<xfdf") {
            xfdf_values(xml)
        } else {
            dataset_values(xml)
        }
    }

    /// `dynamicRender` classification from the config packet.
    pub fn kind(&self) -> XfaKind {
        let Some(config) = self.packet("config") else {
            return XfaKind::Unknown;
        };
        match xml_element_text(config, "dynamicRender").as_deref() {
            Some("required") => XfaKind::Dynamic,
            Some("forbidden") => XfaKind::Static,
            _ => XfaKind::Unknown,
        }
    }

    /// True when the form asks a dynamic XFA processor for layout.  Torcular
    /// only reads static packets, so callers should surface this as a scope
    /// limitation rather than pretending the static fallback is complete.
    pub fn is_dynamic(&self) -> bool {
        self.kind() == XfaKind::Dynamic
    }
}

/// Which form model owns the document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormModel {
    /// The AcroForm widget tree is the model (XFA, if present, is data-only
    /// or a foreground overlay).
    AcroForm,
    /// XFA is the model: the catalog sets `/NeedsRendering` and `/Fields`
    /// holds no non-signature field.
    Xfa,
}

/// Chooses the form model for a document
/// (pdfium `CPDF_InteractiveForm::NeedConstructAP`/`CountFields`; pdf.js
/// `annotation.js:213` and `pdf_editor.js:2049`).
///
/// XFA owns the form only when the catalog says the document needs rendering
/// and the AcroForm has no field that a widget tree would have to render.
/// Signature-only `/Fields` does not keep the widget model alive.
pub fn form_model(document: &Document) -> FormModel {
    let Ok(catalog) = document.catalog() else {
        return FormModel::AcroForm;
    };
    let acroform = match catalog.get_deref(b"AcroForm", document) {
        Ok(Object::Dictionary(dict)) => dict,
        Ok(Object::Reference(id)) => match document.get_dictionary(*id) {
            Ok(dict) => dict,
            Err(_) => return FormModel::AcroForm,
        },
        _ => return FormModel::AcroForm,
    };
    if acroform.get_deref(b"XFA", document).is_err() {
        return FormModel::AcroForm;
    }
    let needs_rendering = catalog
        .get(b"NeedsRendering")
        .map(|object| match object {
            Object::Boolean(value) => *value,
            Object::Name(name) => name == b"true",
            _ => false,
        })
        .unwrap_or(false);
    if !needs_rendering {
        return FormModel::AcroForm;
    }
    let fields = acroform
        .get_deref(b"Fields", document)
        .ok()
        .and_then(|object| object.as_array().ok())
        .map(|fields| fields.as_slice())
        .unwrap_or(&[]);
    if has_non_signature_field(document, fields, None, 0) {
        FormModel::AcroForm
    } else {
        FormModel::Xfa
    }
}

fn field_type_of(dict: &Dictionary, inherited: Option<&[u8]>) -> Option<Vec<u8>> {
    dict.get(b"FT")
        .ok()
        .and_then(|object| object.as_name().ok())
        .map(|name| name.to_vec())
        .or_else(|| inherited.map(|name| name.to_vec()))
}

fn has_non_signature_field(
    document: &Document,
    fields: &[Object],
    inherited: Option<&[u8]>,
    depth: usize,
) -> bool {
    if depth > 32 {
        return true;
    }
    for field in fields {
        let dict = match field {
            Object::Reference(id) => match document.get_dictionary(*id) {
                Ok(dict) => dict,
                Err(_) => continue,
            },
            Object::Dictionary(dict) => dict,
            _ => continue,
        };
        let field_type = field_type_of(dict, inherited);
        if let Some(field_type) = field_type.as_deref() {
            if field_type != b"Sig" {
                return true;
            }
        } else if dict.has(b"T") && dict.get(b"Kids").is_err() {
            // A nameless terminal node is not a signature field.
            return true;
        }
        if let Ok(kids) = dict.get_deref(b"Kids", document).and_then(Object::as_array) {
            if has_non_signature_field(document, kids, field_type.as_deref(), depth + 1) {
                return true;
            }
        }
    }
    false
}

fn packet_pairs(document: &Document, items: &[Object]) -> Result<Vec<XfaPacket>, XfaError> {
    if !items.len().is_multiple_of(2) {
        return Err(XfaError::Malformed(format!(
            "/XFA array has an odd number of entries ({})",
            items.len()
        )));
    }
    let count = items.len() / 2;
    if count > MAX_PACKETS {
        return Err(XfaError::TooManyPackets { limit: MAX_PACKETS });
    }
    let mut packets = Vec::with_capacity(count);
    let mut total = 0usize;
    for pair in items.as_chunks::<2>().0 {
        let name = resolve(document, &pair[0])
            .and_then(|object| match object {
                Object::String(bytes, _) => Some(decode_text(bytes)),
                _ => None,
            })
            .ok_or_else(|| XfaError::Malformed("packet name is not a string".to_string()))?;
        let value = resolve(document, &pair[1])
            .ok_or_else(|| XfaError::Malformed(format!("packet {name:?} is missing")))?;
        let Object::Stream(stream) = value else {
            return Err(XfaError::Malformed(format!(
                "packet {name:?} is not a stream"
            )));
        };
        let data = decode_stream(stream, &name)?;
        total += data.len();
        if total > MAX_TOTAL_BYTES {
            return Err(XfaError::TooMuchData {
                limit: MAX_TOTAL_BYTES,
            });
        }
        packets.push(XfaPacket { name, data });
    }
    Ok(packets)
}

fn decode_stream(stream: &Stream, name: &str) -> Result<String, XfaError> {
    let bytes = stream
        .decompressed_content_with_limit(MAX_PACKET_BYTES)
        .map_err(|error| {
            let message = error.to_string();
            if message.to_ascii_lowercase().contains("limit") {
                XfaError::PacketTooLarge {
                    name: name.to_string(),
                    limit: MAX_PACKET_BYTES,
                }
            } else {
                XfaError::Malformed(format!("packet {name:?} cannot be decoded: {message}"))
            }
        })?;
    if bytes.len() > MAX_PACKET_BYTES {
        return Err(XfaError::PacketTooLarge {
            name: name.to_string(),
            limit: MAX_PACKET_BYTES,
        });
    }
    Ok(decode_text(&bytes))
}

fn resolve<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    let mut current = object;
    for _ in 0..8 {
        match current {
            Object::Reference(id) => current = document.get_object(*id).ok()?,
            other => return Some(other),
        }
    }
    None
}

fn object_type(object: &Object) -> &'static str {
    match object {
        Object::Null => "null",
        Object::Boolean(_) => "boolean",
        Object::Integer(_) => "integer",
        Object::Real(_) => "real",
        Object::String(_, _) => "string",
        Object::Name(_) => "name",
        Object::Array(_) => "array",
        Object::Dictionary(_) => "dictionary",
        Object::Stream(_) => "stream",
        Object::Reference(_) => "reference",
    }
}

/// XML is UTF-8 or UTF-16 with a BOM in practice; fall back to lossy UTF-8
/// rather than failing the whole document on one stray byte.
fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes(*pair))
            .collect::<Vec<_>>();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect::<Vec<_>>();
        return String::from_utf16_lossy(&units);
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(body).into_owned()
}

/// Splits a single XDP stream into its top-level packet elements.  Returns an
/// empty vector when the stream is not an XDP wrapper (the caller keeps the
/// whole stream as `xdp`).
fn split_xdp(xml: &str) -> Vec<XfaPacket> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut depth = 0usize;
    let mut current: Option<(String, usize, usize)> = None;
    let mut packets = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name().into_inner();
                if current.is_none()
                    && depth == 1
                    && PACKET_NAMES
                        .iter()
                        .any(|known| known.eq_ignore_ascii_case(name))
                {
                    let end = reader.buffer_position() as usize;
                    if let Some(start) = xml[..end].rfind('<') {
                        current = Some((name.to_string(), start, depth + 1));
                    }
                }
                depth += 1;
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
                if let Some((name, start, packet_depth)) = &current {
                    if depth == packet_depth.saturating_sub(1) {
                        let end = reader.buffer_position() as usize;
                        packets.push(XfaPacket {
                            name: name.clone(),
                            data: xml[*start..end].to_string(),
                        });
                        current = None;
                        if packets.len() >= MAX_PACKETS {
                            break;
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    packets
}

/// Collects leaf values under `<xfa:data>`.  The path is the local element
/// names below `data`, joined with dots, which matches how XFA SOM names
/// nested subforms.
fn dataset_values(xml: &str) -> Vec<XfaFieldValue> {
    struct Frame {
        name: String,
        text: String,
        has_child: bool,
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<Frame> = Vec::new();
    let mut data_index: Option<usize> = None;
    let mut values = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name().into_inner();
                if data_index.is_none() && name == "data" {
                    data_index = Some(stack.len());
                }
                if data_index.is_some() {
                    if let Some(parent) = stack.last_mut() {
                        parent.has_child = true;
                    }
                    stack.push(Frame {
                        name: name.to_string(),
                        text: String::new(),
                        has_child: false,
                    });
                }
            }
            Ok(Event::Empty(_)) => {
                if data_index.is_some() {
                    if let Some(parent) = stack.last_mut() {
                        parent.has_child = true;
                    }
                }
            }
            Ok(Event::Text(text)) => {
                if data_index.is_some() {
                    if let Some(frame) = stack.last_mut() {
                        let text = text.into_inner();
                        frame.text.push_str(&text);
                    }
                }
            }
            Ok(Event::CData(text)) => {
                if data_index.is_some() {
                    if let Some(frame) = stack.last_mut() {
                        let text = text.into_inner();
                        frame.text.push_str(&text);
                    }
                }
            }
            Ok(Event::End(_)) => {
                let Some(frame) = stack.pop() else {
                    break;
                };
                if let Some(start) = data_index {
                    if stack.len() == start {
                        // Closed the `<data>` wrapper itself.
                        data_index = None;
                    } else if !frame.has_child {
                        let value = frame.text.trim();
                        if !value.is_empty() {
                            let mut path = stack[start + 1..]
                                .iter()
                                .map(|frame| frame.name.as_str())
                                .collect::<Vec<_>>();
                            path.push(&frame.name);
                            values.push(XfaFieldValue {
                                path: path.join("."),
                                value: value.to_string(),
                            });
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    values
}

/// XFDF value packets carry `name` attributes on `<field>` and text in
/// `<value>`; nested fields form dotted paths.
fn xfdf_values(xml: &str) -> Vec<XfaFieldValue> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut fields: Vec<String> = Vec::new();
    let mut value_text: Option<String> = None;
    let mut values = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name().into_inner();
                if name == "field" {
                    let field_name = event
                        .attributes()
                        .flatten()
                        .find(|attribute| attribute.key.local_name().into_inner() == "name")
                        .and_then(|attribute| {
                            attribute
                                .normalized_value(quick_xml::XmlVersion::Explicit1_0)
                                .ok()
                                .map(|value| value.into_owned())
                        })
                        .unwrap_or_default();
                    fields.push(field_name);
                } else if name == "value" {
                    value_text = Some(String::new());
                }
            }
            Ok(Event::Text(text)) => {
                if let Some(buffer) = value_text.as_mut() {
                    buffer.push_str(&text.into_inner());
                }
            }
            Ok(Event::CData(text)) => {
                if let Some(buffer) = value_text.as_mut() {
                    buffer.push_str(&text.into_inner());
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name().into_inner();
                if name == "value" {
                    if let Some(text) = value_text.take() {
                        let value = text.trim();
                        let path = fields
                            .iter()
                            .filter(|name| !name.is_empty())
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(".");
                        if !value.is_empty() && !path.is_empty() {
                            values.push(XfaFieldValue {
                                path,
                                value: value.to_string(),
                            });
                        }
                    }
                } else if name == "field" {
                    fields.pop();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    values
}

/// Returns the trimmed text of the first element with the given local name.
fn xml_element_text(xml: &str, wanted: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut depth = 0usize;
    let mut capture_depth: Option<usize> = None;
    let mut text = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                if capture_depth.is_none() && event.local_name().into_inner() == wanted {
                    capture_depth = Some(depth);
                } else if capture_depth.is_some() {
                    // Nested markup means this is not a text-only element.
                    capture_depth = None;
                }
                depth += 1;
            }
            Ok(Event::Empty(_)) => {
                if capture_depth.is_some() {
                    capture_depth = None;
                }
            }
            Ok(Event::Text(value)) => {
                if capture_depth.is_some() {
                    text.push_str(&value.into_inner());
                }
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
                if capture_depth == Some(depth) {
                    return Some(text.trim().to_string());
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    None
}

/// Convenience: the XFA form of a document, if any.
pub fn document_xfa(document: &Document) -> Result<Option<XfaForm>, XfaError> {
    XfaForm::from_document(document)
}

/// True when the AcroForm dictionary announces XFA through `/XFA`.
pub fn has_xfa(document: &Document) -> bool {
    document
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get_deref(b"AcroForm", document).ok())
        .map(|acroform| match acroform {
            Object::Dictionary(dict) => has_xfa_entry(dict),
            _ => false,
        })
        .unwrap_or(false)
}

fn has_xfa_entry(dict: &Dictionary) -> bool {
    dict.has(b"XFA")
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    fn xfa_document(xfa: Object) -> Document {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => xfa,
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

    fn packet_stream(data: &str) -> Object {
        Object::Stream(Stream::new(dictionary! {}, data.as_bytes().to_vec()))
    }

    #[test]
    fn missing_xfa_is_none() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => Vec::<Object>::new(),
                "Count" => 0,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        assert_eq!(XfaForm::from_document(&document).unwrap(), None);
        assert!(!has_xfa(&document));
    }

    #[test]
    fn reads_an_xfa_packet_array() {
        let template = packet_stream(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
                 <subform name="form1"><field name="a"/></subform>
               </template>"#,
        );
        let datasets = packet_stream(
            r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/">
                 <xfa:data>
                   <form1>
                     <name>Alice</name>
                     <address><city>Oslo</city></address>
                   </form1>
                 </xfa:data>
               </xfa:datasets>"#,
        );
        let config = packet_stream(
            r#"<config xmlns="http://www.xfa.org/schema/xfa-config/3.3/">
                 <dynamicRender>forbidden</dynamicRender>
               </config>"#,
        );
        let document = xfa_document(Object::Array(vec![
            Object::string_literal(b"template".to_vec()),
            template,
            Object::string_literal(b"datasets".to_vec()),
            datasets,
            Object::string_literal(b"config".to_vec()),
            config,
        ]));

        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert_eq!(
            form.packet_names().collect::<Vec<_>>(),
            ["template", "datasets", "config"]
        );
        assert!(form.packet("template").unwrap().contains("<subform"));
        assert_eq!(form.kind(), XfaKind::Static);
        assert_eq!(
            form.field_values(),
            [
                XfaFieldValue {
                    path: "form1.name".to_string(),
                    value: "Alice".to_string()
                },
                XfaFieldValue {
                    path: "form1.address.city".to_string(),
                    value: "Oslo".to_string()
                }
            ]
        );
    }

    #[test]
    fn dereferences_an_indirect_packet_array() {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let template_id = document.add_object(packet_stream("<template><x/></template>"));
        let array_id = document.add_object(Object::Array(vec![
            Object::string_literal(b"template".to_vec()),
            Object::Reference(template_id),
        ]));
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Reference(array_id),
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

        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert_eq!(form.packet_names().collect::<Vec<_>>(), ["template"]);
        assert!(form.packet("template").unwrap().contains("<template>"));
    }

    #[test]
    fn splits_a_single_xdp_stream() {
        let xdp = r#"<?xml version="1.0" encoding="UTF-8"?>
<xdp:xdp xmlns:xdp="http://ns.adobe.com/xdp/">
  <template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
    <subform name="form1"/>
  </template>
  <xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/">
    <xfa:data><form1><total>42</total></form1></xfa:data>
  </xfa:datasets>
</xdp:xdp>"#;
        let document = xfa_document(packet_stream(xdp));
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert_eq!(
            form.packet_names().collect::<Vec<_>>(),
            ["template", "datasets"]
        );
        assert_eq!(
            form.field_values(),
            [XfaFieldValue {
                path: "form1.total".to_string(),
                value: "42".to_string()
            }]
        );
    }

    #[test]
    fn reads_xfdf_values_from_the_data_packet() {
        let xfdf = r#"<?xml version="1.0" encoding="UTF-8"?>
<xfdf xmlns="http://ns.adobe.com/xfdf/" xml:space="preserve">
  <fields>
    <field name="HelloWorldField"><value>Hello World!</value></field>
    <field name="group">
      <field name="city"><value>Oslo</value></field>
    </field>
  </fields>
</xfdf>"#;
        let document = xfa_document(Object::Array(vec![
            Object::string_literal(b"template".to_vec()),
            packet_stream("<template/>"),
            Object::string_literal(b"data".to_vec()),
            packet_stream(xfdf),
        ]));
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert_eq!(
            form.field_values(),
            [
                XfaFieldValue {
                    path: "HelloWorldField".to_string(),
                    value: "Hello World!".to_string()
                },
                XfaFieldValue {
                    path: "group.city".to_string(),
                    value: "Oslo".to_string()
                }
            ]
        );
    }

    #[test]
    fn classifies_dynamic_render() {
        let document = xfa_document(Object::Array(vec![
            Object::string_literal(b"config".to_vec()),
            packet_stream("<config><dynamicRender>required</dynamicRender></config>"),
        ]));
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert_eq!(form.kind(), XfaKind::Dynamic);
        assert!(form.is_dynamic());
    }

    #[test]
    fn rejects_an_odd_packet_array() {
        let document = xfa_document(Object::Array(vec![Object::string_literal(
            b"template".to_vec(),
        )]));
        assert!(matches!(
            XfaForm::from_document(&document),
            Err(XfaError::Malformed(_))
        ));
    }

    fn xfa_model_document(fields: Vec<Object>, needs_rendering: bool) -> Document {
        let mut document = xfa_document(Object::Array(vec![
            Object::string_literal(b"template".to_vec()),
            packet_stream("<template/>"),
        ]));
        document
            .catalog_mut()
            .unwrap()
            .set("NeedsRendering", Object::Boolean(needs_rendering));
        let acroform_id = document
            .catalog()
            .unwrap()
            .get(b"AcroForm")
            .unwrap()
            .as_reference()
            .unwrap();
        document
            .get_dictionary_mut(acroform_id)
            .unwrap()
            .set("Fields", Object::Array(fields));
        document
    }

    #[test]
    fn xfa_model_requires_needs_rendering_and_no_value_fields() {
        let signature = Object::Dictionary(dictionary! {
            "FT" => "Sig",
            "T" => Object::string_literal(b"signature".to_vec()),
        });
        let text = Object::Dictionary(dictionary! {
            "FT" => "Tx",
            "T" => Object::string_literal(b"name".to_vec()),
        });
        assert_eq!(
            form_model(&xfa_model_document(vec![signature.clone()], true)),
            FormModel::Xfa
        );
        assert_eq!(
            form_model(&xfa_model_document(vec![signature], false)),
            FormModel::AcroForm
        );
        assert_eq!(
            form_model(&xfa_model_document(vec![text], true)),
            FormModel::AcroForm
        );
        assert_eq!(
            form_model(&xfa_model_document(Vec::new(), true)),
            FormModel::Xfa
        );
        // No /XFA at all: the widget tree is always the model.
        let mut plain = Document::new();
        let pages_id = plain.new_object_id();
        let acroform_id = plain.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
        });
        plain.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => Vec::<Object>::new(),
                "Count" => 0,
            }),
        );
        let catalog_id = plain.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
            "AcroForm" => Object::Reference(acroform_id),
            "NeedsRendering" => true,
        });
        plain.trailer.set("Root", catalog_id);
        assert_eq!(form_model(&plain), FormModel::AcroForm);
    }
}
