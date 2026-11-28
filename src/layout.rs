//! XFA template layout (spike).
//!
//! This module turns the template packet into page-space boxes and text
//! anchors.  It covers the subset the checked-in XFA corpus actually uses:
//! absolute-positioned fields and draws, captions with a reserve, margins,
//! borders/fills, and the page-area selection needed to pick one page.
//!
//! It does **not** run FormCalc/JavaScript, flow subforms that lack
//! coordinates, format locale values, generate barcodes, or lay out tables.
//! Those are reported as warnings instead of being silently dropped.
//!
//! Coordinates inside the template are top-left, y down.  XfaLayoutPage
//! exposes PDF user space (bottom-left, y up, points), so a painter can push
//! the boxes straight into a display list.

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use quick_xml::XmlVersion;

use crate::{XfaError, XfaForm};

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
/// Baseline offset inside the line box.  pdfium uses the resolved font's
/// ascent (CFDE_TextOut); without font metrics this is a placeholder that
/// must be replaced by the painter's font.
pub const ASCENT_FACTOR: f64 = 0.8;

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

/// Lays out page 1 of a single-page form.
pub fn layout(form: &XfaForm) -> Result<XfaLayoutPage, XfaError> {
    layout_page(form, 1, 1, &ApproxMeasure)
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
    let template = form
        .packet("template")
        .ok_or_else(|| XfaError::Malformed("no template packet".to_string()))?;
    let root = parse_xml(template)?;
    let locale_set = form.packet("localeSet").map(parse_xml).transpose()?;
    let mut builder = Builder {
        page_height: 792.0,
        page_width: 612.0,
        items: Vec::new(),
        warnings: Vec::new(),
        page_area: String::new(),
        measure,
        locale_set,
        default_locale: String::new(),
        datasets: if bind_datasets {
            form.dataset_values()
        } else {
            Vec::new()
        },
    };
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

// ---------------------------------------------------------------------------
// XML tree

#[derive(Clone, Debug)]
struct El {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<El>,
}

impl El {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn child(&self, name: &str) -> Option<&El> {
        self.children.iter().find(|child| child.name == name)
    }

    fn kids<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a El> + 'a {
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

    fn all_text(&self) -> String {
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

fn parse_xml(xml: &str) -> Result<El, XfaError> {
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
            }),
            Ok(Event::Empty(event)) => {
                let el = El {
                    name: local_name(event.local_name().into_inner()),
                    attrs: element_attrs(&event),
                    text: String::new(),
                    children: Vec::new(),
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

struct TextMeta<'a> {
    role: &'static str,
    align: &'a str,
    valign: &'a str,
}

struct Builder<'a> {
    page_width: f64,
    page_height: f64,
    items: Vec<XfaItem>,
    warnings: Vec<String>,
    page_area: String,
    measure: &'a dyn TextMeasure,
    /// Parsed localeSet packet, used for the display picture of date/time
    /// values (CXFA_Node::GetPictureContent, cxfa_node.cpp:5041).
    locale_set: Option<El>,
    /// Inherited locale for nodes without a locale attribute.
    default_locale: String,
    /// Static `datasets` leaf values.  A field bound to one of these shows
    /// the data value instead of the template `<value>` (XFA data binding).
    datasets: Vec<crate::XfaFieldValue>,
}

impl<'a> Builder<'a> {
    fn run(&mut self, template: &El, page_number: u32, page_count: u32) -> Result<(), XfaError> {
        let page_set = template
            .find("pageSet", 4)
            .ok_or_else(|| XfaError::Malformed("template has no pageSet".to_string()))?;
        let areas: Vec<&El> = page_set.kids("pageArea").collect();
        if areas.is_empty() {
            return Err(XfaError::Malformed("pageSet has no pageArea".to_string()));
        }
        let area = select_page_area(&areas, page_number, page_count)
            .ok_or_else(|| XfaError::Malformed("no pageArea for page 1".to_string()))?;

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

        let body_area = Tr {
            x: cx,
            y: cy,
            w: cw,
            h: ch,
        };
        if body.find("script", 12).is_some() || template.find("script", 12).is_some() {
            self.warn("template contains scripts; FormCalc/JavaScript is not executed".to_string());
        }
        if count_layout(template, "table") > 0 {
            self.warn("table layout is not implemented; positions are approximate".to_string());
        }
        if areas.len() > 1 {
            self.warn(format!(
                "{} page areas; page {} selected by pagePosition only",
                areas.len(),
                page_number
            ));
        }
        self.walk_container(body, body_area);
        Ok(())
    }

    fn warn(&mut self, message: String) {
        if !self.warnings.contains(&message) {
            self.warnings.push(message);
        }
    }

    fn walk_container(&mut self, container: &El, area: Tr) {
        let mut cursor_y = area.y;
        for child in &container.children {
            match child.name.as_str() {
                "field" | "draw" | "subform" | "exclGroup" => {}
                _ => continue,
            }
            let explicit_x = measure_attr(child, "x");
            let explicit_y = measure_attr(child, "y");
            let x = explicit_x.map(|v| area.x + v).unwrap_or(area.x);
            let y = explicit_y.map(|v| area.y + v).unwrap_or(cursor_y);
            let w = measure_attr(child, "w").unwrap_or(area.w);
            let h = measure_attr(child, "h").unwrap_or(0.0);
            let pos = Tr { x, y, w, h };
            if child.name == "subform" || child.name == "exclGroup" {
                let inner = if h > 0.0 {
                    pos
                } else {
                    Tr {
                        h: (area.h - (y - area.y)).max(0.0),
                        ..pos
                    }
                };
                self.walk_container(child, inner);
                if explicit_y.is_none() {
                    cursor_y = y + h.max(0.0);
                }
            } else {
                self.layout_leaf(child, pos);
                if explicit_y.is_none() {
                    cursor_y = y + h;
                }
            }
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
        let is_widget = ui.as_deref().is_some_and(|kind| {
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
                let run = self.text_run(
                    TextMeta {
                        role: "caption",
                        align,
                        valign,
                    },
                    &text,
                    content_box,
                    &font,
                    para,
                );
                self.items.push(XfaItem {
                    kind: XfaItemKind::Text,
                    name: name.clone(),
                    rect: run.rect,
                    fill: None,
                    edge: None,
                    edge_thickness: 0.0,
                    ui: ui.clone(),
                    bind: None,
                    text: Some(run),
                });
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
                let run = self.text_run(
                    TextMeta {
                        role: "caption",
                        align,
                        valign,
                    },
                    &text,
                    boxed,
                    &font,
                    para,
                );
                self.items.push(XfaItem {
                    kind: XfaItemKind::Text,
                    name: name.clone(),
                    rect: run.rect,
                    fill: None,
                    edge: None,
                    edge_thickness: 0.0,
                    ui: ui.clone(),
                    bind: None,
                    text: Some(run),
                });
            }
        }

        if node.name == "draw" {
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
                    let run = self.text_run(
                        TextMeta {
                            role: "draw",
                            align,
                            valign,
                        },
                        &value,
                        margin_box,
                        &font,
                        para,
                    );
                    self.items.push(XfaItem {
                        kind: XfaItemKind::Text,
                        name: name.clone(),
                        rect: run.rect,
                        fill: None,
                        edge: None,
                        edge_thickness: 0.0,
                        ui: ui.clone(),
                        bind: None,
                        text: Some(run),
                    });
                }
            }
            return;
        }

        if ui.as_deref() == Some("barcode") {
            self.warn("barcode generation is not implemented; marker emitted".to_string());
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
                text: None,
            };
            self.items.push(item);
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
                        let run = self.text_run(
                            TextMeta {
                                role: "value",
                                align,
                                valign,
                            },
                            &value,
                            text_box,
                            &font,
                            para,
                        );
                        self.items.push(XfaItem {
                            kind: XfaItemKind::Text,
                            name: name.clone(),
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
                        });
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
            if check_ui && check_state(node) {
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
                let run = self.text_run(
                    TextMeta {
                        role: "draw",
                        align,
                        valign,
                    },
                    &value,
                    margin_box,
                    &font,
                    para,
                );
                self.items.push(XfaItem {
                    kind: XfaItemKind::Text,
                    name: name.clone(),
                    rect: run.rect,
                    fill: None,
                    edge: None,
                    edge_thickness: 0.0,
                    ui: ui.clone(),
                    bind: None,
                    text: Some(run),
                });
            }
        }
    }

    fn text_run(
        &mut self,
        meta: TextMeta<'_>,
        text: &str,
        rect: Tr,
        font: &XfaFont,
        para: Option<&El>,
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
        let width = self.measure.width(text, font).min(available);
        let align = match align {
            "center" => XfaTextAlign::Center,
            "right" => XfaTextAlign::Right,
            "justify" => XfaTextAlign::Left,
            _ => XfaTextAlign::Left,
        };
        let origin_x = rect.x
            + margin_left
            + indent
            + match align {
                XfaTextAlign::Left => 0.0,
                XfaTextAlign::Center => (available - width) / 2.0,
                XfaTextAlign::Right => available - width,
            };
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
        }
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
            "time" => parse_time_value(raw)
                .and_then(|(h, mi, s)| format_time_pattern(&pattern, h, mi, s)),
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
                            Some(flag) => {
                                flag != "0" && !flag.eq_ignore_ascii_case("false")
                            }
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
        let selected = raw_value(node)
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
fn check_state(node: &El) -> bool {
    let Some(raw) = raw_value(node) else {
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
        "January", "February", "March", "April", "May", "June", "July", "August", "September",
        "October", "November", "December",
    ];
    const EN_ABBR: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const FR_FULL: [&str; 12] = [
        "janvier", "février", "mars", "avril", "mai", "juin", "juillet", "août", "septembre",
        "octobre", "novembre", "décembre",
    ];
    const FR_ABBR: [&str; 12] = [
        "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.",
        "nov.", "déc.",
    ];
    const NL_FULL: [&str; 12] = [
        "januari", "februari", "maart", "april", "mei", "juni", "juli", "augustus", "september",
        "oktober", "november", "december",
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

fn node_font(node: &El) -> XfaFont {
    font_from(node.child("font"))
}

fn caption_font(caption: Option<&El>, node: &El) -> XfaFont {
    let from_caption = caption
        .and_then(|c| c.child("font"))
        .map(|f| font_from(Some(f)));
    let mut font = from_caption.unwrap_or_else(|| node_font(node));
    if let Some(caption) = caption {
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
    let Some(font) = font else {
        return XfaFont::default();
    };
    let family = font
        .attr("typeface")
        .map(str::to_string)
        .unwrap_or_default();
    let size = measure_attr(font, "size").unwrap_or(DEFAULT_FONT_SIZE);
    let bold = matches!(
        font.attr("weight"),
        Some("bold") | Some("700") | Some("800") | Some("900")
    );
    let italic = matches!(font.attr("posture"), Some("italic") | Some("oblique"));
    let color = font
        .child("fill")
        .and_then(|fill| fill.child("color"))
        .and_then(|color| color.attr("value"))
        .and_then(parse_color)
        .unwrap_or([0, 0, 0, 0xFF]);
    XfaFont {
        family,
        size,
        bold,
        italic,
        color,
    }
}

fn resolve_value(node: &El) -> Option<String> {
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

fn count_layout(el: &El, layout: &str) -> usize {
    let here = usize::from(el.attr("layout") == Some(layout));
    here + el
        .children
        .iter()
        .map(|child| count_layout(child, layout))
        .sum::<usize>()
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

fn select_page_area<'a>(areas: &'a [&El], page: u32, count: u32) -> Option<&'a El> {
    let matches = |area: &El| -> Option<u8> {
        match area.attr("pagePosition") {
            Some("first") if page == 1 => Some(0),
            Some("only") if count == 1 => Some(1),
            Some("rest") if page > 1 => Some(2),
            Some("last") if page == count => Some(3),
            None => Some(4),
            Some("any") => Some(4),
            _ => None,
        }
    };
    areas
        .iter()
        .filter_map(|area| matches(area).map(|rank| (rank, *area)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, area)| area)
}

fn unescape(text: &str) -> String {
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
        let formatting_only = text.trim().is_empty() && (text.contains('\n') || text.contains('\t'));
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
        assert_eq!(value.text, "abcdefg", "the default layout keeps the template value");

        let page = layout_page_with_datasets(&form, 1, 1, &ApproxMeasure, true).unwrap();
        let value = page.items[2].text.as_ref().unwrap();
        assert_eq!(value.text, "Berlin");
    }
}
