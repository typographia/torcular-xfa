//! XFA template layout (spike).
//!
//! This module turns the template packet into page-space boxes and text
//! anchors.  It covers the subset the checked-in XFA corpus actually uses:
//! absolute-positioned fields and draws, captions with a reserve, margins,
//! borders/fills, and the page-area selection needed to pick one page.
//!
//! It does **not** run FormCalc/JavaScript, flow subforms that lack
//! coordinates, format locale values, or encode barcodes; a barcode field
//! carries its spec and value so the painter can encode it (QR only, XFA-2d).
//! Static table and row layout is covered, repeated subforms and flow
//! wrapping are not.
//! Unsupported constructs are reported as warnings instead of being silently
//! dropped.
//!
//! Coordinates inside the template are top-left, y down.  XfaLayoutPage
//! exposes PDF user space (bottom-left, y up, points), so a painter can push
//! the boxes straight into a display list.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use quick_xml::XmlVersion;

use crate::som::{canonicalize_path, format_som_path, unindexed_path, PathEntry, PathSegment};
use crate::{XfaDatasetNode, XfaError, XfaForm};

/// XFA default font size (cxfa_font.cpp:40, GetFontSize falls back to 10).
pub const DEFAULT_FONT_SIZE: f64 = 10.0;
/// XFA default edge thickness (cxfa_edge.cpp:28).
pub const DEFAULT_EDGE_THICKNESS: f64 = 0.5;
/// Acrobat's default field background.  The checked-in goldens paint an
/// unfilled widget with #F1F4FF; pdfium's own XFA theme uses white
/// (cfwl_edittp.cpp:49), so this value follows the golden (the content
/// reference for XFA), not pdfium.
pub const DEFAULT_WIDGET_FILL: [u8; 4] = [0xF1, 0xF4, 0xFF, 0xFF];
/// CXFA_Node::GetLineHeight uses font size * 1.2 (cxfa_node.cpp:2430).
pub const LINE_HEIGHT_FACTOR: f64 = 1.2;
/// A line may exceed its box by this fraction of the font size before XFA
/// breaks it (cxfa_textlayout.cpp:233, cxfa_node.cpp:3498).
pub const LINE_BREAK_TOLERANCE: f64 = 0.2;
/// Baseline offset inside the line box.  pdfium uses the resolved font's
/// ascent (CFDE_TextOut); without font metrics this is a placeholder that
/// must be replaced by the painter's font.
pub const ASCENT_FACTOR: f64 = 0.8;
/// Default XFA tab stop interval: 0.5 inch in points (para tabDefault when
/// it is absent or unparsable).
pub const DEFAULT_TAB_STOP: f64 = 36.0;

/// A rectangle in PDF user space: bottom-left origin, y up, points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct XfaBox {
    pub left: f64,
    pub bottom: f64,
    pub right: f64,
    pub top: f64,
}

impl XfaBox {
    pub fn width(self) -> f64 {
        self.right - self.left
    }

    pub fn height(self) -> f64 {
        self.top - self.bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XfaItemKind {
    Border,
    Text,
    Barcode,
    Image,
}

/// A barcode widget's encoding parameters.  The layout carries the spec and
/// the bound value; turning it into a symbol is the painter's job (XFA-2d).
#[derive(Clone, Debug, PartialEq)]
pub struct XfaBarcode {
    /// Raw `<ui><barcode type="...">` attribute, e.g. "QRCode" or "pdf417".
    pub kind: String,
    /// Bound field value (template `<value>`, or datasets when enabled).
    /// Empty when the field carries no data.
    pub value: String,
    /// Raw `errorCorrectionLevel` attribute.
    pub error_correction: Option<i32>,
    /// `moduleWidth` / `moduleHeight` converted to points.
    pub module_width: Option<f64>,
    pub module_height: Option<f64>,
    /// `wideNarrowRatio` for Code 39, Codabar and the non-interleaved 2 of 5
    /// symbologies; only 2 and 3 are accepted.
    pub wide_narrow_ratio: Option<i8>,
    /// `startChar` for Codabar (first character of the CData value).
    pub start_char: Option<char>,
    /// `endChar` for Codabar.
    pub end_char: Option<char>,
    /// XFA `checksum="auto"`: Code 39 appends its mod-43 check character to
    /// the symbol and the label.  Other symbologies ignore it, as their
    /// writers never read calc_checksum_.
    pub checksum: bool,
}

/// The template `<image aspect>` fit mode, resolved by the shared
/// [crate::image::image_placement] geometry so the painter and the writer
/// scale every mode identically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XfaImageAspect {
    Fit,
    Height,
    Width,
    None,
    Actual,
}

/// Horizontal anchor of an image inside its frame.  Read from the `hAlign`
/// attribute of the `<image>` (when a producer puts it there) or from the
/// containing draw/field's `<para hAlign>`; the XFA default is left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum XfaHAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Vertical anchor of an image inside its frame, from `vAlign` / `<para
/// vAlign>`; the XFA default is top.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum XfaVAlign {
    #[default]
    Top,
    Middle,
    Bottom,
}

impl XfaHAlign {
    /// Parses an XFA alignment name; `None` for a value no painter implements.
    pub fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("left") {
            Some(Self::Left)
        } else if name.eq_ignore_ascii_case("center") {
            Some(Self::Center)
        } else if name.eq_ignore_ascii_case("right") {
            Some(Self::Right)
        } else {
            None
        }
    }
}

impl XfaVAlign {
    /// Parses an XFA vertical alignment name; `None` for an unknown value.
    pub fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("top") {
            Some(Self::Top)
        } else if name.eq_ignore_ascii_case("middle") {
            Some(Self::Middle)
        } else if name.eq_ignore_ascii_case("bottom") {
            Some(Self::Bottom)
        } else {
            None
        }
    }
}

/// Where an XFA image's bytes come from.  The template packet carries either
/// inline content (base64 by default) or an `href`/`usehref`; layout only
/// decodes inline content and never fetches anything.
#[derive(Clone, Debug, PartialEq)]
pub enum XfaImageSource {
    /// Bytes already decoded from the template's transfer encoding.
    Inline(Arc<Vec<u8>>),
    /// `href`/`usehref` that is not in `/Names /XFAImages`: resolved at
    /// paint/write time by an optional image provider (a linked file or an
    /// opt-in network fetch).  Layout stores the reference and leaves
    /// resolution alone; a name-tree hit becomes Inline instead.
    Href(String),
}

/// Container format inferred from the image's magic bytes, separate from the
/// source so a provider can hand back bytes of any supported format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XfaImageFormat {
    Jpeg,
    Png,
    Bmp,
    Gif,
    Tiff,
    Unknown,
}

/// One image carried by an [XfaItemKind::Image] item.
#[derive(Clone, Debug, PartialEq)]
pub struct XfaImage {
    pub source: XfaImageSource,
    pub format: XfaImageFormat,
    /// Raw `contentType` attribute; empty when the template omits it.
    pub content_type: String,
    pub aspect: XfaImageAspect,
    /// Horizontal anchor inside the layout frame.
    pub h_align: XfaHAlign,
    /// Vertical anchor inside the layout frame.
    pub v_align: XfaVAlign,
}

/// Symbology of an [XfaBarcode], normalised from the raw XFA `type` name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XfaBarcodeKind {
    QrCode,
    Pdf417,
    /// Data Matrix, ECC 200.
    DataMatrix,
    /// Code 128, Code Set B.
    Code128,
    /// Code 128, Code Set C (XFA `"code128C"`), digit pairs.
    Code128C,
    /// Code 128, Code Set A (XFA `"code128A"`), ASCII 0..=95.
    Code128A,
    /// Code 39 (XFA `"code3Of9"`), wide/narrow ratio 2 or 3.
    Code39,
    /// Extended Code 39 (XFA `"code3Of9extended"`), full ASCII via shifts.
    Code39Extended,
    /// EAN-13 (XFA `"ean13"`), 13 digits including the check digit.
    Ean13,
    /// EAN-8 (XFA `"ean8"`), 8 digits including the check digit.
    Ean8,
    /// Codabar (XFA `"codabar"`), start/end delimiters A-D.
    Codabar,
    /// Interleaved 2 of 5 (XFA `"code2Of5Interleaved"`), digit pairs.
    Interleaved2Of5,
    /// Standard 2 of 5 (XFA `"code2Of5Standard"`), five bars with fixed
    /// eight-module start/stop guards.
    Standard2Of5,
    /// Industrial 2 of 5 (XFA `"code2Of5Industrial"`), five bars, two wide.
    Industrial2Of5,
    /// Matrix 2 of 5 (XFA `"code2Of5Matrix"`), five alternating elements,
    /// two wide.
    Matrix2Of5,
    /// Code 93 (XFA `"code93"`), basic alphabet plus extended ASCII.
    Code93,
    /// Code 11 (XFA `"code11"`), digits and dash with mod-11 checks.
    Code11,
    /// Code 49 (XFA `"code49"`), stacked ANSI/AIM BC6 rows.
    Code49,
    /// UPC-A (XFA `"upcA"`), 12 digits including the check digit.
    UpcA,
    /// A type no painter implements yet.
    Other,
}

impl XfaBarcodeKind {
    /// pdfium looks the XFA `type` string up by its lowercase hash
    /// (FX_HashCode_GetLoweredW, xfa/fxfa/cxfa_ffbarcode.cpp:129-137), so the
    /// match is case-insensitive.  `"code128"` and `"code128B"` both select
    /// a Code Set B writer (fxbarcode/cfx_barcode.cpp:35-39), while
    /// `"code128C"` selects the Code Set C writer (cfx_barcode.cpp:36-37).
    /// Code 39 is spelled
    /// `"code3Of9"` in XFA (xfa/fxfa/cxfa_ffbarcode.cpp:94).
    pub fn from_name(name: &str) -> Self {
        if name.eq_ignore_ascii_case("QRCode") {
            Self::QrCode
        } else if name.eq_ignore_ascii_case("pdf417") {
            Self::Pdf417
        } else if name.eq_ignore_ascii_case("dataMatrix") {
            Self::DataMatrix
        } else if name.eq_ignore_ascii_case("code128") || name.eq_ignore_ascii_case("code128B") {
            Self::Code128
        } else if name.eq_ignore_ascii_case("code128C") {
            Self::Code128C
        } else if name.eq_ignore_ascii_case("code128A") {
            Self::Code128A
        } else if name.eq_ignore_ascii_case("code3Of9") {
            Self::Code39
        } else if name.eq_ignore_ascii_case("code3Of9extended") {
            Self::Code39Extended
        } else if name.eq_ignore_ascii_case("ean13") {
            Self::Ean13
        } else if name.eq_ignore_ascii_case("ean8") {
            Self::Ean8
        } else if name.eq_ignore_ascii_case("upcA") {
            Self::UpcA
        } else if name.eq_ignore_ascii_case("codabar") {
            Self::Codabar
        } else if name.eq_ignore_ascii_case("code2Of5Interleaved") {
            Self::Interleaved2Of5
        } else if name.eq_ignore_ascii_case("code2Of5Standard") {
            Self::Standard2Of5
        } else if name.eq_ignore_ascii_case("code2Of5Industrial") {
            Self::Industrial2Of5
        } else if name.eq_ignore_ascii_case("code2Of5Matrix") {
            Self::Matrix2Of5
        } else if name.eq_ignore_ascii_case("code93") {
            Self::Code93
        } else if name.eq_ignore_ascii_case("code11") {
            Self::Code11
        } else if name.eq_ignore_ascii_case("code49") {
            Self::Code49
        } else {
            Self::Other
        }
    }
}

impl XfaBarcode {
    /// The symbology this spec asks the painter to encode.
    pub fn symbology(&self) -> XfaBarcodeKind {
        XfaBarcodeKind::from_name(&self.kind)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XfaTextAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XfaVerticalAlign {
    Top,
    Middle,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XfaEdgeStyle {
    Solid,
    Lowered,
    Raised,
    Etched,
    Engraved,
}

#[derive(Clone, Debug, PartialEq)]
pub struct XfaFont {
    pub family: String,
    pub size: f64,
    pub bold: bool,
    pub italic: bool,
    pub color: [u8; 4],
}

impl Default for XfaFont {
    fn default() -> Self {
        Self {
            family: String::new(),
            size: DEFAULT_FONT_SIZE,
            bold: false,
            italic: false,
            color: [0, 0, 0, 0xFF],
        }
    }
}

/// One positioned text run.  origin_x/baseline are in PDF user space;
/// baseline is the y coordinate a painter passes to a text shaper.
#[derive(Clone, Debug, PartialEq)]
pub struct XfaTextRun {
    /// caption, value or draw; useful for diffing against goldens.
    pub role: &'static str,
    pub text: String,
    pub rect: XfaBox,
    pub origin_x: f64,
    pub baseline: f64,
    pub font: XfaFont,
    pub align: XfaTextAlign,
    pub valign: XfaVerticalAlign,
    /// font size * 1.2, the XFA line step.
    pub line_height: f64,
    /// Extra advance per inter-word space for a justified line, in points.
    /// Zero on every non-justified run and on the last line of a paragraph.
    pub word_spacing: f64,
    /// Segments a line with embedded tabs paints as: (dx from `origin_x`, the
    /// tab-free segment text).  Empty for every line without a tab.  A tab
    /// jumps to the next stop instead of advancing by a space, so the painter
    /// and the writer draw each segment at `origin_x + dx`.  Tab lines are
    /// laid out left-aligned and are never justified.
    pub tabs: Vec<(f64, String)>,
    /// A fixed-h static leaf whose line runs past its box clips the paint to
    /// `rect`; every auto-height leaf and every fitted line leaves this false
    /// so their painter/writer bytes stay unchanged.
    pub clip: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct XfaItem {
    pub kind: XfaItemKind,
    pub name: String,
    /// Widget/border box in PDF user space.
    pub rect: XfaBox,
    pub fill: Option<[u8; 4]>,
    pub edge: Option<XfaEdgeStyle>,
    pub edge_thickness: f64,
    pub ui: Option<String>,
    pub bind: Option<String>,
    pub text: Option<XfaTextRun>,
    /// Barcode spec for `XfaItemKind::Barcode`; `None` for every other item.
    pub barcode: Option<XfaBarcode>,
    /// Image payload for `XfaItemKind::Image`; `None` for every other item.
    pub image: Option<XfaImage>,
}

impl XfaItem {
    fn border(name: &str, rect: XfaBox) -> Self {
        Self {
            kind: XfaItemKind::Border,
            name: name.to_string(),
            rect,
            fill: None,
            edge: Some(XfaEdgeStyle::Solid),
            edge_thickness: DEFAULT_EDGE_THICKNESS,
            ui: None,
            bind: None,
            text: None,
            barcode: None,
            image: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct XfaLayoutPage {
    pub page_number: u32,
    pub page_count: u32,
    pub width: f64,
    pub height: f64,
    pub page_area: String,
    pub items: Vec<XfaItem>,
    pub warnings: Vec<String>,
}

/// Measures a single line of text.  The spike uses an average-width
/// approximation; a painter should pass the real shaper.
pub trait TextMeasure {
    fn width(&self, text: &str, font: &XfaFont) -> f64;
}

/// Approximate width: 0.5 em per character.  Only used for centre/right
/// alignment in the standalone spike; never for left-aligned runs (the
/// origin is then independent of the font).
#[derive(Clone, Copy, Debug, Default)]
pub struct ApproxMeasure;

impl TextMeasure for ApproxMeasure {
    fn width(&self, text: &str, font: &XfaFont) -> f64 {
        text.chars().count() as f64 * font.size * 0.5
    }
}

/// Lays out page 1 of a form, using the page count the template's page set
/// resolves to (so a multi-page template still selects its first-page area).
pub fn layout(form: &XfaForm) -> Result<XfaLayoutPage, XfaError> {
    let count = page_count(form).unwrap_or(1);
    layout_page(form, 1, count, &ApproxMeasure)
}

/// Number of pages the template's page set resolves to before content flow:
/// one page, plus one for every flow sibling that carries
/// `<breakBefore targetType="pageArea">`.  Content that overflows a page area
/// is not counted because pagination is not implemented yet.
///
/// This is the page count the layout and the CLI use to select a pageArea by
/// `pagePosition`; the PDF page tree of a dynamic XFA document still has a
/// single placeholder page.
pub fn page_count(form: &XfaForm) -> Result<u32, XfaError> {
    let template = form
        .packet("template")
        .ok_or_else(|| XfaError::Malformed("no template packet".to_string()))?;
    let root = parse_xml(template)?;
    Ok(page_count_at(&root))
}

fn page_count_at(root: &El) -> u32 {
    let Some(form1) = root.find("subform", 3) else {
        return 1;
    };
    let body = form1
        .kids("subform")
        .find(|candidate| candidate.child("pageSet").is_none());
    let mut count = 1;
    for child in form1.kids("subform") {
        // The body starts the first page; a break on it resets to page 1
        // instead of adding a page (pdfium PrepareFirstPage).
        if body.is_some_and(|body| std::ptr::eq(body, child)) {
            continue;
        }
        if starts_new_page_area(child) {
            count += 1;
        }
    }
    count
}

/// True when `node` carries a `breakBefore` that starts a new page area.
fn starts_new_page_area(node: &El) -> bool {
    let Some(brk) = node.child("breakBefore") else {
        return false;
    };
    if brk.attr("targetType") != Some("pageArea") {
        return false;
    }
    // startNew defaults to 1 (start a new page).
    brk.attr("startNew")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(1)
        != 0
}

/// Lays out one page.  page_number is 1-based; page_count is the number
/// of pages the XFA page set resolves to for this document.
pub fn layout_page(
    form: &XfaForm,
    page_number: u32,
    page_count: u32,
    measure: &dyn TextMeasure,
) -> Result<XfaLayoutPage, XfaError> {
    layout_page_with_datasets(form, page_number, page_count, measure, false)
}

/// Like [layout_page], but optionally binds field values to the static
/// `datasets` packet.  Binding is opt-in so a default render keeps the
/// template value; `translate --xfa-datasets` turns it on after the packet
/// has been rewritten.
pub fn layout_page_with_datasets(
    form: &XfaForm,
    page_number: u32,
    page_count: u32,
    measure: &dyn TextMeasure,
    bind_datasets: bool,
) -> Result<XfaLayoutPage, XfaError> {
    layout_page_with_options(
        form,
        page_number,
        page_count,
        measure,
        bind_datasets,
        true,
        false,
    )
}

/// Like [layout_page_with_datasets], but with control over the pageArea's
/// own draw/field children ("page furniture").
///
/// The `layout` CLI commands and text extraction include them; the renderer
/// keeps last round's page-1 output until the multi-page slice validates the
/// furniture paint, so it passes `false`.
#[allow(clippy::too_many_arguments)]
pub fn layout_page_with_options(
    form: &XfaForm,
    page_number: u32,
    page_count: u32,
    measure: &dyn TextMeasure,
    bind_datasets: bool,
    include_page_area_furniture: bool,
    wrap_fixed: bool,
) -> Result<XfaLayoutPage, XfaError> {
    let template = form
        .packet("template")
        .ok_or_else(|| XfaError::Malformed("no template packet".to_string()))?;
    let mut root = parse_xml(template)?;
    inherit_fonts(&mut root, &XfaFont::default());
    let locale_set = form.packet("localeSet").map(parse_xml).transpose()?;
    let mut builder = new_builder(
        form,
        locale_set,
        measure,
        bind_datasets,
        include_page_area_furniture,
        wrap_fixed,
    );
    builder.run(&root, page_number.max(1), page_count.max(1))?;
    Ok(XfaLayoutPage {
        page_number: page_number.max(1),
        page_count: page_count.max(1),
        width: builder.page_width,
        height: builder.page_height,
        page_area: builder.page_area,
        items: builder.items,
        warnings: builder.warnings,
    })
}

/// Lays the whole form out as a sequence of pages, paginating the body flow at
/// top-level child boundaries.
///
/// The template page set still decides the minimum page count and the
/// pageArea each page selects (first / any / rest / last).  When the body does
/// not fit the first page's contentArea, the rest of the body continues on the
/// next page's contentArea; a body child is never split, and a single child
/// taller than a page is placed alone with a warning.  Body overflow past the
/// template page count reuses a "rest" area (then "any", then "last") and
/// warns.
pub fn layout_pages(form: &XfaForm) -> Result<Vec<XfaLayoutPage>, XfaError> {
    layout_pages_with_options(form, &ApproxMeasure, false, true, false)
}

/// Like [layout_pages], but with the painter's font measure, optional datasets
/// binding and control over the pageArea's own draw/field children.
pub fn layout_pages_with_options(
    form: &XfaForm,
    measure: &dyn TextMeasure,
    bind_datasets: bool,
    include_page_area_furniture: bool,
    wrap_fixed: bool,
) -> Result<Vec<XfaLayoutPage>, XfaError> {
    let template = form
        .packet("template")
        .ok_or_else(|| XfaError::Malformed("no template packet".to_string()))?;
    let mut root = parse_xml(template)?;
    inherit_fonts(&mut root, &XfaFont::default());
    let locale_set = form.packet("localeSet").map(parse_xml).transpose()?;
    let mut builder = new_builder(
        form,
        locale_set,
        measure,
        bind_datasets,
        include_page_area_furniture,
        wrap_fixed,
    );
    let mut pages = builder.run_pages(&root)?;
    let count = pages.len() as u32;
    for (index, page) in pages.iter_mut().enumerate() {
        page.page_number = index as u32 + 1;
        page.page_count = count;
    }
    Ok(pages)
}

fn new_builder<'a>(
    form: &'a XfaForm,
    locale_set: Option<El>,
    measure: &'a dyn TextMeasure,
    bind_datasets: bool,
    include_page_area_furniture: bool,
    wrap_fixed: bool,
) -> Builder<'a> {
    Builder {
        page_height: 792.0,
        page_width: 612.0,
        items: Vec::new(),
        warnings: Vec::new(),
        page_area: String::new(),
        measure,
        form,
        form_images: None,
        locale_set,
        default_locale: String::new(),
        datasets: if bind_datasets {
            form.dataset_values()
        } else {
            Vec::new()
        },
        dataset_tree: if bind_datasets {
            form.dataset_tree()
        } else {
            None
        },
        data_scope: None,
        instance_depth: 0,
        include_page_area_furniture,
        wrap_fixed,
        pending_table: None,
        pending_repeat: None,
        pending_fragment: None,
        runtime_values: BTreeMap::new(),
        runtime_instances: BTreeMap::new(),
        repeatable_paths: BTreeSet::new(),
        path: Vec::new(),
        excl_values: Vec::new(),
    }
}

fn collect_template_paths(
    node: &El,
    parent_path: &str,
    entries: &mut Vec<PathEntry>,
    seen: &mut BTreeSet<String>,
    repeatable: &mut BTreeSet<String>,
) {
    let own_name = node.attr("name").map(str::trim).unwrap_or("");
    let path = if own_name.is_empty() {
        parent_path.to_string()
    } else if parent_path.is_empty() {
        own_name.to_string()
    } else {
        format!("{parent_path}.{own_name}")
    };
    if !own_name.is_empty()
        && !path.is_empty()
        && matches!(
            node.name.as_str(),
            "field" | "draw" | "subform" | "exclGroup"
        )
        && seen.insert(path.clone())
    {
        entries.push(PathEntry::new(path.clone(), own_name.to_string()));
    }
    if node.name == "subform"
        && !own_name.is_empty()
        && !path.is_empty()
        && repeated_occur(node).is_some()
    {
        repeatable.insert(path.clone());
    }
    for child in &node.children {
        collect_template_paths(child, &path, entries, seen, repeatable);
    }
}

fn find_node_path(el: &El, target: &El, path: &mut Vec<PathSegment>) -> bool {
    let own_name = el.attr("name").map(str::trim).unwrap_or("");
    let pushed = if own_name.is_empty() {
        false
    } else {
        path.push(PathSegment {
            name: own_name.to_string(),
            index: None,
        });
        true
    };
    if std::ptr::eq(el, target) {
        return true;
    }
    for child in &el.children {
        if find_node_path(child, target, path) {
            return true;
        }
    }
    if pushed {
        path.pop();
    }
    false
}

fn node_path_prefix(template: &El, target: &El) -> Vec<PathSegment> {
    let mut path = Vec::new();
    if find_node_path(template, target, &mut path) {
        path
    } else {
        Vec::new()
    }
}

fn normalize_runtime_values(
    raw: &BTreeMap<String, String>,
    entries: &[PathEntry],
    repeatable: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (key, value) in raw {
        if let Some(canonical) = canonicalize_path(key, entries, "", repeatable) {
            out.insert(canonical, value.clone());
        }
    }
    out
}

fn normalize_runtime_instances(
    raw: &BTreeMap<String, usize>,
    entries: &[PathEntry],
    repeatable: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for (key, count) in raw {
        if let Some(canonical) = canonicalize_path(key, entries, "", repeatable) {
            out.insert(canonical, (*count).min(256));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// XML tree

#[derive(Clone, Debug)]
pub(crate) struct El {
    pub(crate) name: String,
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) text: String,
    pub(crate) children: Vec<El>,
    /// Font resolved from this node's own <font> plus its ancestors; filled by
    /// [inherit_fonts] before layout so inheritable XFA font properties reach
    /// every leaf.
    font: XfaFont,
}

impl El {
    pub(crate) fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn child(&self, name: &str) -> Option<&El> {
        self.children.iter().find(|child| child.name == name)
    }

    pub(crate) fn kids<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a El> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// First descendant with name, breadth-limited to keep the walk cheap.
    fn find(&self, name: &str, depth: usize) -> Option<&El> {
        if self.name == name {
            return Some(self);
        }
        if depth == 0 {
            return None;
        }
        for child in &self.children {
            if let Some(found) = child.find(name, depth - 1) {
                return Some(found);
            }
        }
        None
    }

    pub(crate) fn all_text(&self) -> String {
        let mut out = self.text.clone();
        for child in &self.children {
            out.push_str(&child.all_text());
        }
        out
    }
}

fn local_name(name: &str) -> String {
    name.to_string()
}

fn element_attrs(event: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    event
        .attributes()
        .flatten()
        .filter_map(|attribute| {
            let key = local_name(attribute.key.local_name().into_inner());
            let value = attribute
                .normalized_value(XmlVersion::Explicit1_0)
                .ok()?
                .into_owned();
            Some((key, value))
        })
        .collect()
}

pub(crate) fn parse_xml(xml: &str) -> Result<El, XfaError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<El> = Vec::new();
    let mut root: Option<El> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => stack.push(El {
                name: local_name(event.local_name().into_inner()),
                attrs: element_attrs(&event),
                text: String::new(),
                children: Vec::new(),
                font: XfaFont::default(),
            }),
            Ok(Event::Empty(event)) => {
                let el = El {
                    name: local_name(event.local_name().into_inner()),
                    attrs: element_attrs(&event),
                    text: String::new(),
                    children: Vec::new(),
                    font: XfaFont::default(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(el);
                } else if root.is_none() {
                    root = Some(el);
                }
            }
            Ok(Event::Text(text)) => {
                if let Some(current) = stack.last_mut() {
                    current.text.push_str(text.into_inner().as_ref());
                }
            }
            Ok(Event::CData(text)) => {
                if let Some(current) = stack.last_mut() {
                    current.text.push_str(text.into_inner().as_ref());
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                if let Some(current) = stack.last_mut() {
                    match reference.resolve_char_ref() {
                        Ok(Some(character)) => current.text.push(character),
                        _ => {
                            current.text.push('&');
                            current.text.push_str(reference.as_ref());
                            current.text.push(';');
                        }
                    }
                }
            }
            Ok(Event::End(_)) => {
                if let Some(el) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(el);
                    } else if root.is_none() {
                        root = Some(el);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                return Err(XfaError::Malformed(format!("template XML: {error}")));
            }
            _ => {}
        }
    }
    root.ok_or_else(|| XfaError::Malformed("empty template packet".to_string()))
}

/// Collects every `<value><image>` in a form packet, keyed by the element
/// path below `<form>` (e.g. `form1.photo`).  The first `<image>` child of a
/// `<value>` is the one pdfium's `GetImageIfExists()` would read
/// (cxfa_node.cpp:3316-3319); later siblings are ignored.  Walking element
/// names rather than `name` attributes matches how XFA form packets mirror
/// the template's SOM hierarchy.
fn collect_form_images(el: &El, path: &mut Vec<String>, out: &mut Vec<FormImage>) {
    for child in &el.children {
        if child.name == "value" {
            if let Some(image) = child.child("image") {
                out.push(FormImage {
                    path: path.join("."),
                    image: image.clone(),
                });
            }
        }
        path.push(child.name.clone());
        collect_form_images(child, path, out);
        path.pop();
    }
}

// ---------------------------------------------------------------------------
// Units and colours

fn parse_measure(value: &str) -> Option<f64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let split = value
        .find(|ch: char| ch.is_ascii_alphabetic())
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let number: f64 = number.trim().parse().ok()?;
    match unit.trim() {
        "" | "pt" => Some(number),
        "in" => Some(number * 72.0),
        "mm" => Some(number * 72.0 / 25.4),
        "cm" => Some(number * 72.0 / 2.54),
        "px" => Some(number * 0.75),
        "pc" => Some(number * 12.0),
        _ => None,
    }
}

fn measure_attr(el: &El, name: &str) -> Option<f64> {
    el.attr(name).and_then(parse_measure)
}

/// Alignment a tab stop gives the text that follows it.
///
/// pdfium parses `para/tabStops` as alignment/location pairs
/// (cxfa_textparser.cpp GetTabstops) and shifts the piece after the tab by its
/// half width, full width or decimal prefix in cxfa_textlayout.cpp DoTabstops.
/// The one-letter XFA spellings (`l`, `r`, `c`, `d`) and the trailing-letter
/// form (`36ptl`) resolve to the same values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabAlign {
    Left,
    Right,
    Center,
    Decimal,
}

/// One resolved tab stop: a position measured from the line origin, plus the
/// alignment of the text that starts there.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TabStop {
    pos: f64,
    align: TabAlign,
}

/// Resolved tab stop geometry for a paragraph.  Positions are distances from
/// the line origin (the left edge text starts at).
///
/// XFA declares `para/tabDefault` (the repeating interval) and
/// `para/tabStops` (an explicit list).  pdf.js reads tabStops as alternating
/// alignment and measurement tokens (template.js Para), so `left 36pt right
/// 72pt` and a bare `36 72` list both resolve.  Alignment applies to the
/// explicit stop that follows it; implicit stops are always left-aligned.
#[derive(Clone, Debug, PartialEq)]
struct TabStops {
    /// Distance between implicit stops when no explicit stop lies ahead.
    interval: f64,
    /// Explicit stops, ascending.  Empty when only tabDefault applies.
    explicit: Vec<TabStop>,
}

impl TabStops {
    /// Next stop after `pen` and the alignment it carries.  A stop at exactly
    /// `pen` is passed: consecutive tabs move on (pdfium's positioned tabs use
    /// a strict upper bound, so A\t\tB puts B two stops on).  Past the last
    /// explicit stop the repeating interval applies, left-aligned.
    fn next(&self, pen: f64) -> (f64, TabAlign) {
        if let Some(stop) = self.explicit.iter().find(|stop| stop.pos > pen + 1e-6) {
            return (stop.pos, stop.align);
        }
        let base = self.explicit.last().map(|stop| stop.pos).unwrap_or(0.0);
        let interval = self.interval.max(1e-6);
        let steps = ((pen.max(base) - base) / interval).floor() + 1.0;
        (base + steps * interval, TabAlign::Left)
    }

    /// Advance from a pen at `pen` to the next stop.  Line breaking uses this
    /// left-aligned reach (pdfium's break engine advances the tab to the stop
    /// in cfgas_rtfbreak.cpp AppendChar_Tab and only shifts the following
    /// piece afterwards), so wrapped lines keep the existing rule.
    fn advance(&self, pen: f64) -> f64 {
        (self.next(pen).0 - pen).max(0.0)
    }
}

/// Tab stops a paragraph declares: tabStops wins, tabDefault else 0.5in.
fn para_tab_stops(para: Option<&El>) -> TabStops {
    let interval = para
        .and_then(|p| measure_attr(p, "tabDefault"))
        .filter(|value| *value > 0.0)
        .unwrap_or(DEFAULT_TAB_STOP);
    let mut explicit: Vec<TabStop> = para
        .and_then(|p| p.attr("tabStops"))
        .map(parse_tab_stop_list)
        .unwrap_or_default();
    explicit.sort_by(|a, b| {
        a.pos
            .partial_cmp(&b.pos)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    explicit.dedup_by(|a, b| (a.pos - b.pos).abs() < 1e-6);
    TabStops { interval, explicit }
}

/// Alignment word or letter at the start of a tabStops token.
fn tab_align_word(token: &str) -> Option<TabAlign> {
    match token {
        "left" | "l" => Some(TabAlign::Left),
        "right" | "r" => Some(TabAlign::Right),
        "center" | "centre" | "c" => Some(TabAlign::Center),
        "decimal" | "d" => Some(TabAlign::Decimal),
        _ => None,
    }
}

/// Byte offset of the decimal separator that anchors a decimal-aligned tab
/// piece: the ASCII point plus the fullwidth/small full stops and Arabic
/// decimal separator used by CJK and RTL numeric text.
fn decimal_separator_offset(piece: &str) -> Option<usize> {
    piece
        .char_indices()
        .find(|(_, ch)| matches!(ch, '.' | '．' | '﹒' | '٫'))
        .map(|(index, _)| index)
}

/// Parse a tabStops attribute.  A measurement takes the alignment word that
/// precedes it (left when none does) or a trailing l/r/c/d letter such as
/// `36ptl`; other tokens are ignored.
fn parse_tab_stop_list(value: &str) -> Vec<TabStop> {
    let mut stops = Vec::new();
    let mut align = TabAlign::Left;
    for token in value.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if let Some(word) = tab_align_word(&lower) {
            align = word;
            continue;
        }
        if let Some(pos) = parse_measure(token) {
            stops.push(TabStop { pos, align });
            align = TabAlign::Left;
            continue;
        }
        let trimmed = token.trim_end_matches(['l', 'L', 'r', 'R', 'c', 'C', 'd', 'D']);
        if trimmed.len() == token.len() {
            continue;
        }
        if let Some(pos) = parse_measure(trimmed) {
            let suffix = token[trimmed.len()..].to_ascii_lowercase();
            align = tab_align_word(&suffix).unwrap_or(TabAlign::Left);
            stops.push(TabStop { pos, align });
            align = TabAlign::Left;
        }
    }
    stops
}

fn parse_color(value: &str) -> Option<[u8; 4]> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    if value.contains(',') {
        let parts: Vec<&str> = value.split(',').map(str::trim).collect();
        if parts.len() == 3 {
            let r = parts[0].parse().ok()?;
            let g = parts[1].parse().ok()?;
            let b = parts[2].parse().ok()?;
            return Some([r, g, b, 0xFF]);
        }
    }
    parse_hex_color(value)
}

fn parse_hex_color(value: &str) -> Option<[u8; 4]> {
    if value.len() == 6 {
        let r = u8::from_str_radix(&value[0..2], 16).ok()?;
        let g = u8::from_str_radix(&value[2..4], 16).ok()?;
        let b = u8::from_str_radix(&value[4..6], 16).ok()?;
        return Some([r, g, b, 0xFF]);
    }
    if value.len() == 8 {
        let a = u8::from_str_radix(&value[0..2], 16).ok()?;
        let r = u8::from_str_radix(&value[2..4], 16).ok()?;
        let g = u8::from_str_radix(&value[4..6], 16).ok()?;
        let b = u8::from_str_radix(&value[6..8], 16).ok()?;
        return Some([r, g, b, a]);
    }
    None
}

// ---------------------------------------------------------------------------
// Layout

/// Top-left rectangle used while walking the template.
#[derive(Clone, Copy, Debug)]
struct Tr {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Tr {
    fn deflate(self, left: f64, top: f64, right: f64, bottom: f64) -> Self {
        Self {
            x: self.x + left,
            y: self.y + top,
            w: (self.w - left - right).max(0.0),
            h: (self.h - top - bottom).max(0.0),
        }
    }
}

/// `<occur>` bounds of a repeating subform.  `max = -1` is unbounded;
/// the XFA defaults are min=1, max=1, initial=1.
#[derive(Clone, Copy, Debug)]
struct Occur {
    min: usize,
    max: Option<usize>,
    initial: usize,
}

/// Occurrence of a subform that may repeat: more than one instance is allowed
/// (`max != 1`) or more than one is created up front (`initial > 1`).
/// Whether a template subform carries an `<occur>` that permits or creates
/// more than one instance.  Shared with script path resolution so indexed
/// SOM paths bind to repeated containers.
pub(crate) fn node_is_repeatable_subform(subform: &El) -> bool {
    repeated_occur(subform).is_some()
}

fn repeated_occur(subform: &El) -> Option<Occur> {
    let occur = subform.child("occur")?;
    let number = |attr: &str| {
        occur
            .attr(attr)
            .and_then(|value| value.trim().parse::<f64>().ok())
    };
    let min = number("min").unwrap_or(1.0).max(0.0) as usize;
    let initial = number("initial").unwrap_or(1.0).max(0.0) as usize;
    let max = match number("max").unwrap_or(1.0) {
        value if value < 0.0 => None,
        value => Some(value as usize),
    };
    (max != Some(1) || initial > 1).then_some(Occur { min, max, initial })
}

/// Public-within-crate view of a repeated subform's `<occur>` bounds:
/// `(min, max, initial)`.  `max = None` is unbounded.  Used by the script
/// runtime to materialise repeated SOM instances without duplicating layout
/// policy.
pub(crate) fn subform_occurrence_bounds(subform: &El) -> Option<(usize, Option<usize>, usize)> {
    repeated_occur(subform).map(|occur| (occur.min, occur.max, occur.initial))
}

/// Direct flow children of a container, in template order.  A repeated
/// instance splits at these boundaries only: a table/repeat/subform child
/// stays one atomic item.
fn flow_children(container: &El) -> Vec<&El> {
    container
        .children
        .iter()
        .filter(|child| {
            matches!(
                child.name.as_str(),
                "field" | "draw" | "subform" | "exclGroup"
            )
        })
        .collect()
}

/// Whether a repeated instance can be split at its direct-child boundaries.
/// Only a `tb` container with flow children qualifies: a child that carries
/// its own `y` is absolutely positioned inside the instance, so moving it to
/// another page would change its meaning, and `table`/`row` own their child
/// geometry.
fn instance_splittable(subform: &El) -> bool {
    if !matches!(subform.attr("layout"), None | Some("tb")) {
        return false;
    }
    let children = flow_children(subform);
    !children.is_empty()
        && children
            .iter()
            .all(|child| measure_attr(child, "y").is_none())
}

struct TextMeta<'a> {
    role: &'static str,
    align: &'a str,
    valign: &'a str,
}

/// One `<value><image>` found in the form packet.  The `path` is the chain
/// of element names below `<form>` (e.g. `form1.photo`), so a template field
/// can claim it by name — the same rule `dataset_value` uses for text.
#[derive(Clone, Debug)]
struct FormImage {
    path: String,
    image: El,
}

struct Builder<'a> {
    page_width: f64,
    page_height: f64,
    items: Vec<XfaItem>,
    warnings: Vec<String>,
    page_area: String,
    measure: &'a dyn TextMeasure,
    /// The form that owns the packets.  Kept so the form packet is only
    /// parsed when a template field actually carries an image (see
    /// [`Self::ensure_form_images`]).
    form: &'a XfaForm,
    /// Lazily parsed form-packet image overrides: `None` means the packet
    /// has not been read yet, `Some` is the (possibly empty) entry list.
    form_images: Option<Vec<FormImage>>,
    /// Parsed localeSet packet, used for the display picture of date/time
    /// values (CXFA_Node::GetPictureContent, cxfa_node.cpp:5041).
    locale_set: Option<El>,
    /// Inherited locale for nodes without a locale attribute.
    default_locale: String,
    /// Static `datasets` leaf values.  A field bound to one of these shows
    /// the data value instead of the template `<value>` (XFA data binding).
    datasets: Vec<crate::XfaFieldValue>,
    /// The same packet as a tree, keeping order and repeated sibling
    /// elements; repeated subforms bind each instance to its own node.
    dataset_tree: Option<crate::XfaDatasetNode>,
    /// Datasets element the container being walked binds into.
    data_scope: Option<crate::XfaDatasetNode>,
    /// Depth of repeated-instance scopes.  Inside one, a value missing from
    /// the instance node means unbound, never "first leaf of that name
    /// anywhere in the packet".
    instance_depth: usize,
    /// Whether to lay out the pageArea's own draw/field children.
    include_page_area_furniture: bool,
    /// Wrap static text that carries an explicit h instead of clamping it to
    /// one line.  Opt-in: the substitute faces can measure a few percent
    /// wider than the golden's XFA font map, so the default keeps the old
    /// one-line geometry.
    wrap_fixed: bool,
    /// Rows of a fragmented table that did not fit and continue at the top
    /// of the next column/page.  Only the single-column body flow sets it.
    pending_table: Option<PendingTable>,
    /// Instances of a repeated subform that did not fit and continue at the
    /// top of the next page/column.  Only the body flow sets it.
    pending_repeat: Option<PendingRepeat>,
    /// Tail of one repeated instance that was split at a direct-child
    /// boundary; it continues before any remaining whole instance.  Only the
    /// body flow sets it.
    pending_fragment: Option<PendingFragment>,
    /// Runtime values normalized to canonical indexed SOM paths.
    runtime_values: BTreeMap<String, String>,
    /// Runtime repeated-subform instance counts normalized to SOM paths.
    runtime_instances: BTreeMap<String, usize>,
    /// Canonical paths of template nodes that carry an `<occur>` repeat.
    repeatable_paths: BTreeSet<String>,
    /// SOM path of the node currently being laid out.
    path: Vec<PathSegment>,
    /// Runtime rawValue of enclosing exclGroup containers, if any.
    excl_values: Vec<Option<String>>,
}

/// One planned cell in a table row: its grid column and spans.
#[derive(Clone, Debug)]
struct TablePlacedCell {
    cell: El,
    column: usize,
    col_span: usize,
    row_span: usize,
}

/// One row kept for a table fragment: the element plus its placed cells.
#[derive(Clone, Debug)]
struct TableRowPlan {
    row: El,
    cells: Vec<TablePlacedCell>,
}

/// The tail of a table that continues on the next page.  The data scope is
/// the one the table was bound in; the continuation runs outside
/// `walk_tb_child`, so it has to restore that scope explicitly.
#[derive(Clone, Debug)]
struct PendingTable {
    table_name: String,
    rows: Vec<TableRowPlan>,
    columns: Vec<f64>,
    scope: Option<XfaDatasetNode>,
    path: Vec<PathSegment>,
    leader: Option<TableRowPlan>,
    leader_height: f64,
}

/// The tail of a repeated subform that continues on the next page.  Each
/// instance is one atomic flow item; the x, width and pitch of the first page
/// carry over so every page repeats look the same, and the remaining
/// instances bind to the same dataset nodes they would have on page one.
#[derive(Clone, Debug)]
struct PendingRepeat {
    subform: El,
    path: Vec<PathSegment>,
    /// Flow geometry of the subform: x and width are reused, y is the first
    /// page's start (continuation pages restart at the content area top).
    pos: Tr,
    /// Left edge of the column the fragment started in.  A continuation in
    /// another column keeps the instance offset relative to that column.
    column_x: f64,
    y_offset: f64,
    instances: Vec<XfaDatasetNode>,
    /// Total instances to place (data count or an occur bound), which can be
    /// larger than the data nodes when occur min pads blank instances.
    count: usize,
    next: usize,
    pitch: f64,
}

/// The tail of one repeated instance that was split at a direct-child
/// boundary.  The instance keeps its x, width and data binding; only its
/// children's flow position moves to the top of the next page/column.
#[derive(Clone, Debug)]
struct PendingFragment {
    subform: El,
    path: Vec<PathSegment>,
    /// Instance flow geometry: x and width are reused, y is unused (the
    /// continuation restarts at the content area top).
    pos: Tr,
    /// Left edge of the column the instance started in.
    column_x: f64,
    y_offset: f64,
    /// Data node the instance binds to, so its children keep their values.
    data: Option<crate::XfaDatasetNode>,
    /// Index of the first direct flow child not placed yet.
    next_child: usize,
}

impl<'a> Builder<'a> {
    fn prepare_template(&mut self, template: &El) {
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        let mut repeatable = BTreeSet::new();
        collect_template_paths(template, "", &mut entries, &mut seen, &mut repeatable);
        self.runtime_values =
            normalize_runtime_values(&self.form.runtime_values, &entries, &repeatable);
        self.runtime_instances = normalize_runtime_instances(
            &self.form.runtime_instances,
            &entries,
            &repeatable,
        );
        self.repeatable_paths = repeatable;
    }

    fn push_path(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.path.push(PathSegment {
            name: trimmed.to_string(),
            index: None,
        });
        true
    }

    fn pop_path(&mut self) {
        self.path.pop();
    }

    fn set_top_index(&mut self, index: Option<usize>) -> Option<usize> {
        match self.path.last_mut() {
            Some(segment) => std::mem::replace(&mut segment.index, index),
            None => None,
        }
    }

    fn current_indexed_path(&self) -> String {
        format_som_path(&self.path)
    }

    fn run(&mut self, template: &El, page_number: u32, page_count: u32) -> Result<(), XfaError> {
        self.prepare_template(template);
        let page_set = template
            .find("pageSet", 4)
            .ok_or_else(|| XfaError::Malformed("template has no pageSet".to_string()))?;
        let areas: Vec<&El> = page_set.kids("pageArea").collect();
        if areas.is_empty() {
            return Err(XfaError::Malformed("pageSet has no pageArea".to_string()));
        }
        let (area, matched) = select_page_area(&areas, page_number, page_count)
            .ok_or_else(|| XfaError::Malformed("no pageArea for page 1".to_string()))?;
        if !matched {
            self.warn(format!(
                "page {page_number} of {page_count}: no pageArea matches pagePosition; using \"{}\"",
                area.attr("name").unwrap_or("")
            ));
        }

        let medium = area.child("medium");
        let short = medium
            .and_then(|m| measure_attr(m, "short"))
            .unwrap_or(612.0);
        let long = medium
            .and_then(|m| measure_attr(m, "long"))
            .unwrap_or(792.0);
        let content = area.child("contentArea");
        let cx = content.and_then(|c| measure_attr(c, "x")).unwrap_or(0.0);
        let cy = content.and_then(|c| measure_attr(c, "y")).unwrap_or(0.0);
        let cw = content.and_then(|c| measure_attr(c, "w")).unwrap_or(short);
        let ch = content.and_then(|c| measure_attr(c, "h")).unwrap_or(long);

        self.page_width = short;
        self.page_height = long;
        self.page_area = area.attr("name").unwrap_or("").to_string();

        // The body subform is the one that does not own the pageSet.
        let body = template
            .find("subform", 3)
            .and_then(|form1| {
                form1
                    .kids("subform")
                    .find(|candidate| candidate.child("pageSet").is_none())
            })
            .or_else(|| template.find("subform", 3));
        let Some(body) = body else {
            return Err(XfaError::Malformed(
                "template has no body subform".to_string(),
            ));
        };
        self.default_locale = body
            .attr("locale")
            .or_else(|| template.attr("locale"))
            .unwrap_or("en_US")
            .to_string();

        // The datasets root element (below `<xfa:data>`) is the data node
        // the body binds into; its name mirrors the form root (`form1`).
        // When the template body is named and the data tree carries that
        // wrapper (form1 > body > fields), bind into it; datasets that omit
        // the wrapper keep the root scope.
        self.data_scope = self.dataset_tree.clone();
        if let (Some(name), Some(root)) = (
            body.attr("name")
                .map(str::trim)
                .filter(|name| !name.is_empty()),
            self.data_scope.as_ref(),
        ) {
            if root.name != name {
                if let Some(child) = root.children.iter().find(|child| child.name == name) {
                    self.data_scope = Some(child.clone());
                }
            }
        }

        let body_area = Tr {
            x: cx,
            y: cy,
            w: cw,
            h: ch,
        };
        if body.find("script", 12).is_some() || template.find("script", 12).is_some() {
            self.warn("template contains scripts; FormCalc/JavaScript is not executed".to_string());
        }
        // Page furniture: a pageArea's own draw/field children repeat on
        // every page that selects that area.  Their x/y are page
        // coordinates (the golden PagePosition draws sit at x=0 origin),
        // so the walk starts at (0, 0) with the contentArea as the flow box.
        if self.include_page_area_furniture {
            let furniture_area = Tr {
                x: 0.0,
                y: 0.0,
                w: cw,
                h: ch,
            };
            self.path = node_path_prefix(template, area);
            self.walk_container(area, furniture_area);
            self.path.clear();
        }

        // Body flow is only laid out on page 1: splitting it at breakBefore
        // and continuing on later pages is the next pagination slice.
        if page_number <= 1 {
            self.path = node_path_prefix(template, body);
            self.walk_container(body, body_area);
            self.path.clear();
        } else {
            self.warn(format!(
                "page {page_number} of {page_count}: body content is not paginated; only the pageArea's own children are laid out"
            ));
        }
        Ok(())
    }

    /// Lays out every page, continuing the body flow across page areas.
    ///
    /// The template page set decides the minimum page count and which pageArea
    /// each page selects.  The body starts on page 1 and continues on the next
    /// page when the next top-level child does not fit the contentArea; a
    /// child is never split.  Pages past the template count reuse a rest/any/
    /// last area and warn.
    fn run_pages(&mut self, template: &El) -> Result<Vec<XfaLayoutPage>, XfaError> {
        self.prepare_template(template);
        let page_set = template
            .find("pageSet", 4)
            .ok_or_else(|| XfaError::Malformed("template has no pageSet".to_string()))?;
        let areas: Vec<&El> = page_set.kids("pageArea").collect();
        if areas.is_empty() {
            return Err(XfaError::Malformed("pageSet has no pageArea".to_string()));
        }
        let template_pages = page_count_at(template).max(1);

        // The body subform is the one that does not own the pageSet.
        let body = template
            .find("subform", 3)
            .and_then(|form1| {
                form1
                    .kids("subform")
                    .find(|candidate| candidate.child("pageSet").is_none())
            })
            .or_else(|| template.find("subform", 3));
        let Some(body) = body else {
            return Err(XfaError::Malformed(
                "template has no body subform".to_string(),
            ));
        };
        self.default_locale = body
            .attr("locale")
            .or_else(|| template.attr("locale"))
            .unwrap_or("en_US")
            .to_string();
        self.data_scope = self.dataset_tree.clone();

        let paginate = matches!(body.attr("layout"), None | Some("tb"));
        if !paginate {
            self.warn(format!(
                "body layout=\"{}\" is not paginated; laid out on page 1 only",
                body.attr("layout").unwrap_or("")
            ));
        }
        let children: Vec<&El> = if paginate {
            body.children
                .iter()
                .filter(|child| {
                    matches!(
                        child.name.as_str(),
                        "field" | "draw" | "subform" | "exclGroup"
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let has_scripts =
            body.find("script", 12).is_some() || template.find("script", 12).is_some();

        // A body margin insets the flow box on every page.  (Corpus bodies do
        // not carry one; this only moves a body that declares it.)
        let body_margin = body.child("margin");
        let body_inset = |side: &str| {
            body_margin
                .and_then(|margin| measure_attr(margin, side))
                .unwrap_or(0.0)
        };

        let body_prefix = node_path_prefix(template, body);
        let mut pages = Vec::new();
        let mut page_number = 1u32;
        let mut next_child = 0usize;
        loop {
            let overflow = page_number > template_pages;
            let (area, matched) = if overflow {
                select_overflow_area(&areas).ok_or_else(|| {
                    XfaError::Malformed("no pageArea for overflow page".to_string())
                })?
            } else {
                select_page_area(&areas, page_number, template_pages).ok_or_else(|| {
                    XfaError::Malformed(format!("no pageArea for page {page_number}"))
                })?
            };
            let name = area.attr("name").unwrap_or("");
            if overflow {
                self.warn(format!(
                    "body content exceeds the template's {template_pages} page(s); page {page_number} reuses pageArea \"{name}\""
                ));
            } else if !matched {
                self.warn(format!(
                    "page {page_number} of {template_pages}: no pageArea matches pagePosition; using \"{name}\""
                ));
            }

            let medium = area.child("medium");
            let short = medium
                .and_then(|m| measure_attr(m, "short"))
                .unwrap_or(612.0);
            let long = medium
                .and_then(|m| measure_attr(m, "long"))
                .unwrap_or(792.0);
            let content = area.child("contentArea");
            let cx = content.and_then(|c| measure_attr(c, "x")).unwrap_or(0.0);
            let cy = content.and_then(|c| measure_attr(c, "y")).unwrap_or(0.0);
            let cw = content.and_then(|c| measure_attr(c, "w")).unwrap_or(short);
            let ch = content.and_then(|c| measure_attr(c, "h")).unwrap_or(long);
            self.page_width = short;
            self.page_height = long;
            self.page_area = name.to_string();

            if page_number == 1 && has_scripts {
                self.warn(
                    "template contains scripts; FormCalc/JavaScript is not executed".to_string(),
                );
            }
            // Page furniture: a pageArea's own draw/field children repeat on
            // every page that selects that area, laid out from (0, 0) with
            // the contentArea as the flow box.
            if self.include_page_area_furniture {
                let furniture_area = Tr {
                    x: 0.0,
                    y: 0.0,
                    w: cw,
                    h: ch,
                };
                self.path = node_path_prefix(template, area);
                self.walk_container(area, furniture_area);
                self.path.clear();
            }
            self.path = body_prefix.clone();

            let flow = Tr {
                x: cx,
                y: cy,
                w: cw,
                h: ch,
            }
            .deflate(
                body_inset("leftInset"),
                body_inset("topInset"),
                body_inset("rightInset"),
                body_inset("bottomInset"),
            );

            if !paginate && page_number == 1 {
                self.path = body_prefix.clone();
                self.walk_container(body, flow);
            }

            // A tb body with columnCount > 1 fills a column top to bottom,
            // then continues at the top of the next column; only when every
            // column is full does the flow move to the next page.  A single
            // column keeps the original page-area geometry.
            let columns = self.column_flow(body, flow).unwrap_or_else(|| vec![flow]);
            // Tables and repeated instances split inside a column just as they
            // do in a single-column page flow.
            let split_table = true;
            let mut column = 0usize;
            // Whether this column already holds content (body child or a
            // table fragment).  A child that does not fit then moves to the
            // next column/page instead of being placed overflowing.
            let mut column_started = false;
            let mut cursor_y = columns[0].y;
            while next_child < children.len()
                || self.pending_table.is_some()
                || self.pending_repeat.is_some()
                || self.pending_fragment.is_some()
            {
                let column_area = columns[column];

                if self.pending_fragment.is_some() {
                    // The tail of a split repeated instance continues before
                    // any remaining instance of the same stack.
                    let (next_cursor, done) = self.flush_pending_fragment(column_area, cursor_y);
                    if !done {
                        if column + 1 < columns.len() {
                            column += 1;
                            column_started = false;
                            cursor_y = columns[column].y;
                            continue;
                        }
                        break;
                    }
                    cursor_y = next_cursor;
                    column_started = true;
                    continue;
                }

                if self.pending_repeat.is_some() {
                    // A repeated subform's remaining instances come first on
                    // this column/page, before any following body child.
                    let (next_cursor, _done, page_full) =
                        self.flush_pending_repeat(column_area, cursor_y, split_table);
                    if page_full {
                        if column + 1 < columns.len() {
                            column += 1;
                            column_started = false;
                            cursor_y = columns[column].y;
                            continue;
                        }
                        break;
                    }
                    cursor_y = next_cursor;
                    column_started = true;
                    continue;
                }

                if self.pending_table.is_some() {
                    // A fragmented table's tail comes first on this
                    // column/page, before any following body child.
                    let (next_cursor, done) = self.flush_pending_table(column_area);
                    if !done {
                        if column + 1 < columns.len() {
                            column += 1;
                            column_started = false;
                            cursor_y = columns[column].y;
                            continue;
                        }
                        break;
                    }
                    cursor_y = next_cursor;
                    column_started = true;
                    continue;
                }

                let item_mark = self.items.len();
                let warning_mark = self.warnings.len();
                let (next_cursor, bottom) = self.walk_tb_child(
                    children[next_child],
                    column_area,
                    cursor_y,
                    split_table,
                    !column_started,
                    true,
                );
                let used = bottom - column_area.y;
                if used > column_area.h + 1e-6 {
                    if column_started {
                        // Undo the probe and try the same child at the top of
                        // the next column, or start a new page when full.
                        self.items.truncate(item_mark);
                        self.warnings.truncate(warning_mark);
                        if column + 1 < columns.len() {
                            column += 1;
                            column_started = false;
                            cursor_y = columns[column].y;
                            continue;
                        }
                        break;
                    }
                    // A single child taller than a column: place it alone
                    // and continue on the next column/page rather than
                    // splitting it.
                    let what = if columns.len() > 1 {
                        "column"
                    } else {
                        "content area"
                    };
                    self.warn(format!(
                        "body item \"{}\" is {used:.2}pt tall, taller than the {:.2}pt {what}; placed without splitting",
                        children[next_child].attr("name").unwrap_or(""),
                        column_area.h
                    ));
                    next_child += 1;
                    if column + 1 < columns.len() {
                        column += 1;
                        column_started = false;
                        cursor_y = columns[column].y;
                        continue;
                    }
                    break;
                }
                next_child += 1;
                cursor_y = next_cursor;
                column_started = true;
                if self.pending_table.is_some() {
                    // Table fragments are consecutive: the rest starts at the
                    // top of the next column/page, so end this one here.
                    if column + 1 < columns.len() {
                        column += 1;
                        column_started = false;
                        cursor_y = columns[column].y;
                        continue;
                    }
                    break;
                }
                if self.pending_repeat.is_some() || self.pending_fragment.is_some() {
                    // Instance stacks are consecutive too: the remaining
                    // instances (or a split instance's tail) continue at the
                    // top of the next page.
                    if column + 1 < columns.len() {
                        column += 1;
                        column_started = false;
                        cursor_y = columns[column].y;
                        continue;
                    }
                    break;
                }
            }

            pages.push(XfaLayoutPage {
                page_number,
                page_count: 0,
                width: self.page_width,
                height: self.page_height,
                page_area: self.page_area.clone(),
                items: std::mem::take(&mut self.items),
                warnings: std::mem::take(&mut self.warnings),
            });
            if next_child >= children.len()
                && self.pending_table.is_none()
                && self.pending_repeat.is_none()
                && self.pending_fragment.is_none()
                && page_number >= template_pages
            {
                break;
            }
            page_number += 1;
        }
        Ok(pages)
    }

    fn warn(&mut self, message: String) {
        if !self.warnings.contains(&message) {
            self.warnings.push(message);
        }
    }

    /// Lays one container out.  The container's own `layout` decides how
    /// its children stack: `tb` (the default) keeps the existing cursor
    /// behaviour, `table` and `row` own their child geometry, and a layout
    /// this slice does not implement falls back to `tb` with a warning.
    fn walk_container(&mut self, container: &El, area: Tr) -> f64 {
        let pushed = if container.name == "exclGroup" {
            let value = self.runtime_lookup_path(&self.current_indexed_path());
            self.excl_values.push(value);
            true
        } else {
            false
        };
        let result = self.walk_container_inner(container, area);
        if pushed {
            self.excl_values.pop();
        }
        result
    }

    fn walk_container_inner(&mut self, container: &El, area: Tr) -> f64 {
        match container.attr("layout") {
            None | Some("tb") => {}
            Some("table") => return self.layout_table(container, area, false, false),
            Some("row") => return self.layout_row(container, area, None),
            Some("position") => return self.layout_position(container, area),
            Some("lr-tb") => return self.layout_lr_tb(container, area),
            Some("rl-tb") => return self.layout_rl_tb(container, area),
            Some("tb-rl") => return self.layout_tb_rl(container, area),
            Some(other) => {
                self.warn(format!(
                    "layout=\"{other}\" is not implemented; laid out as tb without wrapping"
                ));
            }
        }
        self.walk_tb(container, area)
    }

    fn layout_rl_tb(&mut self, container: &El, area: Tr) -> f64 {
        let margin = container.child("margin");
        let inset = |side: &str| margin.and_then(|m| measure_attr(m, side)).unwrap_or(0.0);
        let inset_top = inset("topInset");
        let inset_bottom = inset("bottomInset");
        let area = area.deflate(
            inset("leftInset"),
            inset_top,
            inset("rightInset"),
            inset_bottom,
        );
        let mut cursor_x = area.x + area.w;
        let mut cursor_y = area.y;
        let mut row_height = 0.0f64;
        for child in &container.children {
            match child.name.as_str() {
                "field" | "draw" | "subform" | "exclGroup" => {}
                _ => continue,
            }
            let child_width = measure_attr(child, "w").unwrap_or(area.w).max(0.0);
            if child_width <= cursor_x - area.x {
                // fits on the current row
            } else if cursor_x < area.x + area.w {
                cursor_x = area.x + area.w;
                cursor_y += row_height;
                row_height = 0.0;
            }
            let child_area = Tr {
                x: cursor_x - child_width,
                y: cursor_y,
                w: child_width,
                h: area.h - (cursor_y - area.y),
            };
            let (_, bottom) =
                self.walk_tb_child(child, child_area, cursor_y, false, false, false);
            let height = (bottom - cursor_y).max(0.0);
            if height > row_height {
                row_height = height;
            }
            cursor_x -= child_width;
            if area.x - cursor_x > 1e-6 {
                self.warn(format!(
                    "container \"{}\" rl-tb content exceeds width {:.2}pt",
                    container.attr("name").unwrap_or(""),
                    area.w
                ));
            }
        }
        cursor_y + row_height - area.y + inset_top + inset_bottom
    }

    /// Lays out one flow child at `cursor_y` and returns the new cursor plus
    /// the child's bottom edge relative to the container's top.  Pagination
    /// uses the bottom to decide whether the child still fits the page.
    ///
    /// `split_flow` is set only by the single-column body flow: it lets a
    /// table split at row boundaries and a repeated instance split at its
    /// direct-child boundaries.
    fn walk_tb_child(
        &mut self,
        child: &El,
        area: Tr,
        cursor_y: f64,
        split_flow: bool,
        at_flow_top: bool,
        paginate_repeat: bool,
    ) -> (f64, f64) {
        let pushed = if matches!(
            child.name.as_str(),
            "field" | "draw" | "subform" | "exclGroup"
        ) {
            self.push_path(child.attr("name").unwrap_or(""))
        } else {
            false
        };
        let result = self.walk_tb_child_inner(
            child,
            area,
            cursor_y,
            split_flow,
            at_flow_top,
            paginate_repeat,
        );
        if pushed {
            self.pop_path();
        }
        result
    }

    fn walk_tb_child_inner(
        &mut self,
        child: &El,
        area: Tr,
        cursor_y: f64,
        split_flow: bool,
        at_flow_top: bool,
        paginate_repeat: bool,
    ) -> (f64, f64) {
        let explicit_x = measure_attr(child, "x");
        let explicit_y = measure_attr(child, "y");
        let x = explicit_x.map(|v| area.x + v).unwrap_or(area.x);
        let y = explicit_y.map(|v| area.y + v).unwrap_or(cursor_y);
        let w = measure_attr(child, "w").unwrap_or(area.w);
        let explicit_h = measure_attr(child, "h");
        let h = explicit_h.unwrap_or(0.0);
        let mut cursor = cursor_y;
        let bottom;
        if child.name == "subform" || child.name == "exclGroup" {
            let pos = Tr { x, y, w, h };
            let inner = if h > 0.0 {
                pos
            } else {
                // Children of an auto-height container still lay out
                // against the remaining area (absolute children and
                // vAlign need a box); the container's own height is the
                // accumulated child height returned below, not this.
                Tr {
                    h: (area.h - (y - area.y)).max(0.0),
                    ..pos
                }
            };
            if child.name == "subform" {
                if let Some(occur) = repeated_occur(child) {
                    // Only the body flow paginates a repeated subform, and
                    // only when the instance stack follows the flow (an
                    // explicit y is an absolute placement, kept atomic).
                    let (next, bottom) = if paginate_repeat {
                        self.walk_repeated_paged(
                            child,
                            pos,
                            area,
                            occur,
                            split_flow,
                            explicit_y.unwrap_or(0.0),
                        )
                    } else {
                        let total = self.walk_repeated(child, pos, area, occur);
                        (y + total, y + total)
                    };
                    if explicit_y.is_none() {
                        cursor = next;
                    }
                    return (cursor, bottom);
                }
            }
            // A subform/exclGroup binds to the same-named data element
            // below the current scope, so a field inside it resolves
            // inside that element.  An unnamed wrapper keeps the parent
            // scope; a name the data does not carry leaves the container
            // unbound (fields fall back to their template value).
            let saved = match child.attr("name") {
                Some(name) => {
                    let scope = self
                        .data_scope
                        .as_ref()
                        .and_then(|scope| scope.children_named(name).next())
                        .cloned();
                    std::mem::replace(&mut self.data_scope, scope)
                }
                // An unnamed wrapper keeps the parent's data scope.
                None => self.data_scope.take(),
            };
            let consumed = if split_flow
                && child.attr("layout") == Some("table")
                && repeated_occur(child).is_none()
            {
                self.layout_table(child, inner, true, at_flow_top)
            } else {
                self.walk_container(child, inner)
            };
            self.data_scope = saved;
            let block = if h > 0.0 { h } else { consumed };
            bottom = y + block;
            if explicit_y.is_none() {
                // An explicit h keeps the declared height; otherwise the
                // parent cursor advances by what the container actually
                // consumed (table/row height or stacked tb children).
                cursor = y + block;
            }
        } else {
            // A leaf without h is as tall as its single line: the line
            // box plus its top/bottom margin insets.  A leaf with h keeps
            // the declared height.
            let leaf_h = explicit_h.unwrap_or_else(|| self.leaf_content_height(child, w));
            let pos = Tr { x, y, w, h: leaf_h };
            self.layout_leaf(child, pos);
            bottom = y + leaf_h;
            if explicit_y.is_none() {
                cursor = y + leaf_h;
            }
        }
        (cursor, bottom)
    }

    fn layout_position(&mut self, container: &El, area: Tr) -> f64 {
        let margin = container.child("margin");
        let inset = |side: &str| margin.and_then(|m| measure_attr(m, side)).unwrap_or(0.0);
        let inset_top = inset("topInset");
        let inset_bottom = inset("bottomInset");
        let area = area.deflate(
            inset("leftInset"),
            inset_top,
            inset("rightInset"),
            inset_bottom,
        );
        let mut bottom = area.y;
        for child in &container.children {
            match child.name.as_str() {
                "field" | "draw" | "subform" | "exclGroup" => {}
                _ => continue,
            }
            let (_, child_bottom) =
                self.walk_tb_child(child, area, area.y, false, false, false);
            bottom = bottom.max(child_bottom);
        }
        bottom - area.y + inset_top + inset_bottom
    }

    fn layout_tb_rl(&mut self, container: &El, area: Tr) -> f64 {
        let margin = container.child("margin");
        let inset = |side: &str| margin.and_then(|m| measure_attr(m, side)).unwrap_or(0.0);
        let inset_top = inset("topInset");
        let inset_bottom = inset("bottomInset");
        let area = area.deflate(
            inset("leftInset"),
            inset_top,
            inset("rightInset"),
            inset_bottom,
        );
        let mut column_right = area.x + area.w;
        let mut cursor_y = area.y;
        let mut column_width = 0.0f64;
        let mut total_height = 0.0f64;
        for child in &container.children {
            match child.name.as_str() {
                "field" | "draw" | "subform" | "exclGroup" => {}
                _ => continue,
            }
            let child_width = measure_attr(child, "w").unwrap_or(area.w).max(0.0);
            let estimated = match child.name.as_str() {
                "field" | "draw" => measure_attr(child, "h")
                    .unwrap_or_else(|| self.leaf_content_height(child, child_width)),
                _ => measure_attr(child, "h").unwrap_or(0.0),
            };
            if cursor_y > area.y && cursor_y + estimated > area.y + area.h + 1e-6 {
                column_right -= column_width;
                cursor_y = area.y;
                column_width = 0.0;
                if column_right < area.x - 1e-6 {
                    self.warn(format!(
                        "container \"{}\" tb-rl content exceeds width {:.2}pt",
                        container.attr("name").unwrap_or(""),
                        area.w
                    ));
                }
            }
            let child_area = Tr {
                x: column_right - child_width,
                y: cursor_y,
                w: child_width,
                h: area.h - (cursor_y - area.y),
            };
            let (_, bottom) =
                self.walk_tb_child(child, child_area, cursor_y, false, false, false);
            let height = (bottom - cursor_y).max(0.0);
            cursor_y += height;
            if child_width > column_width {
                column_width = child_width;
            }
            if cursor_y - area.y > total_height {
                total_height = cursor_y - area.y;
            }
            if cursor_y > area.y + area.h + 1e-6 {
                self.warn(format!(
                    "container \"{}\" tb-rl content exceeds height {:.2}pt",
                    container.attr("name").unwrap_or(""),
                    area.h
                ));
            }
        }
        total_height + inset_top + inset_bottom
    }

    fn layout_lr_tb(&mut self, container: &El, area: Tr) -> f64 {
        let margin = container.child("margin");
        let inset = |side: &str| margin.and_then(|m| measure_attr(m, side)).unwrap_or(0.0);
        let inset_top = inset("topInset");
        let inset_bottom = inset("bottomInset");
        let area = area.deflate(
            inset("leftInset"),
            inset_top,
            inset("rightInset"),
            inset_bottom,
        );
        let mut cursor_x = area.x;
        let mut cursor_y = area.y;
        let mut row_height = 0.0f64;
        for child in &container.children {
            match child.name.as_str() {
                "field" | "draw" | "subform" | "exclGroup" => {}
                _ => continue,
            }
            let child_width = measure_attr(child, "w").unwrap_or(area.w).max(0.0);
            if child_width <= area.w - (cursor_x - area.x) {
                // fits on the current row
            } else if cursor_x > area.x {
                cursor_x = area.x;
                cursor_y += row_height;
                row_height = 0.0;
            }
            let child_area = Tr {
                x: cursor_x,
                y: cursor_y,
                w: child_width,
                h: area.h - (cursor_y - area.y),
            };
            let (_, bottom) =
                self.walk_tb_child(child, child_area, cursor_y, false, false, false);
            let height = (bottom - cursor_y).max(0.0);
            if height > row_height {
                row_height = height;
            }
            cursor_x += child_width;
            if cursor_x - area.x > area.w + 1e-6 {
                self.warn(format!(
                    "container \"{}\" lr-tb content exceeds width {:.2}pt",
                    container.attr("name").unwrap_or(""),
                    area.w
                ));
            }
        }
        cursor_y + row_height - area.y + inset_top + inset_bottom
    }

    fn walk_tb(&mut self, container: &El, area: Tr) -> f64 {
        // A container's own margin insets shrink its child area; an
        // auto-height container adds them back to the height it consumes.
        // (Corpus templates do not use subform margins, so this only moves
        // a container that declares one.)
        let margin = container.child("margin");
        let inset = |side: &str| margin.and_then(|m| measure_attr(m, side)).unwrap_or(0.0);
        let inset_top = inset("topInset");
        let inset_bottom = inset("bottomInset");
        let area = area.deflate(
            inset("leftInset"),
            inset_top,
            inset("rightInset"),
            inset_bottom,
        );

        if let Some(columns) = self.column_flow(container, area) {
            return self.walk_tb_columns(container, area, &columns, inset_top, inset_bottom);
        }

        let mut cursor_y = area.y;
        for child in &container.children {
            match child.name.as_str() {
                "field" | "draw" | "subform" | "exclGroup" => {}
                _ => continue,
            }
            cursor_y = self
                .walk_tb_child(child, area, cursor_y, false, false, false)
                .0;
        }
        let height = cursor_y - area.y + inset_top + inset_bottom;
        if height > area.h + 1e-6 {
            self.warn(format!(
                "container \"{}\" content {height:.2}pt exceeds its area {:.2}pt; not paginated",
                container.attr("name").unwrap_or(""),
                area.h
            ));
        }
        height
    }

    /// Column rectangles for a tb container that declares more than one
    /// column.  Returns None for the single-column case, so callers keep the
    /// original geometry byte for byte.
    ///
    /// `columnCount` is the column count; when it is absent the number of
    /// `columnWidths` values decides.  `columnWidths` is whitespace-separated
    /// measurements; -1 takes an equal share of the width left after the fixed
    /// columns and the gaps, and a missing or mismatched list splits the
    /// content width equally.  `columnGaps` is one gap repeated for every
    /// boundary, or one value per boundary.  All values accept the usual
    /// XFA length units.
    fn column_flow(&mut self, container: &El, area: Tr) -> Option<Vec<Tr>> {
        let count_attr = container.attr("columnCount");
        let declared = count_attr.and_then(|value| value.trim().parse::<usize>().ok());
        if count_attr.is_some() && declared.is_none() {
            self.warn(format!(
                "columnCount=\"{}\" is not an integer; laid out as one column",
                count_attr.unwrap_or("")
            ));
            return None;
        }
        let width_attr = container.attr("columnWidths");
        let width_tokens = parse_measure_list(width_attr);
        if width_attr.is_some() && width_tokens.is_none() {
            self.warn(
                "columnWidths is not a measurement list; columns are equal width".to_string(),
            );
        }
        let count = declared
            .or_else(|| width_tokens.as_ref().map(Vec::len))
            .unwrap_or(1);
        if count <= 1 {
            return None;
        }

        let gap_attr = container.attr("columnGaps");
        let gap_tokens = parse_measure_list(gap_attr);
        if gap_attr.is_some() && gap_tokens.is_none() {
            self.warn("columnGaps is not a measurement list; columns have no gap".to_string());
        }
        let gaps: Vec<f64> = (0..count - 1)
            .map(|index| match gap_tokens.as_ref() {
                Some(tokens) if !tokens.is_empty() => tokens
                    .get(index)
                    .copied()
                    .unwrap_or_else(|| *tokens.last().unwrap()),
                _ => 0.0,
            })
            .collect();
        let gap_total: f64 = gaps.iter().sum();
        let available = (area.w - gap_total).max(0.0);

        let widths = match width_tokens {
            Some(tokens)
                if tokens.len() == count
                    && tokens.iter().all(|value| *value >= 0.0 || *value == -1.0) =>
            {
                resolve_column_widths(tokens, available)
            }
            Some(tokens) => {
                if tokens.len() != count {
                    self.warn(format!(
                        "columnWidths has {} value(s) for {count} columns; equal columns used",
                        tokens.len()
                    ));
                } else {
                    self.warn("columnWidths has an invalid value; equal columns used".to_string());
                }
                equal_columns(available, count)
            }
            None => equal_columns(available, count),
        };

        let mut columns = Vec::with_capacity(count);
        let mut x = area.x;
        for (index, width) in widths.into_iter().enumerate() {
            columns.push(Tr {
                x,
                y: area.y,
                w: width,
                h: area.h,
            });
            if index + 1 < count {
                x += width + gaps[index];
            }
        }
        let end = columns
            .last()
            .map(|column| column.x + column.w)
            .unwrap_or(x);
        if end > area.x + area.w + 1e-6 {
            self.warn(format!(
                "columns span {:.2}pt, wider than the {:.2}pt content area",
                end - area.x,
                area.w
            ));
        }
        Some(columns)
    }

    /// Lays out a tb container's children across its columns without
    /// pagination.  A child that does not fit a column that already has
    /// content starts the next column; a child taller than a whole column is
    /// placed alone with a warning.
    fn walk_tb_columns(
        &mut self,
        container: &El,
        area: Tr,
        columns: &[Tr],
        inset_top: f64,
        inset_bottom: f64,
    ) -> f64 {
        let mut column = 0usize;
        let mut cursor_y = columns[0].y;
        let mut column_has_item = false;
        let mut max_bottom = columns[0].y;
        for child in &container.children {
            if !matches!(
                child.name.as_str(),
                "field" | "draw" | "subform" | "exclGroup"
            ) {
                continue;
            }
            loop {
                let column_area = columns[column];
                let item_mark = self.items.len();
                let warning_mark = self.warnings.len();
                let (next_cursor, bottom) =
                    self.walk_tb_child(child, column_area, cursor_y, false, false, false);
                let used = bottom - column_area.y;
                if used > column_area.h + 1e-6 {
                    if column_has_item && column + 1 < columns.len() {
                        self.items.truncate(item_mark);
                        self.warnings.truncate(warning_mark);
                        column += 1;
                        cursor_y = columns[column].y;
                        column_has_item = false;
                        continue;
                    }
                    if !column_has_item {
                        self.warn(format!(
                            "item \"{}\" is {used:.2}pt tall, taller than the {:.2}pt column; placed without splitting",
                            child.attr("name").unwrap_or(""),
                            column_area.h
                        ));
                    }
                }
                max_bottom = max_bottom.max(bottom);
                cursor_y = next_cursor;
                column_has_item = true;
                break;
            }
        }
        let height = max_bottom - area.y + inset_top + inset_bottom;
        if height > area.h + 1e-6 {
            self.warn(format!(
                "container \"{}\" content {height:.2}pt exceeds its area {:.2}pt; not paginated",
                container.attr("name").unwrap_or(""),
                area.h
            ));
        }
        height
    }

    /// Height a leaf consumes in a flow without an explicit h: the number of
    /// wrapped lines times the paragraph line step, plus the top/bottom margin
    /// insets.  minH is a lower bound.  A check button is its ui square.
    fn leaf_content_height(&mut self, node: &El, w: f64) -> f64 {
        let margin = node.child("margin");
        let top = margin
            .and_then(|m| measure_attr(m, "topInset"))
            .unwrap_or(0.0);
        let bottom = margin
            .and_then(|m| measure_attr(m, "bottomInset"))
            .unwrap_or(0.0);
        let content = if ui_kind(node).as_deref() == Some("checkButton") {
            node.child("ui")
                .and_then(|ui| ui.child("checkButton"))
                .and_then(|cb| measure_attr(cb, "size"))
                .unwrap_or(10.0)
        } else {
            let mut font = node_font(node);
            apply_rich_text(&mut font, node);
            let para = node.child("para");
            let line_height = para_line_height(&font, para);
            let available = self.leaf_text_width(node, w);
            let lines = if leaf_text_wraps(node, self.wrap_fixed) {
                let stops = para_tab_stops(para);
                self.leaf_value_text(node)
                    .filter(|text| !text.is_empty())
                    .map(|text| self.wrap_text(&text, &font, available, &stops).len())
                    .unwrap_or(1)
            } else {
                1
            };
            lines as f64 * line_height + top + bottom
        };
        content.max(measure_attr(node, "minH").unwrap_or(0.0))
    }

    /// Text a leaf displays: a draw's value or an editable field's formatted
    /// value (which also honours datasets, password bullets and date/time
    /// pictures), mirroring the branches in [Self::layout_leaf].
    fn leaf_value_text(&mut self, node: &El) -> Option<String> {
        if node.name == "draw" {
            self.runtime_value(node).or_else(|| resolve_value(node))
        } else {
            self.display_value(node)
        }
    }

    /// Width available to a leaf's text at leaf width `w`: the box after the
    /// margin insets and the caption reserve, minus the widget text box
    /// deflation for editable fields and the paragraph left/right margins.
    /// This mirrors the rectangle [Self::layout_leaf] hands to the text run so
    /// the wrapped line count and the painted lines agree.
    fn leaf_text_width(&self, node: &El, w: f64) -> f64 {
        let ui = ui_kind(node);
        let caption = node.child("caption");
        let caption_inside = ui.as_deref() == Some("button");
        let probe = Tr {
            x: 0.0,
            y: 0.0,
            w,
            h: 0.0,
        };
        let content_w = if caption_inside {
            deflate_by(probe, node.child("margin")).w
        } else {
            let placement = caption.and_then(|c| c.attr("placement")).unwrap_or("left");
            caption_geometry(caption, node, probe, placement, self.measure)
                .1
                .w
        };
        let is_widget = node.name == "field"
            && ui.as_deref().is_some_and(|kind| {
                matches!(
                    kind,
                    "textEdit"
                        | "dateTimeEdit"
                        | "numericEdit"
                        | "passwordEdit"
                        | "barcode"
                        | "imageEdit"
                )
            });
        let content_w = if is_widget {
            let border = node
                .child("border")
                .or_else(|| node.child("ui").and_then(|ui| ui.find("border", 2)));
            let (_, thickness) = border_style(border);
            (content_w - 2.0 * thickness).max(0.0)
        } else {
            content_w
        };
        let para = node.child("para");
        let margin_left = para
            .and_then(|p| measure_attr(p, "marginLeft"))
            .unwrap_or(0.0);
        let margin_right = para
            .and_then(|p| measure_attr(p, "marginRight"))
            .unwrap_or(0.0);
        (content_w - margin_left - margin_right).max(0.0)
    }

    /// Lays a repeated subform: instance *n* binds to the *n*-th same-named
    /// datasets element and starts at `base + n * pitch`, with no gap between
    /// instances.  Only fixed-height repetition is implemented (no flow, no
    /// pagination).  Returns the height the parent cursor advances by.
    fn walk_repeated(&mut self, subform: &El, pos: Tr, area: Tr, occur: Occur) -> f64 {
        let name = subform.attr("name").unwrap_or("subform").to_string();
        let instances: Vec<crate::XfaDatasetNode> = self
            .data_scope
            .as_ref()
            .map(|scope| scope.children_named(&name).cloned().collect())
            .unwrap_or_default();
        let count = self.repeat_count(&name, occur, instances.len());
        if count == 0 {
            return 0.0;
        }
        // The pitch is the subform's own h; without one the first instance's
        // content height is measured and reused, and 0 stacks everything at
        // the same y with a warning (no flow/auto-height yet).
        let pitch = if pos.h > 0.0 {
            pos.h
        } else {
            self.probe_instance_height(subform, pos, area, instances.first())
        };
        let remaining = (area.h - (pos.y - area.y)).max(0.0);
        let total = pitch * count as f64;
        if total > remaining + 0.001 {
            self.warn(format!(
                "{name}: {count} instances ({total:.2}pt) exceed the remaining {remaining:.2}pt; not paginated"
            ));
        }
        if pitch <= 0.0 && count > 1 {
            self.warn(format!(
                "{name}: repeated subform has no h and no content height; {count} instances overlap"
            ));
        }
        for index in 0..count {
            let instance = if pitch > 0.0 {
                Tr {
                    y: pos.y + index as f64 * pitch,
                    h: pitch,
                    ..pos
                }
            } else {
                Tr {
                    y: pos.y,
                    h: remaining,
                    ..pos
                }
            };
            self.place_repeat_instance(subform, instance, instances.get(index).cloned(), index);
        }
        total
    }

    /// Lays out one repeated instance with its own data scope.
    fn place_repeat_instance(
        &mut self,
        subform: &El,
        rect: Tr,
        data: Option<crate::XfaDatasetNode>,
        index: usize,
    ) {
        let saved = std::mem::replace(&mut self.data_scope, data);
        let saved_index = self.set_top_index(Some(index));
        self.instance_depth += 1;
        self.walk_container(subform, rect);
        self.instance_depth -= 1;
        self.set_top_index(saved_index);
        self.data_scope = saved;
    }

    /// Lays a repeated subform as pageable instances instead of one atomic
    /// item: instances fill the current page top to bottom and the rest
    /// continue at the top of the next page (or column).
    ///
    /// When `split` is set (single-column body flow) an instance that does not
    /// fit the space left is split at its direct-child boundaries: as many
    /// children as fit stay on this page and the rest continue at the top of
    /// the next one, keeping the instance x, width and data binding.  A child
    /// is never split (a table/repeat/subform child stays atomic), and an
    /// instance whose children are absolutely positioned stays whole.  Returns
    /// the new cursor and the bottom edge, matching [Self::walk_tb_child].
    fn walk_repeated_paged(
        &mut self,
        subform: &El,
        pos: Tr,
        area: Tr,
        occur: Occur,
        split: bool,
        y_offset: f64,
    ) -> (f64, f64) {
        let name = subform.attr("name").unwrap_or("subform").to_string();
        let instances: Vec<crate::XfaDatasetNode> = self
            .data_scope
            .as_ref()
            .map(|scope| scope.children_named(&name).cloned().collect())
            .unwrap_or_default();
        let count = self.repeat_count(&name, occur, instances.len());
        if count == 0 {
            return (pos.y, pos.y);
        }
        let pitch = if pos.h > 0.0 {
            pos.h
        } else {
            self.probe_instance_height(subform, pos, area, instances.first())
        };
        if pitch <= 0.0 {
            // No height to page on: keep the atomic overlap behaviour.
            let total = self.walk_repeated(subform, pos, area, occur);
            return (pos.y + total, pos.y + total);
        }

        let limit = area.y + area.h;
        let child_count = flow_children(subform).len();
        let mut y = pos.y;
        let mut index = 0usize;
        let mut split_instance = false;
        while index < count {
            if y + pitch <= limit + 1e-6 {
                self.place_repeat_instance(
                    subform,
                    Tr { y, h: pitch, ..pos },
                    instances.get(index).cloned(),
                    index,
                );
                y += pitch;
                index += 1;
                continue;
            }
            // The next whole instance does not fit the space left: keep the
            // children that do fit and continue the rest on the next page.
            if !split || !instance_splittable(subform) {
                break;
            }
            let (cursor, next_child) = self.place_instance_slice(
                subform,
                Tr { y, ..pos },
                instances.get(index).cloned(),
                0,
                limit,
                y <= area.y + 1e-6,
                Some(index),
            );
            y = cursor;
            index += 1;
            if next_child < child_count {
                let mut fragment_path = self.path.clone();
                if let Some(last) = fragment_path.last_mut() {
                    last.index = Some(index - 1);
                }
                self.pending_fragment = Some(PendingFragment {
                    subform: subform.clone(),
                    path: fragment_path,
                    pos,
                    column_x: area.x,
                    y_offset,
                    data: instances.get(index - 1).cloned(),
                    next_child,
                });
                split_instance = true;
                break;
            }
        }

        if index == 0 && !split_instance {
            if pos.y > area.y + 1e-6 {
                // No room left on this page/column; the caller retries at the
                // top of the next one.
                return (pos.y, pos.y + pitch);
            }
            // The instance itself is taller than a whole page and cannot be
            // split: place one alone, report the overflow through the bottom
            // edge so the caller ends the page, and queue whatever follows.
            self.place_repeat_instance(
                subform,
                Tr {
                    y: pos.y,
                    h: pitch,
                    ..pos
                },
                instances.first().cloned(),
                0,
            );
            y = pos.y + pitch;
            index = 1;
        }

        if index < count {
            self.pending_repeat = Some(PendingRepeat {
                subform: subform.clone(),
                path: self.path.clone(),
                pos,
                column_x: area.x,
                y_offset,
                instances,
                count,
                next: index,
                pitch,
            });
        }
        (y, y)
    }

    /// Lays part of one repeated instance: its direct flow children from
    /// `start`, starting at `pos.y` and filling down to `limit`.  The
    /// instance keeps its own data scope and x/width, so the children bind and
    /// align exactly as they would inside the whole instance.  Returns the new
    /// cursor and the index of the first child not placed.
    ///
    /// A single child taller than the space left is placed alone (its bottom
    /// runs past `limit`, which ends the page) instead of being split, and one
    /// child is always placed so the caller makes progress.
    fn place_instance_slice(
        &mut self,
        subform: &El,
        pos: Tr,
        data: Option<crate::XfaDatasetNode>,
        start: usize,
        limit: f64,
        force_first: bool,
        instance_index: Option<usize>,
    ) -> (f64, usize) {
        let saved_top_index = instance_index.map(|index| self.set_top_index(Some(index)));
        let children = flow_children(subform);
        // Mirror walk_tb: the instance margin insets its child area.
        let margin = subform.child("margin");
        let inset = |side: &str| margin.and_then(|m| measure_attr(m, side)).unwrap_or(0.0);
        let area = Tr {
            x: pos.x + inset("leftInset"),
            y: pos.y + inset("topInset"),
            w: (pos.w - inset("leftInset") - inset("rightInset")).max(0.0),
            h: (limit - pos.y).max(0.0),
        };
        let saved = std::mem::replace(&mut self.data_scope, data);
        self.instance_depth += 1;
        let mut cursor = area.y;
        let mut index = start;
        while index < children.len() {
            let child = children[index];
            // A subform/table child has no cheap declared height: measure it
            // against the whole page so a child that only fits a fresh page is
            // deferred instead of being dropped by the table fit rule.
            if let Some(block) = self.instance_child_height(child, area, cursor, limit) {
                if cursor + block > limit + 1e-6 {
                    if index > start || !force_first {
                        // Nothing of this child fits; it starts the next page.
                        break;
                    }
                    self.warn(format!(
                        "instance child \"{}\" is {block:.2}pt tall, taller than the {:.2}pt page; placed without splitting",
                        child.attr("name").unwrap_or(""),
                        (limit - pos.y).max(0.0)
                    ));
                }
            }
            let item_mark = self.items.len();
            let warning_mark = self.warnings.len();
            let (next, bottom) = self.walk_tb_child(child, area, cursor, false, false, false);
            if bottom > limit + 1e-6 {
                if index > start || !force_first {
                    // The child does not fit the space left; the tail starts
                    // on the next page.
                    self.items.truncate(item_mark);
                    self.warnings.truncate(warning_mark);
                    break;
                }
                // One child taller than the space left: place it alone so the
                // page makes progress instead of looping.
                self.warn(format!(
                    "instance child \"{}\" is {:.2}pt tall, taller than the {:.2}pt left on the page; placed without splitting",
                    child.attr("name").unwrap_or(""),
                    bottom - cursor,
                    (limit - cursor).max(0.0)
                ));
            }
            cursor = next;
            index += 1;
        }
        self.instance_depth -= 1;
        self.data_scope = saved;
        if let Some(saved_index) = saved_top_index {
            self.set_top_index(saved_index);
        }
        (cursor, index)
    }

    /// Height a subform/exclGroup instance child consumes when it has no
    /// explicit h.  Measured against the whole remaining page (not the space
    /// left at the cursor) so the caller can tell "does not fit here" from
    /// "taller than a page".  The probe items and warnings are dropped and the
    /// data scope is untouched: only the height is used.
    fn instance_child_height(
        &mut self,
        child: &El,
        area: Tr,
        cursor: f64,
        limit: f64,
    ) -> Option<f64> {
        if child.name != "subform" && child.name != "exclGroup" {
            return None;
        }
        if measure_attr(child, "h").is_some() {
            return None;
        }
        let items = self.items.len();
        let warnings = self.warnings.len();
        let x = measure_attr(child, "x")
            .map(|value| area.x + value)
            .unwrap_or(area.x);
        let w = measure_attr(child, "w").unwrap_or(area.w);
        let pushed = self.push_path(child.attr("name").unwrap_or(""));
        let height = self.walk_container(
            child,
            Tr {
                x,
                y: cursor,
                w,
                h: (limit - area.y).max(0.0),
            },
        );
        if pushed {
            self.pop_path();
        }
        self.items.truncate(items);
        self.warnings.truncate(warnings);
        Some(height.max(0.0))
    }

    /// Continues a split instance at `start_y`.  Returns the new cursor and
    /// whether the instance is finished.
    fn flush_pending_fragment(&mut self, area: Tr, start_y: f64) -> (f64, bool) {
        let Some(pending) = self.pending_fragment.take() else {
            return (start_y, true);
        };
        let saved_path = std::mem::replace(&mut self.path, pending.path.clone());
        let limit = area.y + area.h;
        let total = flow_children(&pending.subform).len();
        let start_y = if pending.y_offset > 0.0 {
            area.y + pending.y_offset
        } else {
            start_y
        };
        let (y, next_child) = self.place_instance_slice(
            &pending.subform,
            Tr {
                x: area.x + (pending.pos.x - pending.column_x),
                y: start_y,
                ..pending.pos
            },
            pending.data.clone(),
            pending.next_child,
            limit,
            start_y <= area.y + 1e-6,
            None,
        );
        let result = if next_child < total {
            self.pending_fragment = Some(PendingFragment {
                next_child,
                ..pending
            });
            (y, false)
        } else {
            (y, true)
        };
        self.path = saved_path;
        result
    }

    /// Places the queued instances from `start_y` down.  Returns the new
    /// cursor, whether the queue is empty, and whether the page is full (the
    /// caller then moves to the next column/page even when done).  With
    /// `split` an instance that does not fit the space left is split at its
    /// direct-child boundaries and the tail goes to [Self::pending_fragment].
    fn flush_pending_repeat(&mut self, area: Tr, start_y: f64, split: bool) -> (f64, bool, bool) {
        let Some(mut pending) = self.pending_repeat.take() else {
            return (start_y, true, false);
        };
        let saved_path = std::mem::replace(&mut self.path, pending.path.clone());
        let result = (|| {
            let limit = area.y + area.h;
            let mut y = if pending.y_offset > 0.0 {
                area.y + pending.y_offset
            } else {
                start_y
            };
            let mut placed = 0usize;
            let pos = Tr {
                x: area.x + (pending.pos.x - pending.column_x),
                ..pending.pos
            };
            while pending.next < pending.count {
                if y + pending.pitch <= limit + 1e-6 {
                    let next_index = pending.next;
                    self.place_repeat_instance(
                        &pending.subform,
                        Tr {
                            y,
                            h: pending.pitch,
                            ..pos
                        },
                        pending.instances.get(next_index).cloned(),
                        next_index,
                    );
                    pending.next += 1;
                    y += pending.pitch;
                    placed += 1;
                    continue;
                }
                if split && instance_splittable(&pending.subform) {
                    let total = flow_children(&pending.subform).len();
                    let next_index = pending.next;
                    let instance = pending.instances.get(next_index).cloned();
                    let (cursor, next_child) = self.place_instance_slice(
                        &pending.subform,
                        Tr { y, ..pos },
                        instance.clone(),
                        0,
                        limit,
                        y <= area.y + 1e-6,
                        Some(next_index),
                    );
                    y = cursor;
                    pending.next += 1;
                    placed += 1;
                    if next_child < total {
                        let mut fragment_path = pending.path.clone();
                        if let Some(last) = fragment_path.last_mut() {
                            last.index = Some(next_index);
                        }
                        self.pending_fragment = Some(PendingFragment {
                            subform: pending.subform.clone(),
                            path: fragment_path,
                            pos: pending.pos,
                            column_x: pending.column_x,
                            y_offset: pending.y_offset,
                            data: instance,
                            next_child,
                        });
                        self.pending_repeat = Some(pending);
                        return (y, false, true);
                    }
                    continue;
                }
                break;
            }
            if pending.next < pending.count {
                if placed == 0 {
                    if start_y > area.y + 1e-6 {
                        self.pending_repeat = Some(pending);
                        return (start_y, false, true);
                    }
                    let next_index = pending.next;
                    self.place_repeat_instance(
                        &pending.subform,
                        Tr {
                            y: area.y,
                            h: pending.pitch,
                            ..pos
                        },
                        pending.instances.get(next_index).cloned(),
                        next_index,
                    );
                    pending.next += 1;
                    self.warn(format!(
                        "body item \"{}\" is {:.2}pt tall, taller than the {:.2}pt content area; placed without splitting",
                        pending.subform.attr("name").unwrap_or(""),
                        pending.pitch,
                        area.h
                    ));
                    return (area.y + pending.pitch, pending.next >= pending.count, true);
                }
                self.pending_repeat = Some(pending);
                return (y, false, true);
            }
            (y, true, false)
        })();
        self.path = saved_path;
        result
    }

    /// Number of instances to create: runtime `instanceManager` overrides
    /// win, then the datasets element count over `initial`; `max` truncates
    /// and `min` pads with empty instances.
    fn repeat_count(&mut self, name: &str, occur: Occur, data_count: usize) -> usize {
        let path = format_som_path(&self.path);
        let runtime = self
            .runtime_instances
            .get(&path)
            .copied()
            .or_else(|| self.runtime_instances.get(&unindexed_path(&path)).copied());
        if let Some(mut count) = runtime {
            if let Some(max) = occur.max {
                if count > max {
                    self.warn(format!(
                        "{name}: runtime instance count {count} exceeds occur max=\"{max}\"; {max} laid out"
                    ));
                    count = max;
                }
            }
            if count < occur.min {
                self.warn(format!(
                    "{name}: runtime instance count {count} is below occur min=\"{}\"; {} laid out",
                    occur.min, occur.min
                ));
                count = occur.min;
            }
            return count;
        }
        let mut count = if data_count > 0 {
            data_count
        } else {
            occur.initial
        };
        // max bounds the data instances; instances created from initial are
        // not truncated by it (the template asked for them up front).
        if let (true, Some(max)) = (data_count > 0, occur.max) {
            if count > max {
                self.warn(format!(
                    "{name}: {count} data instances exceed occur max=\"{max}\"; {max} laid out"
                ));
                count = max;
            }
        }
        if count < occur.min {
            self.warn(format!(
                "{name}: {count} instances for occur min=\"{}\"; blank instances added",
                occur.min
            ));
            count = occur.min;
        }
        count
    }

    /// Height the first instance consumes when the subform has no h.  The
    /// probe runs the real layout pass and drops its items, so the pitch pass
    /// can lay the same instance out again at the measured height.
    fn probe_instance_height(
        &mut self,
        subform: &El,
        pos: Tr,
        area: Tr,
        data: Option<&crate::XfaDatasetNode>,
    ) -> f64 {
        let items = self.items.len();
        let warnings = self.warnings.len();
        let saved = std::mem::replace(&mut self.data_scope, data.cloned());
        let saved_index = self.set_top_index(Some(0));
        self.instance_depth += 1;
        let consumed = self.walk_container(
            subform,
            Tr {
                h: (area.h - (pos.y - area.y)).max(0.0),
                ..pos
            },
        );
        self.instance_depth -= 1;
        self.set_top_index(saved_index);
        self.data_scope = saved;
        self.items.truncate(items);
        self.warnings.truncate(warnings);
        consumed.max(0.0)
    }

    /// Static table: each row is a subform with layout="row" and the table's
    /// columnWidths gives the column widths (XFA template table layout).
    /// Cells fill the grid in row order; `colSpan` widens a cell across the
    /// following columns and `rowSpan` lets it cover the following rows so
    /// their cells flow into the remaining free columns.
    fn layout_table(&mut self, table: &El, area: Tr, split: bool, at_flow_top: bool) -> f64 {
        let table_name = table.attr("name").unwrap_or("table").to_string();
        let rows: Vec<&El> = table
            .children
            .iter()
            .filter(|child| child.name == "subform" && child.attr("layout") == Some("row"))
            .collect();
        for child in &table.children {
            match child.name.as_str() {
                "border" | "assist" | "occur" | "margin" | "para" | "break" | "bookend"
                | "traversal" | "keep" => {}
                "subform" if child.attr("layout") == Some("row") => {}
                "subform" => self.warn(format!(
                    "{table_name}: subform \"{}\" is not a row; ignored",
                    child.attr("name").unwrap_or("")
                )),
                "field" | "draw" | "exclGroup" => self.warn(format!(
                    "{table_name}: cell \"{}\" is outside a row; ignored",
                    child.attr("name").unwrap_or("")
                )),
                _ => {}
            }
        }
        if rows.is_empty() {
            self.warn(format!("{table_name}: table has no row subforms; skipped"));
            return 0.0;
        }
        let mut row_defs: Vec<(&El, Vec<&El>)> = Vec::new();
        for row in &rows {
            let cells = row_cells(row);
            if cells.is_empty() {
                self.warn(format!(
                    "{table_name}: row \"{}\" has no cells; ignored",
                    row.attr("name").unwrap_or("")
                ));
                continue;
            }
            row_defs.push((row, cells));
        }
        if row_defs.is_empty() {
            self.warn(format!("{table_name}: table has no cells; skipped"));
            return 0.0;
        }

        let declared = parse_column_widths(table.attr("columnWidths"), area.w);
        if declared.is_none() {
            self.warn(format!(
                "{table_name}: columnWidths is missing or invalid; columns are equal width"
            ));
        }
        let grid_columns = match declared.as_ref() {
            Some(widths) if !widths.is_empty() => widths.len(),
            _ => row_defs
                .iter()
                .map(|(_, cells)| {
                    cells
                        .iter()
                        .map(|cell| span_attr(cell, "colSpan"))
                        .sum::<usize>()
                })
                .max()
                .unwrap_or(1)
                .max(1),
        };
        let columns = match declared {
            Some(widths) if widths.len() == grid_columns => widths,
            Some(widths) => {
                self.warn(format!(
                    "{table_name}: {} columnWidths for {grid_columns} grid columns; equal columns used",
                    widths.len()
                ));
                equal_columns(area.w, grid_columns)
            }
            None => equal_columns(area.w, grid_columns),
        };

        let mut occupied = vec![vec![false; grid_columns]; row_defs.len()];
        let mut planned: Vec<TableRowPlan> = Vec::with_capacity(row_defs.len());
        for (row_index, (row, cells)) in row_defs.iter().enumerate() {
            let mut column = 0usize;
            let mut placed_cells = Vec::new();
            for cell in cells {
                while column < grid_columns && occupied[row_index][column] {
                    column += 1;
                }
                if column >= grid_columns {
                    self.warn(format!(
                        "{table_name}: row \"{}\" has cells beyond {grid_columns} columns; extra cells ignored",
                        row.attr("name").unwrap_or("")
                    ));
                    break;
                }
                let mut col_span = span_attr(cell, "colSpan").min(grid_columns - column);
                let mut row_span = span_attr(cell, "rowSpan").min(row_defs.len() - row_index);
                while col_span > 1
                    && (row_index..row_index + row_span).any(|r| {
                        (column..column + col_span).any(|c| occupied[r][c])
                    })
                {
                    col_span -= 1;
                }
                while row_span > 1
                    && (row_index + row_span - 1 < row_defs.len())
                    && (column..column + col_span)
                        .any(|c| occupied[row_index + row_span - 1][c])
                {
                    row_span -= 1;
                }
                for r in row_index..row_index + row_span {
                    for c in column..column + col_span {
                        occupied[r][c] = true;
                    }
                }
                placed_cells.push(TablePlacedCell {
                    cell: (*cell).clone(),
                    column,
                    col_span,
                    row_span,
                });
                column += col_span;
            }
            planned.push(TableRowPlan {
                row: (*row).clone(),
                cells: placed_cells,
            });
        }
        if planned.is_empty() {
            self.warn(format!("{table_name}: table has no cells; skipped"));
            return 0.0;
        }

        let leader_name = table
            .child("overflow")
            .and_then(|overflow| overflow.attr("leader"))
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let leader_index = leader_name.and_then(|name| {
            planned
                .iter()
                .position(|plan| plan.row.attr("name") == Some(name))
        });
        let leader = leader_index.map(|index| planned[index].clone());
        let heights = self.table_row_heights(&table_name, &planned);
        let leader_height = leader_index.map(|index| heights[index]).unwrap_or(0.0);
        let total: f64 = heights.iter().sum();
        if !split {
            if total > area.h + 0.001 {
                self.warn(format!(
                    "{table_name}: {total:.2}pt does not fit the remaining {:.2}pt; table skipped",
                    area.h
                ));
                return 0.0;
            }
            self.place_table_row_range(&table_name, &planned, 0, &heights, &columns, area);
            return total;
        }

        let mut placed = 0usize;
        let mut used = 0.0;
        while placed < heights.len() && used + heights[placed] <= area.h + 0.001 {
            used += heights[placed];
            placed += 1;
        }
        if placed == planned.len() {
            self.place_table_row_range(&table_name, &planned, 0, &heights, &columns, area);
            return used;
        }
        if placed == 0 && at_flow_top {
            let height = heights[0];
            self.warn(format!(
                "{table_name}: row \"{}\" is {height:.2}pt tall, taller than the {:.2}pt content area; placed without splitting",
                planned[0].row.attr("name").unwrap_or(""),
                area.h
            ));
            self.place_table_row_range(
                &table_name,
                &planned[..1],
                0,
                &heights[..1],
                &columns,
                area,
            );
            let mut pending_rows = planned;
            pending_rows.drain(..1);
            if !pending_rows.is_empty() {
                self.pending_table = Some(PendingTable {
                    table_name,
                    rows: pending_rows,
                    columns,
                    scope: self.data_scope.clone(),
                    path: self.path.clone(),
                    leader,
                    leader_height,
                });
            }
            return height;
        }

        if placed > 0 {
            self.place_table_row_range(
                &table_name,
                &planned[..placed],
                0,
                &heights[..placed],
                &columns,
                area,
            );
        }
        let mut pending_rows = planned;
        pending_rows.drain(..placed);
        if !pending_rows.is_empty() {
            self.warn(format!(
                "{table_name}: table does not fit the remaining content area; continued on the next page"
            ));
            self.pending_table = Some(PendingTable {
                table_name,
                rows: pending_rows,
                columns,
                scope: self.data_scope.clone(),
                path: self.path.clone(),
                leader,
                leader_height,
            });
        }
        if placed == 0 {
            return area.h;
        }
        used
    }

    /// Computes each row height from its single-row cells, then grows the
    /// last spanned row when a rowSpan cell needs more vertical space.
    fn table_row_heights(&mut self, table_name: &str, plans: &[TableRowPlan]) -> Vec<f64> {
        let mut heights: Vec<f64> = plans
            .iter()
            .map(|plan| {
                plan.cells
                    .iter()
                    .filter(|cell| cell.row_span == 1)
                    .map(|cell| self.cell_height(table_name, &cell.cell))
                    .fold(0.0, f64::max)
            })
            .collect();
        for (row_index, plan) in plans.iter().enumerate() {
            for cell in plan.cells.iter().filter(|cell| cell.row_span > 1) {
                let end = (row_index + cell.row_span).min(plans.len());
                let span_height: f64 = heights[row_index..end].iter().sum();
                let needed = self.cell_height(table_name, &cell.cell);
                if needed > span_height + 0.001 {
                    heights[end - 1] += needed - span_height;
                }
            }
        }
        heights
    }

    /// Places `plans[row_start..]` from the top of `area` using their local
    /// row heights; a cell's rowSpan height is the sum of the spanned rows.
    fn place_table_row_range(
        &mut self,
        table_name: &str,
        plans: &[TableRowPlan],
        row_start: usize,
        heights: &[f64],
        columns: &[f64],
        area: Tr,
    ) -> usize {
        let mut y = area.y;
        let mut placed = 0usize;
        for (index, plan) in plans.iter().enumerate() {
            let height = heights.get(index).copied().unwrap_or(0.0);
            self.place_table_row(
                table_name,
                plan,
                row_start + index,
                heights,
                columns,
                area,
                y,
                height,
            );
            y += height;
            placed += 1;
        }
        placed
    }

    fn place_table_row(
        &mut self,
        _table_name: &str,
        plan: &TableRowPlan,
        row_index: usize,
        heights: &[f64],
        columns: &[f64],
        area: Tr,
        y: f64,
        height: f64,
    ) {
        let pushed = self.push_path(plan.row.attr("name").unwrap_or(""));
        for placed_cell in &plan.cells {
            let mut x = area.x;
            for width in columns.iter().take(placed_cell.column) {
                x += *width;
            }
            let mut width = 0.0;
            for offset in 0..placed_cell.col_span {
                if let Some(column_width) = columns.get(placed_cell.column + offset) {
                    width += *column_width;
                }
            }
            let end = (row_index + placed_cell.row_span).min(heights.len());
            let mut span_height: f64 = heights
                .get(row_index..end)
                .map(|slice| slice.iter().sum())
                .unwrap_or(0.0);
            if span_height < height {
                span_height = height;
            }
            self.layout_cell(
                &placed_cell.cell,
                Tr {
                    x,
                    y,
                    w: width,
                    h: span_height,
                },
            );
        }
        if pushed {
            self.pop_path();
        }
    }

    /// Lays a fragmented table's tail at the top of the area, returning the
    /// new cursor and whether the tail is finished.  The table is bound to
    /// its own data scope, which the flow loop no longer carries when the
    /// continuation runs, so it is restored around the placement.
    fn flush_pending_table(&mut self, area: Tr) -> (f64, bool) {
        let Some(mut pending) = self.pending_table.take() else {
            return (area.y, true);
        };
        let saved_path = std::mem::replace(&mut self.path, pending.path.clone());
        let saved_scope = std::mem::replace(&mut self.data_scope, pending.scope.clone());
        let result = (|| {
            let heights = self.table_row_heights(&pending.table_name, &pending.rows);
            let leader_height = if pending.leader.is_some() {
                pending.leader_height
            } else {
                0.0
            };
            let available = (area.h - leader_height).max(0.0);
            let mut placed = 0usize;
            let mut used = 0.0;
            while placed < pending.rows.len() && used + heights[placed] <= available + 0.001 {
                used += heights[placed];
                placed += 1;
            }
            if let Some(leader) = &pending.leader {
                let leader = leader.clone();
                self.place_table_row(
                    &pending.table_name,
                    &leader,
                    0,
                    &[leader_height],
                    &pending.columns,
                    area,
                    area.y,
                    leader_height,
                );
            }
            let rows_area = Tr {
                y: area.y + leader_height,
                h: available,
                ..area
            };
            let y;
            if placed == 0 && !pending.rows.is_empty() {
                let height = heights[0];
                self.warn(format!(
                    "{}: row \"{}\" is {height:.2}pt tall, taller than the {:.2}pt content area; placed without splitting",
                    pending.table_name,
                    pending.rows[0].row.attr("name").unwrap_or(""),
                    available
                ));
                self.place_table_row(
                    &pending.table_name,
                    &pending.rows[0],
                    0,
                    &heights[..1],
                    &pending.columns,
                    rows_area,
                    rows_area.y,
                    height,
                );
                y = rows_area.y + height;
                placed = 1;
            } else {
                if placed > 0 {
                    self.place_table_row_range(
                        &pending.table_name,
                        &pending.rows[..placed],
                        0,
                        &heights[..placed],
                        &pending.columns,
                        rows_area,
                    );
                }
                y = rows_area.y + used;
            }
            pending.rows.drain(..placed);
            let done = pending.rows.is_empty();
            if !done {
                self.pending_table = Some(pending);
            }
            (y, done)
        })();
        self.data_scope = saved_scope;
        self.path = saved_path;
        result
    }

    fn layout_row(&mut self, row: &El, area: Tr, columns: Option<&[f64]>) -> f64 {
        let row_name = row.attr("name").unwrap_or("row").to_string();
        let cells = row_cells(row);
        if cells.is_empty() {
            self.warn(format!("{row_name}: row has no cells; skipped"));
            return 0.0;
        }
        let widths = match columns {
            Some(columns) if columns.len() == cells.len() => columns.to_vec(),
            Some(columns) => {
                self.warn(format!(
                    "{row_name}: {} columnWidths for {} cells; equal columns used",
                    columns.len(),
                    cells.len()
                ));
                equal_columns(area.w, cells.len())
            }
            None => match parse_column_widths(row.attr("columnWidths"), area.w) {
                Some(columns) if columns.len() == cells.len() => columns,
                _ => {
                    self.warn(format!(
                        "{row_name}: columnWidths is missing or invalid; columns are equal width"
                    ));
                    equal_columns(area.w, cells.len())
                }
            },
        };
        let height = self.row_height(&row_name, &cells);
        self.place_row(&cells, &widths, Tr { h: height, ..area });
        height
    }

    fn row_widths(
        &mut self,
        table_name: &str,
        row: &El,
        cells: &[&El],
        declared: Option<&[f64]>,
        width: f64,
    ) -> Vec<f64> {
        match declared {
            Some(columns) if columns.len() == cells.len() => columns.to_vec(),
            Some(columns) => {
                self.warn(format!(
                    "{table_name}: {} columnWidths for {} cells in row \"{}\"; equal columns used",
                    columns.len(),
                    cells.len(),
                    row.attr("name").unwrap_or("")
                ));
                equal_columns(width, cells.len())
            }
            None => match parse_column_widths(row.attr("columnWidths"), width) {
                Some(columns) if columns.len() == cells.len() => columns,
                _ => equal_columns(width, cells.len()),
            },
        }
    }

    /// Row height is the tallest cell: explicit h, then minH, then the
    /// cell's content line height (font size * 1.2 plus its vertical insets).
    fn row_height(&mut self, table_name: &str, cells: &[&El]) -> f64 {
        cells
            .iter()
            .map(|cell| self.cell_height(table_name, cell))
            .fold(0.0, f64::max)
    }

    fn cell_height(&mut self, table_name: &str, cell: &El) -> f64 {
        if let Some(height) = measure_attr(cell, "h") {
            return height;
        }
        if let Some(height) = measure_attr(cell, "minH") {
            return height;
        }
        match cell.name.as_str() {
            "field" | "draw" => {
                let font = node_font(cell);
                let margin = cell.child("margin");
                let top = margin
                    .and_then(|margin| measure_attr(margin, "topInset"))
                    .unwrap_or(0.0);
                let bottom = margin
                    .and_then(|margin| measure_attr(margin, "bottomInset"))
                    .unwrap_or(0.0);
                font.size * LINE_HEIGHT_FACTOR + top + bottom
            }
            _ => {
                self.warn(format!(
                    "{table_name}: cell \"{}\" has no h/minH; height is 0",
                    cell.attr("name").unwrap_or("")
                ));
                0.0
            }
        }
    }

    fn place_row(&mut self, cells: &[&El], widths: &[f64], area: Tr) {
        let mut cell_x = area.x;
        for (cell, width) in cells.iter().zip(widths) {
            let pos = Tr {
                x: cell_x,
                y: area.y,
                w: *width,
                h: area.h,
            };
            self.layout_cell(cell, pos);
            cell_x += width;
        }
    }

    fn layout_cell(&mut self, cell: &El, pos: Tr) {
        let pushed = if matches!(
            cell.name.as_str(),
            "field" | "draw" | "subform" | "exclGroup"
        ) {
            self.push_path(cell.attr("name").unwrap_or(""))
        } else {
            false
        };
        self.layout_cell_inner(cell, pos);
        if pushed {
            self.pop_path();
        }
    }

    fn layout_cell_inner(&mut self, cell: &El, pos: Tr) {
        let cell_name = cell.attr("name").unwrap_or("");
        match cell.name.as_str() {
            "field" | "draw" => self.layout_leaf(cell, pos),
            "subform" => match cell.attr("layout") {
                Some("table") => {
                    let _ = self.layout_table(cell, pos, false, true);
                }
                Some("row") => {
                    let _ = self.layout_row(cell, pos, None);
                }
                _ => {
                    self.walk_tb(cell, pos);
                }
            },
            "exclGroup" => {
                self.walk_container(cell, pos);
            }
            _ => {}
        }
    }

    fn layout_leaf(&mut self, node: &El, pos: Tr) {
        let name = node.attr("name").unwrap_or("").to_string();
        let ui = ui_kind(node);
        let margin = node.child("margin");
        let inset = |side: &str| margin.and_then(|m| measure_attr(m, side)).unwrap_or(0.0);
        let margin_box = pos.deflate(
            inset("leftInset"),
            inset("topInset"),
            inset("rightInset"),
            inset("bottomInset"),
        );

        let border = node
            .child("border")
            .or_else(|| node.child("ui").and_then(|ui| ui.find("border", 2)));
        let (edge, thickness) = border_style(border);
        let explicit_fill = border
            .and_then(|b| b.child("fill"))
            .and_then(|f| f.child("color"))
            .and_then(|c| c.attr("value"))
            .and_then(parse_color);
        // Only a field owns an editable widget; a draw may carry a ui
        // element for the designer (bug_434's table header cells carry
        // <ui><textEdit>) but it is static text, not a widget, so it must
        // not take the widget background.
        let is_widget = node.name == "field"
            && ui.as_deref().is_some_and(|kind| {
                matches!(
                    kind,
                    "textEdit"
                        | "dateTimeEdit"
                        | "numericEdit"
                        | "passwordEdit"
                        | "choiceList"
                        | "checkButton"
                        | "barcode"
                        | "button"
                        | "imageEdit"
                )
            });

        let check_ui = ui.as_deref() == Some("checkButton");
        let (check_round, check_mark) = if check_ui {
            check_button_style(node)
        } else {
            (false, "cross")
        };

        if let Some(value) = node.child("value") {
            if value.child("exData").is_some() {
                self.warn(
                    "rich text exData is flattened to one run with its paragraph style".to_string(),
                );
            }
        }

        let caption = node.child("caption");
        let placement = caption
            .and_then(|c| c.attr("placement"))
            .unwrap_or("left")
            .to_string();

        // A button's caption is painted inside the widget; it is not an
        // adjacent reserve.
        let caption_inside = ui.as_deref() == Some("button");
        let (caption_box, mut content_box, _reserve) = if caption_inside {
            (None, margin_box, 0.0)
        } else {
            caption_geometry(caption, node, pos, &placement, self.measure)
        };

        // A check button's widget is a square of the ui size, aligned inside
        // the content area (cxfa_ffcheckbutton.cpp:104-160).
        if check_ui {
            let size = node
                .child("ui")
                .and_then(|ui| ui.child("checkButton"))
                .and_then(|cb| measure_attr(cb, "size"))
                .unwrap_or(10.0);
            let para = node.child("para");
            let align = para.and_then(|p| p.attr("hAlign")).unwrap_or("left");
            let valign = para.and_then(|p| p.attr("vAlign")).unwrap_or("top");
            let left = match align {
                "center" => content_box.x + (content_box.w - size) / 2.0,
                "right" => content_box.x + content_box.w - size,
                _ => content_box.x,
            };
            let top = match valign {
                "middle" => content_box.y + (content_box.h - size) / 2.0,
                "bottom" => content_box.y + content_box.h - size,
                _ => content_box.y,
            };
            content_box = Tr {
                x: left,
                y: top,
                w: size,
                h: size,
            };
        }

        if let Some(style) = edge {
            let rect = to_pdf(content_box, self.page_height);
            let mut item = XfaItem::border(&name, rect);
            item.edge = Some(style);
            item.edge_thickness = thickness;
            // The goldens fill every widget, check boxes included; pdfium's
            // own FWL theme paints white, so this follows the golden (the
            // content reference for XFA).
            item.fill = explicit_fill.or(if is_widget && !caption_inside {
                Some(DEFAULT_WIDGET_FILL)
            } else {
                None
            });
            item.ui = if check_ui {
                Some(format!(
                    "checkButton:{}",
                    if check_round { "round" } else { "square" }
                ))
            } else {
                ui.clone()
            };
            self.items.push(item);
        }

        if caption_inside {
            // Button: caption text is centred in the widget.
            if let Some(text) = caption.and_then(caption_text) {
                let font = caption_font(caption, node);
                let para = caption
                    .and_then(|c| c.child("para"))
                    .or_else(|| node.child("para"));
                let align = para.and_then(|p| p.attr("hAlign")).unwrap_or("center");
                let valign = para.and_then(|p| p.attr("vAlign")).unwrap_or("middle");
                let runs = self.text_runs(
                    TextMeta {
                        role: "caption",
                        align,
                        valign,
                    },
                    &text,
                    content_box,
                    &font,
                    para,
                    false,
                    false,
                );
                self.push_text_items(&name, &ui, None, runs);
            }
            return;
        }

        if let Some(caption_box) = caption_box {
            if let Some(text) = caption.and_then(caption_text) {
                let font = caption_font(caption, node);
                let para = caption.and_then(|c| c.child("para"));
                let align = para.and_then(|p| p.attr("hAlign")).unwrap_or("left");
                let valign = para.and_then(|p| p.attr("vAlign")).unwrap_or("top");
                let caption_margin = caption.and_then(|c| c.child("margin"));
                let boxed = deflate_by(caption_box, caption_margin);
                let runs = self.text_runs(
                    TextMeta {
                        role: "caption",
                        align,
                        valign,
                    },
                    &text,
                    boxed,
                    &font,
                    para,
                    false,
                    false,
                );
                self.push_text_items(&name, &ui, None, runs);
            }
        }

        if node.name == "draw" {
            if let Some(value) = self.runtime_value(node).or_else(|| resolve_value(node)) {
                if !value.is_empty() {
                    let mut font = node_font(node);
                    if apply_rich_text(&mut font, node) {
                        self.warn(format!(
                            "{name}: rich text spans differ; painted as one run"
                        ));
                    }
                    let para = node.child("para");
                    let align = para.and_then(|p| p.attr("hAlign")).unwrap_or("left");
                    let valign = para.and_then(|p| p.attr("vAlign")).unwrap_or("top");
                    let runs = self.text_runs(
                        TextMeta {
                            role: "draw",
                            align,
                            valign,
                        },
                        &value,
                        margin_box,
                        &font,
                        para,
                        leaf_text_wraps(node, self.wrap_fixed),
                        static_fixed_height(node),
                    );
                    self.push_text_items(&name, &ui, None, runs);
                }
            }
            return;
        }

        if ui.as_deref() == Some("barcode") {
            let spec = node.child("ui").and_then(|ui| ui.child("barcode"));
            let kind = spec
                .and_then(|b| b.attr("type"))
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            // The widget paints its bound value (template <value> or the
            // datasets leaf when --xfa-datasets is on), not a literal.
            let value = self.display_value(node).unwrap_or_default();
            let error_correction = spec
                .and_then(|b| b.attr("errorCorrectionLevel"))
                .and_then(|level| level.trim().parse::<i32>().ok());
            // CXFA_Barcode::GetChecksum maps "auto" to true; every other
            // value returns nullopt and leaves calc_checksum_ alone.
            let checksum = spec
                .and_then(|b| b.attr("checksum"))
                .is_some_and(|raw| raw.trim().eq_ignore_ascii_case("auto"));
            let symbology = XfaBarcodeKind::from_name(&kind);
            match symbology {
                XfaBarcodeKind::QrCode => {
                    if value.is_empty() {
                        self.warn(format!("{name}: QRCode barcode has no value"));
                    }
                    if let Some(level) = error_correction {
                        if !(0..=3).contains(&level) {
                            self.warn(format!(
                                "{name}: QRCode errorCorrectionLevel {level} is not 0..3; using M"
                            ));
                        }
                    }
                }
                XfaBarcodeKind::Pdf417 => {
                    if value.is_empty() {
                        self.warn(format!("{name}: pdf417 barcode has no value"));
                    }
                    // PDF417 accepts 0..8, unlike QR's 0..3.
                    if let Some(level) = error_correction {
                        if !(0..=8).contains(&level) {
                            self.warn(format!(
                                "{name}: pdf417 errorCorrectionLevel {level} is not 0..8; using M"
                            ));
                        }
                    }
                }
                // Data Matrix ECC 200 fixes the error-correction level from
                // the symbol size (iso/iec 16022), and Code 128 has no
                // error-correction level at all (iso/iec 15417), so XFA's
                // errorCorrectionLevel is ignored for both.  Their empty
                // values are reported by the painter, where the encoder runs.
                XfaBarcodeKind::DataMatrix
                | XfaBarcodeKind::Code128
                | XfaBarcodeKind::Code128C
                | XfaBarcodeKind::Code128A
                | XfaBarcodeKind::Code39
                | XfaBarcodeKind::Code39Extended
                | XfaBarcodeKind::Ean13
                | XfaBarcodeKind::Ean8
                | XfaBarcodeKind::UpcA
                | XfaBarcodeKind::Codabar
                | XfaBarcodeKind::Interleaved2Of5
                | XfaBarcodeKind::Standard2Of5
                | XfaBarcodeKind::Industrial2Of5
                | XfaBarcodeKind::Matrix2Of5
                | XfaBarcodeKind::Code93
                | XfaBarcodeKind::Code11
                | XfaBarcodeKind::Code49 => {}
                XfaBarcodeKind::Other => {
                    self.warn(format!(
                        "{name}: barcode type {kind:?} is not implemented; marker emitted"
                    ));
                }
            }
            // pdfium paints a 1D value as human-readable text by default
            // (textLocation below), on a white strip inside the widget.
            let label = self.barcode_label(symbology, &value, checksum, node, spec, content_box);
            let item = XfaItem {
                kind: XfaItemKind::Barcode,
                name: name.clone(),
                rect: to_pdf(content_box, self.page_height),
                fill: explicit_fill,
                edge,
                edge_thickness: thickness,
                ui: ui.clone(),
                bind: node
                    .child("bind")
                    .and_then(|b| b.attr("match"))
                    .map(str::to_string),
                text: label,
                barcode: Some(XfaBarcode {
                    kind,
                    value,
                    error_correction,
                    module_width: spec.and_then(|b| measure_attr(b, "moduleWidth")),
                    module_height: spec.and_then(|b| measure_attr(b, "moduleHeight")),
                    wide_narrow_ratio: spec
                        .and_then(|b| b.attr("wideNarrowRatio"))
                        .and_then(|raw| raw.trim().parse().ok()),
                    start_char: spec
                        .and_then(|b| b.attr("startChar"))
                        .and_then(|raw| raw.chars().next()),
                    end_char: spec
                        .and_then(|b| b.attr("endChar"))
                        .and_then(|raw| raw.chars().next()),
                    checksum,
                }),
                image: None,
            };
            self.items.push(item);
            return;
        }

        // A template <value><image> is carried for the painter/writer; it is
        // not text, so it bypasses every value/caption path below.
        if let Some(image) = self.image_value(node) {
            self.items.push(XfaItem {
                kind: XfaItemKind::Image,
                name: name.clone(),
                rect: to_pdf(content_box, self.page_height),
                fill: None,
                edge: None,
                edge_thickness: 0.0,
                ui: ui.clone(),
                bind: node
                    .child("bind")
                    .and_then(|b| b.attr("match"))
                    .map(str::to_string),
                text: None,
                barcode: None,
                image: Some(image),
            });
            return;
        }

        // Editable widget value text.
        if is_widget {
            // An always-open choice list paints one row per item; a combo
            // keeps a single line and adds the drop-down button.
            let choice = if ui.as_deref() == Some("choiceList") {
                Some(choice_list_open(node))
            } else {
                None
            };
            if choice == Some(ChoiceOpen::List) {
                self.layout_list_box(&name, node, content_box, thickness, ui.clone());
                return;
            }
            if let Some(value) = self.display_value(node) {
                if !value.is_empty() {
                    let mut font = node_font(node);
                    if apply_rich_text(&mut font, node) {
                        self.warn(format!(
                            "{name}: rich text spans differ; painted as one run"
                        ));
                    }
                    let para = node.child("para");
                    let align = para.and_then(|p| p.attr("hAlign")).unwrap_or("left");
                    let valign = para.and_then(|p| p.attr("vAlign")).unwrap_or("top");
                    // The FWL edit control deflates its engine rect by the
                    // UI margin (the edge thickness when the ui margin is
                    // absent), cxfa_node.cpp:3171.
                    let text_box = content_box.deflate(thickness, thickness, thickness, thickness);
                    if !check_ui {
                        let runs = self.text_runs(
                            TextMeta {
                                role: "value",
                                align,
                                valign,
                            },
                            &value,
                            text_box,
                            &font,
                            para,
                            leaf_text_wraps(node, self.wrap_fixed),
                            false,
                        );
                        let bind = node
                            .child("bind")
                            .and_then(|b| b.attr("match"))
                            .map(str::to_string);
                        self.push_text_items(&name, &ui, bind, runs);
                    }
                }
            }
            if choice == Some(ChoiceOpen::Combo) {
                // CFWL_ComboBox::Layout reserves the theme scroll-bar width
                // (9 pt) on the right for the button; the border is 1 pt.
                // cfwl_combobox.cpp:293-305, cxfa_fwltheme.cpp:220.
                let field = to_pdf(content_box, self.page_height);
                let button = XfaBox {
                    left: field.right - 9.0,
                    bottom: field.bottom + 1.0,
                    right: field.right - 1.0,
                    top: field.top - 1.0,
                };
                let mut item = XfaItem::border(&name, button);
                item.edge = Some(XfaEdgeStyle::Solid);
                item.edge_thickness = 1.0;
                item.fill = Some(COMBO_BUTTON_FILL);
                item.ui = Some("comboButton".to_string());
                self.items.push(item);
            }
            let group_value = self.excl_values.last().cloned().flatten();
            let check_raw = if group_value.is_some() {
                group_value
            } else {
                self.runtime_value(node)
                    .or_else(|| self.dataset_value(node))
                    .or_else(|| raw_value(node))
            };
            if check_ui && check_state_with(node, check_raw) {
                let mut item = XfaItem::border(&name, to_pdf(content_box, self.page_height));
                item.edge = Some(XfaEdgeStyle::Solid);
                item.edge_thickness = 1.0;
                item.fill = None;
                item.ui = Some(format!("checkMark:{check_mark}"));
                self.items.push(item);
            }
            return;
        }

        // draw: static text and (later) line/rectangle graphics.
        if let Some(value) = resolve_value(node) {
            if !value.is_empty() {
                let mut font = node_font(node);
                if apply_rich_text(&mut font, node) {
                    self.warn(format!(
                        "{name}: rich text spans differ; painted as one run"
                    ));
                }
                let para = node.child("para");
                let align = para.and_then(|p| p.attr("hAlign")).unwrap_or("left");
                let valign = para.and_then(|p| p.attr("vAlign")).unwrap_or("top");
                let runs = self.text_runs(
                    TextMeta {
                        role: "draw",
                        align,
                        valign,
                    },
                    &value,
                    margin_box,
                    &font,
                    para,
                    leaf_text_wraps(node, self.wrap_fixed),
                    self.wrap_fixed && static_fixed_height(node),
                );
                self.push_text_items(&name, &ui, None, runs);
            }
        }
    }

    /// Width of a line where a \t advances the pen to the next tab stop
    /// instead of taking a glyph width.  Used for the fit test, wrapping and
    /// alignment so the geometry matches [Self::tab_segments].
    fn line_advance(&self, text: &str, font: &XfaFont, stops: &TabStops) -> f64 {
        if !text.contains('\t') {
            return self.measure.width(text, font);
        }
        let mut pen = 0.0;
        let mut start = 0;
        for (index, ch) in text.char_indices() {
            if ch != '\t' {
                continue;
            }
            if index > start {
                pen += self.measure.width(&text[start..index], font);
            }
            pen += stops.advance(pen);
            start = index + 1;
        }
        if start < text.len() {
            pen += self.measure.width(&text[start..], font);
        }
        pen
    }

    /// Split a line into the segments between its tabs, each with its dx from
    /// the line origin.  Empty segments (a leading or doubled tab) are dropped
    /// but still move the pen.  The piece after a tab is anchored to the stop
    /// by its alignment, so its dx can sit left of the stop.
    fn tab_segments<'t>(
        &self,
        text: &'t str,
        font: &XfaFont,
        stops: &TabStops,
    ) -> Vec<(f64, &'t str)> {
        let mut segments = Vec::new();
        let mut pen = 0.0;
        for (index, piece) in text.split('\t').enumerate() {
            if index > 0 {
                let (stop, align) = stops.next(pen);
                pen = self.tab_piece_x(piece, stop, align, pen, font);
            }
            if piece.is_empty() {
                continue;
            }
            segments.push((pen, piece));
            pen += self.measure.width(piece, font);
        }
        segments
    }

    /// Left edge of the piece that follows a tab stop.  The stop anchors the
    /// piece: left starts on it, right ends on it, center straddles it, and
    /// decimal puts the first decimal separator on it (pdfium sums the widths
    /// before the dot in cxfa_textlayout.cpp DoTabstops).  A piece wider than
    /// the gap never moves left past the current pen, matching pdfium's
    /// `left_ = min(fLeft, tab_width_)` clamp.
    fn tab_piece_x(
        &self,
        piece: &str,
        stop: f64,
        align: TabAlign,
        pen: f64,
        font: &XfaFont,
    ) -> f64 {
        let width = self.measure.width(piece, font);
        let x = match align {
            TabAlign::Left => stop,
            TabAlign::Right => stop - width,
            TabAlign::Center => stop - width / 2.0,
            TabAlign::Decimal => match decimal_separator_offset(piece) {
                Some(dot) => stop - self.measure.width(&piece[..dot], font),
                None => stop - width,
            },
        };
        x.max(pen)
    }

    fn text_run(
        &mut self,
        meta: TextMeta<'_>,
        text: &str,
        rect: Tr,
        font: &XfaFont,
        para: Option<&El>,
        clip: bool,
    ) -> XfaTextRun {
        let TextMeta {
            role,
            align,
            valign,
        } = meta;
        let line_height = (font.size * LINE_HEIGHT_FACTOR).max(font.size);
        let block_height = font.size;
        let top = match valign {
            "middle" => rect.y + (rect.h - block_height) / 2.0,
            "bottom" => rect.y + rect.h - block_height,
            _ => rect.y,
        };
        let margin_left = para
            .and_then(|p| measure_attr(p, "marginLeft"))
            .unwrap_or(0.0);
        let margin_right = para
            .and_then(|p| measure_attr(p, "marginRight"))
            .unwrap_or(0.0);
        let indent = para
            .and_then(|p| measure_attr(p, "textIndent"))
            .unwrap_or(0.0);
        let available = (rect.w - margin_left - margin_right).max(0.0);
        let stops = para_tab_stops(para);
        let has_tabs = text.contains('\t');
        let measured = self.line_advance(text, font, &stops);
        let width = measured.min(available);
        // A line with tabs is left-aligned: its tab stops are measured from the
        // line origin, so centring or right-aligning it would move the stops.
        let align = if has_tabs {
            XfaTextAlign::Left
        } else {
            match align {
                "center" => XfaTextAlign::Center,
                "right" => XfaTextAlign::Right,
                "justify" => XfaTextAlign::Left,
                _ => XfaTextAlign::Left,
            }
        };
        let origin_x = rect.x
            + margin_left
            + indent
            + match align {
                XfaTextAlign::Left => 0.0,
                XfaTextAlign::Center => (available - width) / 2.0,
                XfaTextAlign::Right => available - width,
            };
        // A fixed-h static leaf clips what its line paints past the box edge.
        // The 0.2 em line-break tolerance is kept: pdfium lets a line exceed
        // the box by that much without breaking, so those runs stay unclipped.
        let clipped = clip
            && origin_x + measured > rect.x + available + font.size * LINE_BREAK_TOLERANCE + 1e-6;
        let baseline_top = top + font.size * ASCENT_FACTOR;
        let text_rect = Tr {
            x: rect.x,
            y: top,
            w: available,
            h: block_height,
        };
        XfaTextRun {
            role,
            text: text.to_string(),
            rect: to_pdf(text_rect, self.page_height),
            origin_x,
            baseline: self.page_height - baseline_top,
            font: font.clone(),
            align,
            valign: match valign {
                "middle" => XfaVerticalAlign::Middle,
                "bottom" => XfaVerticalAlign::Bottom,
                _ => XfaVerticalAlign::Top,
            },
            line_height,
            word_spacing: 0.0,
            tabs: if has_tabs {
                self.tab_segments(text, font, &stops)
                    .into_iter()
                    .map(|(dx, segment)| (dx, segment.to_string()))
                    .collect()
            } else {
                Vec::new()
            },
            clip: clipped,
        }
    }

    /// Lays `text` out as one or more runs inside `rect`.
    ///
    /// When `wrap` is false, or the whole string fits the available width and
    /// carries no hard line break, this is exactly the single run
    /// [Self::text_run] builds, so fitted pages keep their geometry byte for
    /// byte.  Otherwise the text is broken on explicit newlines, CJK
    /// characters and Latin word boundaries (an over-long word falls back to
    /// per-character breaks) and every line gets its own run.  The line step
    /// is the paragraph `lineHeight` when declared (>= 1pt, cxfa_node.cpp:
    /// 2422-2432) and font size * 1.2 otherwise; the vertical alignment uses
    /// pdfium's text height, (lines - 1) * step + font size (cxfa_node.cpp:
    /// 3900-3902), which reduces to the old font-size block for one line.
    #[allow(clippy::too_many_arguments)]
    fn text_runs(
        &mut self,
        meta: TextMeta<'_>,
        text: &str,
        rect: Tr,
        font: &XfaFont,
        para: Option<&El>,
        wrap: bool,
        clip: bool,
    ) -> Vec<XfaTextRun> {
        let TextMeta {
            role,
            align,
            valign,
        } = meta;
        let margin_left = para
            .and_then(|p| measure_attr(p, "marginLeft"))
            .unwrap_or(0.0);
        let margin_right = para
            .and_then(|p| measure_attr(p, "marginRight"))
            .unwrap_or(0.0);
        let available = (rect.w - margin_left - margin_right).max(0.0);
        let stops = para_tab_stops(para);
        // pdfium lets a line exceed the box by 0.2 em before breaking
        // (CFGAS_Break::IsGreaterThanLineWidth adds SetLineBreakTolerance;
        // cxfa_textlayout.cpp:233 sets it to font size * 0.2 for static text,
        // cxfa_node.cpp:3498 for a field's text out).
        let tolerance = font.size * LINE_BREAK_TOLERANCE;
        if !wrap
            || (!text.contains('\n')
                && self.line_advance(text, font, &stops) <= available + tolerance)
        {
            // A single line always paints, even when its em box is taller than
            // the content rect: the goldens keep it (Date_FormCale's 10 pt line
            // in a 27 pt draw, Test_RadioButton's 16 pt label in a 18.8 pt box)
            // and only later wrapped lines are dropped.
            return vec![self.text_run(
                TextMeta {
                    role,
                    align,
                    valign,
                },
                text,
                rect,
                font,
                para,
                clip,
            )];
        }

        let indent = para
            .and_then(|p| measure_attr(p, "textIndent"))
            .unwrap_or(0.0);
        let lines = self.wrap_text(text, font, available, &stops);
        let line_height = para_line_height(font, para);
        let block_height = font.size;
        let count = lines.len();
        let text_height = (count - 1) as f64 * line_height + block_height;
        let top = match valign {
            "middle" => rect.y + (rect.h - text_height) / 2.0,
            "bottom" => rect.y + rect.h - text_height,
            _ => rect.y,
        };
        let justify = align == "justify";
        let align = match align {
            "center" => XfaTextAlign::Center,
            "right" => XfaTextAlign::Right,
            _ => XfaTextAlign::Left,
        };
        let mut runs = Vec::with_capacity(count);
        for (index, line) in lines.into_iter().enumerate() {
            // A tab line is left-aligned and never justified: its stops are
            // relative to the line origin, and stretching would move them.
            let has_tabs = line.contains('\t');
            let line_align = if has_tabs { XfaTextAlign::Left } else { align };
            let line_top = top + index as f64 * line_height;
            // A fixed-h box clips: a wrapped line whose block falls past the
            // box is dropped instead of growing the box (the sibling cursor
            // already uses the declared h).  The first line is kept so a box
            // shorter than the font never loses its whole text.
            if clip && index > 0 && line_top + block_height > rect.y + rect.h + 1e-6 {
                continue;
            }
            let measured = self.line_advance(&line, font, &stops);
            let width = measured.min(available);
            // A justified paragraph stretches every line but the last to the
            // box width by widening the inter-word spaces; the last line keeps
            // the paragraph's ordinary (left) alignment.  The first line also
            // loses its `textIndent` width.  A line with no space (CJK) is not
            // stretched: word spacing only exists between words.
            let word_spacing = if justify && !has_tabs && index + 1 < count {
                let spaces = line.matches(' ').count();
                let line_available = available - if index == 0 { indent } else { 0.0 };
                if spaces > 0 {
                    ((line_available - measured) / spaces as f64).max(0.0)
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let origin_x = rect.x
                + margin_left
                + if index == 0 { indent } else { 0.0 }
                + match line_align {
                    XfaTextAlign::Left => 0.0,
                    XfaTextAlign::Center => (available - width) / 2.0,
                    XfaTextAlign::Right => available - width,
                };
            // Clip each wrapped line to its own box, not to the leaf's first
            // line: a tab segment or an unbreakable wide glyph can still put
            // ink past this line's right edge.
            let clipped = clip && origin_x + measured > rect.x + available + tolerance + 1e-6;
            let tabs: Vec<(f64, String)> = if has_tabs {
                self.tab_segments(&line, font, &stops)
                    .into_iter()
                    .map(|(dx, segment)| (dx, segment.to_string()))
                    .collect()
            } else {
                Vec::new()
            };
            let baseline_top = line_top + font.size * ASCENT_FACTOR;
            let text_rect = Tr {
                x: rect.x,
                y: line_top,
                w: available,
                h: block_height,
            };
            runs.push(XfaTextRun {
                role,
                text: line,
                rect: to_pdf(text_rect, self.page_height),
                origin_x,
                baseline: self.page_height - baseline_top,
                font: font.clone(),
                align: line_align,
                valign: match valign {
                    "middle" => XfaVerticalAlign::Middle,
                    "bottom" => XfaVerticalAlign::Bottom,
                    _ => XfaVerticalAlign::Top,
                },
                line_height,
                word_spacing,
                tabs,
                clip: clipped,
            });
        }
        runs
    }

    /// Breaks `text` into display lines no wider than `available`.  Explicit
    /// newlines are hard breaks; Chinese/Japanese/Korean characters may break
    /// anywhere (each is measured on its own); other scripts break on spaces,
    /// with a single over-long word split per character.
    fn wrap_text(
        &self,
        text: &str,
        font: &XfaFont,
        available: f64,
        stops: &TabStops,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        for paragraph in text.split('\n') {
            self.wrap_paragraph(paragraph, font, available, stops, &mut lines);
        }
        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }

    fn wrap_paragraph(
        &self,
        paragraph: &str,
        font: &XfaFont,
        available: f64,
        stops: &TabStops,
        lines: &mut Vec<String>,
    ) {
        // pdfium only breaks once the line is wider than the box plus its
        // line-break tolerance (CFGAS_Break::IsGreaterThanLineWidth,
        // cfgas_break.cpp:87-91; tolerance = font size * 0.2 from
        // cxfa_textlayout.cpp:233).
        let limit = available + font.size * LINE_BREAK_TOLERANCE;
        // Without a usable width every break would produce a one-character
        // column, so keep the paragraph on one line instead.
        if available <= 0.0 || self.line_advance(paragraph, font, stops) <= limit {
            lines.push(paragraph.to_string());
            return;
        }
        let chars: Vec<char> = paragraph.chars().collect();
        let mut line = String::new();
        let mut line_width = 0.0;
        let mut index = 0;
        while index < chars.len() {
            let ch = chars[index];
            let end = if ch.is_whitespace() || is_break_char(ch) {
                index + 1
            } else {
                let mut end = index + 1;
                while end < chars.len() && !chars[end].is_whitespace() && !is_break_char(chars[end])
                {
                    end += 1;
                }
                end
            };
            let token: String = chars[index..end].iter().collect();
            index = end;
            // A tab is a single whitespace token that jumps to the next stop
            // from the current pen rather than taking a glyph width.
            let token_width = if token == "\t" {
                stops.advance(line_width)
            } else {
                self.measure.width(&token, font)
            };
            if token.chars().all(char::is_whitespace) {
                if !line.is_empty() {
                    line.push_str(&token);
                    line_width += token_width;
                }
                continue;
            }
            if line_width + token_width <= limit + 1e-6 {
                line.push_str(&token);
                line_width += token_width;
                continue;
            }
            if !line.trim_end().is_empty() {
                lines.push(line.trim_end().to_string());
            }
            line.clear();
            line_width = 0.0;
            if token_width <= limit + 1e-6 {
                line.push_str(&token);
                line_width = token_width;
                continue;
            }
            for piece in token.chars() {
                let piece_width = self.measure.width(&piece.to_string(), font);
                if line_width + piece_width > limit + 1e-6 && !line.is_empty() {
                    lines.push(line.trim_end().to_string());
                    line.clear();
                    line_width = 0.0;
                }
                line.push(piece);
                line_width += piece_width;
            }
        }
        if !line.trim_end().is_empty() || lines.is_empty() {
            lines.push(line.trim_end().to_string());
        }
    }

    /// Emits one text item per wrapped line, in top-to-bottom order.
    /// Human-readable text for a 1D barcode, following pdfium
    /// CBC_OneDimWriter::RenderDeviceResult (BC_OneDimWriter.cpp:174-289):
    /// a strip font_size+1 high sits at the widget bottom (textLocation
    /// below, the default) or top (above), the text is centred horizontally
    /// and the baseline is 1 pt above the widget bottom (below) or font_size
    /// below the top (above).  Only 1D symbols have text; 2D writers never
    /// call ShowChars.  pdfium draws no text when the value contains a space
    /// or the measured width is under 1 pt.
    fn barcode_label(
        &self,
        symbology: XfaBarcodeKind,
        value: &str,
        checksum: bool,
        node: &El,
        spec: Option<&El>,
        content_box: Tr,
    ) -> Option<XfaTextRun> {
        let location = barcode_text_location(spec);
        if location == BarcodeTextLocation::None {
            return None;
        }
        let text = barcode_label_text(symbology, value, checksum)?;
        let mut font = node_font(node);
        font.size = font.size.abs().floor();
        if font.size < 1.0 {
            return None;
        }
        let text_width = self.measure.width(&text, &font);
        if text_width < 1.0 {
            return None;
        }
        let field = to_pdf(content_box, self.page_height);
        let strip_height = font.size + 1.0;
        let embedded = matches!(
            location,
            BarcodeTextLocation::AboveEmbedded | BarcodeTextLocation::BelowEmbedded
        );
        let (left, right) = if embedded {
            let center = (field.left + field.right) / 2.0;
            (center - text_width / 2.0, center + text_width / 2.0)
        } else {
            (field.left, field.right)
        };
        let (bottom, top, baseline) = match location {
            BarcodeTextLocation::Above | BarcodeTextLocation::AboveEmbedded => {
                (field.top - strip_height, field.top, field.top - font.size)
            }
            _ => (
                field.bottom,
                field.bottom + strip_height,
                field.bottom + 1.0,
            ),
        };
        let strip = XfaBox {
            left,
            bottom,
            right,
            top,
        };
        let origin_x = (field.left + field.right) / 2.0 - text_width / 2.0;
        let run = XfaTextRun {
            role: "barcode",
            text,
            rect: strip,
            origin_x,
            baseline,
            font: font.clone(),
            align: XfaTextAlign::Left,
            valign: XfaVerticalAlign::Top,
            line_height: font.size * 1.2,
            word_spacing: 0.0,
            tabs: Vec::new(),
            clip: false,
        };
        Some(run)
    }

    fn push_text_items(
        &mut self,
        name: &str,
        ui: &Option<String>,
        bind: Option<String>,
        runs: Vec<XfaTextRun>,
    ) {
        for run in runs {
            self.items.push(XfaItem {
                kind: XfaItemKind::Text,
                name: name.to_string(),
                rect: run.rect,
                fill: None,
                edge: None,
                edge_thickness: 0.0,
                ui: ui.clone(),
                bind: bind.clone(),
                text: Some(run),
                barcode: None,
                image: None,
            });
        }
    }

    /// Reads an image value for a template field/draw and decodes its inline
    /// content.  pdfium's XFA_LoadImageData (cxfa_node.cpp:474-517) accepts
    /// href/usehref or inline content with a transfer encoding; the layout
    /// only decodes inline base64 (default) and stores href for an optional
    /// provider.  Every `aspect` mode is carried; the shared
    /// [crate::image::image_placement] geometry turns it into a rectangle, so
    /// an unknown value is the only one that skips the image.
    ///
    /// A form packet `<value><image>` with a matching field name wins over
    /// the template placeholder.  pdfium's `CXFA_ImageLayoutData::LoadImageData`
    /// reads the *form* node's value (`GetFormValueIfExists`,
    /// cxfa_node.cpp:891-906) and only `ResetData` falls back to the template
    /// default (cxfa_node.cpp:3246-3257).  The form packet is parsed lazily
    /// (only when an image field is laid out) and a bad form image warns and
    /// falls back to the template.
    fn image_value(&mut self, node: &El) -> Option<XfaImage> {
        let name = node.attr("name").unwrap_or("");
        // The template image carries the geometry defaults (aspect and the
        // containing para's alignment); a form image may override both.
        let template = node.child("value")?.child("image")?;
        let para = node.child("para");
        self.ensure_form_images();
        if let Some(form) = self.find_form_image(name).cloned() {
            if let Some(image) = self.build_image(name, &form, para) {
                return Some(image);
            }
            self.warn(format!(
                "{name}: form image could not be decoded; using template image"
            ));
        }
        self.build_image(name, template, para)
    }

    /// Parses the form packet once, on the first image leaf.  A document
    /// without any image field never reads the form packet at all.
    fn ensure_form_images(&mut self) {
        if self.form_images.is_some() {
            return;
        }
        let entries = self
            .form
            .packet("form")
            .and_then(|xml| parse_xml(xml).ok())
            .map(|root| {
                let mut out = Vec::new();
                collect_form_images(&root, &mut Vec::new(), &mut out);
                out
            })
            .unwrap_or_default();
        self.form_images = Some(entries);
    }

    /// Exact path first, then the shortest suffix path, mirroring
    /// [`Self::dataset_value`]'s name matching.
    fn find_form_image(&self, name: &str) -> Option<&El> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let entries = self.form_images.as_ref()?;
        let suffix = format!(".{name}");
        entries
            .iter()
            .find(|entry| entry.path == name || entry.path.ends_with(&suffix))
            .map(|entry| &entry.image)
    }

    /// Builds one XfaImage from a `<image>` element (template or form),
    /// reusing the existing base64 filter, href handling and format detect.
    fn build_image(&mut self, name: &str, image: &El, para: Option<&El>) -> Option<XfaImage> {
        let aspect = match image.attr("aspect") {
            None => XfaImageAspect::Fit,
            Some(value) => match value.to_ascii_lowercase().as_str() {
                "fit" => XfaImageAspect::Fit,
                "height" => XfaImageAspect::Height,
                "width" => XfaImageAspect::Width,
                "none" => XfaImageAspect::None,
                "actual" => XfaImageAspect::Actual,
                other => {
                    self.warn(format!(
                        "{name}: image aspect \"{other}\" is not implemented; image skipped"
                    ));
                    return None;
                }
            },
        };
        // XFA 3.3 puts alignment on the containing draw/field's <para>; some
        // producers also write it on <image>.  Prefer the image attribute so
        // an explicit anchor wins, and warn (defaulting) on an unknown name.
        let h_align = match image
            .attr("hAlign")
            .or_else(|| para.and_then(|para| para.attr("hAlign")))
        {
            None => XfaHAlign::Left,
            Some(raw) => XfaHAlign::from_name(raw).unwrap_or_else(|| {
                self.warn(format!(
                    "{name}: image hAlign \"{raw}\" is not implemented; using left"
                ));
                XfaHAlign::Left
            }),
        };
        let v_align = match image
            .attr("vAlign")
            .or_else(|| para.and_then(|para| para.attr("vAlign")))
        {
            None => XfaVAlign::Top,
            Some(raw) => XfaVAlign::from_name(raw).unwrap_or_else(|| {
                self.warn(format!(
                    "{name}: image vAlign \"{raw}\" is not implemented; using top"
                ));
                XfaVAlign::Top
            }),
        };
        let content_type = image.attr("contentType").unwrap_or("").to_string();
        if let Some(href) = image
            .attr("href")
            .or_else(|| image.attr("usehref"))
            .map(str::trim)
            .filter(|href| !href.is_empty())
        {
            // pdfium looks a non-http/ftp href up in /Names /XFAImages before
            // opening a linked file (XFA_LoadImageData, cxfa_node.cpp:492-509).
            let named = if href.starts_with("http://") || href.starts_with("ftp://") {
                None
            } else {
                self.form.named_image(href)
            };
            if let Some(data) = named {
                let format = image_format(&data);
                return Some(XfaImage {
                    source: XfaImageSource::Inline(data),
                    format,
                    content_type,
                    aspect,
                    h_align,
                    v_align,
                });
            }
            return Some(XfaImage {
                source: XfaImageSource::Href(href.to_string()),
                format: XfaImageFormat::Unknown,
                content_type,
                aspect,
                h_align,
                v_align,
            });
        }
        let encoding = image.attr("transferEncoding").unwrap_or("base64");
        if !encoding.eq_ignore_ascii_case("base64") {
            self.warn(format!(
                "{name}: image transferEncoding \"{encoding}\" is not base64; image skipped"
            ));
            return None;
        }
        let data = decode_base64(&image.all_text());
        if data.is_empty() {
            self.warn(format!(
                "{name}: image has no base64 payload; image skipped"
            ));
            return None;
        }
        let format = image_format(&data);
        Some(XfaImage {
            source: XfaImageSource::Inline(Arc::new(data)),
            format,
            content_type,
            aspect,
            h_align,
            v_align,
        })
    }

    /// Runtime field value (script update) for this node, matched by its
    /// canonical indexed SOM path first and the unindexed template path as a
    /// wildcard for every repeated instance.  Ambiguous leaf names are resolved
    /// once when the runtime map is normalized, so same-named fields in other
    /// branches never receive each other's writes.
    fn runtime_value(&self, node: &El) -> Option<String> {
        let name = node.attr("name")?.trim();
        if name.is_empty() {
            return None;
        }
        self.runtime_lookup_path(&self.current_indexed_path())
    }

    fn runtime_lookup_path(&self, indexed: &str) -> Option<String> {
        if indexed.is_empty() {
            return None;
        }
        if let Some(value) = self.runtime_values.get(indexed) {
            return Some(value.clone());
        }
        let template = unindexed_path(indexed);
        if template != indexed {
            if let Some(value) = self.runtime_values.get(&template) {
                return Some(value.clone());
            }
        }
        None
    }

    /// Value text as the widget displays it: date/time values use the
    /// locale display picture (CXFA_Node::GetPictureContent, cxfa_node.cpp:
    /// 5013-5095), password edits show one bullet per character, and every
    /// other value is the raw content.
    fn display_value(&mut self, node: &El) -> Option<String> {
        let value = node.child("value");
        // The template declares the value type; the data supplies the text.
        let temporal = value.and_then(|value| {
            ["date", "time", "dateTime"]
                .into_iter()
                .find(|name| value.child(name).is_some())
        });
        if let Some(raw) = self.runtime_value(node) {
            return self.dataset_display(node, temporal, raw);
        }
        if let Some(raw) = self.dataset_value(node) {
            return self.dataset_display(node, temporal, raw);
        }
        let value = value?;
        if let Some(kind) = temporal {
            let content = value.child(kind)?;
            let raw = unescape(&content.all_text());
            if raw.trim().is_empty() {
                return None;
            }
            return Some(self.format_temporal(node, kind, raw.trim()));
        }
        let mut text = resolve_value(node)?;
        if node
            .child("ui")
            .and_then(|ui| ui.child("passwordEdit"))
            .is_some()
        {
            text = text.chars().map(|_| '\u{2022}').collect();
        }
        Some(text)
    }

    /// Static datasets value bound to a field.  XFA SOM names mirror the
    /// datasets tree, so an exact path wins and the shortest same-suffix
    /// path is the fallback (the rule `torcular-content::forms` uses).
    fn dataset_value(&self, node: &El) -> Option<String> {
        if node.name != "field" {
            return None;
        }
        let name = node.attr("name")?.trim();
        if name.is_empty() {
            return None;
        }
        // Inside a container the same-named data element owns the value; a
        // repeated instance must never borrow another instance's leaf, so a
        // missing child is unbound rather than a suffix search.
        if let Some(scope) = &self.data_scope {
            if let Some(child) = scope.children_named(name).next() {
                return Some(child.all_text());
            }
            if self.instance_depth > 0 {
                return None;
            }
        }
        if let Some(value) = self.datasets.iter().find(|value| value.path == name) {
            return Some(value.value.clone());
        }
        let suffix = format!(".{name}");
        self.datasets
            .iter()
            .filter(|value| value.path.ends_with(&suffix))
            .min_by_key(|value| value.path.len())
            .map(|value| value.value.clone())
    }

    fn dataset_display(
        &mut self,
        node: &El,
        temporal: Option<&str>,
        raw: String,
    ) -> Option<String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        if let Some(kind) = temporal {
            return Some(self.format_temporal(node, kind, raw));
        }
        let mut text = raw.to_string();
        if node
            .child("ui")
            .and_then(|ui| ui.child("passwordEdit"))
            .is_some()
        {
            text = text.chars().map(|_| '\u{2022}').collect();
        }
        Some(text)
    }

    /// Formats a date/time value with the display picture.  Month and day
    /// names are out of scope, so a pattern that needs them keeps the raw
    /// value and reports a warning instead of guessing a locale.
    fn format_temporal(&mut self, node: &El, kind: &str, raw: &str) -> String {
        let explicit = node
            .child("format")
            .and_then(|format| format.child("picture"))
            .map(|picture| unescape(&picture.all_text()))
            .filter(|picture| !picture.trim().is_empty());
        let locale = node
            .attr("locale")
            .unwrap_or(self.default_locale.as_str())
            .to_string();
        let pattern = match explicit {
            Some(pattern) => Some(pattern),
            None => match kind {
                "date" => self.locale_pattern(&locale, "date", "med"),
                "time" => self.locale_pattern(&locale, "time", "med"),
                _ => match (
                    self.locale_pattern(&locale, "date", "med"),
                    self.locale_pattern(&locale, "time", "med"),
                ) {
                    (Some(date), Some(time)) => Some(format!("{date}T{time}")),
                    _ => None,
                },
            },
        };
        let Some(pattern) = pattern else {
            self.warn(format!(
                "no display picture for {kind} value; raw value shown"
            ));
            return raw.to_string();
        };
        // Month names come from the document's localeSet (CXFA_Node::
        // GetCalendarSymbols); the built-in table is only the fallback for a
        // locale the packet does not carry.  Quoted CJK literals
        // (zh_HK's YYYY'年'M'月'D'日') are part of the picture and pass through.
        let full_months = self
            .month_names(&locale, false)
            .or_else(|| builtin_month_names(&locale, false));
        let abbr_months = self
            .month_names(&locale, true)
            .or_else(|| builtin_month_names(&locale, true));
        let formatted = match kind {
            "date" => parse_date_value(raw).and_then(|(y, m, d)| {
                format_date_pattern(
                    &pattern,
                    y,
                    m,
                    d,
                    full_months.as_deref(),
                    abbr_months.as_deref(),
                )
            }),
            "time" => {
                parse_time_value(raw).and_then(|(h, mi, s)| format_time_pattern(&pattern, h, mi, s))
            }
            _ => parse_date_value(raw).zip(parse_time_value(raw)).and_then(
                |((y, m, d), (h, mi, s))| {
                    format_date_time_pattern(
                        &pattern,
                        y,
                        m,
                        d,
                        h,
                        mi,
                        s,
                        full_months.as_deref(),
                        abbr_months.as_deref(),
                    )
                },
            ),
        };
        match formatted {
            Some(text) => text,
            None => {
                self.warn(format!(
                    "{kind} picture {pattern:?} needs names or is unsupported; raw value shown"
                ));
                raw.to_string()
            }
        }
    }

    /// Medium date/time picture for one locale from the localeSet packet.
    fn locale_pattern(&self, locale: &str, group: &str, category: &str) -> Option<String> {
        let root = self.locale_set.as_ref()?;
        let container = match group {
            "date" => "datePatterns",
            "time" => "timePatterns",
            _ => return None,
        };
        let child = match group {
            "date" => "datePattern",
            "time" => "timePattern",
            _ => return None,
        };
        let find = |name: &str| {
            root.kids("locale")
                .find(|candidate| candidate.attr("name") == Some(name))
                .and_then(|locale| locale.child(container))
                .and_then(|patterns| {
                    patterns
                        .kids(child)
                        .find(|pattern| pattern.attr("name") == Some(category))
                })
                .map(|pattern| unescape(&pattern.all_text()))
                .filter(|text| !text.trim().is_empty())
        };
        find(locale).or_else(|| root.kids("locale").next().and_then(|_| find("en_US")))
    }

    /// Month names for one locale from the localeSet packet.  The packet
    /// carries both the full (`<monthNames>`) and abbreviated
    /// (`<monthNames abbr="1">`) lists (CXFA_Node::GetCalendarSymbols).
    fn month_names(&self, locale: &str, abbreviated: bool) -> Option<Vec<String>> {
        let root = self.locale_set.as_ref()?;
        let find = |name: &str| {
            root.kids("locale")
                .find(|candidate| candidate.attr("name") == Some(name))
                .and_then(|locale| locale.child("calendarSymbols"))
                .and_then(|symbols| {
                    symbols.kids("monthNames").find(|names| {
                        let is_abbr = match names.attr("abbr") {
                            Some(flag) => flag != "0" && !flag.eq_ignore_ascii_case("false"),
                            None => false,
                        };
                        is_abbr == abbreviated
                    })
                })
                .map(|names| {
                    names
                        .kids("month")
                        .map(|month| unescape(&month.all_text()))
                        .collect::<Vec<_>>()
                })
                .filter(|names| names.len() >= 12)
        };
        find(locale).or_else(|| find("en_US"))
    }

    /// Always-open choice lists paint one line per item and highlight the
    /// selected one (CFWL_ListBox, cfwl_listboxtp.cpp:31-70).
    fn layout_list_box(
        &mut self,
        name: &str,
        node: &El,
        content_box: Tr,
        thickness: f64,
        ui: Option<String>,
    ) {
        let font = node_font(node);
        // CFWL_ListBox::CalcItemHeight: font size + 2 * kItemTextMargin
        // (cfwl_listbox.cpp:33,600-603).
        let line_height = font.size + 4.0;
        let items: Vec<String> = node
            .child("items")
            .map(|items| {
                items
                    .children
                    .iter()
                    .map(|item| unescape(&item.all_text()))
                    .collect()
            })
            .unwrap_or_default();
        let selected = self
            .runtime_value(node)
            .or_else(|| self.dataset_value(node))
            .or_else(|| raw_value(node))
            .and_then(|value| items.iter().position(|item| item.trim() == value.trim()));
        let inner = content_box.deflate(thickness, thickness, thickness, thickness);
        let bottom = inner.y + inner.h;
        let mut top = inner.y;
        for (index, item) in items.iter().enumerate() {
            // The widget clips rows to its box; do not paint a row that
            // would extend past the bottom edge (the golden clips its last
            // row, which a stream without a clip path cannot reproduce).
            if top + line_height > bottom {
                break;
            }
            let row = Tr {
                x: inner.x,
                y: top,
                w: inner.w,
                h: line_height.min(bottom - top),
            };
            if selected == Some(index) {
                let mut highlight = XfaItem::border(name, to_pdf(row, self.page_height));
                highlight.edge = None;
                highlight.fill = Some(LIST_SELECTION_FILL);
                highlight.ui = Some("choiceRow".to_string());
                self.items.push(highlight);
            }
            let mut row_font = font.clone();
            if selected == Some(index) {
                row_font.color = [0xFF, 0xFF, 0xFF, 0xFF];
            }
            // The item's line step is its height (cfde_textout.cpp:333-335,
            // 418) and the golden's single line sits on the step's bottom.
            // The painter derives the baseline from rect.top + ascent, so
            // place the rect top to put the baseline on the step bottom.
            let text_top = line_height - font.size * ASCENT_FACTOR;
            let run = self.text_run(
                TextMeta {
                    role: "value",
                    align: "left",
                    valign: "top",
                },
                item,
                row.deflate(2.0, text_top, 2.0, 2.0),
                &row_font,
                node.child("para"),
                false,
            );
            self.items.push(XfaItem {
                kind: XfaItemKind::Text,
                name: name.to_string(),
                rect: run.rect,
                fill: None,
                edge: None,
                edge_thickness: 0.0,
                ui: ui.clone(),
                bind: node
                    .child("bind")
                    .and_then(|b| b.attr("match"))
                    .map(str::to_string),
                text: Some(run),
                barcode: None,
                image: None,
            });
            top += line_height;
        }
    }
}

fn ui_kind(node: &El) -> Option<String> {
    let ui = node.child("ui")?;
    ui.children.first().map(|child| child.name.clone())
}

/// Combo-box drop-down button fill (cfwl_widgettp.cpp:65, normal state).
const COMBO_BUTTON_FILL: [u8; 4] = [0xAF, 0xCC, 0xFB, 0xFF];
/// List-box selected row fill (cfwl_utils.h:24 kFwlThemeColorBackgroundSelected).
const LIST_SELECTION_FILL: [u8; 4] = [153, 193, 218, 0xFF];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChoiceOpen {
    /// open="userControl" (the default): one line plus a drop-down button.
    Combo,
    /// open="always" / "multiSelect": every item is a row.
    List,
}

fn choice_list_open(node: &El) -> ChoiceOpen {
    let open = node
        .child("ui")
        .and_then(|ui| ui.child("choiceList"))
        .and_then(|choice| choice.attr("open"));
    match open {
        Some("always") | Some("multiSelect") => ChoiceOpen::List,
        _ => ChoiceOpen::Combo,
    }
}

/// Check-button shape and mark.  The XFA mark attribute names the sign
/// (cxfa_ffcheckbutton.cpp:64-100); the AcroForm /MK /CA codes 4 8 H l n u
/// are accepted as aliases.  shape="round" falls back to the circle mark.
fn check_button_style(node: &El) -> (bool, &'static str) {
    let check = node.child("ui").and_then(|ui| ui.child("checkButton"));
    let round = check.and_then(|button| button.attr("shape")) == Some("round");
    let mark = check
        .and_then(|button| button.attr("mark"))
        .unwrap_or("")
        .to_ascii_lowercase();
    let mark = match mark.as_str() {
        "check" | "4" => "check",
        "cross" | "8" => "cross",
        "circle" | "l" => "circle",
        "diamond" | "u" => "diamond",
        "square" | "n" => "square",
        "star" | "h" => "star",
        _ => {
            if round {
                "circle"
            } else {
                "cross"
            }
        }
    };
    (round, mark)
}

/// A check button is on when its raw value equals the first item
/// (CXFA_Node::GetCheckState, cxfa_node.cpp:4217-4240).  A nil or empty
/// value is off, and the second item is the neutral state, which the golden
/// paints as nothing when allowNeutral is absent.
fn check_state_with(node: &El, raw: Option<String>) -> bool {
    let Some(raw) = raw else {
        return false;
    };
    let Some(items) = node.child("items") else {
        return false;
    };
    items
        .children
        .first()
        .map(|first| unescape(&first.all_text()).trim() == raw.trim())
        .unwrap_or(false)
}

/// First non-empty child content of value (<value><integer>1</integer>).
fn raw_value(node: &El) -> Option<String> {
    let value = node.child("value")?;
    value
        .children
        .iter()
        .map(|child| unescape(&child.all_text()))
        .find(|text| !text.trim().is_empty())
}

/// Parses a date value: 20160406, 2016-04-06 or, when the year is last,
/// 06/04/2016.  Returns (year, month, day).
fn parse_date_value(raw: &str) -> Option<(i32, u32, u32)> {
    let parts: Vec<&str> = raw
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .collect();
    let (year, month, day) = match parts.as_slice() {
        [single] if single.len() == 8 => (
            single[0..4].parse().ok()?,
            single[4..6].parse().ok()?,
            single[6..8].parse().ok()?,
        ),
        [year, month, day] if year.len() == 4 => {
            (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?)
        }
        [day, month, year] if year.len() == 4 => {
            (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?)
        }
        _ => return None,
    };
    (1..=12).contains(&month).then_some((year, month, day))
}

/// Parses a time value (134505, 13:45:05).
fn parse_time_value(raw: &str) -> Option<(u32, u32, u32)> {
    let parts: Vec<&str> = raw
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .collect();
    let (hour, minute, second) = match parts.as_slice() {
        [single] if single.len() == 6 => (
            single[0..2].parse().ok()?,
            single[2..4].parse().ok()?,
            single[4..6].parse().ok()?,
        ),
        [hour, minute, second] => (
            hour.parse().ok()?,
            minute.parse().ok()?,
            second.parse().ok()?,
        ),
        _ => return None,
    };
    (hour < 24 && minute < 60 && second < 60).then_some((hour, minute, second))
}

/// Formats a date picture pattern.  MMM/MMMM use the locale's calendar
/// symbols when the caller supplies them; E/G (day/era names) remain
/// unsupported and keep the raw value.
fn format_date_pattern(
    pattern: &str,
    year: i32,
    month: u32,
    day: u32,
    full_months: Option<&[String]>,
    abbr_months: Option<&[String]>,
) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\'' {
            index += 1;
            while index < chars.len() {
                if chars[index] == '\'' {
                    if chars.get(index + 1) == Some(&'\'') {
                        out.push('\'');
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                out.push(chars[index]);
                index += 1;
            }
            continue;
        }
        if ch.is_ascii_alphabetic() {
            let start = index;
            while index < chars.len() && chars[index] == ch {
                index += 1;
            }
            let count = index - start;
            match ch {
                'Y' => match count {
                    4 => out.push_str(&format!("{year:04}")),
                    2 => out.push_str(&format!("{:02}", year.rem_euclid(100))),
                    _ => return None,
                },
                'M' => match count {
                    1 => out.push_str(&month.to_string()),
                    2 => out.push_str(&format!("{month:02}")),
                    3 => out.push_str(abbr_months?.get(month as usize - 1)?),
                    4 => out.push_str(full_months?.get(month as usize - 1)?),
                    _ => return None,
                },
                'D' => match count {
                    1 => out.push_str(&day.to_string()),
                    2 => out.push_str(&format!("{day:02}")),
                    _ => return None,
                },
                _ => return None,
            }
        } else {
            out.push(ch);
            index += 1;
        }
    }
    Some(out)
}

/// Formats a time picture pattern; meridiem (A) and zone (Z) are locale
/// symbols, so a pattern that uses them keeps the raw value.
fn format_time_pattern(pattern: &str, hour: u32, minute: u32, second: u32) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\'' {
            index += 1;
            while index < chars.len() {
                if chars[index] == '\'' {
                    if chars.get(index + 1) == Some(&'\'') {
                        out.push('\'');
                        index += 2;
                        continue;
                    }
                    index += 1;
                    break;
                }
                out.push(chars[index]);
                index += 1;
            }
            continue;
        }
        if ch.is_ascii_alphabetic() {
            let start = index;
            while index < chars.len() && chars[index] == ch {
                index += 1;
            }
            let count = index - start;
            match ch {
                'H' => match count {
                    1 => out.push_str(&hour.to_string()),
                    2 => out.push_str(&format!("{hour:02}")),
                    _ => return None,
                },
                'h' => {
                    let clock = if hour.is_multiple_of(12) {
                        12
                    } else {
                        hour % 12
                    };
                    match count {
                        1 => out.push_str(&clock.to_string()),
                        2 => out.push_str(&format!("{clock:02}")),
                        _ => return None,
                    }
                }
                'M' => match count {
                    1 => out.push_str(&minute.to_string()),
                    2 => out.push_str(&format!("{minute:02}")),
                    _ => return None,
                },
                'S' => match count {
                    1 => out.push_str(&second.to_string()),
                    2 => out.push_str(&format!("{second:02}")),
                    _ => return None,
                },
                // Meridiem, zone, era, day names.
                'A' | 'a' | 'Z' | 'z' | 'G' | 'E' => return None,
                // XFA uses T between date and time pictures.
                'T' => out.push('T'),
                _ => return None,
            }
        } else {
            out.push(ch);
            index += 1;
        }
    }
    Some(out)
}

/// dateTime pictures are date picture + literal T + time picture
/// (cxfa_node.cpp:5078-5084).
#[allow(clippy::too_many_arguments)]
fn format_date_time_pattern(
    pattern: &str,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    full_months: Option<&[String]>,
    abbr_months: Option<&[String]>,
) -> Option<String> {
    let (date, time) = pattern.split_once('T')?;
    let date = format_date_pattern(date, year, month, day, full_months, abbr_months)?;
    let time = format_time_pattern(time, hour, minute, second)?;
    Some(format!("{date}T{time}"))
}

/// Fallback month names for the corpus locales, used only when the
/// localeSet packet carries no entry for the locale (the packet wins).
fn builtin_month_names(locale: &str, abbreviated: bool) -> Option<Vec<String>> {
    const EN_FULL: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const EN_ABBR: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const FR_FULL: [&str; 12] = [
        "janvier",
        "février",
        "mars",
        "avril",
        "mai",
        "juin",
        "juillet",
        "août",
        "septembre",
        "octobre",
        "novembre",
        "décembre",
    ];
    const FR_ABBR: [&str; 12] = [
        "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.",
        "déc.",
    ];
    const NL_FULL: [&str; 12] = [
        "januari",
        "februari",
        "maart",
        "april",
        "mei",
        "juni",
        "juli",
        "augustus",
        "september",
        "oktober",
        "november",
        "december",
    ];
    const NL_ABBR: [&str; 12] = [
        "jan", "feb", "mrt", "apr", "mei", "jun", "jul", "aug", "sep", "okt", "nov", "dec",
    ];
    let language = locale.split(['_', '-']).next()?.to_ascii_lowercase();
    let names: &[&str; 12] = match (language.as_str(), abbreviated) {
        ("en", false) => &EN_FULL,
        ("en", true) => &EN_ABBR,
        ("fr", false) => &FR_FULL,
        ("fr", true) => &FR_ABBR,
        ("nl", false) => &NL_FULL,
        ("nl", true) => &NL_ABBR,
        _ => return None,
    };
    Some(names.iter().map(|name| (*name).to_string()).collect())
}

fn border_style(border: Option<&El>) -> (Option<XfaEdgeStyle>, f64) {
    let Some(border) = border else {
        return (None, DEFAULT_EDGE_THICKNESS);
    };
    let Some(edge) = border.child("edge") else {
        return (None, DEFAULT_EDGE_THICKNESS);
    };
    if edge.attr("presence") == Some("hidden") {
        return (None, DEFAULT_EDGE_THICKNESS);
    }
    let thickness = measure_attr(edge, "thickness").unwrap_or(DEFAULT_EDGE_THICKNESS);
    let style = match edge.attr("stroke").unwrap_or("solid") {
        "lowered" => XfaEdgeStyle::Lowered,
        "raised" => XfaEdgeStyle::Raised,
        "etched" => XfaEdgeStyle::Etched,
        "engraved" => XfaEdgeStyle::Engraved,
        _ => XfaEdgeStyle::Solid,
    };
    (Some(style), thickness)
}

fn caption_text(caption: &El) -> Option<String> {
    caption
        .child("value")
        .and_then(|value| {
            value
                .child("text")
                .map(|text| text.all_text())
                .or_else(|| value.child("exData").map(|data| data.all_text()))
        })
        .map(|text| unescape(&text))
        .filter(|text| !text.is_empty())
}

/// Line step of a node's paragraph: an explicit `lineHeight` of at least
/// 1pt wins, otherwise pdfium falls back to font size * 1.2 (cxfa_node.cpp:
/// 2422-2432).  The old one-line layout used the same default, so a paragraph
/// without `lineHeight` keeps its geometry.
fn para_line_height(font: &XfaFont, para: Option<&El>) -> f64 {
    para.and_then(|p| measure_attr(p, "lineHeight"))
        .filter(|line_height| *line_height >= 1.0)
        .unwrap_or((font.size * LINE_HEIGHT_FACTOR).max(font.size))
}

/// Whether a leaf's text wraps at the box width.
///
/// A multi-line textEdit always wraps: pdfium sets `line_wrap_` only for that
/// widget (cxfa_node.cpp:3503-3505).  Static text (a draw, or a field without
/// a widget) wraps too, but this slice only does so when the leaf has no
/// explicit h: a declared h keeps its height, and the old one-line clamp there
/// is also what keeps the absolute-positioned corpus stable when our
/// substitute face is a few percent wider than the golden's.  Fixed-h static
/// text is therefore still one line by default; `wrap_fixed` opts in to
/// wrapping it, clipping whatever does not fit the declared h.
fn leaf_text_wraps(node: &El, wrap_fixed: bool) -> bool {
    if is_static_text(node) {
        return wrap_fixed || measure_attr(node, "h").is_none();
    }
    node.child("ui")
        .and_then(|ui| ui.child("textEdit"))
        .and_then(|edit| edit.attr("multiLine"))
        .is_some_and(|value| matches!(value.trim(), "1" | "true"))
}

/// Static text: a draw, or a field that owns no editable widget.
fn is_static_text(node: &El) -> bool {
    node.name == "draw" || ui_kind(node).is_none()
}

/// Static text that declares an explicit h, so a fixed-h box clips its lines.
fn static_fixed_height(node: &El) -> bool {
    is_static_text(node) && measure_attr(node, "h").is_some()
}

/// True for scripts XFA may break between any two characters (Han, Kana,
/// Hangul, full-width forms and their supplementary planes).
fn is_break_char(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x11FF
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFF)
}

/// Where a 1D barcode label sits, from XFA textLocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarcodeTextLocation {
    None,
    Above,
    AboveEmbedded,
    Below,
    BelowEmbedded,
}

/// Characters a Code 39 symbol can carry (the encoding alphabet in
/// torcular-content::xfa_code39, including the * delimiter and space).
const CODE39_TEXT_ALPHABET: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-. *$/+%";
/// Codabar data characters; the A-D delimiters are not part of the value.
const CODABAR_TEXT_ALPHABET: &str = "0123456789-$:/.+";

/// XFA textLocation, case-insensitive; the XFA default is below.  An
/// unknown value keeps that default, like TextLocFromAttribute returning
/// nullopt for an enum outside its switch.
fn barcode_text_location(spec: Option<&El>) -> BarcodeTextLocation {
    let Some(raw) = spec.and_then(|b| b.attr("textLocation")) else {
        return BarcodeTextLocation::Below;
    };
    let value = raw.trim();
    if value.eq_ignore_ascii_case("none") {
        BarcodeTextLocation::None
    } else if value.eq_ignore_ascii_case("above") {
        BarcodeTextLocation::Above
    } else if value.eq_ignore_ascii_case("aboveEmbedded") {
        BarcodeTextLocation::AboveEmbedded
    } else if value.eq_ignore_ascii_case("belowEmbedded") {
        BarcodeTextLocation::BelowEmbedded
    } else {
        BarcodeTextLocation::Below
    }
}

/// The display string for a 1D barcode, or None when the value cannot be
/// encoded, is empty, or contains a space (pdfium skips ShowChars for a
/// space).  Code 128C pads an odd digit count with 0 (CBC_Code128::Encode),
/// and Code 39 drops a leading/trailing * while keeping the input case
/// (BC_OnedCode39Writer::RenderTextContents).
fn barcode_label_text(symbology: XfaBarcodeKind, value: &str, checksum: bool) -> Option<String> {
    if !barcode_encodable(symbology, value) {
        return None;
    }
    let mut text = value.to_string();
    match symbology {
        XfaBarcodeKind::Ean13 | XfaBarcodeKind::Ean8 | XfaBarcodeKind::UpcA => {
            text = ean_label_digits(symbology, value)?;
        }
        XfaBarcodeKind::Code128C if value.chars().count() % 2 == 1 => text.push('0'),
        XfaBarcodeKind::Code128A if value.chars().any(|ch| (ch as u32) < 32) => text.clear(),
        XfaBarcodeKind::Interleaved2Of5 if value.chars().count() % 2 == 1 => {
            text.insert(0, '0');
        }
        XfaBarcodeKind::Code39 => {
            if let Some(rest) = text.strip_prefix('*') {
                text = rest.to_string();
            }
            if let Some(rest) = text.strip_suffix('*') {
                text = rest.to_string();
            }
            // The XFA widget forces printCheckDigit on for Code 39, so the
            // check character appears in the text whenever it is computed.
            if checksum && !text.is_empty() {
                if let Some(check) = code39_check_character(&text) {
                    text.push(check);
                }
            }
        }
        _ => {}
    }
    if text.is_empty() || text.contains(' ') {
        return None;
    }
    Some(text)
}

/// Mod-43 check character for Code 39, mirroring pdfium CalcCheckSum
/// (BC_OnedCode39Writer.cpp:63-84).  The label needs it before the painter
/// encodes the symbol, and layout cannot depend on torcular-content, so the
/// small table and sum live here too.
fn code39_check_character(value: &str) -> Option<char> {
    const CHECKSUM: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ-. $/+%";
    let mut chars: Vec<char> = value.chars().collect();
    if chars.first() == Some(&'*') {
        chars.remove(0);
    }
    if chars.last() == Some(&'*') {
        chars.pop();
    }
    let mut sum = 0usize;
    for ch in chars {
        let upper = ch.to_ascii_uppercase();
        let index = CODE39_TEXT_ALPHABET.find(upper)?;
        if upper != '*' {
            sum += index;
        }
    }
    CHECKSUM.chars().nth(sum % CHECKSUM.chars().count())
}

/// EAN/UPC display digits after CBC_EANCode::Preprocess: a value of at most
/// the family data length is left-padded with zeros and gains the EAN check
/// digit; a longer value keeps its first full length (13/8/12) and its
/// supplied check digit.
fn ean_label_digits(symbology: XfaBarcodeKind, value: &str) -> Option<String> {
    let max_data = match symbology {
        XfaBarcodeKind::Ean13 => 12,
        XfaBarcodeKind::Ean8 => 7,
        XfaBarcodeKind::UpcA => 11,
        _ => return None,
    };
    if value.is_empty() || !value.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let digits: Vec<u8> = value.chars().map(|ch| ch as u8 - b'0').collect();
    if digits.len() <= max_data {
        let mut padded = vec![0u8; max_data - digits.len()];
        padded.extend_from_slice(&digits);
        let check = ean_check_digit(&padded);
        padded.push(check);
        Some(padded.iter().map(|digit| (b'0' + digit) as char).collect())
    } else {
        Some(value.chars().take(max_data + 1).collect())
    }
}

/// EANCalcChecksum (BC_OnedEANChecksum.cpp:9-22) over data digits.
fn ean_check_digit(data: &[u8]) -> u8 {
    let mut odd = 0u32;
    let mut even = 0u32;
    for (position, digit) in data.iter().rev().enumerate() {
        if position % 2 == 0 {
            odd += u32::from(*digit);
        } else {
            even += u32::from(*digit);
        }
    }
    ((10 - (odd * 3 + even) % 10) % 10) as u8
}

/// Whether the encoder in torcular-content can turn this value into a
/// symbol.  Layout cannot depend on that crate, so the preconditions live
/// here too; they mirror xfa_code128, xfa_code39, xfa_codabar and xfa_ean.
fn barcode_encodable(symbology: XfaBarcodeKind, value: &str) -> bool {
    let count = value.chars().count();
    let digits = || value.chars().all(|ch| ch.is_ascii_digit());
    match symbology {
        XfaBarcodeKind::Code128 => {
            (1..=80).contains(&count) && value.chars().all(|ch| (32..=126).contains(&(ch as u32)))
        }
        XfaBarcodeKind::Code128C => (1..=80).contains(&count) && digits(),
        XfaBarcodeKind::Code128A => {
            (1..=80).contains(&count) && value.chars().all(|ch| (ch as u32) <= 95)
        }
        XfaBarcodeKind::Code39 => {
            (1..=80).contains(&count)
                && value
                    .chars()
                    .all(|ch| CODE39_TEXT_ALPHABET.contains(ch.to_ascii_uppercase()))
        }
        XfaBarcodeKind::Code39Extended => {
            (1..=80).contains(&count) && value.chars().all(|ch| (ch as u32) <= 127)
        }
        XfaBarcodeKind::Codabar => {
            (1..=8192).contains(&count)
                && value
                    .chars()
                    .all(|ch| CODABAR_TEXT_ALPHABET.contains(ch.to_ascii_uppercase()))
        }
        XfaBarcodeKind::Interleaved2Of5
        | XfaBarcodeKind::Standard2Of5
        | XfaBarcodeKind::Industrial2Of5
        | XfaBarcodeKind::Matrix2Of5 => (1..=8192).contains(&count) && digits(),
        XfaBarcodeKind::Code93 => {
            (1..=80).contains(&count) && value.chars().all(|ch| (ch as u32) <= 127)
        }
        XfaBarcodeKind::Code11 => {
            (1..=80).contains(&count) && value.chars().all(|ch| ch.is_ascii_digit() || ch == '-')
        }
        // Any non-empty digit string: short values gain zeros and a check
        // digit, long ones are truncated to the family length.
        XfaBarcodeKind::Ean13 | XfaBarcodeKind::Ean8 | XfaBarcodeKind::UpcA => {
            count > 0 && digits()
        }
        _ => false,
    }
}

fn node_font(node: &El) -> XfaFont {
    node.font.clone()
}

/// Resolves inheritable font properties down the template tree.  XFA keeps
/// font on the nearest subform/field/draw/exclGroup ancestor; a nested <font>
/// overrides only the attributes it carries.
fn inherit_fonts(node: &mut El, inherited: &XfaFont) {
    let font = match node.name.as_str() {
        "subform" | "field" | "draw" | "exclGroup" => {
            let own = node.child("font").cloned();
            merge_font(inherited, own.as_ref())
        }
        _ => inherited.clone(),
    };
    node.font = font.clone();
    for child in &mut node.children {
        inherit_fonts(child, &font);
    }
}

fn caption_font(caption: Option<&El>, node: &El) -> XfaFont {
    let mut font = node_font(node);
    if let Some(caption) = caption {
        font = merge_font(&font, caption.child("font"));
        apply_rich_text(&mut font, caption);
    }
    font
}

/// Applies the run-level style of a node's rich-text (`exData`) value to its
/// font.  XFA keeps rich text as an XHTML fragment inside `<value><exData>`;
/// the layout IR carries one font per run, so a property that differs between
/// spans is dropped instead of guessed (the plain text is still painted).
/// Returns true when per-span formatting had to be flattened.
fn apply_rich_text(font: &mut XfaFont, node: &El) -> bool {
    let Some(data) = node.child("value").and_then(|value| value.child("exData")) else {
        return false;
    };
    let base = complete_style(font);
    let rich = collect_rich_text(data, &base);
    apply_style(font, &rich.style);
    rich.mixed
}

fn font_from(font: Option<&El>) -> XfaFont {
    merge_font(&XfaFont::default(), font)
}

fn merge_font(base: &XfaFont, font: Option<&El>) -> XfaFont {
    let Some(font) = font else {
        return base.clone();
    };
    let mut resolved = base.clone();
    if let Some(typeface) = font.attr("typeface") {
        resolved.family = typeface.to_string();
    }
    if let Some(size) = measure_attr(font, "size") {
        resolved.size = size;
    }
    if let Some(weight) = font.attr("weight") {
        resolved.bold = matches!(weight, "bold" | "700" | "800" | "900");
    }
    if let Some(posture) = font.attr("posture") {
        resolved.italic = matches!(posture, "italic" | "oblique");
    }
    if let Some(color) = font
        .child("fill")
        .and_then(|fill| fill.child("color"))
        .and_then(|color| color.attr("value"))
        .and_then(parse_color)
    {
        resolved.color = color;
    }
    resolved
}

/// Inverse base64 digit table, 255 for anything that is not a digit
/// (XFA_Base64Decode's kInvBase64).
fn base64_digit(byte: u8) -> u8 {
    match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => 255,
    }
}

/// XFA base64 decoding: drop every byte that is not a base64 digit or '='
/// (this also strips whitespace), then decode 4-byte limbs and stop at the
/// first '=' in the first two positions.  This is a direct port of
/// XFA_RemoveBase64Whitespace + XFA_Base64Decode (cxfa_node.cpp:396-446).
fn decode_base64(text: &str) -> Vec<u8> {
    let buffer: Vec<u8> = text
        .bytes()
        .filter(|byte| base64_digit(*byte) != 255 || *byte == b'=')
        .collect();
    let mut result = Vec::with_capacity(3 * (buffer.len() / 4));
    for limb in buffer.chunks_exact(4) {
        if limb.iter().any(|byte| *byte == b'=') {
            if limb[0] == b'=' || limb[1] == b'=' {
                break;
            }
            if limb[2] == b'=' {
                let value =
                    (u32::from(base64_digit(limb[0])) << 6) | u32::from(base64_digit(limb[1]));
                result.push((value >> 4) as u8);
            } else {
                let value = (u32::from(base64_digit(limb[0])) << 12)
                    | (u32::from(base64_digit(limb[1])) << 6)
                    | u32::from(base64_digit(limb[2]));
                result.push((value >> 10) as u8);
                result.push((value >> 2) as u8);
            }
        } else {
            let value = (u32::from(base64_digit(limb[0])) << 18)
                | (u32::from(base64_digit(limb[1])) << 12)
                | (u32::from(base64_digit(limb[2])) << 6)
                | u32::from(base64_digit(limb[3]));
            result.push((value >> 16) as u8);
            result.push((value >> 8) as u8);
            result.push(value as u8);
        }
    }
    result
}

/// Container format by magic bytes; the template's contentType is only a
/// hint (pdfium's XFA_GetImageType maps it, but the bytes decide what a
/// writer can actually embed).  JPEG and PNG are the two a provider may
/// return today.
pub fn image_format(data: &[u8]) -> XfaImageFormat {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        XfaImageFormat::Jpeg
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        XfaImageFormat::Png
    } else if data.starts_with(b"BM") {
        XfaImageFormat::Bmp
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        XfaImageFormat::Gif
    } else if data.starts_with(b"II\x2A\x00")
        || data.starts_with(b"MM\x00\x2A")
        || data.starts_with(b"II\x2B\x00")
        || data.starts_with(b"MM\x00\x2B")
    {
        XfaImageFormat::Tiff
    } else {
        XfaImageFormat::Unknown
    }
}

pub(crate) fn resolve_value(node: &El) -> Option<String> {
    let value = node.child("value")?;
    for name in [
        "text", "date", "time", "dateTime", "integer", "float", "decimal", "boolean",
    ] {
        if let Some(child) = value.child(name) {
            let text = unescape(&child.all_text());
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    if let Some(data) = value.child("exData") {
        let text = strip_tags(&data.all_text());
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

/// Cells are the positioned children of a row; a nested subform in a cell
/// is one cell, not a set of cells.
fn span_attr(el: &El, name: &str) -> usize {
    el.attr(name)
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1)
}

fn row_cells(row: &El) -> Vec<&El> {
    row.children
        .iter()
        .filter(|child| {
            matches!(
                child.name.as_str(),
                "field" | "draw" | "subform" | "exclGroup"
            )
        })
        .collect()
}

/// A whitespace-separated list of XFA measurements (e.g. `columnWidths` or
/// `columnGaps`).  Returns None when the attribute is absent, empty, or any
/// token is not a measurement.
fn parse_measure_list(value: Option<&str>) -> Option<Vec<f64>> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let mut list = Vec::new();
    for token in value.split_whitespace() {
        list.push(parse_measure(token)?);
    }
    (!list.is_empty()).then_some(list)
}

/// Replaces each -1 in a column size list with an equal share of the width
/// left after the fixed columns.
fn resolve_column_widths(tokens: Vec<f64>, available: f64) -> Vec<f64> {
    let fills = tokens.iter().filter(|value| **value == -1.0).count();
    let fixed: f64 = tokens.iter().filter(|value| **value >= 0.0).sum();
    let share = if fills > 0 {
        ((available - fixed) / fills as f64).max(0.0)
    } else {
        0.0
    };
    tokens
        .into_iter()
        .map(|value| if value == -1.0 { share } else { value })
        .collect()
}

/// A table's columnWidths is a whitespace-separated list of measurements;
/// -1 takes a share of the space left by the fixed columns (XFA columnWidths,
/// pdf.js html_utils.js:333-357).  Returns None when the attribute is absent
/// or any token is not a measurement.
fn parse_column_widths(value: Option<&str>, width: f64) -> Option<Vec<f64>> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let mut columns = Vec::new();
    let mut fixed = 0.0;
    let mut fills = 0usize;
    for token in value.split_whitespace() {
        let measure = parse_measure(token)?;
        if measure == -1.0 {
            columns.push(f64::NAN);
            fills += 1;
        } else if measure >= 0.0 {
            fixed += measure;
            columns.push(measure);
        } else {
            return None;
        }
    }
    if columns.is_empty() {
        return None;
    }
    if fills > 0 {
        let rest = ((width - fixed) / fills as f64).max(0.0);
        for column in &mut columns {
            if column.is_nan() {
                *column = rest;
            }
        }
    }
    Some(columns)
}

fn equal_columns(width: f64, count: usize) -> Vec<f64> {
    if count == 0 {
        return Vec::new();
    }
    vec![(width / count as f64).max(0.0); count]
}

fn caption_geometry(
    caption: Option<&El>,
    node: &El,
    pos: Tr,
    placement: &str,
    measure: &dyn TextMeasure,
) -> (Option<Tr>, Tr, f64) {
    // pdfium deflates the whole field by the margin before splitting the
    // caption off (cxfa_fffield.cpp:186-284), so the caption inherits the
    // margin too.
    let inner = deflate_by(pos, node.child("margin"));
    let Some(caption) = caption else {
        return (None, inner, 0.0);
    };
    if caption.attr("presence") == Some("hidden") {
        return (None, inner, 0.0);
    }
    let mut reserve = measure_attr(caption, "reserve").unwrap_or(0.0);
    if reserve <= 0.0 {
        let font = caption_font(Some(caption), node);
        reserve = match placement {
            "top" | "bottom" => font.size * LINE_HEIGHT_FACTOR,
            _ => caption_text(caption)
                .map(|text| measure.width(&text, &font))
                .unwrap_or(0.0),
        };
    }
    let (caption_box, content_box) = match placement {
        "right" => (
            Tr {
                x: inner.x + inner.w - reserve,
                y: inner.y,
                w: reserve,
                h: inner.h,
            },
            Tr {
                x: inner.x,
                y: inner.y,
                w: inner.w - reserve,
                h: inner.h,
            },
        ),
        "top" => (
            Tr {
                x: inner.x,
                y: inner.y,
                w: inner.w,
                h: reserve,
            },
            Tr {
                x: inner.x,
                y: inner.y + reserve,
                w: inner.w,
                h: inner.h - reserve,
            },
        ),
        "bottom" => (
            Tr {
                x: inner.x,
                y: inner.y + inner.h - reserve,
                w: inner.w,
                h: reserve,
            },
            Tr {
                x: inner.x,
                y: inner.y,
                w: inner.w,
                h: inner.h - reserve,
            },
        ),
        _ => (
            Tr {
                x: inner.x,
                y: inner.y,
                w: reserve,
                h: inner.h,
            },
            Tr {
                x: inner.x + reserve,
                y: inner.y,
                w: inner.w - reserve,
                h: inner.h,
            },
        ),
    };
    (Some(caption_box), content_box, reserve)
}

fn deflate_by(rect: Tr, margin: Option<&El>) -> Tr {
    let Some(margin) = margin else {
        return rect;
    };
    rect.deflate(
        measure_attr(margin, "leftInset").unwrap_or(0.0),
        measure_attr(margin, "topInset").unwrap_or(0.0),
        measure_attr(margin, "rightInset").unwrap_or(0.0),
        measure_attr(margin, "bottomInset").unwrap_or(0.0),
    )
}

fn to_pdf(rect: Tr, page_height: f64) -> XfaBox {
    XfaBox {
        left: rect.x,
        bottom: page_height - (rect.y + rect.h),
        right: rect.x + rect.w,
        top: page_height - rect.y,
    }
}

/// `pagePosition` of a page area.  The spec default is `any`
/// (cxfa_pagearea.cpp kPageAreaAttributeData).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PagePosition {
    First,
    Only,
    Rest,
    Last,
    Any,
}

fn page_position(area: &El) -> PagePosition {
    match area.attr("pagePosition") {
        Some("first") => PagePosition::First,
        Some("only") => PagePosition::Only,
        Some("rest") => PagePosition::Rest,
        Some("last") => PagePosition::Last,
        _ => PagePosition::Any,
    }
}

/// Selects the page area for one page of the resolved page set.
///
/// Follows pdfium `CXFA_ViewLayoutProcessor::FindPageAreaFromPageSet_SimplexDuplex`:
/// the first page looks for `first`, later pages look for `rest` and accept
/// `any` as a rest area, and the last page looks for `last` (or `only` when
/// the page set has a single page).  The scan is in template order, so an
/// earlier `any` beats a later `rest` — this is why the PagePosition golden
/// shows "Any" on the middle pages even though a "rest" area exists.
///
/// Returns the area and whether it matched the page's preferred position.
/// When nothing matches, the first area is used and the caller warns.
fn select_page_area<'a>(areas: &'a [&El], page: u32, count: u32) -> Option<(&'a El, bool)> {
    let first = *areas.first()?;
    let find = |wanted: &[PagePosition]| {
        areas
            .iter()
            .copied()
            .find(|area| wanted.contains(&page_position(area)))
    };
    if count <= 1 {
        // A one-page set uses `first`/`only`; the default `any` is normal.
        if let Some(area) = find(&[PagePosition::First, PagePosition::Only]) {
            return Some((area, true));
        }
        if let Some(area) = find(&[PagePosition::Any]) {
            return Some((area, true));
        }
        if let Some(area) = find(&[PagePosition::Last]) {
            return Some((area, true));
        }
        return Some((first, false));
    }
    if page <= 1 {
        if let Some(area) = find(&[PagePosition::First]) {
            return Some((area, true));
        }
        if let Some(area) = find(&[PagePosition::Any]) {
            return Some((area, false));
        }
        return Some((first, false));
    }
    if page >= count {
        if let Some(area) = find(&[PagePosition::Last]) {
            return Some((area, true));
        }
        if let Some(area) = find(&[PagePosition::Any]) {
            return Some((area, false));
        }
        return Some((first, false));
    }
    // Middle pages: `rest` and `any` both qualify, in template order.
    if let Some(area) = find(&[PagePosition::Rest, PagePosition::Any]) {
        return Some((area, true));
    }
    Some((first, false))
}

/// Selects the pageArea for a page past the template's page count: body
/// overflow reuses a "rest" area, then "any", then "last".  Never matches the
/// page's preferred position, so the caller warns.
fn select_overflow_area<'a>(areas: &'a [&El]) -> Option<(&'a El, bool)> {
    for wanted in [PagePosition::Rest, PagePosition::Any, PagePosition::Last] {
        if let Some(area) = areas
            .iter()
            .copied()
            .find(|area| page_position(area) == wanted)
        {
            return Some((area, false));
        }
    }
    areas.first().map(|area| (*area, false))
}

pub(crate) fn unescape(text: &str) -> String {
    text.trim()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

// ---------------------------------------------------------------------------
// Rich text (the XHTML fragment an `exData` value carries)

/// Effective font attributes of one rich-text text node.  Every field is
/// filled by the walk (the node font seeds it), so two nodes are comparable.
#[derive(Clone, Debug, Default, PartialEq)]
struct RichStyle {
    size: Option<f64>,
    color: Option<[u8; 4]>,
    bold: Option<bool>,
    italic: Option<bool>,
    family: Option<String>,
}

/// One element's own declarations; `None` inherits from the parent.
#[derive(Clone, Debug, Default)]
struct StyleOverride {
    size: Option<f64>,
    color: Option<[u8; 4]>,
    bold: Option<bool>,
    italic: Option<bool>,
    family: Option<String>,
}

fn complete_style(font: &XfaFont) -> RichStyle {
    RichStyle {
        size: Some(font.size),
        color: Some(font.color),
        bold: Some(font.bold),
        italic: Some(font.italic),
        family: Some(font.family.clone()),
    }
}

fn over_style(base: &RichStyle, own: &StyleOverride) -> RichStyle {
    RichStyle {
        size: own.size.or(base.size),
        color: own.color.or(base.color),
        bold: own.bold.or(base.bold),
        italic: own.italic.or(base.italic),
        family: own.family.clone().or_else(|| base.family.clone()),
    }
}

fn merge_value<T: Clone + PartialEq>(a: &Option<T>, b: &Option<T>, mixed: &mut bool) -> Option<T> {
    match (a, b) {
        (Some(x), Some(y)) if x == y => Some(x.clone()),
        (Some(_), Some(_)) => {
            *mixed = true;
            None
        }
        (Some(x), None) => Some(x.clone()),
        (None, Some(y)) => Some(y.clone()),
        (None, None) => None,
    }
}

/// Merges the effective styles of two text nodes.  A property the nodes
/// disagree on is dropped: a single run cannot carry per-span formatting.
fn merge_styles(a: &RichStyle, b: &RichStyle, mixed: &mut bool) -> RichStyle {
    RichStyle {
        size: merge_value(&a.size, &b.size, mixed),
        color: merge_value(&a.color, &b.color, mixed),
        bold: merge_value(&a.bold, &b.bold, mixed),
        italic: merge_value(&a.italic, &b.italic, mixed),
        family: merge_value(&a.family, &b.family, mixed),
    }
}

fn apply_style(font: &mut XfaFont, style: &RichStyle) {
    if let Some(size) = style.size {
        if size > 0.0 {
            font.size = size;
        }
    }
    if let Some(color) = style.color {
        font.color = color;
    }
    if let Some(bold) = style.bold {
        font.bold = bold;
    }
    if let Some(italic) = style.italic {
        font.italic = italic;
    }
    if let Some(family) = &style.family {
        font.family = family.clone();
    }
}

/// `font-size` in CSS units; XFA rich text uses points, and the fragment is
/// browser HTML, so px/in/mm are accepted too.
fn parse_font_size(value: &str) -> Option<f64> {
    let value = value.trim();
    let (number, scale) = if let Some(rest) = value.strip_suffix("pt") {
        (rest, 1.0)
    } else if let Some(rest) = value.strip_suffix("px") {
        (rest, 0.75)
    } else if let Some(rest) = value.strip_suffix("in") {
        (rest, 72.0)
    } else if let Some(rest) = value.strip_suffix("mm") {
        (rest, 72.0 / 25.4)
    } else {
        (value, 1.0)
    };
    let size = number.trim().parse::<f64>().ok()?;
    (size.is_finite() && size > 0.0).then_some(size * scale)
}

fn parse_css_color(value: &str) -> Option<[u8; 4]> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        if hex.len() == 3 {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            return Some([r, g, b, 0xFF]);
        }
        return parse_hex_color(hex);
    }
    if let Some(inner) = value.strip_prefix("rgb(").and_then(|v| v.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() == 3 {
            let r = parts[0].parse::<u8>().ok()?;
            let g = parts[1].parse::<u8>().ok()?;
            let b = parts[2].parse::<u8>().ok()?;
            return Some([r, g, b, 0xFF]);
        }
    }
    match value.to_ascii_lowercase().as_str() {
        "black" => Some([0, 0, 0, 0xFF]),
        "white" => Some([0xFF, 0xFF, 0xFF, 0xFF]),
        "red" => Some([0xFF, 0, 0, 0xFF]),
        "green" => Some([0, 0x80, 0, 0xFF]),
        "blue" => Some([0, 0, 0xFF, 0xFF]),
        _ => None,
    }
}

fn apply_declaration(declaration: &str, style: &mut StyleOverride) {
    let Some((key, value)) = declaration.split_once(':') else {
        return;
    };
    let key = key.trim().to_ascii_lowercase();
    let value = value.trim();
    match key.as_str() {
        "font-size" => {
            if let Some(size) = parse_font_size(value) {
                style.size = Some(size);
            }
        }
        "color" => {
            if let Some(color) = parse_css_color(value) {
                style.color = Some(color);
            }
        }
        "font-weight" => {
            let lower = value.to_ascii_lowercase();
            style.bold = Some(match lower.as_str() {
                "bold" | "bolder" => true,
                "normal" | "lighter" => false,
                other => other
                    .parse::<u32>()
                    .map(|weight| weight >= 600)
                    .unwrap_or(false),
            });
        }
        "font-style" => {
            let lower = value.to_ascii_lowercase();
            style.italic = Some(matches!(lower.as_str(), "italic" | "oblique"));
        }
        "font-family" => {
            let family = value
                .split(',')
                .next()
                .unwrap_or(value)
                .trim()
                .trim_matches(|c| c == '"' || c == '\'');
            if !family.is_empty() {
                style.family = Some(family.to_string());
            }
        }
        _ => {}
    }
}

/// The style an element contributes: HTML tags (`b`/`i`/`font`) and the
/// inline CSS Designer writes on `p` / `span`.
fn element_style(el: &El) -> StyleOverride {
    let mut style = StyleOverride::default();
    match el.name.as_str() {
        "b" | "strong" => style.bold = Some(true),
        "i" | "em" => style.italic = Some(true),
        "font" => {
            if let Some(size) = el.attr("size").and_then(parse_font_size) {
                style.size = Some(size);
            }
            if let Some(color) = el.attr("color").and_then(parse_css_color) {
                style.color = Some(color);
            }
            if let Some(face) = el.attr("face") {
                let family = face.split(',').next().unwrap_or(face).trim();
                if !family.is_empty() {
                    style.family = Some(family.to_string());
                }
            }
        }
        _ => {}
    }
    if let Some(css) = el.attr("style") {
        for declaration in css.split(';') {
            apply_declaration(declaration, &mut style);
        }
    }
    style
}

/// The flattened text of a rich-text fragment plus the run-level style every
/// text node agrees on.
#[derive(Clone, Debug, Default)]
struct RichText {
    style: RichStyle,
    mixed: bool,
}

struct RichCollector {
    style: RichStyle,
    has_text: bool,
    mixed: bool,
}

impl RichCollector {
    fn walk(&mut self, el: &El, inherited: &RichStyle) {
        let style = over_style(inherited, &element_style(el));
        let text = &el.text;
        let formatting_only =
            text.trim().is_empty() && (text.contains('\n') || text.contains('\t'));
        if !text.is_empty() && !formatting_only {
            if self.has_text {
                self.style = merge_styles(&self.style, &style, &mut self.mixed);
            } else {
                self.style = style.clone();
                self.has_text = true;
            }
        }
        for child in &el.children {
            self.walk(child, &style);
        }
    }
}

fn collect_rich_text(data: &El, base: &RichStyle) -> RichText {
    let mut collector = RichCollector {
        style: RichStyle::default(),
        has_text: false,
        mixed: false,
    };
    collector.walk(data, base);
    RichText {
        style: collector.style,
        mixed: collector.mixed,
    }
}

fn strip_tags(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    unescape(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use torcular_syntax::lopdf::{dictionary, Document, Object, Stream};

    fn form(template: &str) -> XfaForm {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Stream(Stream::new(dictionary! {}, template.as_bytes().to_vec())),
            ]),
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
        XfaForm::from_document(&document).unwrap().unwrap()
    }

    const TEXT_FIELD: &str = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1" id="Page1">
            <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
            <medium stock="default" short="612pt" long="792pt"/>
          </pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <field name="TextField1" y="60.325mm" x="60.325mm" w="62mm" h="9mm">
            <ui><textEdit><border><edge stroke="lowered"/></border><margin/></textEdit></ui>
            <font typeface="Myriad Pro"/>
            <margin topInset="1mm" bottomInset="1mm" leftInset="1mm" rightInset="1mm"/>
            <para vAlign="middle"/>
            <caption reserve="25mm">
              <para vAlign="middle"/>
              <value><text>Text Field</text></value>
            </caption>
            <value><text>abcdefg</text></value>
          </field>
        </subform>
      </subform>
    </template>"#;

    #[test]
    fn text_field_matches_golden_geometry() {
        let form = form(TEXT_FIELD);
        let page = layout(&form).unwrap();
        assert_eq!((page.width, page.height), (612.0, 792.0));
        assert_eq!(page.items.len(), 3);
        let border = &page.items[0];
        assert_eq!(border.kind, XfaItemKind::Border);
        assert!((border.rect.left - 262.70).abs() < 0.01);
        assert!((border.rect.right - 361.91).abs() < 0.01);
        assert!((border.rect.top - 600.17).abs() < 0.01);
        assert!((border.rect.bottom - 580.32).abs() < 0.01);
        assert_eq!(border.fill, Some(DEFAULT_WIDGET_FILL));

        let caption = page.items[1].text.as_ref().unwrap();
        assert_eq!(caption.role, "caption");
        assert_eq!(caption.text, "Text Field");
        // Field left 189pt is margin-deflated (1mm) before the caption split.
        assert!((caption.origin_x - 191.835).abs() < 0.01);
        assert!((caption.baseline - 587.244).abs() < 0.01);

        let value = page.items[2].text.as_ref().unwrap();
        assert_eq!(value.role, "value");
        assert!((value.origin_x - 263.201).abs() < 0.01);
    }

    #[test]
    fn check_box_shrinks_to_the_ui_size() {
        let template = r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet>
              <pageArea name="Page1"><contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/><medium short="612pt" long="792pt"/></pageArea>
            </pageSet>
            <subform w="576pt" h="756pt">
              <field name="CheckBox1" y="57.15mm" x="53.975mm" w="47.625mm" h="6.35mm">
                <ui><checkButton><border><edge stroke="lowered"/><fill/></border></checkButton></ui>
                <font typeface="Myriad Pro"/>
                <margin leftInset="1mm" rightInset="1mm"/>
                <para vAlign="middle"/>
                <value><integer>1</integer></value>
                <caption placement="right" reserve="40.625mm">
                  <para vAlign="middle"/>
                  <value><text>football</text></value>
                </caption>
                <items><integer>1</integer><integer>0</integer></items>
              </field>
            </subform>
          </subform>
        </template>"#;
        let form = form(template);
        let page = layout(&form).unwrap();
        let border = &page.items[0];
        assert!((border.rect.width() - 10.0).abs() < 0.01);
        assert!((border.rect.height() - 10.0).abs() < 0.01);
        // The golden fills the check box with the widget background.
        assert_eq!(border.fill, Some(DEFAULT_WIDGET_FILL));
        assert_eq!(border.ui.as_deref(), Some("checkButton:square"));
        // Field x is 171pt, margin 1mm -> 173.835; y is 180 + 4 (centred).
        assert!((border.rect.left - 173.835).abs() < 0.01);
        assert!((border.rect.top - 608.0).abs() < 0.01);
        let caption = page.items[1].text.as_ref().unwrap();
        assert!((caption.origin_x - 188.008).abs() < 0.01);

        // The on state paints a cross over the same box.
        let mark = page
            .items
            .iter()
            .find(|item| item.ui.as_deref() == Some("checkMark:cross"))
            .unwrap();
        assert_eq!(mark.kind, XfaItemKind::Border);
        assert!((mark.rect.left - border.rect.left).abs() < 0.01);
    }

    fn form_with_packets(template: &str, extra: &[(&str, &str)]) -> XfaForm {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let mut packets = vec![
            Object::string_literal(b"template".to_vec()),
            Object::Stream(Stream::new(dictionary! {}, template.as_bytes().to_vec())),
        ];
        for (name, data) in extra {
            packets.push(Object::string_literal(name.as_bytes().to_vec()));
            packets.push(Object::Stream(Stream::new(
                dictionary! {},
                data.as_bytes().to_vec(),
            )));
        }
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(packets),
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
        XfaForm::from_document(&document).unwrap().unwrap()
    }

    fn page_template(body: &str) -> String {
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
              <subform name="form1" layout="tb">
                <pageSet>
                  <pageArea name="Page1"><contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/><medium short="612pt" long="792pt"/></pageArea>
                </pageSet>
                <subform w="576pt" h="756pt">{body}</subform>
              </subform>
            </template>"#
        )
    }

    #[test]
    fn radio_round_checks_the_first_item_as_a_circle() {
        let template = page_template(
            r#"<field name="Radio" x="20mm" y="20mm" w="28mm" h="6mm">
              <ui><checkButton shape="round"><border><edge stroke="lowered"/></border></checkButton></ui>
              <value><text>2</text></value>
              <items><text>2</text></items>
            </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let border = page
            .items
            .iter()
            .find(|item| item.kind == XfaItemKind::Border)
            .unwrap();
        assert_eq!(border.ui.as_deref(), Some("checkButton:round"));
        let mark = page
            .items
            .iter()
            .find(|item| item.ui.as_deref() == Some("checkMark:circle"))
            .unwrap();
        assert!((mark.rect.width() - border.rect.width()).abs() < 0.01);
    }

    #[test]
    fn runtime_excl_group_value_selects_the_radio_child() {
        let template = page_template(
            r#"<exclGroup name="Radio" x="20mm" y="20mm" w="40mm" h="20mm">
              <field x="0mm" y="0mm" w="28mm" h="6mm">
                <ui><checkButton shape="round"><border><edge stroke="lowered"/></border></checkButton></ui>
                <value><text xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:nil="true"/></value>
                <items><integer>1</integer></items>
              </field>
              <field x="0mm" y="12mm" w="28mm" h="6mm">
                <ui><checkButton shape="round"><border><edge stroke="lowered"/></border></checkButton></ui>
                <value><text>2</text></value>
                <items><integer>2</integer></items>
              </field>
            </exclGroup>"#,
        );
        let form = form(&template);
        let page = layout(&form).unwrap();
        let buttons: Vec<_> = page
            .items
            .iter()
            .filter(|item| item.ui.as_deref() == Some("checkButton:round"))
            .collect();
        assert_eq!(buttons.len(), 2);
        let mark = page
            .items
            .iter()
            .find(|item| item.ui.as_deref() == Some("checkMark:circle"))
            .unwrap();
        assert!((mark.rect.top - buttons[1].rect.top).abs() < 0.01);

        let updated = form.with_field_values([("form1.Radio".to_string(), "1".to_string())]);
        let page = layout(&updated).unwrap();
        let buttons: Vec<_> = page
            .items
            .iter()
            .filter(|item| item.ui.as_deref() == Some("checkButton:round"))
            .collect();
        let marks: Vec<_> = page
            .items
            .iter()
            .filter(|item| item.ui.as_deref() == Some("checkMark:circle"))
            .collect();
        assert_eq!(marks.len(), 1);
        assert!((marks[0].rect.top - buttons[0].rect.top).abs() < 0.01);
    }

    #[test]
    fn check_button_off_state_paints_no_mark() {
        let template = page_template(
            r#"<field name="Check" x="20mm" y="20mm" w="28mm" h="6mm">
              <ui><checkButton><border><edge stroke="lowered"/></border></checkButton></ui>
              <value><integer>0</integer></value>
              <items><integer>1</integer><integer>0</integer></items>
            </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        assert!(!page.items.iter().any(|item| item
            .ui
            .as_deref()
            .is_some_and(|ui| ui.starts_with("checkMark"))));
    }

    #[test]
    fn password_edit_masks_the_value() {
        let template = page_template(
            r#"<field name="Password" x="20mm" y="20mm" w="40mm" h="8mm">
              <ui><passwordEdit><border><edge stroke="lowered"/></border></passwordEdit></ui>
              <value><text>123</text></value>
            </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let value = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .find(|run| run.role == "value")
            .unwrap();
        assert_eq!(value.text, "\u{2022}\u{2022}\u{2022}");
    }

    const ZH_CN_LOCALE: &str = r#"<localeSet xmlns="http://www.xfa.org/schema/xfa-locale-set/2.7/">
      <locale name="zh_CN"><datePatterns><datePattern name="med">YYYY-M-D</datePattern></datePatterns></locale>
      <locale name="en_US">
        <calendarSymbols name="gregorian">
          <monthNames><month>January</month><month>February</month><month>March</month><month>April</month><month>May</month><month>June</month><month>July</month><month>August</month><month>September</month><month>October</month><month>November</month><month>December</month></monthNames>
          <monthNames abbr="1"><month>Jan</month><month>Feb</month><month>Mar</month><month>Apr</month><month>May</month><month>Jun</month><month>Jul</month><month>Aug</month><month>Sep</month><month>Oct</month><month>Nov</month><month>Dec</month></monthNames>
        </calendarSymbols>
        <datePatterns><datePattern name="med">MMM D, YYYY</datePattern></datePatterns>
      </locale>
      <locale name="zh_HK"><datePatterns><datePattern name="med">YYYY'年'M'月'D'日'</datePattern></datePatterns></locale>
    </localeSet>"#;

    fn date_template(locale: &str) -> String {
        page_template(&format!(
            r#"<field name="Date" locale="{locale}" x="20mm" y="20mm" w="60mm" h="8mm">
              <ui><dateTimeEdit><border><edge stroke="lowered"/></border></dateTimeEdit></ui>
              <value><date>20160406</date></value>
            </field>"#
        ))
    }

    #[test]
    fn date_value_uses_the_numeric_locale_picture() {
        let form = form_with_packets(&date_template("zh_CN"), &[("localeSet", ZH_CN_LOCALE)]);
        let page = layout(&form).unwrap();
        let value = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .find(|run| run.role == "value")
            .unwrap();
        assert_eq!(value.text, "2016-4-6");
    }

    #[test]
    fn date_picture_with_month_names_uses_the_locale_symbols() {
        let form = form_with_packets(&date_template("en_US"), &[("localeSet", ZH_CN_LOCALE)]);
        let page = layout(&form).unwrap();
        let value = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .find(|run| run.role == "value")
            .unwrap();
        assert_eq!(value.text, "Apr 6, 2016");
    }

    #[test]
    fn date_picture_with_cjk_literals_keeps_them() {
        let form = form_with_packets(&date_template("zh_HK"), &[("localeSet", ZH_CN_LOCALE)]);
        let page = layout(&form).unwrap();
        let value = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .find(|run| run.role == "value")
            .unwrap();
        assert_eq!(value.text, "2016年4月6日");
    }

    #[test]
    fn builtin_month_names_cover_the_corpus_locales() {
        assert_eq!(builtin_month_names("fr_FR", false).unwrap()[3], "avril");
        assert_eq!(builtin_month_names("fr_CA", true).unwrap()[3], "avr.");
        assert_eq!(builtin_month_names("nl_NL", true).unwrap()[2], "mrt");
        assert_eq!(builtin_month_names("en_GB", false).unwrap()[0], "January");
        assert!(builtin_month_names("de_DE", false).is_none());
    }

    #[test]
    fn rich_text_paragraph_size_reaches_the_run() {
        let template = page_template(
            r#"<draw name="Text1" x="20mm" y="20mm" w="80mm" h="9mm">
              <ui><textEdit/></ui>
              <value><exData contentType="text/html"><body xmlns="http://www.w3.org/1999/xhtml"><p style="font-size:16pt;letter-spacing:0in">Please enter your password:</p></body></exData></value>
              <font typeface="Times New Roman"/>
            </draw>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let run = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .find(|run| run.role == "draw")
            .unwrap();
        assert_eq!(run.text, "Please enter your password:");
        assert!((run.font.size - 16.0).abs() < 1e-9);
    }

    #[test]
    fn rich_text_font_tag_sets_style() {
        let template = page_template(
            r##"<draw name="Text1" x="20mm" y="20mm" w="80mm" h="9mm">
              <ui><textEdit/></ui>
              <value><exData contentType="text/html"><body xmlns="http://www.w3.org/1999/xhtml"><p><font size="18" color="#ff0000"><b>bold</b></font></p></body></exData></value>
              <font typeface="Times New Roman"/>
            </draw>"##,
        );
        let page = layout(&form(&template)).unwrap();
        let run = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .find(|run| run.role == "draw")
            .unwrap();
        assert_eq!(run.text, "bold");
        assert!((run.font.size - 18.0).abs() < 1e-9);
        assert_eq!(run.font.color, [0xFF, 0, 0, 0xFF]);
        assert!(run.font.bold);
    }

    #[test]
    fn rich_text_span_overrides_drop_the_property() {
        let template = page_template(
            r##"<draw name="Text1" x="20mm" y="20mm" w="80mm" h="9mm">
              <ui><textEdit/></ui>
              <value><exData contentType="text/html"><body xmlns="http://www.w3.org/1999/xhtml"><p style="color:#0000ff">a<span style="color:#000000">b</span></p></body></exData></value>
              <font typeface="Times New Roman"/>
            </draw>"##,
        );
        let page = layout(&form(&template)).unwrap();
        let run = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .find(|run| run.role == "draw")
            .unwrap();
        assert_eq!(run.text, "ab");
        assert_eq!(run.font.color, [0, 0, 0, 0xFF]);
    }

    #[test]
    fn combo_box_reserves_the_drop_down_button() {
        let template = page_template(
            r#"<field name="Combo" x="20mm" y="20mm" w="60mm" h="10mm">
              <ui><choiceList><border><edge stroke="lowered"/></border></choiceList></ui>
              <value><text>China</text></value>
              <items><text>China</text><text>Japan</text></items>
            </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let border = page
            .items
            .iter()
            .find(|item| {
                item.kind == XfaItemKind::Border && item.ui.as_deref() == Some("choiceList")
            })
            .unwrap();
        let button = page
            .items
            .iter()
            .find(|item| item.ui.as_deref() == Some("comboButton"))
            .unwrap();
        assert!((button.rect.width() - 8.0).abs() < 0.01);
        assert!((button.rect.right - (border.rect.right - 1.0)).abs() < 0.01);
        assert!((button.rect.top - (border.rect.top - 1.0)).abs() < 0.01);
    }

    #[test]
    fn list_box_paints_every_item_and_the_selected_row() {
        let template = page_template(
            r#"<field name="List" x="20mm" y="20mm" w="60mm" h="20mm">
              <ui><choiceList open="always"><border><edge stroke="lowered"/></border></choiceList></ui>
              <value><text>b</text></value>
              <items><text>a</text><text>b</text><text>c</text></items>
            </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let texts: Vec<&str> = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .filter(|run| run.role == "value")
            .map(|run| run.text.as_str())
            .collect();
        assert_eq!(texts, ["a", "b", "c"]);
        let highlight = page
            .items
            .iter()
            .find(|item| item.ui.as_deref() == Some("choiceRow"))
            .unwrap();
        let selected = page
            .items
            .iter()
            .find(|item| item.text.as_ref().is_some_and(|run| run.text == "b"))
            .unwrap();
        assert!(highlight.rect.top >= selected.rect.top);
        assert!(highlight.rect.bottom >= selected.rect.bottom);
    }

    fn form_with_datasets(template: &str, datasets: &str) -> XfaForm {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Stream(Stream::new(dictionary! {}, template.as_bytes().to_vec())),
                Object::string_literal(b"datasets".to_vec()),
                Object::Stream(Stream::new(dictionary! {}, datasets.as_bytes().to_vec())),
            ]),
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
        XfaForm::from_document(&document).unwrap().unwrap()
    }

    #[test]
    fn datasets_binding_is_opt_in_and_overrides_the_template_value() {
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1><TextField1>Berlin</TextField1></form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(TEXT_FIELD, datasets);

        let page = layout(&form).unwrap();
        let value = page.items[2].text.as_ref().unwrap();
        assert_eq!(value.role, "value");
        assert_eq!(
            value.text, "abcdefg",
            "the default layout keeps the template value"
        );

        let page = layout_page_with_datasets(&form, 1, 1, &ApproxMeasure, true).unwrap();
        let value = page.items[2].text.as_ref().unwrap();
        assert_eq!(value.text, "Berlin");
    }

    fn cell_box(page: &XfaLayoutPage, name: &str) -> XfaBox {
        page.items
            .iter()
            .find(|item| item.name == name && item.kind == XfaItemKind::Border)
            .unwrap_or_else(|| panic!("no border item named {name}"))
            .rect
    }

    fn text_item<'a>(page: &'a XfaLayoutPage, name: &str) -> &'a XfaTextRun {
        page.items
            .iter()
            .find(|item| item.name == name && item.kind == XfaItemKind::Text)
            .and_then(|item| item.text.as_ref())
            .unwrap_or_else(|| panic!("no text item named {name}"))
    }

    #[test]
    fn static_table_uses_column_widths_and_row_heights() {
        let template = page_template(
            r#"<subform name="Table" layout="table" columnWidths="100pt 150pt 200pt">
              <subform name="Row1" layout="row">
                <draw name="A1" h="20pt"><border><edge/></border><value><text>A1</text></value></draw>
                <draw name="B1" h="30pt"><border><edge/></border><para vAlign="middle"/><value><text>B1</text></value></draw>
                <draw name="C1" h="20pt"><border><edge/></border><value><text>C1</text></value></draw>
              </subform>
              <subform name="Row2" layout="row">
                <draw name="A2" h="24pt"><border><edge/></border><value><text>A2</text></value></draw>
                <draw name="B2" h="24pt"><border><edge/></border><value><text>B2</text></value></draw>
                <draw name="C2" h="24pt"><border><edge/></border><value><text>C2</text></value></draw>
              </subform>
              <subform name="Row3" layout="row">
                <draw name="A3" h="18pt"><border><edge/></border><value><text>A3</text></value></draw>
                <draw name="B3" h="18pt"><border><edge/></border><value><text>B3</text></value></draw>
                <draw name="C3" h="40pt"><border><edge/></border><value><text>C3</text></value></draw>
              </subform>
            </subform>"#,
        );
        let form = form(&template);
        let page = layout(&form).unwrap();
        // The body content area starts at 0.25in; the table starts there.
        let (area_x, area_y) = (18.0, 18.0);

        for (name, offset, width) in [
            ("A1", 0.0, 100.0),
            ("B1", 100.0, 150.0),
            ("C1", 250.0, 200.0),
        ] {
            let cell = cell_box(&page, name);
            assert!((cell.left - (area_x + offset)).abs() < 0.01, "{name} x");
            assert!((cell.width() - width).abs() < 0.01, "{name} width");
            // Row 1 is as tall as its tallest cell (30pt), not 20pt.
            assert!((cell.height() - 30.0).abs() < 0.01, "{name} row height");
        }

        // Rows start at 0/30/54 relative to the content area top; the table
        // bottom is 30 + 24 + 40 = 94 below it.
        let row2 = cell_box(&page, "A2");
        assert!(
            (page.height - row2.top - (area_y + 30.0)).abs() < 0.01,
            "row 2 y"
        );
        let row3 = cell_box(&page, "C3");
        assert!(
            (page.height - row3.top - (area_y + 54.0)).abs() < 0.01,
            "row 3 y"
        );
        assert!((row3.height() - 40.0).abs() < 0.01, "row 3 height");
        assert!(
            (page.height - row3.bottom - (area_y + 94.0)).abs() < 0.01,
            "table bottom"
        );

        // vAlign middle centres the text block in the 30pt first row; its
        // baseline sits 3pt below the centre (5pt half-block - 8pt ascent).
        let middle = text_item(&page, "B1");
        let row_center = page.height - (area_y + 15.0);
        assert!(
            ((middle.rect.top + middle.rect.bottom) / 2.0 - row_center).abs() < 0.01,
            "text block centre"
        );
        assert!(
            (middle.baseline - (row_center - 3.0)).abs() < 0.01,
            "baseline"
        );
    }

    #[test]
    fn table_without_column_widths_uses_equal_columns() {
        let template = page_template(
            r#"<subform name="Table" layout="table">
              <subform name="Row1" layout="row">
                <draw name="Left" h="12pt"><border><edge/></border></draw>
                <draw name="Right" h="12pt"><border><edge/></border></draw>
              </subform>
            </subform>"#,
        );
        let page = layout(&form(&template)).unwrap();
        assert!((cell_box(&page, "Left").width() - 288.0).abs() < 0.01);
        assert!((cell_box(&page, "Right").left - 306.0).abs() < 0.01);
        assert!(page
            .warnings
            .iter()
            .any(|warning| warning.contains("columnWidths is missing")));
    }

    #[test]
    fn table_col_and_row_spans_place_cells_on_the_grid() {
        let template = page_template(
            r#"<subform name="Table" layout="table" columnWidths="100pt 100pt 100pt">
              <subform name="Row1" layout="row">
                <draw name="A" colSpan="2" h="20pt"><border><edge/></border><value><text>A</text></value></draw>
                <draw name="B" h="20pt"><border><edge/></border><value><text>B</text></value></draw>
              </subform>
              <subform name="Row2" layout="row">
                <draw name="C" rowSpan="2" h="50pt"><border><edge/></border><value><text>C</text></value></draw>
                <draw name="D" h="20pt"><border><edge/></border><value><text>D</text></value></draw>
                <draw name="E" h="20pt"><border><edge/></border><value><text>E</text></value></draw>
              </subform>
              <subform name="Row3" layout="row">
                <draw name="F" h="20pt"><border><edge/></border><value><text>F</text></value></draw>
                <draw name="G" h="20pt"><border><edge/></border><value><text>G</text></value></draw>
              </subform>
            </subform>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let (area_x, area_y) = (18.0, 18.0);
        let a = cell_box(&page, "A");
        assert!((a.left - area_x).abs() < 0.01);
        assert!((a.width() - 200.0).abs() < 0.01);
        assert!((a.height() - 20.0).abs() < 0.01);
        let b = cell_box(&page, "B");
        assert!((b.left - (area_x + 200.0)).abs() < 0.01);
        assert!((b.width() - 100.0).abs() < 0.01);
        let c = cell_box(&page, "C");
        assert!((page.height - c.top - (area_y + 20.0)).abs() < 0.01);
        assert!((c.height() - 50.0).abs() < 0.01);
        let d = cell_box(&page, "D");
        assert!((d.left - (area_x + 100.0)).abs() < 0.01);
        assert!((page.height - d.top - (area_y + 20.0)).abs() < 0.01);
        // Row 3 has only F and G: the occupied first column is skipped.
        let f = cell_box(&page, "F");
        assert!((f.left - (area_x + 100.0)).abs() < 0.01);
        assert!((page.height - f.top - (area_y + 40.0)).abs() < 0.01);
        assert!((f.height() - 30.0).abs() < 0.01, "row 3 grows for the rowSpan cell");
        let g = cell_box(&page, "G");
        assert!((g.left - (area_x + 200.0)).abs() < 0.01);
        assert!((g.height() - 30.0).abs() < 0.01);
        assert!(page
            .warnings
            .iter()
            .all(|warning| !warning.contains("is not implemented")));
    }

    #[test]
    fn standalone_row_uses_its_own_column_widths() {
        let template = page_template(
            r#"<subform name="Row" layout="row" columnWidths="120pt 80pt">
              <draw name="L" h="14pt"><border><edge/></border></draw>
              <draw name="R" h="20pt"><border><edge/></border></draw>
            </subform>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let left = cell_box(&page, "L");
        let right = cell_box(&page, "R");
        assert!((left.left - 18.0).abs() < 0.01);
        assert!((left.width() - 120.0).abs() < 0.01);
        assert!((right.left - 138.0).abs() < 0.01);
        assert!((right.width() - 80.0).abs() < 0.01);
        // The row is 20pt tall; both cells take the row height, not the
        // remaining page height.
        assert!((left.height() - 20.0).abs() < 0.01);
        assert!((right.height() - 20.0).abs() < 0.01);
        assert!((page.height - left.top - 18.0).abs() < 0.01);
    }

    const REPEAT_TEMPLATE: &str = r#"<subform name="Items" layout="tb" h="20pt">
        <occur max="-1"/>
        <field name="A" x="0pt" y="0pt" w="100pt" h="20pt">
          <ui><textEdit><border><edge/></border></textEdit></ui>
          <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
        </field>
        <field name="B" x="100pt" y="0pt" w="100pt" h="20pt">
          <ui><textEdit><border><edge/></border></textEdit></ui>
          <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
        </field>
        <field name="C" x="200pt" y="0pt" w="100pt" h="20pt">
          <ui><textEdit><border><edge/></border></textEdit></ui>
          <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
        </field>
      </subform>"#;

    const REPEAT_DATASETS: &str = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
        <Items><A>A</A></Items>
        <Items><B>B</B></Items>
        <Items><C>C</C></Items>
      </form1></xfa:data></xfa:datasets>"#;

    #[test]
    fn repeated_subform_binds_each_instance_and_stacks_at_the_pitch() {
        let form = form_with_datasets(&page_template(REPEAT_TEMPLATE), REPEAT_DATASETS);
        let page = layout_page_with_datasets(&form, 1, 1, &ApproxMeasure, true).unwrap();
        // Three instances of the 20pt subform start at the content area top
        // and follow each other with no gap.
        for (index, name) in ["A", "B", "C"].iter().enumerate() {
            let borders: Vec<&XfaItem> = page
                .items
                .iter()
                .filter(|item| item.name == *name && item.kind == XfaItemKind::Border)
                .collect();
            assert_eq!(borders.len(), 3, "{name}: one border per instance");
            let border = borders[index].rect;
            let top = 18.0 + index as f64 * 20.0;
            assert!(
                (page.height - border.top - top).abs() < 0.01,
                "{name}[{index}] y: {border:?}"
            );
            assert!((border.width() - 100.0).abs() < 0.01, "{name} width");
            assert!((border.height() - 20.0).abs() < 0.01, "{name} height");
        }
        // Each instance shows only its own value: the bound child is the
        // nth same-named data element, never another instance's leaf.
        let values: Vec<&str> = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .filter(|run| run.role == "value")
            .map(|run| run.text.as_str())
            .collect();
        assert_eq!(values, ["A", "B", "C"]);
    }

    #[test]
    fn repeated_instance_pitch_falls_back_to_the_first_content_height() {
        let template = r#"<subform name="Items" layout="tb">
            <occur max="-1"/>
            <field name="V" w="100pt" h="18pt">
              <ui><textEdit><border><edge/></border></textEdit></ui>
              <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
            </field>
          </subform>"#;
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
            <Items><V>one</V></Items><Items><V>two</V></Items>
          </form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(&page_template(template), datasets);
        let page = layout_page_with_datasets(&form, 1, 1, &ApproxMeasure, true).unwrap();
        let borders: Vec<XfaBox> = page
            .items
            .iter()
            .filter(|item| item.name == "V" && item.kind == XfaItemKind::Border)
            .map(|item| item.rect)
            .collect();
        assert_eq!(borders.len(), 2);
        // No h on the subform: the pitch is the 18pt field the first instance
        // consumed, and the second instance starts one pitch lower.
        assert!((borders[0].height() - 18.0).abs() < 0.01);
        assert!((page.height - borders[0].top - 18.0).abs() < 0.01);
        assert!((page.height - borders[1].top - 36.0).abs() < 0.01);
        let values: Vec<&str> = page
            .items
            .iter()
            .filter_map(|item| item.text.as_ref())
            .filter(|run| run.role == "value")
            .map(|run| run.text.as_str())
            .collect();
        assert_eq!(values, ["one", "two"]);
    }

    #[test]
    fn repeated_subform_honours_initial_without_data() {
        let template = r#"<subform name="Items" layout="tb" h="10pt">
            <occur initial="3"/>
            <draw name="D" w="50pt" h="10pt"><border><edge/></border></draw>
          </subform>"#;
        let page = layout(&form(&page_template(template))).unwrap();
        let tops: Vec<f64> = page
            .items
            .iter()
            .filter(|item| item.name == "D" && item.kind == XfaItemKind::Border)
            .map(|item| item.rect.top)
            .collect();
        assert_eq!(tops.len(), 3);
        for (index, top) in tops.iter().enumerate() {
            assert!((page.height - top - (18.0 + index as f64 * 10.0)).abs() < 0.01);
        }
    }

    #[test]
    fn repeated_subform_clamps_instances_to_occur_max() {
        let template = r#"<subform name="Items" layout="tb" h="10pt">
            <occur max="2"/>
            <draw name="D" w="50pt" h="10pt"><border><edge/></border></draw>
          </subform>"#;
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
            <Items><D>1</D></Items><Items><D>2</D></Items><Items><D>3</D></Items>
          </form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(&page_template(template), datasets);
        let page = layout_page_with_datasets(&form, 1, 1, &ApproxMeasure, true).unwrap();
        let count = page
            .items
            .iter()
            .filter(|item| item.name == "D" && item.kind == XfaItemKind::Border)
            .count();
        assert_eq!(count, 2);
        assert!(page
            .warnings
            .iter()
            .any(|warning| warning.contains("exceed occur max")));
    }

    const REPEAT_PAGED_TEMPLATE: &str = r#"<subform name="Items" layout="tb" h="40pt">
        <occur max="-1"/>
        <field name="V" x="0pt" y="0pt" w="180pt" h="40pt">
          <ui><textEdit><border><edge/></border></textEdit></ui>
          <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
        </field>
      </subform>"#;

    fn repeat_paged_form(count: usize) -> XfaForm {
        repeat_paged_body(REPEAT_PAGED_TEMPLATE, "", count)
    }

    fn repeat_paged_body(subform: &str, lead: &str, count: usize) -> XfaForm {
        let items: String = (1..=count)
            .map(|index| format!("<Items><V>I{index}</V></Items>"))
            .collect();
        let datasets = format!(
            r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>{items}</form1></xfa:data></xfa:datasets>"#
        );
        let body = format!("{lead}{subform}");
        form_with_datasets(
            &paginated_template(100.0, &simple_area("Page1", None), &body, ""),
            &datasets,
        )
    }

    fn repeat_boxes(page: &XfaLayoutPage) -> Vec<XfaBox> {
        page.items
            .iter()
            .filter(|item| item.name == "V" && item.kind == XfaItemKind::Border)
            .map(|item| item.rect)
            .collect()
    }

    /// Distance from the page top to a box's top edge.
    fn top_from_page(page: &XfaLayoutPage, rect: XfaBox) -> f64 {
        page.height - rect.top
    }

    #[test]
    fn repeated_subform_instances_paginate_as_separate_flow_items() {
        // Three 40pt instances in a 100pt content area: two on page 1, the
        // third at the top of page 2.
        let form = repeat_paged_form(3);
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(item_texts(&pages[0]), vec!["I1", "I2"]);
        assert_eq!(item_texts(&pages[1]), vec!["I3"]);

        // Every page starts its instances at the content area top and keeps
        // the 40pt pitch and the subform's width.
        let first = repeat_boxes(&pages[0]);
        assert_eq!(first.len(), 2);
        assert!((top_from_page(&pages[0], first[0]) - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], first[1]) - 40.0).abs() < 0.01);
        assert!((first[0].width() - 180.0).abs() < 0.01);
        assert!((first[0].height() - 40.0).abs() < 0.01);
        let second = repeat_boxes(&pages[1]);
        assert_eq!(second.len(), 1);
        assert!((top_from_page(&pages[1], second[0]) - 0.0).abs() < 0.01);
        assert!((second[0].height() - 40.0).abs() < 0.01);
    }

    #[test]
    fn repeated_instances_continue_after_a_lead_item() {
        // A 40pt lead leaves 60pt: one 40pt instance fits, the other two
        // continue at the top of page 2.
        let lead = r#"<draw name="Lead" w="180pt" h="40pt"><font size="10pt"/><value><text>Lead</text></value></draw>"#;
        let form = repeat_paged_body(REPEAT_PAGED_TEMPLATE, lead, 3);
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(item_texts(&pages[0]), vec!["Lead", "I1"]);
        assert_eq!(item_texts(&pages[1]), vec!["I2", "I3"]);
        let boxes = repeat_boxes(&pages[0]);
        assert!((top_from_page(&pages[0], boxes[0]) - 40.0).abs() < 0.01);
        let next = repeat_boxes(&pages[1]);
        assert!((top_from_page(&pages[1], next[0]) - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[1], next[1]) - 40.0).abs() < 0.01);
    }

    #[test]
    fn repeated_instance_taller_than_the_page_is_placed_alone() {
        // A single 120pt instance in a 100pt content area: it owns the page
        // and the page warns instead of splitting the instance.
        let tall = r#"<subform name="Items" layout="tb" h="120pt">
            <occur max="-1"/>
            <field name="V" x="0pt" y="0pt" w="180pt" h="120pt">
              <ui><textEdit><border><edge/></border></textEdit></ui>
              <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
            </field>
          </subform>"#;
        let form = repeat_paged_body(tall, "", 1);
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(item_texts(&pages[0]), vec!["I1"]);
        let boxes = repeat_boxes(&pages[0]);
        assert_eq!(boxes.len(), 1);
        assert!((boxes[0].height() - 120.0).abs() < 0.01);
        assert!(pages[0]
            .warnings
            .iter()
            .any(|warning| { warning.contains("Items") && warning.contains("taller than") }));
    }

    #[test]
    fn repeated_blank_instances_pad_across_pages() {
        // occur min pads blank instances beyond the data; the padded ones
        // continue on the next page like any other instance.
        let template = r#"<subform name="Items" layout="tb" h="40pt">
            <occur min="3" max="-1"/>
            <field name="V" x="0pt" y="0pt" w="180pt" h="40pt">
              <ui><textEdit><border><edge/></border></textEdit></ui>
              <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
            </field>
          </subform>"#;
        let form = form(&paginated_template(
            100.0,
            &simple_area("Page1", None),
            template,
            "",
        ));
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(repeat_boxes(&pages[0]).len(), 2);
        assert_eq!(repeat_boxes(&pages[1]).len(), 1);
        assert!((top_from_page(&pages[1], repeat_boxes(&pages[1])[0]) - 0.0).abs() < 0.01);
    }

    #[test]
    fn nested_repeats_bind_each_parent_instance() {
        let template = r#"<subform name="Items" layout="tb" h="60pt">
            <occur max="-1"/>
            <subform name="Subs" layout="tb" h="20pt">
              <occur max="-1"/>
              <field name="D" w="180pt" h="20pt">
                <ui><textEdit><border><edge/></border></textEdit></ui>
                <font size="10pt"/><value><text>placeholder</text></value>
              </field>
            </subform>
          </subform>"#;
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
            <Items><Subs><D>a1</D></Subs><Subs><D>a2</D></Subs></Items>
            <Items><Subs><D>b1</D></Subs><Subs><D>b2</D></Subs></Items>
          </form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(
            &paginated_template(200.0, &simple_area("Page1", None), template, ""),
            datasets,
        );
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(item_texts(&pages[0]), vec!["a1", "a2", "b1", "b2"]);
        let boxes = split_boxes(&pages[0], "D");
        assert_eq!(boxes.len(), 4);
        assert!((top_from_page(&pages[0], boxes[0]) - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], boxes[1]) - 20.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], boxes[2]) - 60.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], boxes[3]) - 80.0).abs() < 0.01);
    }

    /// One 30pt field row of a repeated instance fixture.
    fn split_field(name: &str, h: &str) -> String {
        format!(
            r#"<field name="{name}" w="180pt" h="{h}">
                 <ui><textEdit><border><edge/></border></textEdit></ui>
                 <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
               </field>"#
        )
    }

    fn split_boxes(page: &XfaLayoutPage, name: &str) -> Vec<XfaBox> {
        page.items
            .iter()
            .filter(|item| item.name == name && item.kind == XfaItemKind::Border)
            .map(|item| item.rect)
            .collect()
    }

    #[test]
    fn repeated_instance_splits_at_direct_child_boundaries() {
        // Two instances of five 30pt fields in a 100pt content area.  The
        // first instance does not fit a page, so it keeps three children on
        // page 1 and the rest continue at the top of page 2 with the same
        // binding, x and width.  The second instance follows on that page.
        let fields: String = ["A", "B", "C", "D", "E"]
            .iter()
            .map(|name| split_field(name, "30pt"))
            .collect();
        let template =
            format!(r#"<subform name="Items" layout="tb"><occur max="-1"/>{fields}</subform>"#);
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
            <Items><A>a1</A><B>b1</B><C>c1</C><D>d1</D><E>e1</E></Items>
            <Items><A>a2</A><B>b2</B><C>c2</C><D>d2</D><E>e2</E></Items>
          </form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(
            &paginated_template(100.0, &simple_area("Page1", None), &template, ""),
            datasets,
        );
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 4);
        assert_eq!(item_texts(&pages[0]), vec!["a1", "b1", "c1"]);
        assert_eq!(item_texts(&pages[1]), vec!["d1", "e1", "a2"]);
        assert_eq!(item_texts(&pages[2]), vec!["b2", "c2", "d2"]);
        assert_eq!(item_texts(&pages[3]), vec!["e2"]);

        // The split keeps the child geometry: 30pt tall, 180pt wide, and the
        // remaining children restart at the content area top.
        let first = split_boxes(&pages[0], "A");
        let fourth = split_boxes(&pages[1], "D");
        let fifth = split_boxes(&pages[1], "E");
        assert_eq!((first.len(), fourth.len(), fifth.len()), (1, 1, 1));
        assert!((top_from_page(&pages[0], first[0]) - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[1], fourth[0]) - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[1], fifth[0]) - 30.0).abs() < 0.01);
        assert!((fourth[0].width() - 180.0).abs() < 0.01);
        assert!((fourth[0].height() - 30.0).abs() < 0.01);
        assert!((fourth[0].left - first[0].left).abs() < 0.01);
    }

    #[test]
    fn instance_children_fill_the_page_exactly_before_splitting() {
        // 50 + 50 fill the 100pt content area exactly; the third child moves
        // to the next page instead of overflowing.
        let fields = [
            split_field("A", "50pt"),
            split_field("B", "50pt"),
            split_field("C", "10pt"),
        ]
        .concat();
        let template =
            format!(r#"<subform name="Items" layout="tb"><occur max="-1"/>{fields}</subform>"#);
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
            <Items><A>a</A><B>b</B><C>c</C></Items>
          </form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(
            &paginated_template(100.0, &simple_area("Page1", None), &template, ""),
            datasets,
        );
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(item_texts(&pages[0]), vec!["a", "b"]);
        assert_eq!(item_texts(&pages[1]), vec!["c"]);
        let second = split_boxes(&pages[0], "B");
        assert!((top_from_page(&pages[0], second[0]) - 50.0).abs() < 0.01);
        assert!((top_from_page(&pages[1], split_boxes(&pages[1], "C")[0]) - 0.0).abs() < 0.01);
    }

    #[test]
    fn instance_child_table_keeps_its_rows_together_when_split() {
        // A table child is atomic: the leading 30pt draw stays on page 1 but
        // the 80pt table moves whole instead of splitting between its rows.
        let template = r#"<subform name="Items" layout="tb" h="110pt">
            <occur max="-1"/>
            <draw name="Lead" w="180pt" h="30pt"><border><edge/></border><value><text>lead</text></value></draw>
            <subform name="T" layout="table" columnWidths="180pt">
              <subform name="Row1" layout="row">
                <draw name="R1" h="40pt"><border><edge/></border><value><text>r1</text></value></draw>
              </subform>
              <subform name="Row2" layout="row">
                <draw name="R2" h="40pt"><border><edge/></border><value><text>r2</text></value></draw>
              </subform>
            </subform>
          </subform>"#;
        let form = form(&paginated_template(
            100.0,
            &simple_area("Page1", None),
            template,
            "",
        ));
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(item_texts(&pages[0]), vec!["lead"]);
        assert_eq!(item_texts(&pages[1]), vec!["r1", "r2"]);
        let rows = split_boxes(&pages[1], "R1");
        let second = split_boxes(&pages[1], "R2");
        assert!((top_from_page(&pages[1], rows[0]) - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[1], second[0]) - 40.0).abs() < 0.01);
    }
    #[test]
    fn table_taller_than_the_area_is_skipped() {
        let template = page_template(
            r#"<subform name="Table" layout="table" columnWidths="50pt">
              <subform name="Row1" layout="row">
                <draw name="Tall" h="800pt"><border><edge/></border></draw>
              </subform>
            </subform>"#,
        );
        let page = layout(&form(&template)).unwrap();
        assert!(page.items.is_empty());
        assert!(page
            .warnings
            .iter()
            .any(|warning| warning.contains("does not fit")));
    }

    fn table_row(index: usize, height: &str) -> String {
        format!(
            r#"<subform name="Row{index}" layout="row">
                 <draw name="A{index}" h="{height}"><border><edge/></border><value><text>A{index}</text></value></draw>
                 <draw name="B{index}" h="{height}"><border><edge/></border><value><text>B{index}</text></value></draw>
               </subform>"#
        )
    }

    #[test]
    fn table_repeats_its_overflow_leader_row_on_each_page() {
        let rows: String = (1..=8).map(|index| table_row(index, "20pt")).collect();
        let header = r#"<subform name="HeaderRow" layout="row">
            <draw name="H1" h="20pt"><border><edge/></border><value><text>H1</text></value></draw>
            <draw name="H2" h="20pt"><border><edge/></border><value><text>H2</text></value></draw>
          </subform>"#;
        let body = format!(
            r#"<subform name="Table" layout="table" columnWidths="40pt 60pt">{header}{rows}
               <overflow leader="HeaderRow"/>
             </subform>"#
        );
        let form = form(&paginated_template(
            100.0,
            &simple_area("Page1", None),
            &body,
            "",
        ));
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2);
        let names = |page: &XfaLayoutPage| -> Vec<String> {
            page.items
                .iter()
                .filter(|item| item.kind == XfaItemKind::Text)
                .map(|item| item.name.clone())
                .collect()
        };
        assert_eq!(
            names(&pages[0]),
            vec!["H1", "H2", "A1", "B1", "A2", "B2", "A3", "B3", "A4", "B4"]
        );
        assert_eq!(
            names(&pages[1]),
            vec!["H1", "H2", "A5", "B5", "A6", "B6", "A7", "B7", "A8", "B8"]
        );
        let header2 = cell_box(&pages[1], "H1");
        let first2 = cell_box(&pages[1], "A5");
        assert!((header2.top - pages[1].height).abs() < 0.01);
        assert!((first2.top - (pages[1].height - 20.0)).abs() < 0.01);
    }

    #[test]
    fn table_splits_between_pages_at_row_boundaries() {
        // Ten 20pt rows in a 100pt content area: five rows on each page.
        let rows: String = (1..=10).map(|index| table_row(index, "20pt")).collect();
        let body = format!(
            r#"<subform name="Table" layout="table" columnWidths="40pt 60pt">{rows}</subform>"#
        );
        let form = form(&paginated_template(
            100.0,
            &simple_area("Page1", None),
            &body,
            "",
        ));
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2);

        let names = |page: &XfaLayoutPage| -> Vec<String> {
            page.items
                .iter()
                .filter(|item| item.kind == XfaItemKind::Text)
                .map(|item| item.name.clone())
                .collect()
        };
        let expected = |first: usize| -> Vec<String> {
            (first..first + 5)
                .flat_map(|index| [format!("A{index}"), format!("B{index}")])
                .collect()
        };
        assert_eq!(names(&pages[0]), expected(1));
        assert_eq!(names(&pages[1]), expected(6));

        // Each fragment restarts at the top of its content area, keeps the
        // table's column widths and its 20pt row height.
        for (page, first) in [(&pages[0], 1usize), (&pages[1], 6usize)] {
            let a = cell_box(page, &format!("A{first}"));
            let b = cell_box(page, &format!("B{first}"));
            assert!((a.left - 0.0).abs() < 0.01, "page {first} A left");
            assert!((a.width() - 40.0).abs() < 0.01, "page {first} A width");
            assert!((b.left - 40.0).abs() < 0.01, "page {first} B left");
            assert!((b.width() - 60.0).abs() < 0.01, "page {first} B width");
            assert!((a.top - page.height).abs() < 0.01, "page {first} top");
            assert!((a.height() - 20.0).abs() < 0.01, "page {first} height");
            let last = cell_box(page, &format!("A{}", first + 4));
            assert!(
                (last.bottom - (page.height - 100.0)).abs() < 0.01,
                "page {first} fragment bottom"
            );
        }
    }

    #[test]
    fn table_split_leaves_the_rest_of_the_body_in_order() {
        // A 40pt lead leaves 60pt on page 1: three rows fit, five continue on
        // page 2, and the draw after the table follows the last fragment (on
        // page 3, because the second fragment fills its page).
        let rows: String = (1..=8).map(|index| table_row(index, "20pt")).collect();
        let body = format!(
            r#"<draw name="Lead" h="40pt"><font size="10pt"/><value><text>Lead</text></value></draw>
               <subform name="Table" layout="table" columnWidths="40pt 60pt">{rows}</subform>
               <draw name="Tail" h="10pt"><font size="10pt"/><value><text>Tail</text></value></draw>"#
        );
        let form = form(&paginated_template(
            100.0,
            &simple_area("Page1", None),
            &body,
            "",
        ));
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 3);
        assert_eq!(
            item_texts(&pages[0]),
            vec!["Lead", "A1", "B1", "A2", "B2", "A3", "B3"]
        );
        assert_eq!(
            item_texts(&pages[1]),
            vec!["A4", "B4", "A5", "B5", "A6", "B6", "A7", "B7", "A8", "B8"]
        );
        assert_eq!(item_texts(&pages[2]), vec!["Tail"]);
        // The continuation starts at the top of its own content area.
        let a4 = cell_box(&pages[1], "A4");
        assert!((a4.top - pages[1].height).abs() < 0.01);
    }

    #[test]
    fn table_row_taller_than_the_page_is_placed_alone() {
        let body = r#"<subform name="Table" layout="table" columnWidths="100pt">
            <subform name="TallRow" layout="row">
              <draw name="Cell" h="120pt"><border><edge/></border><value><text>Tall</text></value></draw>
            </subform>
            <subform name="After" layout="row">
              <draw name="Next" h="20pt"><border><edge/></border><value><text>Next</text></value></draw>
            </subform>
          </subform>"#;
        let form = form(&paginated_template(
            100.0,
            &simple_area("Page1", None),
            body,
            "",
        ));
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(item_texts(&pages[0]), vec!["Tall"]);
        assert_eq!(item_texts(&pages[1]), vec!["Next"]);
        assert!(pages[0]
            .warnings
            .iter()
            .any(|warning| warning.contains("TallRow") && warning.contains("taller than")));
    }

    fn flowed_draw(name: &str, extra: &str) -> String {
        format!(
            r#"<draw name="{name}" w="100pt"{extra}>
                 <font size="10pt"/>
                 <margin topInset="4pt" bottomInset="4pt"/>
                 <value><text>{name}</text></value>
               </draw>"#
        )
    }

    fn text_top(page: &XfaLayoutPage, name: &str) -> f64 {
        page.items
            .iter()
            .find(|item| item.name == name && item.kind == XfaItemKind::Text)
            .and_then(|item| item.text.as_ref())
            .map(|run| run.rect.top)
            .unwrap_or_else(|| panic!("no text run for {name}"))
    }

    #[test]
    fn flowed_leaves_without_h_stack_by_content_height() {
        // Three leaves with no h inside a subform with no h: each line is
        // 10pt * 1.2 + 4pt + 4pt = 20pt, so they start 20pt apart and the
        // container consumes 60pt instead of eating the remaining area.
        let body = format!(
            r#"<subform name="Block" layout="tb">{}{}{}</subform>{}"#,
            flowed_draw("A", ""),
            flowed_draw("B", ""),
            flowed_draw("C", ""),
            flowed_draw("After", ""),
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let (a, b, c, after) = (
            text_top(&page, "A"),
            text_top(&page, "B"),
            text_top(&page, "C"),
            text_top(&page, "After"),
        );
        // The content area starts at y = 0.25in = 18pt; each text box is
        // margin-deflated by 4pt, so the run top sits 22pt below the page top.
        let top = page.height - 18.0 - 4.0;
        assert!((a - top).abs() < 0.01, "A at {a}");
        assert!((b - (top - 20.0)).abs() < 0.01, "B at {b}");
        assert!((c - (top - 40.0)).abs() < 0.01, "C at {c}");
        // The wrapper's height is the 60pt its children consumed.
        assert!((after - (top - 60.0)).abs() < 0.01, "After at {after}");
    }

    /// Six 8-letter words at 10pt in a 100pt-wide draw: two words fit per
    /// line under both the approximate and the Helvetica style measures.
    const WRAP_TEXT: &str = "absolute bootstrap creation dwelling elephant familiar";

    fn wrapped_draw(name: &str, text: &str, para: &str) -> String {
        format!(
            r#"<draw name="{name}" w="100pt">
                 <font size="10pt"/>
                 <margin topInset="4pt" bottomInset="4pt"/>
                 {para}
                 <value><text>{text}</text></value>
               </draw>"#
        )
    }

    fn name_runs<'a>(page: &'a XfaLayoutPage, name: &'a str) -> Vec<&'a XfaTextRun> {
        page.items
            .iter()
            .filter(|item| item.kind == XfaItemKind::Text && item.name == name)
            .filter_map(|item| item.text.as_ref())
            .collect()
    }

    #[test]
    fn wrapped_text_flows_three_lines_and_grows_the_leaf() {
        // 10pt text, default line step 12pt: the 100pt draw fills three
        // lines, the no-h leaf is 3 * 12 + 4 + 4 = 44pt tall, and the next
        // sibling starts after that height.
        let body = format!(
            "{}{}",
            wrapped_draw("Wrap", WRAP_TEXT, ""),
            wrapped_draw("After", "After", ""),
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Wrap");
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "absolute bootstrap",
                "creation dwelling",
                "elephant familiar"
            ]
        );
        let tops: Vec<f64> = runs.iter().map(|run| run.rect.top).collect();
        for pair in tops.windows(2) {
            assert!(
                (pair[0] - pair[1] - 12.0).abs() < 0.01,
                "line tops not 12pt apart: {tops:?}"
            );
        }
        let first = text_top(&page, "Wrap");
        let after = text_top(&page, "After");
        assert!(
            (first - after - 44.0).abs() < 0.01,
            "next sibling at {after}, first line at {first}"
        );
    }

    #[test]
    fn paragraph_line_height_sets_the_wrapped_line_step() {
        let body = format!(
            "{}{}",
            wrapped_draw("Wrap", WRAP_TEXT, r#"<para lineHeight="14pt"/>"#),
            wrapped_draw("After", "After", ""),
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Wrap");
        assert_eq!(runs.len(), 3);
        assert!((runs[0].line_height - 14.0).abs() < 0.01);
        let tops: Vec<f64> = runs.iter().map(|run| run.rect.top).collect();
        for pair in tops.windows(2) {
            assert!(
                (pair[0] - pair[1] - 14.0).abs() < 0.01,
                "line tops not 14pt apart: {tops:?}"
            );
        }
        // 3 * 14pt + 8pt of insets.
        let first = text_top(&page, "Wrap");
        let after = text_top(&page, "After");
        assert!((first - after - 50.0).abs() < 0.01);
    }

    /// A single-line draw with an explicit font size, paragraph and text.
    fn tabbed_draw(name: &str, size: &str, para: &str, text: &str) -> String {
        format!(
            r#"<draw name="{name}" w="300pt">
                 <font size="{size}"/>
                 <margin topInset="4pt" bottomInset="4pt"/>
                 {para}
                 <value><text>{text}</text></value>
               </draw>"#
        )
    }

    #[test]
    fn tab_jumps_to_the_next_default_stop() {
        // 20pt under ApproxMeasure: "A" is 10pt.  A tab from x=0 must reach the
        // 0.5in (36pt) stop, not advance by a space width (so B does not start
        // at 10pt).
        let body = tabbed_draw("Tab", "20pt", "", "A\tB");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert_eq!(run.tabs.len(), 2, "{run:?}");
        assert_eq!(run.tabs[0].1, "A");
        assert_eq!(run.tabs[1].1, "B");
        assert!((run.tabs[0].0 - 0.0).abs() < 1e-9);
        assert!(
            (run.tabs[1].0 - 36.0).abs() < 1e-9,
            "B dx {:?} is not the 36pt stop",
            run.tabs
        );
        // The second segment's absolute origin is the line origin plus the stop.
        let origin = run.origin_x;
        assert!((origin - 18.0).abs() < 1e-9, "line origin {origin}");
        assert!((origin + run.tabs[1].0 - 54.0).abs() < 1e-9);
        // A tab line carries no word spacing and stays left aligned.
        assert_eq!(run.word_spacing, 0.0);
        assert_eq!(run.align, XfaTextAlign::Left);
    }

    #[test]
    fn two_tabs_advance_two_stops() {
        // "A" is 10pt, so the first tab reaches 36 and the second must move on
        // to 72 (a stop at the pen is passed, not reused).
        let body = tabbed_draw("Tab", "20pt", "", "A\t\tB");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert_eq!(run.tabs.len(), 2, "{run:?}");
        assert!((run.tabs[1].0 - 72.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn tab_after_a_wide_segment_uses_the_next_stop() {
        // Seven chars at 20pt are 70pt wide: past the 36pt stop but before 72,
        // so B lands on 72 rather than at 70.
        let body = tabbed_draw("Tab", "20pt", "", "ABCDEFG\tB");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert_eq!(run.tabs.len(), 2, "{run:?}");
        assert!((run.tabs[1].0 - 72.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn explicit_tab_stops_override_the_default_interval() {
        // pdf.js reads tabStops as alignment/measurement pairs; the first stop
        // past the 10pt "A" is 50pt, not the default 36pt.
        let body = tabbed_draw(
            "Tab",
            "20pt",
            r#"<para tabStops="left 50pt right 100pt"/>"#,
            "A\tB",
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert!((run.tabs[1].0 - 50.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn tab_default_attribute_sets_the_interval() {
        let body = tabbed_draw("Tab", "20pt", r#"<para tabDefault="24pt"/>"#, "A\tB");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert!((run.tabs[1].0 - 24.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn wrapped_line_with_a_tab_keeps_stops_per_line() {
        // A hard newline forces the wrap path; each display line measures its
        // own tab stop from its own origin.
        let body = tabbed_draw("Tab", "20pt", "", "A\tB\nC\tD");
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Tab");
        assert_eq!(runs.len(), 2, "{runs:?}");
        for run in &runs {
            assert_eq!(run.tabs.len(), 2, "{run:?}");
            assert!((run.tabs[1].0 - 36.0).abs() < 1e-9, "{:?}", run.tabs);
        }
        assert_eq!(runs[0].tabs[1].1, "B");
        assert_eq!(runs[1].tabs[1].1, "D");
    }

    #[test]
    fn text_without_tabs_has_no_segments() {
        let body = tabbed_draw("Plain", "10pt", "", "hello world");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Plain");
        assert!(run.tabs.is_empty(), "{run:?}");
    }

    #[test]
    fn right_tab_stop_anchors_the_segment_end() {
        // "B" is 10pt at 20pt, so a right stop at 72 puts its left edge at 62.
        let body = tabbed_draw("Tab", "20pt", r#"<para tabStops="right 72pt"/>"#, "A\tB");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert!((run.tabs[1].0 - 62.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn center_tab_stop_centres_the_segment() {
        // "B" is 10pt wide: half of it sits left of the 72pt stop.
        let body = tabbed_draw("Tab", "20pt", r#"<para tabStops="center 72pt"/>"#, "A\tB");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert!((run.tabs[1].0 - 67.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn left_tab_stop_starts_the_segment_on_the_stop() {
        let body = tabbed_draw("Tab", "20pt", r#"<para tabStops="left 72pt"/>"#, "A\tB");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert!((run.tabs[1].0 - 72.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn decimal_tab_stop_puts_the_dot_on_the_stop() {
        // 20pt ApproxMeasure: "12" is 20pt, so "12.3" starts at 80 and its
        // decimal point lands exactly on the 100pt stop.
        let body = tabbed_draw(
            "Tab",
            "20pt",
            r#"<para tabStops="decimal 100pt"/>"#,
            "A\t12.3",
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        let dx = run.tabs[1].0;
        assert!((dx - 80.0).abs() < 1e-9, "{:?}", run.tabs);
        assert_eq!(run.tabs[1].1, "12.3");
        // The prefix is two characters wide, so dot_offset = dx + 20 = 100.
        assert!((dx + 20.0 - 100.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn decimal_tab_stop_accepts_non_ascii_decimal_separators() {
        // Fullwidth/small full stops and the Arabic decimal separator anchor
        // decimal alignment like ASCII '.', putting the separator on the stop.
        // "12" is 20pt under ApproxMeasure at 20pt, so each piece starts at 80.
        for separator in ['．', '﹒', '٫'] {
            let text = format!("A\t12{separator}3");
            let body = tabbed_draw("Tab", "20pt", r#"<para tabStops="decimal 100pt"/>"#, &text);
            let page = layout(&form(&page_template(&body))).unwrap();
            let run = text_item(&page, "Tab");
            let dx = run.tabs[1].0;
            assert!((dx - 80.0).abs() < 1e-9, "{separator}: {:?}", run.tabs);
            assert_eq!(run.tabs[1].1, text.split('\t').nth(1).unwrap());
            assert!(
                (dx + 20.0 - 100.0).abs() < 1e-9,
                "{separator}: {:?}",
                run.tabs
            );
        }
    }

    #[test]
    fn decimal_tab_stop_without_a_dot_right_aligns() {
        // No '.' in the segment: the stop behaves like a right stop.
        let body = tabbed_draw("Tab", "20pt", r#"<para tabStops="decimal 72pt"/>"#, "A\tB");
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert!((run.tabs[1].0 - 62.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn trailing_letter_tab_stops_select_the_alignment() {
        // The one-letter suffix form (36l / 36r / 36c / 36d) must resolve like
        // the full alignment word.
        for (stops, expected) in [("72l", 72.0), ("72r", 62.0), ("72c", 67.0), ("100d", 90.0)] {
            let para = format!(r#"<para tabStops="{stops}"/>"#);
            let body = tabbed_draw("Tab", "20pt", &para, "A\tB");
            let page = layout(&form(&page_template(&body))).unwrap();
            let run = text_item(&page, "Tab");
            assert!(
                (run.tabs[1].0 - expected).abs() < 1e-9,
                "{stops}: {:?}",
                run.tabs
            );
        }
    }

    #[test]
    fn aligned_tab_segment_wider_than_the_gap_stays_at_the_pen() {
        // Ten characters at 20pt are 100pt: wider than the 36pt gap after the
        // 10pt "A".  pdfium clamps the shift to the gap, so the segment starts
        // at the pen (10pt) instead of crossing back over "A".
        let body = tabbed_draw(
            "Tab",
            "20pt",
            r#"<para tabStops="right 36pt"/>"#,
            "A\tABCDEFGHIJ",
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert!((run.tabs[1].0 - 10.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn later_aligned_tabs_measure_from_the_shifted_pen() {
        // "B" ends on the 72pt right stop, so the pen is at 72; the second
        // right stop at 120 then puts "C" at 110.
        let body = tabbed_draw(
            "Tab",
            "20pt",
            r#"<para tabStops="right 72pt right 120pt"/>"#,
            "A\tB\tC",
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let run = text_item(&page, "Tab");
        assert_eq!(run.tabs.len(), 3, "{run:?}");
        assert!((run.tabs[1].0 - 62.0).abs() < 1e-9, "{:?}", run.tabs);
        assert!((run.tabs[2].0 - 110.0).abs() < 1e-9, "{:?}", run.tabs);
    }

    #[test]
    fn justify_widens_spaces_on_every_line_but_the_last() {
        // 10pt ApproxMeasure: 5pt per character incl. space.  The 100pt draw
        // fills "alpha bravo charlie" (95pt, 2 spaces) then the last line
        // "delta echo foxtrot" (90pt).  Justification adds
        // (100 - 95) / 2 = 2.5pt per space to the first line only.
        let body = wrapped_draw(
            "Just",
            "alpha bravo charlie delta echo foxtrot",
            r#"<para hAlign="justify"/>"#,
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Just");
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, ["alpha bravo charlie", "delta echo foxtrot"]);
        assert!((runs[0].word_spacing - 2.5).abs() < 1e-9, "{runs:?}");
        assert_eq!(runs[1].word_spacing, 0.0);
    }

    #[test]
    fn justify_leaves_space_free_cjk_lines_unstretched() {
        let cjk: String = "汉".repeat(25);
        let body = wrapped_draw("Cjk", &cjk, r#"<para hAlign="justify"/>"#);
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Cjk");
        assert_eq!(runs.len(), 2);
        for run in &runs {
            assert_eq!(run.word_spacing, 0.0, "{run:?}");
        }
    }

    #[test]
    fn justify_does_not_stretch_a_single_line() {
        let body = wrapped_draw("One", "hi there", r#"<para hAlign="justify"/>"#);
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "One");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].word_spacing, 0.0);
    }

    #[test]
    fn fixed_height_text_stays_one_line_and_is_not_justified() {
        // A declared height turns wrap off (leaf_text_wraps), so the long text
        // is a single left-aligned run even under hAlign="justify".
        let body = format!(
            r#"<draw name="Fixed" w="100pt" h="40pt">
                 <font size="10pt"/>
                 <para hAlign="justify"/>
                 <value><text>{}</text></value>
               </draw>"#,
            WRAP_TEXT
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Fixed");
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].text, WRAP_TEXT);
        assert_eq!(runs[0].word_spacing, 0.0);
    }

    fn fixed_draw(name: &str, h: &str) -> String {
        format!(
            r#"<draw name="{name}" w="100pt" h="{h}">
                 <font size="10pt"/>
                 <value><text>{WRAP_TEXT}</text></value>
               </draw>"#
        )
    }

    fn after_draw() -> &'static str {
        r#"<draw name="After" w="100pt" h="20pt">
             <font size="10pt"/>
             <value><text>After</text></value>
           </draw>"#
    }

    #[test]
    fn wrap_fixed_wraps_static_text_in_a_declared_height() {
        // 10pt text in a 100pt draw needs three lines.  The opt-in flag wraps
        // it inside the declared 50pt box instead of one clamped line; the
        // box keeps its h, so the next sibling does not move.
        let body = format!("{}{}", fixed_draw("Fixed", "50pt"), after_draw());
        let form = form(&page_template(&body));
        let default = layout(&form).unwrap();
        assert_eq!(name_runs(&default, "Fixed").len(), 1);

        let wrapped =
            layout_page_with_options(&form, 1, 1, &ApproxMeasure, false, true, true).unwrap();
        let runs = name_runs(&wrapped, "Fixed");
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "absolute bootstrap",
                "creation dwelling",
                "elephant familiar"
            ]
        );
        // 10pt * 1.2 = 12pt between line tops.
        let tops: Vec<f64> = runs.iter().map(|run| run.rect.top).collect();
        for pair in tops.windows(2) {
            assert!((pair[0] - pair[1] - 12.0).abs() < 0.01, "{tops:?}");
        }
        let box_bottom = runs[0].rect.top - 50.0;
        for run in &runs {
            assert!(run.rect.bottom >= box_bottom - 1e-6, "{run:?}");
        }
        assert!((text_top(&wrapped, "After") - text_top(&default, "After")).abs() < 1e-9);
    }

    #[test]
    fn wrap_fixed_clips_lines_that_overflow_the_declared_height() {
        // Three lines need (3 - 1) * 12 + 10 = 34pt.  A 26pt box keeps the
        // two lines that fit and drops the third instead of growing the box.
        let body = format!("{}{}", fixed_draw("Fixed", "26pt"), after_draw());
        let form = form(&page_template(&body));
        let page =
            layout_page_with_options(&form, 1, 1, &ApproxMeasure, false, true, true).unwrap();
        let runs = name_runs(&page, "Fixed");
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!(
            runs.iter().map(|run| run.text.as_str()).collect::<Vec<_>>(),
            ["absolute bootstrap", "creation dwelling"]
        );
        // The sibling still starts at the declared 26pt, not the text height.
        let top = page.height - 18.0 - 26.0;
        assert!((text_top(&page, "After") - top).abs() < 0.01);
    }

    #[test]
    fn wrap_fixed_keeps_a_single_line_taller_than_the_box() {
        // A 16pt label in a 12pt box: its em box is taller than the content
        // rect, but the goldens still paint the line (Test_RadioButton's
        // "Your gender:"), so only wrapped overflow lines are dropped.
        let body = r#"<draw name="Tall" w="100pt" h="12pt">
             <font size="16pt"/>
             <value><text>Your gender:</text></value>
           </draw>"#;
        let form = form(&page_template(body));
        let page =
            layout_page_with_options(&form, 1, 1, &ApproxMeasure, false, true, true).unwrap();
        let runs = name_runs(&page, "Tall");
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].text, "Your gender:");
    }

    #[test]
    fn wrap_fixed_leaves_a_single_line_text_edit_alone() {
        let template = page_template(&format!(
            r#"<field name="One" x="20pt" y="20pt" w="100pt" h="50pt">
                 <ui><textEdit/></ui>
                 <font size="10pt"/>
                 <value><text>{WRAP_TEXT}</text></value>
               </field>"#
        ));
        let form = form(&template);
        let page =
            layout_page_with_options(&form, 1, 1, &ApproxMeasure, false, true, true).unwrap();
        let runs = name_runs(&page, "One");
        assert_eq!(runs.len(), 1, "{runs:?}");
    }

    #[test]
    fn fixed_h_overflowing_token_is_marked_for_clipping() {
        // A 100pt draw with an explicit h and one unbreakable ~240pt token:
        // with wrap_fixed off the line stays whole and must clip at the box.
        let body = r#"<draw name="Wide" x="20pt" y="20pt" w="100pt" h="40pt">
             <font size="12pt"/>
             <value><text>WIDEUNBREAKABLETOKENWIDEUNBREAKABLETOKEN</text></value>
           </draw>"#;
        let page = layout(&form(&page_template(body))).unwrap();
        let runs = name_runs(&page, "Wide");
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert!(runs[0].clip, "{:?}", runs[0]);
        assert!(
            (runs[0].rect.width() - 100.0).abs() < 1e-6,
            "{:?}",
            runs[0].rect
        );
    }

    #[test]
    fn fitted_and_auto_height_runs_are_not_clipped() {
        let body = r#"<draw name="Fitted" x="20pt" y="20pt" w="100pt" h="40pt">
             <font size="12pt"/>
             <value><text>Short</text></value>
           </draw>
           <draw name="Auto" x="20pt" y="80pt" w="100pt">
             <font size="12pt"/>
             <value><text>WIDEUNBREAKABLETOKENWIDEUNBREAKABLETOKEN</text></value>
           </draw>"#;
        let page = layout(&form(&page_template(body))).unwrap();
        assert_eq!(name_runs(&page, "Fitted").len(), 1);
        assert!(!name_runs(&page, "Fitted")[0].clip);
        let auto = name_runs(&page, "Auto");
        assert!(auto.len() > 1, "{auto:?}");
        assert!(auto.iter().all(|run| !run.clip), "{auto:?}");
    }

    #[test]
    fn each_wrapped_line_carries_its_own_clip_flag() {
        // A 1pt box with 10pt CJK characters: every line is one 5pt glyph, so
        // each line overflows its own box and is clipped independently.
        let body = r#"<draw name="Cjk" x="20pt" y="20pt" w="1pt" h="100pt">
             <font size="10pt"/>
             <value><text>中文文字测试</text></value>
           </draw>"#;
        let form = form(&page_template(body));
        let page =
            layout_page_with_options(&form, 1, 1, &ApproxMeasure, false, true, true).unwrap();
        let runs = name_runs(&page, "Cjk");
        assert_eq!(runs.len(), 6, "{runs:?}");
        assert!(runs.iter().all(|run| run.clip), "{runs:?}");
        let tops: Vec<f64> = runs.iter().map(|run| run.rect.top).collect();
        assert!(tops
            .windows(2)
            .all(|pair| (pair[0] - pair[1] - 12.0).abs() < 0.01));
    }

    #[test]
    fn justify_counts_each_space_and_never_shrinks_a_line() {
        // "aa  bb  cc" keeps both spaces of each pair as one whitespace run;
        // the line is 13 chars = 65pt over 4 spaces, so 8.75pt each.  A line
        // that already overflowed by the break tolerance clamps to zero.
        let body = wrapped_draw(
            "Spaces",
            "aa  bb  cc  dd  ee  ff  gg  hh  ii  jj  kk  ll",
            r#"<para hAlign="justify"/>"#,
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Spaces");
        assert!(runs.len() > 1);
        let spaces = runs[0].text.matches(' ').count();
        assert!(spaces > 0);
        let measured = runs[0].text.chars().count() as f64 * 5.0;
        let expected = ((100.0 - measured) / spaces as f64).max(0.0);
        assert!(
            (runs[0].word_spacing - expected).abs() < 1e-9,
            "{:?} vs {expected}",
            runs[0]
        );
        assert_eq!(runs.last().unwrap().word_spacing, 0.0);
    }

    #[test]
    fn cjk_and_overlong_words_break_by_character() {
        let cjk: String = "汉".repeat(25);
        let body = wrapped_draw("Cjk", &cjk, "");
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Cjk");
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, ["汉".repeat(20), "汉".repeat(5)]);

        let word = "abcdefghijklmnopqrstuvwxyz";
        let body = wrapped_draw("Word", word, "");
        let page = layout(&form(&page_template(&body))).unwrap();
        let runs = name_runs(&page, "Word");
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, ["abcdefghijklmnopqrst", "uvwxyz"]);
    }

    #[test]
    fn explicit_height_and_absolute_position_keep_their_geometry() {
        let body = format!(
            r#"{}{}{}{}{}"#,
            flowed_draw("A", ""),
            flowed_draw("B", r#" h="30pt""#),
            flowed_draw("C", ""),
            flowed_draw("Abs", r#" y="200pt""#),
            flowed_draw("D", ""),
        );
        let page = layout(&form(&page_template(&body))).unwrap();
        let top = page.height - 18.0 - 4.0;
        // A uses its 20pt content height; B keeps the declared 30pt.
        assert!((text_top(&page, "A") - top).abs() < 0.01);
        assert!((text_top(&page, "B") - (top - 20.0)).abs() < 0.01);
        // C starts after the declared 30pt, not B's line box.
        assert!((text_top(&page, "C") - (top - 50.0)).abs() < 0.01);
        // The absolutely positioned draw sits at its y and does not advance
        // the cursor, so D follows C's 20pt.
        assert!((text_top(&page, "Abs") - (top - 200.0)).abs() < 0.01);
        assert!((text_top(&page, "D") - (top - 70.0)).abs() < 0.01);
    }

    const QR_FIELD: &str = r#"<field name="QR" x="20mm" y="20mm" w="25.4mm" h="25.4mm">
      <ui><barcode type="QRCode" dataLength="100" moduleWidth="0.0167in"
                   moduleHeight="0.0167in" errorCorrectionLevel="1"/></ui>
      <value><text>1234567890</text></value>
    </field>"#;

    #[test]
    fn barcode_field_carries_its_spec_and_value() {
        let page = layout(&form(&page_template(QR_FIELD))).unwrap();
        let item = page
            .items
            .iter()
            .find(|item| item.kind == XfaItemKind::Barcode)
            .expect("barcode item");
        let spec = item.barcode.as_ref().expect("barcode spec");
        assert_eq!(spec.kind, "QRCode");
        assert_eq!(spec.value, "1234567890");
        assert_eq!(spec.error_correction, Some(1));
        // 0.0167in * 72 pt/in.
        assert!((spec.module_width.expect("module width") - 1.2024).abs() < 0.001);
        assert!((spec.module_height.expect("module height") - 1.2024).abs() < 0.001);
        assert!(page.warnings.is_empty(), "warnings: {:?}", page.warnings);
    }

    #[test]
    fn barcode_value_can_come_from_datasets() {
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1><QR>9876543210</QR></form1></xfa:data></xfa:datasets>"#;
        let template = page_template(
            r#"<field name="QR" x="20mm" y="20mm" w="25.4mm" h="25.4mm">
                 <ui><barcode type="QRCode"/></ui>
                 <value><text/></value>
               </field>"#,
        );
        let form = form_with_datasets(&template, datasets);
        let page = layout_page_with_datasets(&form, 1, 1, &ApproxMeasure, true).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.value, "9876543210");
    }

    #[test]
    fn empty_qr_barcode_warns_without_failing() {
        let template = page_template(
            r#"<field name="QR" x="20mm" y="20mm" w="25.4mm" h="25.4mm">
                 <ui><barcode type="QRCode" errorCorrectionLevel="1"/></ui>
                 <value><text/></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert!(spec.value.is_empty());
        assert!(
            page.warnings
                .iter()
                .any(|warning| warning.contains("has no value")),
            "warnings: {:?}",
            page.warnings
        );
    }

    #[test]
    fn pdf417_is_a_supported_barcode_with_its_own_level_range() {
        let template = page_template(
            r#"<field name="PDF" x="20mm" y="20mm" w="60mm" h="20mm">
                 <ui><barcode type="pdf417" errorCorrectionLevel="5"/></ui>
                 <value><text>1234567890</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.kind, "pdf417");
        assert_eq!(spec.value, "1234567890");
        // The painter owns the encoder; layout only reports missing values and
        // out-of-range levels.  PDF417's level 5 is valid for that symbology,
        // so neither the QR 0..3 check nor the old marker warning may fire.
        assert!(!page
            .warnings
            .iter()
            .any(|warning| { warning.contains("not implemented") || warning.contains("0..3") }));
    }

    #[test]
    fn datamatrix_is_supported_and_ignores_the_level() {
        let template = page_template(
            r#"<field name="DM" x="20mm" y="20mm" w="25.4mm" h="25.4mm">
                 <ui><barcode type="dataMatrix" moduleWidth="0.0167in"
                              moduleHeight="0.0167in" errorCorrectionLevel="9"/></ui>
                 <value><text>12345</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.kind, "dataMatrix");
        assert_eq!(spec.value, "12345");
        // Data Matrix ECC 200 derives the correction level from the symbol
        // size, so even a nonsense errorCorrectionLevel must not warn.
        assert!(
            !page.warnings.iter().any(|warning| {
                warning.contains("not implemented") || warning.contains("errorCorrectionLevel")
            }),
            "warnings: {:?}",
            page.warnings
        );
    }

    #[test]
    fn code128_is_supported_and_ignores_the_level() {
        let template = page_template(
            r#"<field name="C128" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="code128" errorCorrectionLevel="9"/></ui>
                 <value><text>123456</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.kind, "code128");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Code128);
        assert_eq!(spec.value, "123456");
        // Code 128 has no error-correction level, so the attribute is not
        // read: no range warning, and the type is no longer a marker.
        assert!(
            !page.warnings.iter().any(|warning| {
                warning.contains("not implemented") || warning.contains("errorCorrectionLevel")
            }),
            "warnings: {:?}",
            page.warnings
        );
    }

    #[test]
    fn barcode_type_names_match_case_insensitively() {
        // pdfium lowercases the type name before its table lookup
        // (cxfa_ffbarcode.cpp:129-137).
        for name in ["Code128", "CODE128", "code128B", "Code128B"] {
            assert_eq!(
                XfaBarcodeKind::from_name(name),
                XfaBarcodeKind::Code128,
                "{name}"
            );
        }
        // Code 128 also has a Code Set C writer (cfx_barcode.cpp:36-37).
        assert_eq!(
            XfaBarcodeKind::from_name("code128C"),
            XfaBarcodeKind::Code128C
        );
        assert_eq!(
            XfaBarcodeKind::from_name("CODE128C"),
            XfaBarcodeKind::Code128C
        );
        // XFA spells Code 39 as "code3Of9"; the bare "code39" is not in
        // pdfium's table and stays unimplemented.
        assert_eq!(
            XfaBarcodeKind::from_name("code3Of9"),
            XfaBarcodeKind::Code39
        );
        assert_eq!(
            XfaBarcodeKind::from_name("CODE3OF9"),
            XfaBarcodeKind::Code39
        );
        assert_eq!(XfaBarcodeKind::from_name("code39"), XfaBarcodeKind::Other);
        assert_eq!(XfaBarcodeKind::from_name("ean13"), XfaBarcodeKind::Ean13);
        assert_eq!(XfaBarcodeKind::from_name("EAN13"), XfaBarcodeKind::Ean13);
        assert_eq!(XfaBarcodeKind::from_name("ean8"), XfaBarcodeKind::Ean8);
        assert_eq!(XfaBarcodeKind::from_name("upcA"), XfaBarcodeKind::UpcA);
        assert_eq!(XfaBarcodeKind::from_name("upca"), XfaBarcodeKind::UpcA);
        assert_eq!(
            XfaBarcodeKind::from_name("codabar"),
            XfaBarcodeKind::Codabar
        );
        assert_eq!(XfaBarcodeKind::from_name("QRCode"), XfaBarcodeKind::QrCode);
        assert_eq!(XfaBarcodeKind::from_name("pdf417"), XfaBarcodeKind::Pdf417);
        assert_eq!(
            XfaBarcodeKind::from_name("dataMatrix"),
            XfaBarcodeKind::DataMatrix
        );
        for (name, expected) in [
            ("code2Of5Standard", XfaBarcodeKind::Standard2Of5),
            ("CODE2OF5STANDARD", XfaBarcodeKind::Standard2Of5),
            ("code2Of5Industrial", XfaBarcodeKind::Industrial2Of5),
            ("code2of5industrial", XfaBarcodeKind::Industrial2Of5),
            ("code2Of5Matrix", XfaBarcodeKind::Matrix2Of5),
            ("CODE2OF5MATRIX", XfaBarcodeKind::Matrix2Of5),
        ] {
            assert_eq!(XfaBarcodeKind::from_name(name), expected, "{name}");
        }
    }

    #[test]
    fn code128c_resolves_to_its_own_symbology() {
        let template = page_template(
            r#"<field name="C128C" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="code128C"/></ui>
                 <value><text>123456</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Code128C);
        assert!(
            !page
                .warnings
                .iter()
                .any(|warning| warning.contains("not implemented")),
            "warnings: {:?}",
            page.warnings
        );
    }

    fn barcode_page(barcode: &str, value: &str) -> XfaLayoutPage {
        let template = page_template(&format!(
            r#"<field name="B" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode {}/></ui>
                 <value><text>{}</text></value>
               </field>"#,
            barcode, value
        ));
        layout(&form(&template)).unwrap()
    }

    fn barcode_label(page: &XfaLayoutPage) -> Option<&XfaTextRun> {
        page.items
            .iter()
            .find_map(|item| item.text.as_ref().filter(|run| run.role == "barcode"))
    }

    #[test]
    fn barcode_label_defaults_to_below_inside_the_widget() {
        let page = barcode_page(r#"type="code128B""#, "123456");
        let field = page
            .items
            .iter()
            .find(|item| item.kind == XfaItemKind::Barcode)
            .expect("barcode item")
            .rect;
        let run = barcode_label(&page).expect("label");
        assert_eq!(run.text, "123456");
        assert_eq!(run.font.size, 10.0);
        // textLocation defaults to below: an 11 pt strip at the widget
        // bottom, spanning the whole widget because it is not embedded.
        assert!((run.rect.bottom - field.bottom).abs() < 1e-9);
        assert!((run.rect.top - (field.bottom + 11.0)).abs() < 1e-9);
        assert!((run.rect.left - field.left).abs() < 1e-9);
        assert!((run.rect.right - field.right).abs() < 1e-9);
        // Baseline 1 pt above the widget bottom; the emboldened text is
        // centred with the 0.5 em ApproxMeasure (6 * 10 * 0.5 = 30 pt).
        assert!((run.baseline - (field.bottom + 1.0)).abs() < 1e-9);
        let center = (field.left + field.right) / 2.0;
        assert!((run.origin_x - (center - 15.0)).abs() < 1e-9);
    }

    #[test]
    fn barcode_text_location_none_and_above_embedded() {
        let page = barcode_page(r#"type="code128B" textLocation="none""#, "123456");
        assert!(barcode_label(&page).is_none());

        let page = barcode_page(r#"type="code128B" textLocation="aboveEmbedded""#, "123456");
        let field = page
            .items
            .iter()
            .find(|item| item.kind == XfaItemKind::Barcode)
            .expect("barcode item")
            .rect;
        let run = barcode_label(&page).expect("label");
        assert!((run.rect.top - field.top).abs() < 1e-9);
        assert!((run.rect.bottom - (field.top - 11.0)).abs() < 1e-9);
        assert!((run.baseline - (field.top - 10.0)).abs() < 1e-9);
        let center = (field.left + field.right) / 2.0;
        assert!((run.rect.left - (center - 15.0)).abs() < 1e-9);
        assert!((run.rect.right - (center + 15.0)).abs() < 1e-9);
    }

    #[test]
    fn barcode_label_text_mirrors_the_encoders() {
        // Code 128C pads an odd digit count with 0, like the encoder.
        let page = barcode_page(r#"type="code128C""#, "123");
        assert_eq!(barcode_label(&page).expect("label").text, "1230");

        // Code 39 drops the start/stop stars but keeps the input case.
        let page = barcode_page(r#"type="code3Of9""#, "*abc*");
        assert_eq!(barcode_label(&page).expect("label").text, "abc");

        // pdfium skips the human-readable text when the value has a space.
        let page = barcode_page(r#"type="code128B""#, "12 34");
        assert!(barcode_label(&page).is_none());
        assert!(page
            .items
            .iter()
            .any(|item| item.kind == XfaItemKind::Barcode));

        // EAN short values gain zeros and the check digit in the label.
        let page = barcode_page(r#"type="ean13""#, "123");
        assert_eq!("0000000001236", barcode_label(&page).expect("label").text);
        // A non-digit value is rejected by the encoder and has no label.
        let page = barcode_page(r#"type="ean13""#, "12a");
        assert!(barcode_label(&page).is_none());
    }

    #[test]
    fn ean_short_values_gain_padding_and_a_check_digit() {
        for (kind, value, expected) in [
            ("ean13", "123", "0000000001236"),
            ("ean13", "123456789012", "1234567890128"),
            ("ean13", "12345678901234", "1234567890123"),
            ("ean8", "1234567", "12345670"),
            ("upcA", "12345678901", "123456789012"),
        ] {
            let page = barcode_page(&format!(r#"type="{}""#, kind), value);
            assert_eq!(
                barcode_label(&page).expect(kind).text,
                expected,
                "{kind} {value}"
            );
        }
    }

    #[test]
    fn code39_checksum_appends_the_check_character_to_the_label() {
        let page = barcode_page(r#"type="code3Of9" checksum="auto""#, "123");
        assert_eq!(barcode_label(&page).expect("label").text, "1236");
        assert!(
            page.items
                .iter()
                .find_map(|item| item.barcode.as_ref())
                .expect("spec")
                .checksum
        );

        // XFA forces printCheckDigit on for Code 39, so an explicit false
        // does not hide the check character.
        let page = barcode_page(
            r#"type="code3Of9" checksum="auto" printCheckDigit="false""#,
            "123",
        );
        assert_eq!(barcode_label(&page).expect("label").text, "1236");

        let page = barcode_page(r#"type="code3Of9" checksum="none""#, "123");
        assert_eq!(barcode_label(&page).expect("label").text, "123");
        assert!(
            !page
                .items
                .iter()
                .find_map(|item| item.barcode.as_ref())
                .expect("spec")
                .checksum
        );
    }

    #[test]
    fn two_dimensional_barcodes_have_no_label() {
        for kind in ["QRCode", "pdf417", "dataMatrix"] {
            let page = barcode_page(&format!(r#"type="{}""#, kind), "123456");
            assert!(barcode_label(&page).is_none(), "{kind}");
        }
    }

    #[test]
    fn code39_reads_the_wide_narrow_ratio() {
        let template = page_template(
            r#"<field name="C39" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="code3Of9" wideNarrowRatio="2"/></ui>
                 <value><text>abc-123</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.kind, "code3Of9");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Code39);
        assert_eq!(spec.wide_narrow_ratio, Some(2));
        assert!(
            !page
                .warnings
                .iter()
                .any(|warning| warning.contains("not implemented")),
            "warnings: {:?}",
            page.warnings
        );
    }

    #[test]
    fn code49_field_maps_without_a_text_label() {
        let template = page_template(
            r#"<field name="C49" x="20mm" y="20mm" w="80mm" h="40mm">
                 <ui><barcode type="code49"/></ui>
                 <value><text>12345</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Code49);
        assert!(
            page.items.iter().all(|item| item.text.is_none()),
            "Code 49 is a 2D writer and has no human-readable text"
        );
    }

    #[test]
    fn extended_code39_field_maps_and_labels_the_original_value() {
        let template = page_template(
            r#"<field name="C39E" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="code3Of9extended"/></ui>
                 <value><text>abc</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Code39Extended);
        let label = page
            .items
            .iter()
            .find_map(|item| item.text.as_ref())
            .expect("extended Code39 label");
        assert_eq!(label.text, "abc");
    }

    #[test]
    fn code11_field_maps_and_labels_its_value() {
        let template = page_template(
            r#"<field name="C11" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="code11"/></ui>
                 <value><text>123-45</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Code11);
        let label = page
            .items
            .iter()
            .find_map(|item| item.text.as_ref())
            .expect("Code11 label");
        assert_eq!(label.text, "123-45");
    }

    #[test]
    fn code128a_field_maps_and_labels_its_value() {
        let template = page_template(
            r#"<field name="C128A" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="code128A"/></ui>
                 <value><text>ABC-123</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Code128A);
        let label = page
            .items
            .iter()
            .find_map(|item| item.text.as_ref())
            .expect("Code128A label");
        assert_eq!(label.text, "ABC-123");
    }

    #[test]
    fn code93_field_maps_and_labels_its_value() {
        let template = page_template(
            r#"<field name="C93" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="code93"/></ui>
                 <value><text>ABC-123</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Code93);
        let label = page
            .items
            .iter()
            .find_map(|item| item.text.as_ref())
            .expect("Code93 label");
        assert_eq!(label.text, "ABC-123");
    }

    #[test]
    fn interleaved_2of5_pads_an_odd_value_and_labels_it() {
        let template = page_template(
            r#"<field name="ITF" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="code2Of5Interleaved"/></ui>
                 <value><text>123</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Interleaved2Of5);
        let label = page
            .items
            .iter()
            .find_map(|item| item.text.as_ref())
            .expect("ITF label");
        assert_eq!(label.text, "0123");
    }

    #[test]
    fn non_interleaved_2of5_fields_map_validate_and_label_their_values() {
        for (name, value, expected) in [
            ("code2Of5Standard", "1234", XfaBarcodeKind::Standard2Of5),
            (
                "code2Of5Industrial",
                "12345",
                XfaBarcodeKind::Industrial2Of5,
            ),
            ("code2Of5Matrix", "0", XfaBarcodeKind::Matrix2Of5),
        ] {
            let page = barcode_page(&format!(r#"type="{}""#, name), value);
            let spec = page
                .items
                .iter()
                .find_map(|item| item.barcode.as_ref())
                .expect("barcode spec");
            assert_eq!(spec.symbology(), expected, "{name}");
            assert_eq!(barcode_label(&page).expect(name).text, value, "{name}");
            assert!(
                !page
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("not implemented")),
                "{name} warnings: {:?}",
                page.warnings
            );
        }

        // Non-digit values stay on the widget but get no label; the painter
        // reports the encoder rejection.
        for name in ["code2Of5Standard", "code2Of5Industrial", "code2Of5Matrix"] {
            let page = barcode_page(&format!(r#"type="{}""#, name), "12a");
            assert_eq!(
                page.items
                    .iter()
                    .find_map(|item| item.barcode.as_ref())
                    .expect("spec")
                    .symbology(),
                XfaBarcodeKind::from_name(name)
            );
            assert!(barcode_label(&page).is_none(), "{name}");
        }

        // wideNarrowRatio is carried for the 2 of 5 encoders too.
        let page = barcode_page(r#"type="code2Of5Industrial" wideNarrowRatio="2""#, "1234");
        assert_eq!(
            page.items
                .iter()
                .find_map(|item| item.barcode.as_ref())
                .expect("spec")
                .wide_narrow_ratio,
            Some(2)
        );
    }

    #[test]
    fn codabar_reads_delimiters_and_ratio() {
        let template = page_template(
            r#"<field name="CB" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="codabar" startChar="N" endChar="*"
                              wideNarrowRatio="3"/></ui>
                 <value><text>987</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let spec = page
            .items
            .iter()
            .find_map(|item| item.barcode.as_ref())
            .expect("barcode spec");
        assert_eq!(spec.symbology(), XfaBarcodeKind::Codabar);
        assert_eq!(spec.start_char, Some('N'));
        assert_eq!(spec.end_char, Some('*'));
        assert_eq!(spec.wide_narrow_ratio, Some(3));
        assert!(
            !page
                .warnings
                .iter()
                .any(|warning| warning.contains("not implemented")),
            "warnings: {:?}",
            page.warnings
        );
    }

    #[test]
    fn codabar_accepts_a_value_longer_than_eighty_characters() {
        let value = "1".repeat(100);
        let template = page_template(&format!(
            r#"<field name="CB" x="20mm" y="20mm" w="80mm" h="20mm">
                 <ui><barcode type="codabar"/></ui>
                 <value><text>{value}</text></value>
               </field>"#
        ));
        let page = layout(&form(&template)).unwrap();
        assert!(
            page.items.iter().any(|item| item.text.is_some()),
            "a 100-character Codabar must still produce its label"
        );
    }

    #[test]
    fn child_font_inherits_from_the_parent_subform() {
        let template = page_template(
            r#"<font typeface="Courier" size="14pt"/>
               <draw name="Inherit" x="20pt" y="20pt" w="200pt" h="20pt">
                 <value><text>Hi</text></value>
               </draw>
               <draw name="Partial" x="20pt" y="60pt" w="200pt" h="20pt">
                 <font size="9pt"/>
                 <value><text>Hi</text></value>
               </draw>
               <draw name="Own" x="20pt" y="100pt" w="200pt" h="20pt">
                 <font typeface="Times" size="11pt"/>
                 <value><text>Hi</text></value>
               </draw>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let font = |name: &str| {
            page.items
                .iter()
                .find(|item| item.name == name)
                .and_then(|item| item.text.as_ref())
                .map(|run| run.font.clone())
                .unwrap_or_else(|| panic!("no text run for {name}"))
        };
        let inherited = font("Inherit");
        assert_eq!(inherited.family, "Courier");
        assert_eq!(inherited.size, 14.0);
        let partial = font("Partial");
        assert_eq!(partial.family, "Courier");
        assert_eq!(partial.size, 9.0);
        let own = font("Own");
        assert_eq!(own.family, "Times");
        assert_eq!(own.size, 11.0);
    }

    #[test]
    fn pdf417_out_of_range_level_warns() {
        let template = page_template(
            r#"<field name="PDF" x="20mm" y="20mm" w="60mm" h="20mm">
                 <ui><barcode type="pdf417" errorCorrectionLevel="9"/></ui>
                 <value><text>1234567890</text></value>
               </field>"#,
        );
        let page = layout(&form(&template)).unwrap();
        assert!(page
            .warnings
            .iter()
            .any(|warning| { warning.contains("pdf417") && warning.contains("0..8") }));
    }

    fn item_texts(page: &XfaLayoutPage) -> Vec<&str> {
        page.items
            .iter()
            .filter_map(|item| item.text.as_ref().map(|run| run.text.as_str()))
            .collect()
    }

    fn page_area(name: &str, position: Option<&str>, text: &str) -> String {
        let position = position
            .map(|value| format!(" pagePosition=\"{value}\""))
            .unwrap_or_default();
        format!(
            r#"<pageArea name="{name}"{position}>
                 <medium short="612pt" long="792pt"/>
                 <contentArea x="0.25in" y="0.25in" w="576pt" h="756pt"/>
                 <draw name="{name}Draw" x="10pt" y="20pt">
                   <value><text>{text}</text></value>
                   <font size="12pt"/>
                 </draw>
               </pageArea>"#
        )
    }

    /// Five page areas in the order of the PagePosition corpus sample
    /// (only, any, rest, last, first) and four breakBefore flow siblings.
    fn page_position_template() -> String {
        let areas = [
            page_area("Only", Some("only"), "Only"),
            page_area("AnyArea", None, "Any"),
            page_area("RestArea", Some("rest"), "Rest"),
            page_area("LastArea", Some("last"), "Last"),
            page_area("FirstArea", Some("first"), "First"),
        ]
        .join("");
        let breaks = r#"<subform w="576pt" h="756pt"><breakBefore targetType="pageArea" startNew="1"/></subform>"#.repeat(4);
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
              <subform name="form1" layout="tb">
                <pageSet>{areas}</pageSet>
                <subform w="576pt" h="756pt">
                  <draw name="BodyDraw" x="10pt" y="40pt">
                    <value><text>Body</text></value>
                    <font size="12pt"/>
                  </draw>
                </subform>
                {breaks}
              </subform>
            </template>"#
        )
    }

    #[test]
    fn position_layout_keeps_declared_coordinates() {
        let form = form(r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet>
              <pageArea name="A">
                <medium short="612pt" long="792pt"/>
                <contentArea x="0pt" y="0pt" w="612pt" h="792pt"/>
              </pageArea>
            </pageSet>
            <subform name="pos" layout="position" w="612pt" h="792pt">
              <draw name="A" x="10pt" y="20pt">
                <value><text>A</text></value>
                <font size="12pt"/>
              </draw>
              <draw name="B" x="100pt" y="20pt">
                <value><text>B</text></value>
                <font size="12pt"/>
              </draw>
            </subform>
          </subform>
        </template>"#);
        let page = layout(&form).unwrap();
        assert!(
            page.warnings
                .iter()
                .all(|warning| !warning.contains("layout=\"position\"")),
            "{:?}",
            page.warnings
        );
        let a = page.items.iter().find(|item| item.name == "A").expect("A");
        let b = page.items.iter().find(|item| item.name == "B").expect("B");
        assert!(b.rect.left > a.rect.left);
        assert_eq!(a.rect.top, b.rect.top);
    }

    #[test]
    fn lr_tb_layout_flows_children_left_to_right_and_wraps() {
        let form = form(r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet>
              <pageArea name="A">
                <medium short="300pt" long="300pt"/>
                <contentArea x="0pt" y="0pt" w="300pt" h="300pt"/>
              </pageArea>
            </pageSet>
            <subform name="form1body" layout="tb">
            <subform name="row" layout="lr-tb" w="220pt" h="100pt">
              <draw name="A" w="100pt" h="20pt">
                <value><text>A</text></value>
                <font size="12pt"/>
              </draw>
              <draw name="B" w="100pt" h="20pt">
                <value><text>B</text></value>
                <font size="12pt"/>
              </draw>
              <draw name="C" w="100pt" h="20pt">
                <value><text>C</text></value>
                <font size="12pt"/>
              </draw>
            </subform>
            </subform>
          </subform>
        </template>"#);
        let page = layout(&form).unwrap();
        let item = |name: &str| {
            page.items
                .iter()
                .find(|item| item.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        let (a, b, c) = (item("A"), item("B"), item("C"));
        assert_eq!(a.rect.top, b.rect.top);
        assert!(b.rect.left > a.rect.left);
        assert!(c.rect.top < a.rect.top);
        assert!((c.rect.left - a.rect.left).abs() < 0.01);
    }

    #[test]
    fn rl_tb_layout_flows_right_to_left_and_wraps() {
        let form = form(r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet>
              <pageArea name="A">
                <medium short="300pt" long="300pt"/>
                <contentArea x="0pt" y="0pt" w="300pt" h="300pt"/>
              </pageArea>
            </pageSet>
            <subform name="form1body" layout="tb">
            <subform name="row" layout="rl-tb" w="220pt" h="100pt">
              <draw name="A" w="100pt" h="20pt">
                <value><text>A</text></value>
                <font size="12pt"/>
              </draw>
              <draw name="B" w="100pt" h="20pt">
                <value><text>B</text></value>
                <font size="12pt"/>
              </draw>
              <draw name="C" w="100pt" h="20pt">
                <value><text>C</text></value>
                <font size="12pt"/>
              </draw>
            </subform>
            </subform>
          </subform>
        </template>"#);
        let page = layout(&form).unwrap();
        let item = |name: &str| {
            page.items
                .iter()
                .find(|item| item.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        let (a, b, c) = (item("A"), item("B"), item("C"));
        assert_eq!(a.rect.top, b.rect.top);
        assert!(b.rect.left < a.rect.left);
        assert!(c.rect.top < a.rect.top);
        assert!((c.rect.left - a.rect.left).abs() < 0.01);
    }

    #[test]
    fn tb_rl_layout_flows_down_and_wraps_into_left_columns() {
        let form = form(r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
          <subform name="form1" layout="tb">
            <pageSet>
              <pageArea name="A">
                <medium short="300pt" long="300pt"/>
                <contentArea x="0pt" y="0pt" w="300pt" h="300pt"/>
              </pageArea>
            </pageSet>
            <subform name="form1body" layout="tb">
            <subform name="row" layout="tb-rl" w="220pt" h="100pt">
              <draw name="A" w="100pt" h="40pt">
                <value><text>A</text></value>
                <font size="12pt"/>
              </draw>
              <draw name="B" w="100pt" h="40pt">
                <value><text>B</text></value>
                <font size="12pt"/>
              </draw>
              <draw name="C" w="100pt" h="40pt">
                <value><text>C</text></value>
                <font size="12pt"/>
              </draw>
            </subform>
            </subform>
          </subform>
        </template>"#);
        let page = layout(&form).unwrap();
        assert!(
            page.warnings
                .iter()
                .all(|warning| !warning.contains("tb-rl content exceeds")),
            "{:?}",
            page.warnings
        );
        let item = |name: &str| {
            page.items
                .iter()
                .find(|item| item.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        let (a, b, c) = (item("A"), item("B"), item("C"));
        assert!((a.rect.left - b.rect.left).abs() < 0.01);
        assert!(b.rect.top < a.rect.top);
        assert!(c.rect.left < a.rect.left);
        assert!((c.rect.top - a.rect.top).abs() < 0.01);
    }

    #[test]
    fn break_before_page_area_adds_pages() {
        let form = form(&page_position_template());
        assert_eq!(page_count(&form).unwrap(), 5);
    }

    #[test]
    fn page_position_selects_first_any_last() {
        let form = form(&page_position_template());
        // The golden PagePosition pages: First, Any, Any, Any, Last.  The
        // "any" area comes before "rest" in template order and wins.
        let expected = ["First", "Any", "Any", "Any", "Last"];
        for (index, want) in expected.iter().enumerate() {
            let page = layout_page(&form, index as u32 + 1, 5, &ApproxMeasure).unwrap();
            assert_eq!(
                &page.page_area,
                &format!("{want}Area"),
                "page {}",
                index + 1
            );
            let texts = item_texts(&page);
            assert!(texts.contains(want), "page {} texts {:?}", index + 1, texts);
            if index == 0 {
                // Page 1 also carries the body; later pages do not.
                assert!(texts.contains(&"Body"));
            } else {
                assert!(
                    !texts.contains(&"Body"),
                    "page {} texts {:?}",
                    index + 1,
                    texts
                );
            }
        }
    }

    #[test]
    fn single_page_uses_only_area() {
        let template = format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
              <subform name="form1" layout="tb">
                <pageSet>{}</pageSet>
                <subform w="576pt" h="756pt"/>
              </subform>
            </template>"#,
            page_area("Only", Some("only"), "Only")
        );
        let form = form(&template);
        assert_eq!(page_count(&form).unwrap(), 1);
        let page = layout(&form).unwrap();
        assert_eq!(page.page_area, "Only");
        assert!(item_texts(&page).contains(&"Only"));
    }

    #[test]
    fn rest_area_is_used_when_no_any_area_precedes_it() {
        let areas = [
            page_area("FirstArea", Some("first"), "First"),
            page_area("RestArea", Some("rest"), "Rest"),
            page_area("LastArea", Some("last"), "Last"),
        ]
        .join("");
        let breaks =
            r#"<subform w="576pt" h="756pt"><breakBefore targetType="pageArea"/></subform>"#
                .repeat(2);
        let template = format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
              <subform name="form1" layout="tb">
                <pageSet>{areas}</pageSet>
                <subform w="576pt" h="756pt"/>
                {breaks}
              </subform>
            </template>"#
        );
        let form = form(&template);
        assert_eq!(page_count(&form).unwrap(), 3);
        let names: Vec<String> = (1..=3)
            .map(|page| {
                layout_page(&form, page, 3, &ApproxMeasure)
                    .unwrap()
                    .page_area
            })
            .collect();
        assert_eq!(names, vec!["FirstArea", "RestArea", "LastArea"]);
    }

    /// Body of N fixed-height draws, one per flow item.
    fn draw_body(count: usize) -> String {
        (1..=count)
            .map(|index| {
                format!(
                    r#"<draw name="D{index}" w="180pt" h="20pt"><font size="10pt"/><value><text>L{index}</text></value></draw>"#
                )
            })
            .collect()
    }

    fn paginated_template(content_h: f64, areas: &str, body: &str, breaks: &str) -> String {
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
              <subform name="form1" layout="tb">
                <pageSet>{areas}</pageSet>
                <subform w="200pt" h="{content_h}pt">{body}</subform>
                {breaks}
              </subform>
            </template>"#
        )
    }

    fn simple_area(name: &str, position: Option<&str>) -> String {
        let position = position
            .map(|value| format!(" pagePosition=\"{value}\""))
            .unwrap_or_default();
        format!(
            r#"<pageArea name="{name}"{position}>
                 <medium short="200pt" long="300pt"/>
                 <contentArea x="0pt" y="0pt" w="200pt" h="100pt"/>
               </pageArea>"#
        )
    }

    #[test]
    fn body_paginates_at_item_boundaries() {
        let areas = simple_area("Page1", None);
        let form = form(&paginated_template(100.0, &areas, &draw_body(10), ""));
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2, "10 x 20pt in a 100pt area is 2 pages");
        assert_eq!(item_texts(&pages[0]), vec!["L1", "L2", "L3", "L4", "L5"]);
        assert_eq!(item_texts(&pages[1]), vec!["L6", "L7", "L8", "L9", "L10"]);
        assert!(pages
            .iter()
            .all(|page| page.page_count == 2 && page.page_area == "Page1"));
        assert!(pages[1]
            .warnings
            .iter()
            .any(|warning| warning.contains("reuses pageArea")));
        // Each page's own page_number is 1-based.
        assert_eq!(pages[0].page_number, 1);
        assert_eq!(pages[1].page_number, 2);
    }

    #[test]
    fn item_taller_than_the_page_is_not_split() {
        let areas = simple_area("Page1", None);
        let body = format!(
            r#"<draw name="Tall" w="180pt" h="150pt"><font size="10pt"/><value><text>Tall</text></value></draw>{}"#,
            draw_body(3)
        );
        let form = form(&paginated_template(100.0, &areas, &body, ""));
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(item_texts(&pages[0]), vec!["Tall"]);
        assert_eq!(item_texts(&pages[1]), vec!["L1", "L2", "L3"]);
        assert!(pages[0]
            .warnings
            .iter()
            .any(|warning| { warning.contains("Tall") && warning.contains("taller than") }));
    }

    #[test]
    fn body_past_the_template_pages_reuses_rest() {
        let areas = [
            simple_area("FirstArea", Some("first")),
            simple_area("AnyArea", None),
            simple_area("RestArea", Some("rest")),
        ]
        .join("");
        let breaks =
            r#"<subform w="200pt" h="100pt"><breakBefore targetType="pageArea"/></subform>"#;
        let form = form(&paginated_template(100.0, &areas, &draw_body(15), breaks));
        assert_eq!(page_count(&form).unwrap(), 2);
        let pages = layout_pages(&form).unwrap();
        assert_eq!(
            pages.len(),
            3,
            "body overflow adds a page past the template"
        );
        let names: Vec<&str> = pages.iter().map(|page| page.page_area.as_str()).collect();
        assert_eq!(names, vec!["FirstArea", "AnyArea", "RestArea"]);
        assert!(pages[2]
            .warnings
            .iter()
            .any(|warning| warning.contains("reuses pageArea \"RestArea\"")));
        for (index, page) in pages.iter().enumerate() {
            assert_eq!(item_texts(page).len(), 5, "page {}", index + 1);
        }
    }

    /// Fixed-height flow items that leave w unset, so a column flow gives
    /// each one the column width.
    fn column_items(count: usize) -> String {
        (1..=count)
            .map(|index| {
                format!(
                    r#"<draw name="D{index}" h="20pt"><font size="10pt"/><value><text>L{index}</text></value></draw>"#
                )
            })
            .collect()
    }

    /// Page area with a furniture draw plus a body subform that declares
    /// columns.  The page is content_w wide and content_h tall.
    fn column_template(
        content_w: f64,
        content_h: f64,
        count: usize,
        widths: &str,
        gaps: &str,
        body: &str,
    ) -> String {
        let widths = if widths.is_empty() {
            String::new()
        } else {
            format!(" columnWidths=\"{widths}\"")
        };
        let gaps = if gaps.is_empty() {
            String::new()
        } else {
            format!(" columnGaps=\"{gaps}\"")
        };
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
              <subform name="form1" layout="tb">
                <pageSet>
                  <pageArea name="Page1">
                    <medium short="{content_w}pt" long="200pt"/>
                    <contentArea x="0pt" y="0pt" w="{content_w}pt" h="{content_h}pt"/>
                    <draw name="Furniture" x="10pt" y="10pt"><font size="8pt"/><value><text>F</text></value></draw>
                  </pageArea>
                </pageSet>
                <subform w="{content_w}pt" h="{content_h}pt" columnCount="{count}"{widths}{gaps}>{body}</subform>
              </subform>
            </template>"#
        )
    }

    #[test]
    fn body_flows_into_columns_before_the_next_page() {
        // 2 columns of 100pt, 100pt tall, ten 20pt items: five per column.
        let template = column_template(200.0, 100.0, 2, "100pt 100pt", "", &column_items(10));
        let form = form(&template);
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 1, "ten items fit two 5-item columns");
        let top = |run: &XfaTextRun| pages[0].height - run.rect.top;
        for (index, name) in ["D1", "D2", "D3", "D4", "D5"].iter().enumerate() {
            let run = text_item(&pages[0], name);
            assert!(
                (run.rect.left - 0.0).abs() < 1e-6,
                "{name} x {}",
                run.rect.left
            );
            assert!(
                (run.rect.width() - 100.0).abs() < 1e-6,
                "{name} w {}",
                run.rect.width()
            );
            assert!(
                (top(run) - index as f64 * 20.0).abs() < 1e-6,
                "{name} y {}",
                top(run)
            );
        }
        for (index, name) in ["D6", "D7", "D8", "D9", "D10"].iter().enumerate() {
            let run = text_item(&pages[0], name);
            assert!(
                (run.rect.left - 100.0).abs() < 1e-6,
                "{name} x {} (column 2 starts at 100)",
                run.rect.left
            );
            assert!(
                (run.rect.width() - 100.0).abs() < 1e-6,
                "{name} w {}",
                run.rect.width()
            );
            assert!(
                (top(run) - index as f64 * 20.0).abs() < 1e-6,
                "{name} y {}",
                top(run)
            );
        }
        assert!(item_texts(&pages[0]).contains(&"F"), "page furniture");
    }

    #[test]
    fn columns_fill_before_the_body_continues_on_the_next_page() {
        // 3 columns of 60pt with 10pt gaps (200pt total), 100pt tall: five
        // items per column, so fifteen fit page 1 and the last three start
        // page 2 at column 1.
        let template =
            column_template(200.0, 100.0, 3, "60pt 60pt 60pt", "10pt", &column_items(18));
        let form = form(&template);
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(
            pages[0]
                .items
                .iter()
                .filter(|item| item.kind == XfaItemKind::Text && item.name.starts_with('D'))
                .count(),
            15
        );
        let page2: Vec<&str> = item_texts(&pages[1])
            .into_iter()
            .filter(|text| *text != "F")
            .collect();
        assert_eq!(page2, vec!["L16", "L17", "L18"]);
        let last = text_item(&pages[0], "D15");
        assert!(
            (last.rect.left - 140.0).abs() < 1e-6,
            "D15 x {}",
            last.rect.left
        );
        assert!(
            (pages[0].height - last.rect.top - 80.0).abs() < 1e-6,
            "D15 y {}",
            pages[0].height - last.rect.top
        );
        let first = text_item(&pages[1], "D16");
        assert!(
            (first.rect.left - 0.0).abs() < 1e-6,
            "D16 x {}",
            first.rect.left
        );
        assert!(
            (pages[1].height - first.rect.top - 0.0).abs() < 1e-6,
            "D16 y {}",
            pages[1].height - first.rect.top
        );
        // Page furniture repeats on both pages.
        assert!(item_texts(&pages[0]).contains(&"F"));
        assert!(item_texts(&pages[1]).contains(&"F"));
    }

    #[test]
    fn table_splits_between_columns_at_row_boundaries() {
        // Two 100pt columns, a ten-row 20pt table with a 100pt total width:
        // rows 1..5 fill column 1 and rows 6..10 continue at the top of
        // column 2 instead of moving whole to page 2.
        let rows: String = (1..=10).map(|index| table_row(index, "20pt")).collect();
        let body = format!(
            r#"<subform name="Table" layout="table" columnWidths="40pt 60pt">{rows}</subform>"#
        );
        let template = column_template(200.0, 100.0, 2, "100pt 100pt", "", &body);
        let form = form(&template);
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 1, "the table splits across the two columns");
        let a1 = cell_box(&pages[0], "A1");
        let b1 = cell_box(&pages[0], "B1");
        let a6 = cell_box(&pages[0], "A6");
        let b6 = cell_box(&pages[0], "B6");
        assert!((a1.left - 0.0).abs() < 0.01);
        assert!((b1.left - 40.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], a1) - 0.0).abs() < 0.01);
        assert!((a6.left - 100.0).abs() < 0.01, "A6 in column 2");
        assert!((b6.left - 140.0).abs() < 0.01, "B6 in column 2");
        assert!((top_from_page(&pages[0], a6) - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], cell_box(&pages[0], "A5")) - 80.0).abs() < 0.01);
    }

    #[test]
    fn repeated_instance_splits_between_columns_at_child_boundaries() {
        // One repeated instance of five 30pt fields in two 100pt columns:
        // three fields fill column 1 and the remaining two restart at the top
        // of column 2 with the instance width.
        let fields: String = ["A", "B", "C", "D", "E"]
            .iter()
            .map(|name| {
                format!(
                    r#"<field name="{name}" w="80pt" h="30pt">
                         <ui><textEdit><border><edge/></border></textEdit></ui>
                         <font typeface="Myriad Pro"/><margin/><para vAlign="middle"/>
                       </field>"#
                )
            })
            .collect();
        let body = format!(r#"<subform name="Items" layout="tb"><occur max="-1"/>{fields}</subform>"#);
        let template = column_template(200.0, 100.0, 2, "100pt 100pt", "", &body);
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
            <Items><A>a</A><B>b</B><C>c</C><D>d</D><E>e</E></Items>
          </form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(&template, datasets);
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 1, "the instance splits across the columns");
        let texts: Vec<String> = item_texts(&pages[0])
            .into_iter()
            .filter(|text| *text != "F")
            .map(str::to_string)
            .collect();
        assert_eq!(texts, vec!["a", "b", "c", "d", "e"]);
        let a = split_boxes(&pages[0], "A");
        let c = split_boxes(&pages[0], "C");
        let d = split_boxes(&pages[0], "D");
        let e = split_boxes(&pages[0], "E");
        assert!((a[0].left - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], a[0]) - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], c[0]) - 60.0).abs() < 0.01);
        assert!((d[0].left - 100.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], d[0]) - 0.0).abs() < 0.01);
        assert!((e[0].left - 100.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], e[0]) - 30.0).abs() < 0.01);
        assert!((d[0].width() - 80.0).abs() < 0.01);
    }

    #[test]
    fn absolute_repeated_instances_paginate_and_keep_their_offset() {
        let body = r#"<subform name="Items" layout="tb" x="10pt" y="10pt" h="20pt">
            <occur max="-1"/>
            <draw name="D" w="80pt" h="20pt"><border><edge/></border><value><text>V</text></value></draw>
          </subform>"#;
        let template = column_template(200.0, 100.0, 1, "", "", body);
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
            <Items><D>x1</D></Items><Items><D>x2</D></Items><Items><D>x3</D></Items>
            <Items><D>x4</D></Items><Items><D>x5</D></Items>
          </form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(&template, datasets);
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 2, "the fifth absolute instance moves to page 2");
        let first = split_boxes(&pages[0], "D");
        let second = split_boxes(&pages[1], "D");
        assert_eq!(first.len(), 4);
        assert_eq!(second.len(), 1);
        for (index, box_) in first.iter().enumerate() {
            assert!((box_.left - 10.0).abs() < 0.01);
            assert!((top_from_page(&pages[0], *box_) - (10.0 + index as f64 * 20.0)).abs() < 0.01);
        }
        assert!((second[0].left - 10.0).abs() < 0.01);
        assert!((top_from_page(&pages[1], second[0]) - 10.0).abs() < 0.01);
    }

    #[test]
    fn repeated_instances_continue_in_the_next_column() {
        // Three 40pt instances fill the first 100pt column with two and the
        // third starts at the top of column 2 with the instance x offset
        // relative to that column.
        let body = r#"<subform name="Items" layout="tb" h="40pt">
            <occur max="-1"/>
            <draw name="D" w="80pt" h="40pt"><border><edge/></border><value><text>V</text></value></draw>
          </subform>"#;
        let template = column_template(200.0, 100.0, 2, "100pt 100pt", "", body);
        let datasets = r#"<xfa:datasets xmlns:xfa="http://www.xfa.org/schema/xfa-data/1.0/"><xfa:data><form1>
            <Items><D>x1</D></Items><Items><D>x2</D></Items><Items><D>x3</D></Items>
          </form1></xfa:data></xfa:datasets>"#;
        let form = form_with_datasets(&template, datasets);
        let pages = layout_pages_with_options(&form, &ApproxMeasure, true, false, false).unwrap();
        assert_eq!(pages.len(), 1);
        let boxes = split_boxes(&pages[0], "D");
        assert_eq!(boxes.len(), 3);
        assert!((boxes[0].left - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], boxes[0]) - 0.0).abs() < 0.01);
        assert!((boxes[1].left - 0.0).abs() < 0.01);
        assert!((top_from_page(&pages[0], boxes[1]) - 40.0).abs() < 0.01);
        assert!(
            (boxes[2].left - 100.0).abs() < 0.01,
            "third instance in column 2: {:?}",
            boxes
        );
        assert!((top_from_page(&pages[0], boxes[2]) - 0.0).abs() < 0.01);
    }

    #[test]
    fn one_column_is_the_existing_pagination() {
        let template = column_template(200.0, 100.0, 1, "", "", &draw_body(10));
        let form = form(&template);
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 2);
        let body = |page: &XfaLayoutPage| -> Vec<String> {
            item_texts(page)
                .into_iter()
                .filter(|text| *text != "F")
                .map(str::to_string)
                .collect()
        };
        assert_eq!(body(&pages[0]), vec!["L1", "L2", "L3", "L4", "L5"]);
        assert_eq!(body(&pages[1]), vec!["L6", "L7", "L8", "L9", "L10"]);
    }

    #[test]
    fn page_position_pages_stay_at_five_with_body_pagination() {
        let form = form(&page_position_template());
        let pages = layout_pages(&form).unwrap();
        assert_eq!(pages.len(), 5);
        let expected = ["First", "Any", "Any", "Any", "Last"];
        for (index, want) in expected.iter().enumerate() {
            assert_eq!(&pages[index].page_area, &format!("{want}Area"));
            assert!(item_texts(&pages[index]).contains(want));
            assert_eq!(
                item_texts(&pages[index]).contains(&"Body"),
                index == 0,
                "body must stay on page 1, page {}",
                index + 1
            );
        }
    }

    #[test]
    fn page_area_furniture_is_painted_only_when_requested() {
        let form = form(&page_position_template());
        // Slice 1's page-1 render output: body flow only, no furniture.
        let page1 =
            layout_page_with_options(&form, 1, 5, &ApproxMeasure, false, false, false).unwrap();
        let texts = item_texts(&page1);
        assert!(texts.contains(&"Body"), "{texts:?}");
        assert!(
            !texts.contains(&"First"),
            "page 1 must not paint pageArea furniture by default: {texts:?}"
        );

        // The same page with furniture carries both the body and FirstArea's draw.
        let page1 =
            layout_page_with_options(&form, 1, 5, &ApproxMeasure, false, true, false).unwrap();
        let texts = item_texts(&page1);
        assert!(texts.contains(&"Body"), "{texts:?}");
        assert!(texts.contains(&"First"), "{texts:?}");

        // A later logical page has only its selected pageArea's furniture.
        let page2 =
            layout_page_with_options(&form, 2, 5, &ApproxMeasure, false, true, false).unwrap();
        let texts = item_texts(&page2);
        assert!(texts.contains(&"Any"), "{texts:?}");
        assert!(!texts.contains(&"Body"), "{texts:?}");
    }

    fn image_template(aspect: &str, encoding: &str, content: &str) -> String {
        format!(
            r#"<template xmlns="http://www.xfa.org/schema/xfa-template/3.3/">
      <subform name="form1" layout="tb">
        <pageSet>
          <pageArea name="Page1"><contentArea x="18pt" y="18pt" w="576pt" h="756pt"/><medium short="612pt" long="792pt"/></pageArea>
        </pageSet>
        <subform w="576pt" h="756pt">
          <field name="ImageField1" x="0pt" y="0pt" w="425pt" h="80pt">
            <ui><imageEdit data="embed"/></ui>
            <value><image contentType="image/jpg" aspect="{aspect}" transferEncoding="{encoding}">{content}</image></value>
          </field>
        </subform>
      </subform>
    </template>"#
        )
    }

    #[test]
    fn inline_base64_image_is_carried_as_a_fit_item() {
        let page = layout(&form(&image_template("fit", "base64", "aGVsbG8="))).unwrap();
        let image = page
            .items
            .iter()
            .find(|item| item.kind == XfaItemKind::Image)
            .expect("image item");
        let payload = image.image.as_ref().expect("payload");
        assert_eq!(payload.aspect, XfaImageAspect::Fit);
        match &payload.source {
            XfaImageSource::Inline(data) => assert_eq!(data.as_slice(), b"hello"),
            other => panic!("expected inline bytes, got {other:?}"),
        }
    }

    #[test]
    fn every_image_aspect_is_carried_for_the_shared_geometry() {
        for (name, aspect) in [
            ("height", XfaImageAspect::Height),
            ("width", XfaImageAspect::Width),
            ("none", XfaImageAspect::None),
            ("actual", XfaImageAspect::Actual),
        ] {
            let page = layout(&form(&image_template(name, "base64", "aGVsbG8="))).unwrap();
            let payload = page
                .items
                .iter()
                .find_map(|item| item.image.as_ref())
                .unwrap_or_else(|| panic!("{name} image item"));
            assert_eq!(payload.aspect, aspect);
            // The default anchor is the paragraph default left/top.
            assert_eq!(payload.h_align, XfaHAlign::Left);
            assert_eq!(payload.v_align, XfaVAlign::Top);
            assert!(page.warnings.is_empty(), "{:?}", page.warnings);
        }
    }

    #[test]
    fn image_alignment_comes_from_the_image_or_the_container_para() {
        let template = image_template("fit", "base64", "aGVsbG8=").replace(
            r#"aspect="fit""#,
            r#"aspect="fit" hAlign="center" vAlign="middle""#,
        );
        let page = layout(&form(&template)).unwrap();
        let payload = page
            .items
            .iter()
            .find_map(|item| item.image.as_ref())
            .expect("image item");
        assert_eq!(payload.h_align, XfaHAlign::Center);
        assert_eq!(payload.v_align, XfaVAlign::Middle);

        // Without image attributes the containing field's <para> decides.
        let template = image_template("fit", "base64", "aGVsbG8=").replace(
            r#"<ui><imageEdit data="embed"/></ui>"#,
            r#"<ui><imageEdit data="embed"/></ui><para hAlign="right" vAlign="bottom"/>"#,
        );
        let page = layout(&form(&template)).unwrap();
        let payload = page
            .items
            .iter()
            .find_map(|item| item.image.as_ref())
            .expect("image item");
        assert_eq!(payload.h_align, XfaHAlign::Right);
        assert_eq!(payload.v_align, XfaVAlign::Bottom);
    }

    #[test]
    fn unknown_image_alignment_warns_and_uses_the_default() {
        let template = image_template("fit", "base64", "aGVsbG8=").replace(
            r#"aspect="fit""#,
            r#"aspect="fit" hAlign="diagonal" vAlign="upside""#,
        );
        let page = layout(&form(&template)).unwrap();
        let payload = page
            .items
            .iter()
            .find_map(|item| item.image.as_ref())
            .expect("image item");
        assert_eq!(payload.h_align, XfaHAlign::Left);
        assert_eq!(payload.v_align, XfaVAlign::Top);
        assert!(
            page.warnings
                .iter()
                .any(|warning| warning.contains("hAlign")),
            "{:?}",
            page.warnings
        );
        assert!(
            page.warnings
                .iter()
                .any(|warning| warning.contains("vAlign")),
            "{:?}",
            page.warnings
        );
    }

    #[test]
    fn image_href_is_kept_for_a_provider_without_fetching() {
        let template = image_template("fit", "base64", "").replace(
            "<image contentType=\"image/jpg\" aspect=\"fit\" transferEncoding=\"base64\">",
            "<image contentType=\"image/jpg\" aspect=\"fit\" href=\"patient.png\">",
        );
        let page = layout(&form(&template)).unwrap();
        let image = page
            .items
            .iter()
            .find_map(|item| item.image.as_ref())
            .expect("image item");
        assert_eq!(
            image.source,
            XfaImageSource::Href("patient.png".to_string())
        );
    }

    /// A minimal XFA document whose catalog carries /Names /XFAImages.
    /// `nested` puts the name array under a /Kids node so the tree walker
    /// visits more than one level.
    fn form_with_named_image(template: &str, name: &str, bytes: &[u8], nested: bool) -> XfaForm {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let image_id = document.add_object(Stream::new(dictionary! {}, bytes.to_vec()));
        let leaf_id = document.add_object(dictionary! {
            "Names" => vec![Object::string_literal(name), Object::Reference(image_id)],
        });
        let tree_id = if nested {
            document.add_object(dictionary! {
                "Kids" => vec![Object::Reference(leaf_id)],
            })
        } else {
            leaf_id
        };
        let names_id = document.add_object(dictionary! {
            "XFAImages" => Object::Reference(tree_id),
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Stream(Stream::new(dictionary! {}, template.as_bytes().to_vec())),
            ]),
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
            "Names" => Object::Reference(names_id),
        });
        document.trailer.set("Root", catalog_id);
        XfaForm::from_document(&document).unwrap().unwrap()
    }

    fn href_image_template(href: &str) -> String {
        page_template(&format!(
            r#"<field name="Logo" x="20mm" y="20mm" w="40mm" h="40mm">
                 <value><image contentType="image/png" href="{}"/></value>
               </field>"#,
            href
        ))
    }

    /// PNG signature; layout only sniffs the format, it does not decode.
    const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    fn image_source(page: &XfaLayoutPage) -> &XfaImageSource {
        &page
            .items
            .iter()
            .find_map(|item| item.image.as_ref())
            .expect("image item")
            .source
    }

    #[test]
    fn named_xfa_image_resolves_to_inline_bytes() {
        let template = href_image_template("logo");
        let bytes: &[u8] = &PNG_MAGIC;
        for nested in [false, true] {
            let page = layout(&form_with_named_image(&template, "logo", bytes, nested)).unwrap();
            match image_source(&page) {
                XfaImageSource::Inline(data) => assert_eq!(data.as_slice(), bytes),
                other => panic!("expected inline bytes, got {other:?}"),
            }
            let image = page
                .items
                .iter()
                .find_map(|item| item.image.as_ref())
                .expect("image");
            assert_eq!(image.format, XfaImageFormat::Png);
            assert!(page.warnings.is_empty(), "{:?}", page.warnings);
        }
    }

    #[test]
    fn missing_named_image_stays_an_href_for_a_provider() {
        let template = href_image_template("other");
        let page = layout(&form_with_named_image(&template, "logo", &PNG_MAGIC, false)).unwrap();
        assert_eq!(
            image_source(&page),
            &XfaImageSource::Href("other".to_string())
        );
    }

    #[test]
    fn http_href_skips_the_named_image_tree() {
        let template = href_image_template("http://example.invalid/logo.png");
        let page = layout(&form_with_named_image(
            &template,
            "http://example.invalid/logo.png",
            &PNG_MAGIC,
            false,
        ))
        .unwrap();
        assert!(matches!(
            image_source(&page),
            XfaImageSource::Href(href) if href.starts_with("http://")
        ));
    }

    fn form_with_image_packet(template: &str, form_xml: &str) -> XfaForm {
        let mut document = Document::new();
        let pages_id = document.new_object_id();
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
        let acroform_id = document.add_object(dictionary! {
            "Fields" => Vec::<Object>::new(),
            "XFA" => Object::Array(vec![
                Object::string_literal(b"template".to_vec()),
                Object::Stream(Stream::new(dictionary! {}, template.as_bytes().to_vec())),
                Object::string_literal(b"form".to_vec()),
                Object::Stream(Stream::new(dictionary! {}, form_xml.as_bytes().to_vec())),
            ]),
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
        XfaForm::from_document(&document).unwrap().unwrap()
    }

    fn image_form_packet(field: &str, encoding: &str, content: &str) -> String {
        format!(
            r#"<form xmlns="http://www.xfa.org/schema/xfa-form/2.6/">
      <form1>
        <{field}>
          <value><image contentType="image/jpg" transferEncoding="{encoding}">{content}</image></value>
        </{field}>
      </form1>
    </form>"#
        )
    }

    fn item_bytes(page: &XfaLayoutPage) -> Vec<u8> {
        match &page
            .items
            .iter()
            .find_map(|item| item.image.as_ref())
            .expect("image item")
            .source
        {
            XfaImageSource::Inline(data) => data.as_slice().to_vec(),
            other => panic!("expected inline bytes, got {other:?}"),
        }
    }

    #[test]
    fn form_image_overrides_the_template_placeholder() {
        let template = image_template("fit", "base64", "aGVsbG8="); // "hello"
        let form_xml = image_form_packet("ImageField1", "base64", "d29ybGQ="); // "world"
        let page = layout(&form_with_image_packet(&template, &form_xml)).unwrap();
        assert_eq!(item_bytes(&page), b"world");
        let payload = page
            .items
            .iter()
            .find_map(|item| item.image.as_ref())
            .unwrap();
        assert_eq!(payload.content_type, "image/jpg");
        assert_eq!(payload.aspect, XfaImageAspect::Fit);
        assert!(page.warnings.is_empty(), "{:?}", page.warnings);
    }

    #[test]
    fn form_image_name_mismatch_falls_back_to_the_template() {
        let template = image_template("fit", "base64", "aGVsbG8=");
        let form_xml = image_form_packet("AnotherField", "base64", "d29ybGQ=");
        let page = layout(&form_with_image_packet(&template, &form_xml)).unwrap();
        assert_eq!(item_bytes(&page), b"hello");
    }

    #[test]
    fn bad_form_image_warns_and_falls_back_to_the_template() {
        let template = image_template("fit", "base64", "aGVsbG8=");
        let form_xml = image_form_packet("ImageField1", "hex", "deadbeef");
        let page = layout(&form_with_image_packet(&template, &form_xml)).unwrap();
        assert_eq!(item_bytes(&page), b"hello");
        assert!(
            page.warnings
                .iter()
                .any(|warning| warning.contains("form image could not be decoded")),
            "{:?}",
            page.warnings
        );
    }

    fn layout_texts(page: &XfaLayoutPage) -> Vec<&str> {
        page.items
            .iter()
            .filter_map(|item| item.text.as_ref().map(|run| run.text.as_str()))
            .collect()
    }

    #[test]
    fn runtime_updates_cover_controls_draws_and_distinct_same_named_fields() {
        let template = page_template(
            r#"<field name="Check" x="20pt" y="20pt" w="40pt" h="18pt">
              <ui><checkButton><border><edge stroke="lowered"/></border></checkButton></ui>
              <value><integer>0</integer></value>
              <items><integer>1</integer><integer>0</integer></items>
            </field>
            <field name="List" x="20pt" y="50pt" w="80pt" h="45pt">
              <ui><choiceList open="always"><border><edge stroke="lowered"/></border></choiceList></ui>
              <value><text>a</text></value>
              <items><text>a</text><text>b</text></items>
            </field>
            <draw name="Label" x="20pt" y="105pt" w="120pt" h="16pt">
              <font typeface="Helvetica"/>
              <value><text>old label</text></value>
            </draw>
            <subform name="Left" x="20pt" y="130pt" w="120pt" h="20pt">
              <field name="A" x="0pt" y="0pt" w="80pt" h="16pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>left-old</text></value>
              </field>
            </subform>
            <subform name="Right" x="160pt" y="130pt" w="120pt" h="20pt">
              <field name="A" x="0pt" y="0pt" w="80pt" h="16pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>right-old</text></value>
              </field>
            </subform>"#,
        );
        let form = form(&template);
        let updated = form.with_field_values([
            ("form1.Check".to_string(), "1".to_string()),
            ("form1.List".to_string(), "b".to_string()),
            ("form1.Label".to_string(), "new label".to_string()),
            ("form1.Left.A".to_string(), "left-new".to_string()),
            ("form1.Right.A".to_string(), "right-new".to_string()),
        ]);
        let page = layout(&updated).unwrap();
        let texts = layout_texts(&page);
        assert!(texts.contains(&"new label"), "{texts:?}");
        assert!(texts.contains(&"left-new"), "{texts:?}");
        assert!(texts.contains(&"right-new"), "{texts:?}");
        assert!(texts.contains(&"b"), "{texts:?}");
        assert!(texts.contains(&"a"), "{texts:?}");
        assert!(page
            .items
            .iter()
            .any(|item| item.ui.as_deref() == Some("checkMark:cross")));
        assert!(page
            .items
            .iter()
            .any(|item| item.ui.as_deref() == Some("choiceRow")));

        let one = form.with_field_values([("form1.Left.A".to_string(), "only-left".to_string())]);
        let one_page = layout(&one).unwrap();
        let texts = layout_texts(&one_page);
        assert!(texts.contains(&"only-left"), "{texts:?}");
        assert!(texts.contains(&"right-old"), "{texts:?}");

        let ambiguous = form.with_field_values([("A".to_string(), "wrong".to_string())]);
        let ambiguous_page = layout(&ambiguous).unwrap();
        let texts = layout_texts(&ambiguous_page);
        assert!(texts.contains(&"left-old"), "{texts:?}");
        assert!(texts.contains(&"right-old"), "{texts:?}");
        assert!(!texts.contains(&"wrong"), "{texts:?}");
    }

    #[test]
    fn repeated_instance_runtime_updates_use_indexed_or_leaf_indexed_paths() {
        let template = page_template(
            r#"<subform name="Items" layout="tb" x="20pt" y="20pt" w="180pt">
              <occur initial="2" max="-1"/>
              <field name="V" x="0pt" y="0pt" w="100pt" h="16pt">
                <ui><textEdit/></ui><font typeface="Helvetica"/>
                <value><text>old</text></value>
              </field>
            </subform>"#,
        );
        let form = form(&template);
        let updated = form.with_field_values([
            ("form1.Items[0].V".to_string(), "first".to_string()),
            ("form1.Items[1].V".to_string(), "second".to_string()),
        ]);
        let updated_page = layout(&updated).unwrap();
        let texts = layout_texts(&updated_page);
        assert!(texts.contains(&"first"), "{texts:?}");
        assert!(texts.contains(&"second"), "{texts:?}");
        assert!(!texts.contains(&"old"), "{texts:?}");

        let one =
            form.with_field_values([("form1.Items.V[1]".to_string(), "only-second".to_string())]);
        let one_page = layout(&one).unwrap();
        let texts = layout_texts(&one_page);
        assert!(texts.contains(&"old"), "{texts:?}");
        assert!(texts.contains(&"only-second"), "{texts:?}");
        assert!(!texts.contains(&"first"), "{texts:?}");
    }
}
