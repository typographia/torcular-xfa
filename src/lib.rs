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
//! values.  It does not execute FormCalc/JavaScript, format locale values or
//! encode barcodes (it carries the barcode spec/value for the painter);
//! static table/row layout and fixed-height repeated
//! subforms (`occur` + datasets instances) are implemented, while flow
//! wrapping and pagination are reported as warnings.
//! Painting the result into `LayoutPage`/`DisplayList` is still a separate
//! step, so rendering keeps using the AcroForm widget appearances for now.
//! A document that carries only XFA and no widget appearances reports no page
//! marks, and that is a recorded scope boundary rather than a silent failure.
//!
//! Scope (2026-11-08, extended 2026-11-27): packet container, packet lookup,
//! XDP splitting, `datasets`/XFDF value extraction, `dynamicRender`
//! classification, and absolute-position template layout.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

mod formcalc;
mod formcalc_builtins;
pub mod image;
pub mod layout;
pub mod script;
mod script_runtime;
mod som;
mod update;
pub use script::{
    XfaScriptActivity, XfaScriptError, XfaScriptExecution, XfaScriptHost, XfaScriptOutcome,
    XfaScriptRequest, XfaScriptSkip,
};

use crate::som::parse_som_path;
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
///
/// `form` is included so a single XDP stream's runtime form packet is split
/// out and reachable through [`XfaForm::packet`]; the layout reads its
/// `<value><image>` to override a template's placeholder image (see
/// `layout::image_value`).
const PACKET_NAMES: &[&str] = &[
    "preamble",
    "config",
    "template",
    "datasets",
    "data",
    "form",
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

/// One runtime repeated-subform instance count update produced by scripts
/// (`subform.instanceManager.addInstance` / `removeInstance` / `setInstances`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XfaInstanceUpdate {
    /// Canonical SOM path of the repeated subform container.
    pub path: String,
    /// Number of instances requested at runtime.
    pub count: usize,
}

/// UTC clock reading exposed to FormCalc `Date()` and `Time()`.
///
/// Hosts can override the reading through
/// [`XfaScriptHost::formcalc_clock`]; the default reads the system clock on
/// native targets and falls back to a fixed 1970-01-01 epoch on wasm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XfaFormCalcClock {
    /// Day serial in the XFA 1900 epoch (`1900-01-01` is 1).
    pub date_serial: i64,
    /// Milliseconds since midnight UTC.
    pub time_millis: i64,
}

impl XfaFormCalcClock {
    /// Parses `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM[:SS[.mmm]][Z]` as a UTC
    /// clock reading.  Fractional seconds are truncated to milliseconds.
    pub fn from_iso8601(text: &str) -> Option<Self> {
        let text = text.trim().trim_end_matches(['Z', 'z']);
        let (date, time) = match text.split_once(['T', ' ']) {
            Some((date, time)) => (date, Some(time)),
            None => (text, None),
        };
        let mut date_parts = date.split('-');
        let year = date_parts.next()?.parse::<i64>().ok()?;
        let month = date_parts.next()?.parse::<i64>().ok()?;
        let day = date_parts.next()?.parse::<i64>().ok()?;
        if date_parts.next().is_some() {
            return None;
        }
        let date_serial = crate::formcalc_builtins::serial_from_ymd(year, month, day);
        if date_serial == 0 {
            return None;
        }
        let time_millis = match time {
            None => 0,
            Some(time) => {
                let (clock, fraction) = match time.split_once('.') {
                    Some((clock, fraction)) => (clock, Some(fraction)),
                    None => (time, None),
                };
                let mut parts = clock.split(':');
                let hour = parts.next()?.parse::<i64>().ok()?;
                let minute = parts.next()?.parse::<i64>().ok()?;
                let second = match parts.next() {
                    Some(value) => value.parse::<i64>().ok()?,
                    None => 0,
                };
                if parts.next().is_some()
                    || !(0..24).contains(&hour)
                    || !(0..60).contains(&minute)
                    || !(0..60).contains(&second)
                {
                    return None;
                }
                let millis = match fraction {
                    Some(fraction) => {
                        if fraction.is_empty()
                            || fraction.len() > 3
                            || !fraction.bytes().all(|byte| byte.is_ascii_digit())
                        {
                            return None;
                        }
                        let mut digits: String = fraction.to_string();
                        while digits.len() < 3 {
                            digits.push('0');
                        }
                        digits.parse::<i64>().ok()?
                    }
                    None => 0,
                };
                hour * 3_600_000 + minute * 60_000 + second * 1000 + millis
            }
        };
        Some(Self {
            date_serial,
            time_millis,
        })
    }
}

/// One element of the static `datasets` tree below `<xfa:data>`.
///
/// Unlike the flat [`XfaFieldValue`] list this keeps source order and
/// repeated sibling elements, so a repeated subform can bind instance *n* to
/// the *n*-th data element instead of the first same-named leaf.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XfaDatasetNode {
    /// Local element name (`form1`, `item`, `A`, …).
    pub name: String,
    /// Character data directly inside the element.
    pub text: String,
    /// Child elements in source order; repeated names are separate entries.
    pub children: Vec<XfaDatasetNode>,
}

impl XfaDatasetNode {
    /// Child elements with this name, in source order.
    pub fn children_named<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = &'a XfaDatasetNode> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// Text of this element and its descendants, in document order.
    pub fn all_text(&self) -> String {
        let mut out = self.text.clone();
        for child in &self.children {
            out.push_str(&child.all_text());
        }
        out
    }
}

/// One requested datasets edit, keyed by the same dotted path that
/// [`XfaFieldValue::path`] uses (`form1.address.city`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatasetEdit {
    pub path: String,
    pub value: String,
}

/// A path that matched a text node but could not be rewritten, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatasetSkip {
    pub path: String,
    pub reason: String,
}

/// Result of rewriting a datasets packet in memory.  `xml` is the complete
/// packet XML with only the requested text nodes replaced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DatasetRewrite {
    pub xml: String,
    /// Edits that were written; `value` is the old text.
    pub applied: Vec<XfaFieldValue>,
    /// Requested paths with no matching leaf element.
    pub unmatched: Vec<String>,
    /// Matched paths that were left alone.
    pub skipped: Vec<DatasetSkip>,
}

/// Result of applying datasets edits to a document's `/XFA` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DatasetWrite {
    pub applied: Vec<XfaFieldValue>,
    pub unmatched: Vec<String>,
    pub skipped: Vec<DatasetSkip>,
}

/// Result of persisting script/UI field updates into `/XFA` packets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldUpdateWrite {
    /// Update paths applied in at least one packet; `value` is the previous
    /// value (same convention as [`DatasetWrite::applied`]).
    pub applied: Vec<XfaFieldValue>,
    /// Dataset leaves rewritten.
    pub datasets: Vec<XfaFieldValue>,
    /// Template `<value>` defaults rewritten.
    pub template: Vec<XfaFieldValue>,
    /// Requested paths not found in any writable packet.
    pub unmatched: Vec<String>,
    /// Matched paths that could not be rewritten.
    pub skipped: Vec<DatasetSkip>,
}

pub use update::write_field_updates;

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
    /// Decoded stream bytes from the PDF `/Names /XFAImages` name tree.
    /// pdfium resolves `image href` against this tree before opening a linked
    /// file (CXFA_FFDoc::GetPDFNamedImage, cxfa_ffdoc.cpp:291-330).
    named_images: BTreeMap<String, Arc<Vec<u8>>>,
    /// Runtime field values (e.g. updates produced by XFA scripts).  These
    /// override the template value and datasets during layout.
    runtime_values: BTreeMap<String, String>,
    /// Runtime repeated-subform instance counts produced by scripts.
    runtime_instances: BTreeMap<String, usize>,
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
        let named_images = read_named_images(document);
        Ok(Some(Self {
            packets,
            named_images,
            runtime_values: BTreeMap::new(),
            runtime_instances: BTreeMap::new(),
        }))
    }

    /// Runtime field values overlaid on the template/datasets during layout.
    pub fn runtime_values(&self) -> &BTreeMap<String, String> {
        &self.runtime_values
    }

    /// Returns a copy of the form with runtime field overrides (keyed by SOM
    /// path, e.g. `form1.page1.TextField1`, or by a unique leaf name).
    pub fn with_field_values(&self, values: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut form = self.clone();
        form.runtime_values.extend(values);
        form
    }

    /// Returns a copy of the form with script/dataset-style updates applied.
    pub fn with_updates(&self, updates: &[XfaFieldValue]) -> Self {
        self.with_field_values(
            updates
                .iter()
                .map(|update| (update.path.clone(), update.value.clone())),
        )
    }

    /// Runtime repeated-subform instance counts produced by scripts.
    pub fn runtime_instances(&self) -> &BTreeMap<String, usize> {
        &self.runtime_instances
    }

    /// Returns a copy of the form with runtime repeated-subform counts set.
    pub fn with_instance_counts(
        &self,
        counts: impl IntoIterator<Item = (String, usize)>,
    ) -> Self {
        let mut form = self.clone();
        form.runtime_instances.extend(counts);
        form
    }

    /// Returns a copy of the form with the instance updates from a script
    /// run applied.
    pub fn with_instance_updates(&self, updates: &[XfaInstanceUpdate]) -> Self {
        self.with_instance_counts(
            updates
                .iter()
                .map(|update| (update.path.clone(), update.count)),
        )
    }

    /// Decoded bytes of a `/Names /XFAImages` entry, by exact name.
    ///
    /// pdfium looks the raw `href` up in that name tree whenever it is not
    /// an http/ftp URL (cxfa_node.cpp:492-509); the bytes are the image
    /// container (JPEG/PNG in this port), not raw pixels.
    pub fn named_image(&self, name: &str) -> Option<Arc<Vec<u8>>> {
        self.named_images.get(name).cloned()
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

    /// Static values from the `datasets` packet only (the `data` alias is
    /// accepted, but an XFDF `data` packet is not).  Unlike
    /// [`Self::field_values`] this never falls back to XFDF, because a
    /// datasets write must not rewrite annotation data.
    pub fn dataset_values(&self) -> Vec<XfaFieldValue> {
        let Some(xml) = self.packet("datasets").or_else(|| self.packet("data")) else {
            return Vec::new();
        };
        if xml.contains("<xfdf") {
            return Vec::new();
        }
        dataset_values(xml)
    }

    /// The static `datasets` element tree (the single element below
    /// `<xfa:data>`), keeping source order and repeated instances.  `None`
    /// when the document has no datasets packet or the packet is XFDF.
    pub fn dataset_tree(&self) -> Option<XfaDatasetNode> {
        self.dataset_packet().and_then(dataset_tree)
    }

    /// The datasets packet XML (`datasets`, or the `data` alias when it is
    /// not XFDF).
    pub fn dataset_packet(&self) -> Option<&str> {
        self.packet("datasets")
            .or_else(|| self.packet("data").filter(|xml| !xml.contains("<xfdf")))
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

/// Largest number of named images kept from one document.
const MAX_NAMED_IMAGES: usize = 64;
/// Largest decoded size of one named image stream.
const MAX_NAMED_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Largest accumulated named image bytes kept from one document.
const MAX_NAMED_IMAGE_TOTAL: usize = 64 * 1024 * 1024;

/// Walks `/Names /XFAImages` into name -> container bytes.
///
/// A missing tree or a malformed entry is ignored: images are optional and
/// the template may still carry inline content or a provider-resolvable
/// href.  Filters are applied here so the painter and writer see the same
/// JPEG/PNG bytes they would read from an inline value.
fn read_named_images(document: &Document) -> BTreeMap<String, Arc<Vec<u8>>> {
    let mut out = BTreeMap::new();
    let Ok(catalog) = document.catalog() else {
        return out;
    };
    let Ok(Object::Dictionary(names)) = catalog.get_deref(b"Names", document) else {
        return out;
    };
    let Ok(tree) = names.get_deref(b"XFAImages", document) else {
        return out;
    };
    let mut total = 0usize;
    collect_named_images(document, tree, &mut out, &mut total, 0);
    out
}

fn collect_named_images(
    document: &Document,
    node: &Object,
    out: &mut BTreeMap<String, Arc<Vec<u8>>>,
    total: &mut usize,
    depth: usize,
) {
    if depth > 8 || out.len() >= MAX_NAMED_IMAGES || *total >= MAX_NAMED_IMAGE_TOTAL {
        return;
    }
    let Some(Object::Dictionary(dict)) = resolve(document, node) else {
        return;
    };
    if let Ok(Object::Array(pairs)) = dict.get_deref(b"Names", document) {
        for pair in pairs.chunks(2) {
            if out.len() >= MAX_NAMED_IMAGES || *total >= MAX_NAMED_IMAGE_TOTAL {
                break;
            }
            let [key, value] = pair else {
                continue;
            };
            let Some(Object::String(bytes, _)) = resolve(document, key) else {
                continue;
            };
            let name = String::from_utf8_lossy(bytes).into_owned();
            let Some(Object::Stream(stream)) = resolve(document, value) else {
                continue;
            };
            let Ok(data) = stream.decompressed_content_with_limit(MAX_NAMED_IMAGE_BYTES) else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            *total += data.len();
            out.insert(name, Arc::new(data));
        }
    }
    if let Ok(Object::Array(kids)) = dict.get_deref(b"Kids", document) {
        for kid in kids {
            collect_named_images(document, kid, out, total, depth + 1);
        }
    }
}

pub(crate) fn decode_stream(stream: &Stream, name: &str) -> Result<String, XfaError> {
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

/// Parses the element tree below `<xfa:data>`, keeping source order and
/// repeated sibling elements.  Returns the first top-level element (the XFA
/// data root, usually the body subform name, e.g. `form1`).
fn dataset_tree(xml: &str) -> Option<XfaDatasetNode> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<XfaDatasetNode> = Vec::new();
    let mut in_data = false;
    let mut root: Option<XfaDatasetNode> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name().into_inner();
                if !in_data {
                    if name == "data" {
                        in_data = true;
                    }
                    continue;
                }
                stack.push(XfaDatasetNode {
                    name: name.to_string(),
                    ..XfaDatasetNode::default()
                });
            }
            Ok(Event::Empty(event)) => {
                if !in_data {
                    continue;
                }
                let name = event.local_name().into_inner();
                attach_dataset_node(
                    &mut stack,
                    &mut root,
                    XfaDatasetNode {
                        name: name.to_string(),
                        ..XfaDatasetNode::default()
                    },
                );
            }
            Ok(Event::Text(text)) => {
                if in_data {
                    if let Some(frame) = stack.last_mut() {
                        frame.text.push_str(&text.into_inner());
                    }
                }
            }
            Ok(Event::CData(text)) => {
                if in_data {
                    if let Some(frame) = stack.last_mut() {
                        frame.text.push_str(&text.into_inner());
                    }
                }
            }
            Ok(Event::End(_)) => {
                if !in_data {
                    continue;
                }
                match stack.pop() {
                    Some(node) => attach_dataset_node(&mut stack, &mut root, node),
                    // The `</data>` end tag: the tree is complete.
                    None => break,
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    root
}

fn attach_dataset_node(
    stack: &mut [XfaDatasetNode],
    root: &mut Option<XfaDatasetNode>,
    node: XfaDatasetNode,
) {
    match stack.last_mut() {
        Some(parent) => parent.children.push(node),
        None => {
            if root.is_none() {
                *root = Some(node);
            }
        }
    }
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

/// A leaf text node in a datasets packet.
#[derive(Clone, Debug)]
pub(crate) struct DatasetLeaf {
    pub(crate) path: String,
    /// Source segment names with zero-based sibling positions; repeated
    /// siblings are addressed with `[n]` by path matching.
    pub(crate) segments: Vec<(String, usize)>,
    /// Byte span of the text between the start and end tags.
    pub(crate) content: Option<(usize, usize)>,
    /// Byte span of an empty-element tag plus its qualified name.
    pub(crate) empty_tag: Option<(usize, usize, String)>,
}

struct DatasetFrame {
    name: String,
    content_start: usize,
    has_child: bool,
    sibling_index: usize,
    child_counts: BTreeMap<String, usize>,
}

/// Collects leaf elements below the first `<data>` element with byte spans
/// into `xml`.  The path rule is the same one [`dataset_values`] uses, so an
/// edit path always names a value that extraction would report.
pub(crate) fn dataset_leaf_spans(xml: &str) -> Vec<DatasetLeaf> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<DatasetFrame> = Vec::new();
    let mut data_depth: Option<usize> = None;
    let mut leaves = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name().into_inner().to_string();
                let sibling_index = match stack.last_mut() {
                    Some(parent) => {
                        parent.has_child = true;
                        let next = parent.child_counts.entry(name.clone()).or_insert(0);
                        let index = *next;
                        *next += 1;
                        index
                    }
                    None => 0,
                };
                if data_depth.is_none() && name == "data" {
                    data_depth = Some(stack.len());
                }
                stack.push(DatasetFrame {
                    name,
                    content_start: reader.buffer_position() as usize,
                    has_child: false,
                    sibling_index,
                    child_counts: BTreeMap::new(),
                });
            }
            Ok(Event::End(_)) => {
                let Some(frame) = stack.pop() else {
                    break;
                };
                let Some(depth) = data_depth else {
                    continue;
                };
                if stack.len() == depth {
                    // Closed the `<data>` wrapper itself.
                    data_depth = None;
                } else if !frame.has_child {
                    let end = reader.buffer_position() as usize;
                    let close = xml[..end].rfind('<').unwrap_or(end);
                    let mut segments: Vec<(String, usize)> = stack[depth + 1..]
                        .iter()
                        .map(|frame| (frame.name.clone(), frame.sibling_index))
                        .collect();
                    segments.push((frame.name.clone(), frame.sibling_index));
                    let path = segments
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    leaves.push(DatasetLeaf {
                        path,
                        segments,
                        content: Some((frame.content_start, close)),
                        empty_tag: None,
                    });
                }
            }
            Ok(Event::Empty(event)) => {
                let Some(depth) = data_depth else {
                    continue;
                };
                let name = event.local_name().into_inner().to_string();
                let sibling_index = match stack.last_mut() {
                    Some(parent) => {
                        parent.has_child = true;
                        let next = parent.child_counts.entry(name.clone()).or_insert(0);
                        let index = *next;
                        *next += 1;
                        index
                    }
                    None => 0,
                };
                let end = reader.buffer_position() as usize;
                let tag_start = xml[..end].rfind('<').unwrap_or(end);
                let raw_name = event.name().as_ref().to_string();
                let mut segments: Vec<(String, usize)> = stack[depth + 1..]
                    .iter()
                    .map(|frame| (frame.name.clone(), frame.sibling_index))
                    .collect();
                segments.push((name.clone(), sibling_index));
                let path = segments
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                leaves.push(DatasetLeaf {
                    path,
                    segments,
                    content: None,
                    empty_tag: Some((tag_start, end, raw_name)),
                });
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    leaves
}

pub(crate) fn escape_xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn rewrite_dataset_values_with<F>(xml: &str, edits: &[DatasetEdit], select: F) -> DatasetRewrite
where
    F: Fn(&[DatasetLeaf], &str) -> Vec<usize>,
{
    let leaves = dataset_leaf_spans(xml);
    let mut applied = Vec::new();
    let mut unmatched = Vec::new();
    let mut skipped = Vec::new();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();

    for edit in edits {
        if seen.iter().any(|path| *path == edit.path) {
            skipped.push(DatasetSkip {
                path: edit.path.clone(),
                reason: "duplicate path".to_string(),
            });
            continue;
        }
        seen.push(&edit.path);

        let selected = select(&leaves, &edit.path);
        if selected.is_empty() {
            unmatched.push(edit.path.clone());
            continue;
        }

        let mut local: Vec<(usize, usize, String)> = Vec::with_capacity(selected.len());
        let mut old_value = String::new();
        let mut reason: Option<String> = None;
        for leaf_index in selected {
            let leaf = &leaves[leaf_index];
            if let Some((start, end)) = leaf.content {
                let original = &xml[start..end];
                let lead = original.len() - original.trim_start().len();
                let trail = original.len() - original.trim_end().len();
                let inner = &original[lead..original.len() - trail];
                let (cdata, text) = if inner.starts_with("<![CDATA[") && inner.ends_with("]]>") {
                    (true, &inner["<![CDATA[".len()..inner.len() - "]]>".len()])
                } else {
                    (false, inner)
                };
                if !cdata && text.contains('<') {
                    reason = Some("mixed content".to_string());
                    break;
                }
                if old_value.is_empty() {
                    old_value = text.trim().to_string();
                }
                let encoded = if cdata {
                    format!(
                        "<![CDATA[{}]]>",
                        edit.value.replace("]]>", "]]]]><![CDATA[>")
                    )
                } else {
                    escape_xml_text(&edit.value)
                };
                local.push((
                    start,
                    end,
                    format!(
                        "{}{}{}",
                        &original[..lead],
                        encoded,
                        &original[original.len() - trail..]
                    ),
                ));
            } else if let Some((tag_start, tag_end, raw_name)) = &leaf.empty_tag {
                let tag = &xml[*tag_start..*tag_end];
                let Some(body) = tag.strip_suffix("/>") else {
                    reason = Some("unexpected empty-element syntax".to_string());
                    break;
                };
                local.push((
                    *tag_start,
                    *tag_end,
                    format!("{body}>{}</{raw_name}>", escape_xml_text(&edit.value)),
                ));
            }
        }

        if let Some(reason) = reason {
            skipped.push(DatasetSkip {
                path: edit.path.clone(),
                reason,
            });
            continue;
        }
        replacements.extend(local);
        applied.push(XfaFieldValue {
            path: edit.path.clone(),
            value: old_value,
        });
    }

    let mut out = xml.to_string();
    replacements.sort_by(|a, b| b.0.cmp(&a.0));
    for (start, end, text) in replacements {
        out.replace_range(start..end, &text);
    }

    DatasetRewrite {
        xml: out,
        applied,
        unmatched,
        skipped,
    }
}

fn select_exact_leaf(leaves: &[DatasetLeaf], path: &str) -> Vec<usize> {
    if let Ok(segments) = parse_som_path(path) {
        leaves
            .iter()
            .enumerate()
            .filter(|(_, leaf)| {
                leaf.segments.len() == segments.len()
                    && leaf
                        .segments
                        .iter()
                        .zip(segments.iter())
                        .all(|((name, index), segment)| {
                            *name == segment.name
                                && segment.index.is_none_or(|wanted| wanted == *index)
                        })
            })
            .map(|(index, _)| index)
            .collect()
    } else {
        leaves
            .iter()
            .enumerate()
            .filter(|(_, leaf)| leaf.path == path)
            .map(|(index, _)| index)
            .collect()
    }
}

fn select_som_leaf(leaves: &[DatasetLeaf], path: &str) -> Vec<usize> {
    let Ok(segments) = parse_som_path(path) else {
        return select_exact_leaf(leaves, path);
    };
    if segments.is_empty() {
        return Vec::new();
    }
    let mut exact = Vec::new();
    let mut best_score = 0usize;
    let mut best = Vec::new();
    for (index, leaf) in leaves.iter().enumerate() {
        if leaf.segments.is_empty()
            || leaf.segments.last().map(|(name, _)| name.as_str())
                != Some(
                    segments
                        .last()
                        .map(|segment| segment.name.as_str())
                        .unwrap_or(""),
                )
        {
            continue;
        }
        let mut cursor = 0usize;
        let mut matched = true;
        let mut score = 0usize;
        for (name, sibling_index) in &leaf.segments {
            let mut found = None;
            while cursor < segments.len() {
                if segments[cursor].name == *name {
                    if let Some(wanted) = segments[cursor].index {
                        if wanted != *sibling_index {
                            matched = false;
                            break;
                        }
                    }
                    found = Some(cursor);
                    break;
                }
                cursor += 1;
            }
            if !matched {
                break;
            }
            let Some(position) = found else {
                matched = false;
                break;
            };
            cursor = position + 1;
            score += 1;
        }
        if !matched {
            continue;
        }
        let is_exact = leaf.segments.len() == segments.len()
            && leaf
                .segments
                .iter()
                .zip(segments.iter())
                .all(|((name, index), segment)| {
                    *name == segment.name && segment.index.is_none_or(|wanted| wanted == *index)
                });
        if is_exact {
            exact.push(index);
        } else if score > best_score {
            best_score = score;
            best.clear();
            best.push(index);
        } else if score == best_score {
            best.push(index);
        }
    }
    if !exact.is_empty() {
        exact
    } else {
        best
    }
}

/// Rewrites leaf text nodes in a datasets packet.
///
/// Everything outside the replaced text is copied verbatim: namespace
/// declarations, attributes, comments, CDATA wrappers, indentation and the
/// element order are preserved.  Only a leaf's character data changes; an
/// empty element (`<city/>`) is expanded to `<city>value</city>` because it
/// has no text node to replace.  Content that mixes text with child markup
/// (comments, processing instructions) is reported as skipped rather than
/// flattened.
pub fn rewrite_dataset_values(xml: &str, edits: &[DatasetEdit]) -> DatasetRewrite {
    rewrite_dataset_values_with(xml, edits, select_exact_leaf)
}

/// Like [rewrite_dataset_values], but a template SOM path matches a datasets
/// leaf even when the packet omits an intermediate wrapper subform, and
/// `[n]` addresses one repeated sibling.
pub(crate) fn rewrite_dataset_values_som(xml: &str, edits: &[DatasetEdit]) -> DatasetRewrite {
    rewrite_dataset_values_with(xml, edits, select_som_leaf)
}

/// Splits an XDP stream into `(name, start, end)` byte ranges.
pub(crate) fn split_xdp_ranges(xml: &str) -> Vec<(String, usize, usize)> {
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
                        packets.push((name.clone(), *start, end));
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

fn rewrite_xdp_datasets(xml: &str, edits: &[DatasetEdit]) -> DatasetRewrite {
    let range = split_xdp_ranges(xml)
        .into_iter()
        .find(|(name, _, _)| name.eq_ignore_ascii_case("datasets"));
    let Some((_, start, end)) = range else {
        return DatasetRewrite {
            xml: xml.to_string(),
            applied: Vec::new(),
            unmatched: edits.iter().map(|edit| edit.path.clone()).collect(),
            skipped: Vec::new(),
        };
    };
    let packet = rewrite_dataset_values_som(&xml[start..end], edits);
    let mut out = String::with_capacity(xml.len() + packet.xml.len());
    out.push_str(&xml[..start]);
    out.push_str(&packet.xml);
    out.push_str(&xml[end..]);
    DatasetRewrite { xml: out, ..packet }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamEncoding {
    Plain,
    Flate,
}

pub(crate) fn stream_encoding(stream: &Stream) -> Result<StreamEncoding, String> {
    if stream.dict.has(b"F") {
        return Err("external XFA stream".to_string());
    }
    if !stream.dict.has(b"Filter") {
        return Ok(StreamEncoding::Plain);
    }
    if stream.dict.has(b"DecodeParms") || stream.dict.has(b"DP") {
        return Err("stream DecodeParms are not re-encoded".to_string());
    }
    let filters = stream
        .filters()
        .map_err(|error| format!("stream filter cannot be read: {error}"))?;
    match filters.as_slice() {
        [] => Ok(StreamEncoding::Plain),
        [name] if *name == b"FlateDecode" || *name == b"Fl" => Ok(StreamEncoding::Flate),
        other => Err(format!(
            "stream filter chain is not re-encodable: {:?}",
            other
                .iter()
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .collect::<Vec<_>>()
        )),
    }
}

pub(crate) fn encode_packet_stream(stream: &Stream, xml: &str) -> Result<Stream, String> {
    let encoding = stream_encoding(stream)?;
    let mut dict = stream.dict.clone();
    dict.remove(b"Length");
    dict.remove(b"DecodeParms");
    dict.remove(b"DP");
    let content = match encoding {
        StreamEncoding::Plain => {
            dict.remove(b"Filter");
            xml.as_bytes().to_vec()
        }
        StreamEncoding::Flate => {
            use flate2::write::ZlibEncoder;
            use flate2::Compression;
            use std::io::Write;
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
            encoder
                .write_all(xml.as_bytes())
                .map_err(|error| format!("zlib encode failed: {error}"))?;
            let bytes = encoder
                .finish()
                .map_err(|error| format!("zlib encode failed: {error}"))?;
            dict.set("Filter", "FlateDecode");
            bytes
        }
    };
    Ok(Stream::new(dict, content).with_compression(false))
}

#[derive(Clone, Debug)]
pub(crate) enum PacketSlot {
    /// `/XFA` is an indirect stream (single XDP).
    XdpObject(torcular_syntax::ObjectId),
    /// `/XFA` is a direct stream in the AcroForm dictionary.
    XdpDirect,
    /// The datasets stream is an indirect object referenced by the array.
    ArrayStream { stream: torcular_syntax::ObjectId },
    /// The datasets stream is direct inside the array; `array` is None when
    /// the array itself sits directly in the AcroForm dictionary.
    ArrayDirect {
        array: Option<torcular_syntax::ObjectId>,
        index: usize,
    },
}

pub(crate) fn catalog_acroform_id(document: &Document) -> Option<torcular_syntax::ObjectId> {
    let catalog = document.catalog().ok()?;
    match catalog.get(b"AcroForm").ok()? {
        Object::Reference(id) => Some(*id),
        _ => None,
    }
}

fn packet_array_entry(
    document: &Document,
    items: &[Object],
    wanted: &[&str],
) -> Result<Option<(usize, Option<torcular_syntax::ObjectId>)>, XfaError> {
    if !items.len().is_multiple_of(2) {
        return Err(XfaError::Malformed(
            "/XFA array has an odd number of entries".to_string(),
        ));
    }
    for (index, pair) in items.as_chunks::<2>().0.iter().enumerate() {
        let Some(Object::String(bytes, _)) = resolve(document, &pair[0]) else {
            continue;
        };
        let name = decode_text(bytes);
        if !wanted
            .iter()
            .any(|candidate| name.eq_ignore_ascii_case(candidate))
        {
            continue;
        }
        let value = resolve(document, &pair[1])
            .ok_or_else(|| XfaError::Malformed(format!("packet {name:?} is missing")))?;
        match value {
            Object::Stream(_) => {
                let stream = match &pair[1] {
                    Object::Reference(id) => Some(*id),
                    _ => None,
                };
                return Ok(Some((index * 2 + 1, stream)));
            }
            other => {
                return Err(XfaError::Malformed(format!(
                    "packet {name:?} is not a stream but {}",
                    object_type(other)
                )));
            }
        }
    }
    Ok(None)
}

pub(crate) fn locate_packet(
    document: &Document,
    acroform_id: torcular_syntax::ObjectId,
) -> Result<Option<PacketSlot>, XfaError> {
    locate_packet_named(document, acroform_id, &["datasets", "data"])
}

pub(crate) fn locate_packet_named(
    document: &Document,
    acroform_id: torcular_syntax::ObjectId,
    wanted: &[&str],
) -> Result<Option<PacketSlot>, XfaError> {
    let dict = document
        .get_dictionary(acroform_id)
        .map_err(|error| XfaError::Malformed(error.to_string()))?;
    let Ok(xfa) = dict.get(b"XFA") else {
        return Ok(None);
    };
    match xfa {
        Object::Reference(id) => {
            let object = document
                .get_object(*id)
                .map_err(|error| XfaError::Malformed(error.to_string()))?;
            match object {
                Object::Stream(_) => Ok(Some(PacketSlot::XdpObject(*id))),
                Object::Array(items) => {
                    let Some((index, stream)) = packet_array_entry(document, items, wanted)? else {
                        return Ok(None);
                    };
                    Ok(Some(match stream {
                        Some(stream) => PacketSlot::ArrayStream { stream },
                        None => PacketSlot::ArrayDirect {
                            array: Some(*id),
                            index,
                        },
                    }))
                }
                other => Err(XfaError::Malformed(format!(
                    "/XFA has unexpected type {}",
                    object_type(other)
                ))),
            }
        }
        Object::Stream(_) => Ok(Some(PacketSlot::XdpDirect)),
        Object::Array(items) => {
            let Some((index, stream)) = packet_array_entry(document, items, wanted)? else {
                return Ok(None);
            };
            Ok(Some(match stream {
                Some(stream) => PacketSlot::ArrayStream { stream },
                None => PacketSlot::ArrayDirect { array: None, index },
            }))
        }
        other => Err(XfaError::Malformed(format!(
            "/XFA has unexpected type {}",
            object_type(other)
        ))),
    }
}

pub(crate) fn packet_stream<'a>(
    document: &'a Document,
    slot: &PacketSlot,
    acroform_id: torcular_syntax::ObjectId,
) -> Result<&'a Stream, XfaError> {
    let object = match slot {
        PacketSlot::XdpObject(id) | PacketSlot::ArrayStream { stream: id } => document
            .get_object(*id)
            .map_err(|error| XfaError::Malformed(error.to_string()))?,
        PacketSlot::XdpDirect => document
            .get_dictionary(acroform_id)
            .ok()
            .and_then(|dict| dict.get(b"XFA").ok())
            .ok_or_else(|| XfaError::Malformed("XFA entry disappeared".to_string()))?,
        PacketSlot::ArrayDirect { array, index } => {
            let items = match array {
                Some(id) => document
                    .get_object(*id)
                    .ok()
                    .and_then(|object| object.as_array().ok()),
                None => document
                    .get_dictionary(acroform_id)
                    .ok()
                    .and_then(|dict| dict.get(b"XFA").ok())
                    .and_then(|object| object.as_array().ok()),
            }
            .ok_or_else(|| XfaError::Malformed("XFA array disappeared".to_string()))?;
            items
                .get(*index)
                .ok_or_else(|| XfaError::Malformed("XFA array entry disappeared".to_string()))?
        }
    };
    object
        .as_stream()
        .map_err(|error| XfaError::Malformed(error.to_string()))
}

pub(crate) fn store_packet_stream(
    document: &mut Document,
    slot: &PacketSlot,
    acroform_id: torcular_syntax::ObjectId,
    stream: Stream,
) -> Result<(), XfaError> {
    let object = Object::Stream(stream);
    match slot {
        PacketSlot::XdpObject(id) | PacketSlot::ArrayStream { stream: id } => {
            *document
                .get_object_mut(*id)
                .map_err(|error| XfaError::Malformed(error.to_string()))? = object;
        }
        PacketSlot::XdpDirect => {
            document
                .get_dictionary_mut(acroform_id)
                .map_err(|error| XfaError::Malformed(error.to_string()))?
                .set("XFA", object);
        }
        PacketSlot::ArrayDirect { array, index } => {
            let items = match array {
                Some(id) => document
                    .get_object_mut(*id)
                    .ok()
                    .and_then(|object| object.as_array_mut().ok()),
                None => document
                    .get_dictionary_mut(acroform_id)
                    .ok()
                    .and_then(|dict| dict.get_mut(b"XFA").ok())
                    .and_then(|object| object.as_array_mut().ok()),
            }
            .ok_or_else(|| XfaError::Malformed("XFA array disappeared".to_string()))?;
            let slot = items
                .get_mut(*index)
                .ok_or_else(|| XfaError::Malformed("XFA array entry disappeared".to_string()))?;
            *slot = object;
        }
    }
    Ok(())
}

/// Rewrites the document's static `datasets` packet in place.
///
/// `Ok(None)` means the document has no AcroForm `/XFA` or no datasets
/// packet, so there is nothing to write.  A packet whose stream cannot be
/// re-encoded (external file, predictor parameters, an unusual filter chain)
/// leaves the document untouched and reports every requested path as skipped.
/// The rest of the document — template, xfdf, page streams — is not modified.
pub fn write_dataset_edits(
    document: &mut Document,
    edits: &[DatasetEdit],
) -> Result<Option<DatasetWrite>, XfaError> {
    if edits.is_empty() {
        return Ok(None);
    }
    let Some(acroform_id) = catalog_acroform_id(document) else {
        return Ok(None);
    };
    let Some(slot) = locate_packet(document, acroform_id)? else {
        return Ok(None);
    };

    let (rewrite, encoded) = {
        let stream = packet_stream(document, &slot, acroform_id)?;
        let xml = decode_stream(stream, "datasets")?;
        // The `data` alias can carry XFDF; that is annotation data, not a
        // datasets tree, and must not be rewritten.
        let is_xdp = matches!(slot, PacketSlot::XdpObject(_) | PacketSlot::XdpDirect);
        if !is_xdp && xml.contains("<xfdf") {
            return Ok(None);
        }
        let rewrite = if is_xdp {
            rewrite_xdp_datasets(&xml, edits)
        } else {
            rewrite_dataset_values(&xml, edits)
        };
        let encoded = if rewrite.applied.is_empty() {
            None
        } else {
            match encode_packet_stream(stream, &rewrite.xml) {
                Ok(stream) => Some(stream),
                Err(reason) => {
                    let mut report = DatasetWrite {
                        applied: Vec::new(),
                        unmatched: rewrite.unmatched.clone(),
                        skipped: rewrite.skipped.clone(),
                    };
                    for applied in &rewrite.applied {
                        report.skipped.push(DatasetSkip {
                            path: applied.path.clone(),
                            reason: reason.clone(),
                        });
                    }
                    return Ok(Some(report));
                }
            }
        };
        (rewrite, encoded)
    };

    if let Some(stream) = encoded {
        store_packet_stream(document, &slot, acroform_id, stream)?;
    }
    Ok(Some(DatasetWrite {
        applied: rewrite.applied,
        unmatched: rewrite.unmatched,
        skipped: rewrite.skipped,
    }))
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
    fn splits_a_form_packet_from_a_single_xdp_stream() {
        let xdp = r#"<?xml version="1.0" encoding="UTF-8"?>
<xdp:xdp xmlns:xdp="http://ns.adobe.com/xdp/">
  <template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
    <subform name="form1"/>
  </template>
  <form xmlns="http://www.xfa.org/schema/xfa-form/2.6/">
    <form1><photo><value><image contentType="image/jpeg">aGk=</image></value></photo></form1>
  </form>
</xdp:xdp>"#;
        let document = xfa_document(packet_stream(xdp));
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert_eq!(
            form.packet_names().collect::<Vec<_>>(),
            ["template", "form"]
        );
        assert!(form.packet("form").unwrap().contains("<photo>"));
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

    fn flate_stream(data: &str) -> Object {
        use flate2::write::ZlibEncoder;
        use std::io::Write;
        let mut encoder = ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(data.as_bytes()).unwrap();
        Object::Stream(
            Stream::new(
                dictionary! { "Filter" => "FlateDecode" },
                encoder.finish().unwrap(),
            )
            .with_compression(false),
        )
    }

    fn packet_array(template: Object, datasets: Object) -> Object {
        Object::Array(vec![
            Object::string_literal(b"template".to_vec()),
            template,
            Object::string_literal(b"datasets".to_vec()),
            datasets,
        ])
    }

    fn xfa_dataset_xml() -> &'static str {
        "<xfa:datasets xmlns:xfa=\"http://www.xfa.org/schema/xfa-data/1.0/\">\n  <xfa:data>\n    <form1>\n      <city>Oslo</city>\n      <zip>0150</zip>\n    </form1>\n  </xfa:data>\n</xfa:datasets>"
    }

    #[test]
    fn rewrite_changes_only_the_text_node() {
        let xml = "<xfa:datasets xmlns:xfa=\"urn:xfa\">\n  <xfa:data>\n    <!-- keep me -->\n    <form1 a=\"b\">\n      <city>Oslo</city>\n      <zip>0150</zip>\n    </form1>\n  </xfa:data>\n</xfa:datasets>";
        let out = rewrite_dataset_values(
            xml,
            &[DatasetEdit {
                path: "form1.city".to_string(),
                value: "A & B <C>".to_string(),
            }],
        );
        assert_eq!(
            out.applied,
            vec![XfaFieldValue {
                path: "form1.city".to_string(),
                value: "Oslo".to_string(),
            }]
        );
        assert!(out.unmatched.is_empty());
        assert!(out.skipped.is_empty());
        assert_eq!(
            out.xml,
            "<xfa:datasets xmlns:xfa=\"urn:xfa\">\n  <xfa:data>\n    <!-- keep me -->\n    <form1 a=\"b\">\n      <city>A &amp; B &lt;C&gt;</city>\n      <zip>0150</zip>\n    </form1>\n  </xfa:data>\n</xfa:datasets>"
        );
    }

    #[test]
    fn rewrite_keeps_cdata_and_whitespace() {
        let xml = "<xfa:datasets><xfa:data><form1><city>\n  <![CDATA[Oslo & co]]>\n</city></form1></xfa:data></xfa:datasets>";
        let out = rewrite_dataset_values(
            xml,
            &[DatasetEdit {
                path: "form1.city".to_string(),
                value: "A & B ]]> C".to_string(),
            }],
        );
        assert_eq!(
            out.xml,
            "<xfa:datasets><xfa:data><form1><city>\n  <![CDATA[A & B ]]]]><![CDATA[> C]]>\n</city></form1></xfa:data></xfa:datasets>"
        );
    }

    #[test]
    fn rewrite_expands_an_empty_element() {
        let xml =
            "<xfa:datasets><xfa:data><form1><city a=\"1\"/></form1></xfa:data></xfa:datasets>";
        let out = rewrite_dataset_values(
            xml,
            &[DatasetEdit {
                path: "form1.city".to_string(),
                value: "Berlin".to_string(),
            }],
        );
        assert_eq!(
            out.xml,
            "<xfa:datasets><xfa:data><form1><city a=\"1\">Berlin</city></form1></xfa:data></xfa:datasets>"
        );
        assert_eq!(out.applied.len(), 1);
    }

    #[test]
    fn rewrite_reports_missing_and_mixed_paths() {
        let xml = "<xfa:datasets><xfa:data><form1><city>a<!--x-->b</city></form1></xfa:data></xfa:datasets>";
        let out = rewrite_dataset_values(
            xml,
            &[
                DatasetEdit {
                    path: "form1.city".to_string(),
                    value: "B".to_string(),
                },
                DatasetEdit {
                    path: "form1.missing".to_string(),
                    value: "C".to_string(),
                },
            ],
        );
        assert_eq!(out.xml, xml);
        assert_eq!(out.unmatched, vec!["form1.missing".to_string()]);
        assert_eq!(out.skipped.len(), 1);
        assert_eq!(out.skipped[0].path, "form1.city");
        assert_eq!(out.skipped[0].reason, "mixed content");
    }

    #[test]
    fn write_rewrites_a_flate_array_and_keeps_the_template() {
        let template = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/"><subform name="form1"/></template>"#;
        let mut document = xfa_document(packet_array(
            flate_stream(template),
            flate_stream(xfa_dataset_xml()),
        ));
        let report = write_dataset_edits(
            &mut document,
            &[DatasetEdit {
                path: "form1.city".to_string(),
                value: "Berlin".to_string(),
            }],
        )
        .unwrap()
        .expect("datasets packet");
        assert_eq!(report.applied.len(), 1);
        assert_eq!(report.applied[0].value, "Oslo");

        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert_eq!(form.packet("template"), Some(template));
        let datasets = form.packet("datasets").expect("datasets");
        assert!(datasets.contains("<city>Berlin</city>"));
        assert!(datasets.contains("<zip>0150</zip>"));
        assert_eq!(
            form.dataset_values(),
            vec![
                XfaFieldValue {
                    path: "form1.city".to_string(),
                    value: "Berlin".to_string(),
                },
                XfaFieldValue {
                    path: "form1.zip".to_string(),
                    value: "0150".to_string(),
                },
            ]
        );

        // The packet keeps its original filter.
        let catalog = document.catalog().unwrap();
        let acroform = catalog
            .get_deref(b"AcroForm", &document)
            .unwrap()
            .as_dict()
            .unwrap();
        let xfa = acroform.get(b"XFA").unwrap().as_array().unwrap();
        let stream = xfa[3].as_stream().unwrap();
        assert_eq!(
            stream.dict.get(b"Filter").unwrap().as_name().unwrap(),
            b"FlateDecode"
        );
    }

    #[test]
    fn write_rewrites_a_single_xdp_stream() {
        let xdp = concat!(
            "<xdp:xdp xmlns:xdp=\"http://ns.adobe.com/xdp/\">",
            "<template xmlns=\"http://www.xfa.org/schema/xfa-template/3.3/\"><subform name=\"form1\"/></template>",
            "<datasets xmlns=\"http://www.xfa.org/schema/xfa-data/1.0/\"><xfa:data xmlns:xfa=\"http://www.xfa.org/schema/xfa-data/1.0/\"><form1><city>Oslo</city></form1></xfa:data></datasets>",
            "<config xmlns=\"http://www.xfa.org/schema/xfa-config/3.3/\"><dynamicRender>forbidden</dynamicRender></config>",
            "</xdp:xdp>"
        );
        let mut document = xfa_document(flate_stream(xdp));
        let report = write_dataset_edits(
            &mut document,
            &[DatasetEdit {
                path: "form1.city".to_string(),
                value: "Berlin".to_string(),
            }],
        )
        .unwrap()
        .expect("datasets packet");
        assert_eq!(report.applied.len(), 1);
        let form = XfaForm::from_document(&document).unwrap().unwrap();
        assert!(form
            .packet("datasets")
            .unwrap()
            .contains("<city>Berlin</city>"));
        assert!(form.packet("template").unwrap().contains("subform"));
        assert_eq!(form.kind(), XfaKind::Static);
    }

    #[test]
    fn write_leaves_a_plain_stream_unfiltered() {
        let template = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/"><subform name="form1"/></template>"#;
        let mut document = xfa_document(packet_array(
            packet_stream(template),
            packet_stream(xfa_dataset_xml()),
        ));
        write_dataset_edits(
            &mut document,
            &[DatasetEdit {
                path: "form1.city".to_string(),
                value: "Berlin".to_string(),
            }],
        )
        .unwrap()
        .expect("datasets packet");
        let catalog = document.catalog().unwrap();
        let acroform = catalog
            .get_deref(b"AcroForm", &document)
            .unwrap()
            .as_dict()
            .unwrap();
        let xfa = acroform.get(b"XFA").unwrap().as_array().unwrap();
        assert!(xfa[3].as_stream().unwrap().dict.get(b"Filter").is_err());
    }

    #[test]
    fn write_ignores_the_xfdf_data_alias() {
        let template = packet_stream(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/"><subform name="form1"/></template>"#,
        );
        let xfdf = packet_stream(r#"<xfdf xmlns="http://ns.adobe.com/xfdf/"><fields/></xfdf>"#);
        let mut document = xfa_document(Object::Array(vec![
            Object::string_literal(b"template".to_vec()),
            template,
            Object::string_literal(b"data".to_vec()),
            xfdf,
        ]));
        assert_eq!(
            write_dataset_edits(
                &mut document,
                &[DatasetEdit {
                    path: "form1.city".to_string(),
                    value: "Berlin".to_string(),
                }],
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn write_reports_no_datasets_packet() {
        let template = packet_stream(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/"><subform name="form1"/></template>"#,
        );
        let mut document = xfa_document(Object::Array(vec![
            Object::string_literal(b"template".to_vec()),
            template,
        ]));
        assert_eq!(
            write_dataset_edits(
                &mut document,
                &[DatasetEdit {
                    path: "form1.city".to_string(),
                    value: "Berlin".to_string(),
                }],
            )
            .unwrap(),
            None
        );
    }
}
