use std::env;

use torcular_syntax::PdfFile;
use torcular_xfa::layout::{
    self, XfaEdgeStyle, XfaItemKind, XfaLayoutPage, XfaTextAlign, XfaVerticalAlign,
};

fn main() {
    let args: Vec<String> = env::args().collect();
    let path = args.get(1).expect("usage: xfa_layout <file.pdf> [page]");
    let page: u32 = args
        .get(2)
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    let bytes = std::fs::read(path).expect("read pdf");
    let document = PdfFile::from_bytes(bytes)
        .document_with_password(None)
        .expect("parse pdf");
    let form = torcular_xfa::XfaForm::from_document(&document)
        .expect("xfa read")
        .expect("no /XFA entry");
    let layout = layout::layout_page(&form, page, 1, &layout::ApproxMeasure).expect("layout");
    println!("{}", to_json(&layout));
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

fn kind_name(kind: XfaItemKind) -> &'static str {
    match kind {
        XfaItemKind::Border => "border",
        XfaItemKind::Text => "text",
        XfaItemKind::Barcode => "barcode",
        XfaItemKind::Image => "image",
    }
}

fn edge_name(edge: XfaEdgeStyle) -> &'static str {
    match edge {
        XfaEdgeStyle::Solid => "solid",
        XfaEdgeStyle::Lowered => "lowered",
        XfaEdgeStyle::Raised => "raised",
        XfaEdgeStyle::Etched => "etched",
        XfaEdgeStyle::Engraved => "engraved",
    }
}

fn align_name(align: XfaTextAlign) -> &'static str {
    match align {
        XfaTextAlign::Left => "left",
        XfaTextAlign::Center => "center",
        XfaTextAlign::Right => "right",
    }
}

fn valign_name(valign: XfaVerticalAlign) -> &'static str {
    match valign {
        XfaVerticalAlign::Top => "top",
        XfaVerticalAlign::Middle => "middle",
        XfaVerticalAlign::Bottom => "bottom",
    }
}

fn to_json(page: &XfaLayoutPage) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!(
        "  \"page\": {}, \"page_count\": {}, \"page_area\": \"{}\",\n",
        page.page_number,
        page.page_count,
        escape(&page.page_area)
    ));
    out.push_str(&format!(
        "  \"width\": {}, \"height\": {},\n",
        page.width, page.height
    ));
    out.push_str("  \"items\": [\n");
    for (index, item) in page.items.iter().enumerate() {
        out.push_str("    {");
        out.push_str(&format!("\"kind\": \"{}\"", kind_name(item.kind)));
        out.push_str(&format!(", \"name\": \"{}\"", escape(&item.name)));
        out.push_str(&format!(
            ", \"rect\": [{:.3}, {:.3}, {:.3}, {:.3}]",
            item.rect.left, item.rect.bottom, item.rect.right, item.rect.top
        ));
        if let Some(fill) = item.fill {
            out.push_str(&format!(
                ", \"fill\": [{}, {}, {}, {}]",
                fill[0], fill[1], fill[2], fill[3]
            ));
        }
        if let Some(edge) = item.edge {
            out.push_str(&format!(
                ", \"edge\": \"{}\", \"thickness\": {}",
                edge_name(edge),
                item.edge_thickness
            ));
        }
        if let Some(ui) = &item.ui {
            out.push_str(&format!(", \"ui\": \"{}\"", escape(ui)));
        }
        if let Some(text) = &item.text {
            out.push_str(&format!(
                ", \"text\": {{\"role\": \"{}\", \"value\": \"{}\", \"origin_x\": {:.3}, \"baseline\": {:.3}, \"font\": \"{}\", \"size\": {}, \"bold\": {}, \"italic\": {}, \"align\": \"{}\", \"valign\": \"{}\", \"line_height\": {:.3}}}",
                text.role,
                escape(&text.text),
                text.origin_x,
                text.baseline,
                escape(&text.font.family),
                text.font.size,
                text.font.bold,
                text.font.italic,
                align_name(text.align),
                valign_name(text.valign),
                text.line_height
            ));
        }
        out.push('}');
        if index + 1 != page.items.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("  ],\n");
    out.push_str("  \"warnings\": [");
    for (index, warning) in page.warnings.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push('"');
        out.push_str(&escape(warning));
        out.push('"');
    }
    out.push_str("]\n}\n");
    out
}
