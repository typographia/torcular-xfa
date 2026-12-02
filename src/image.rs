//! Shared placement geometry for XFA template images.
//!
//! Both the painter (`torcular-content`) and the multi-page writer
//! (`torcular-write`) resolve an image's `aspect`, intrinsic size and
//! `hAlign`/`vAlign` through [`image_placement`].  Keeping the arithmetic in
//! one place is what makes a painted page and a written page put the pixels
//! in the same rectangle.

use crate::layout::{XfaBox, XfaHAlign, XfaImageAspect, XfaVAlign};

/// Where an image lands inside its frame.
///
/// `x`/`y`/`width`/`height` are the draw rectangle for the image matrix:
/// the image's unit square maps to `[width, 0, 0, height, x, y]`.  The
/// rectangle can extend past the frame (`aspect="width"` on a wide frame
/// scales by width only), so [`Self::clip`] carries its intersection with
/// the frame — the part a frame clip can actually show.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct XfaImagePlacement {
    /// Left edge of the scaled image.
    pub x: f64,
    /// Bottom edge of the scaled image (PDF user space, y up).
    pub y: f64,
    /// Scaled image width.
    pub width: f64,
    /// Scaled image height.
    pub height: f64,
    /// Intersection of the draw rectangle with the frame.
    pub clip: XfaBox,
}

impl XfaImagePlacement {
    /// Right edge of the scaled image.
    pub fn right(self) -> f64 {
        self.x + self.width
    }

    /// Top edge of the scaled image.
    pub fn top(self) -> f64 {
        self.y + self.height
    }
}

/// Fits an intrinsic image (`image_w` × `image_h` pixels) into `frame` and
/// anchors the result with `h_align`/`v_align`.
///
/// Scaling follows the XFA `aspect` modes:
/// - `Fit`: the largest uniform scale that fits both axes;
/// - `Height`: fill the frame height, scale width uniformly;
/// - `Width`: fill the frame width, scale height uniformly;
/// - `None`: draw at the intrinsic pixel size, 1 px = 1 pt;
/// - `Actual`: the intrinsic physical size at `dpi` (1 px = 72 / dpi pt).
///
/// `dpi` is only consulted for [`XfaImageAspect::Actual`]; callers pass the
/// JPEG JFIF density when the stream declares one and 96 otherwise.
/// Returns `None` for a degenerate frame, a non-positive or non-finite
/// intrinsic size, or a non-finite result.
pub fn image_placement(
    frame: XfaBox,
    image_w: f64,
    image_h: f64,
    aspect: XfaImageAspect,
    dpi: f64,
    h_align: XfaHAlign,
    v_align: XfaVAlign,
) -> Option<XfaImagePlacement> {
    if !(frame.width() > 0.0 && frame.height() > 0.0)
        || !frame.width().is_finite()
        || !frame.height().is_finite()
        || !(image_w > 0.0 && image_h > 0.0)
        || !image_w.is_finite()
        || !image_h.is_finite()
    {
        return None;
    }
    let (width, height) = match aspect {
        XfaImageAspect::Fit => {
            let scale = (frame.width() / image_w).min(frame.height() / image_h);
            (image_w * scale, image_h * scale)
        }
        XfaImageAspect::Height => {
            let height = frame.height();
            (image_w / image_h * height, height)
        }
        XfaImageAspect::Width => {
            let width = frame.width();
            (width, image_h / image_w * width)
        }
        XfaImageAspect::None => (image_w, image_h),
        XfaImageAspect::Actual => {
            let dpi = if dpi.is_finite() && dpi > 0.0 {
                dpi
            } else {
                96.0
            };
            let scale = 72.0 / dpi;
            (image_w * scale, image_h * scale)
        }
    };
    if !(width > 0.0 && height > 0.0) || !width.is_finite() || !height.is_finite() {
        return None;
    }
    let x = match h_align {
        XfaHAlign::Left => frame.left,
        XfaHAlign::Center => frame.left + (frame.width() - width) / 2.0,
        XfaHAlign::Right => frame.right - width,
    };
    let y = match v_align {
        XfaVAlign::Top => frame.top - height,
        XfaVAlign::Middle => frame.bottom + (frame.height() - height) / 2.0,
        XfaVAlign::Bottom => frame.bottom,
    };
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let clip = XfaBox {
        left: x.max(frame.left),
        bottom: y.max(frame.bottom),
        right: (x + width).min(frame.right),
        top: (y + height).min(frame.top),
    };
    if !(clip.right > clip.left && clip.top > clip.bottom) {
        return None;
    }
    Some(XfaImagePlacement {
        x,
        y,
        width,
        height,
        clip,
    })
}

/// The JFIF pixel density of a JPEG stream in dots per inch, when it declares
/// one.  Reads the first APP0 segment: units 1 is dpi, units 2 is dots/cm
/// (converted with 2.54), and units 0 only gives an aspect ratio.  A stream
/// without a JFIF APP0 returns `None`, leaving the caller's 96 dpi default.
pub fn jpeg_dpi(data: &[u8]) -> Option<f64> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = data[i + 1];
        // Standalone markers carry no length.
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            i += 2;
            continue;
        }
        // Start of scan / end of image: no APP0 before this point.
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let length = usize::from(u16::from_be_bytes([data[i + 2], data[i + 3]]));
        if length < 2 || i + 2 + length > data.len() {
            return None;
        }
        // APP0 payload: "JFIF\0", version(2), units(1), Xdensity(2),
        // Ydensity(2), thumbnail size(2).
        if marker == 0xE0 && length >= 16 && &data[i + 4..i + 9] == b"JFIF\0" {
            let units = data[i + 11];
            let density = u16::from_be_bytes([data[i + 12], data[i + 13]]);
            if density == 0 {
                return None;
            }
            return match units {
                1 => Some(f64::from(density)),
                2 => Some(f64::from(density) * 2.54),
                _ => None,
            };
        }
        i += 2 + length;
    }
    None
}

/// The pHYs pixel density of a PNG stream in dots per inch, when it declares
/// one.  pHYs stores pixels per metre; unit 0 means the values are only an
/// aspect ratio, so it returns `None` and the caller keeps its 96 dpi
/// default.  Only chunks before the first IDAT are considered.
pub fn png_dpi(data: &[u8]) -> Option<f64> {
    const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 8 || &data[..8] != SIGNATURE {
        return None;
    }
    let mut i = 8;
    while i + 12 <= data.len() {
        let length = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        let chunk = &data[i + 4..i + 8];
        if chunk == b"IDAT" || chunk == b"IEND" {
            return None;
        }
        if i + 12 + length > data.len() {
            return None;
        }
        if chunk == b"pHYs" && length == 9 {
            let x = u32::from_be_bytes([
                data[i + 8],
                data[i + 9],
                data[i + 10],
                data[i + 11],
            ]);
            let unit = data[i + 16];
            if x == 0 || unit != 1 {
                return None;
            }
            // Pixels per metre -> pixels per inch.
            return Some(f64::from(x) * 0.0254);
        }
        i += 12 + length;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The xfa_image_edit field: 425×80 pt at (18, 18) in PDF user space.
    fn frame() -> XfaBox {
        XfaBox {
            left: 18.0,
            bottom: 18.0,
            right: 443.0,
            top: 98.0,
        }
    }

    fn left_top(aspect: XfaImageAspect, dpi: f64) -> XfaImagePlacement {
        image_placement(
            frame(),
            120.0,
            120.0,
            aspect,
            dpi,
            XfaHAlign::Left,
            XfaVAlign::Top,
        )
        .expect("placement")
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn fit_scales_both_axes_uniformly() {
        // min(425/120, 80/120) = 2/3 -> 80x80 at the frame's top-left.
        let place = left_top(XfaImageAspect::Fit, 96.0);
        assert!(close(place.width, 80.0) && close(place.height, 80.0));
        assert!(close(place.x, 18.0) && close(place.y, 18.0));
        assert_eq!(
            place.clip,
            XfaBox {
                left: 18.0,
                bottom: 18.0,
                right: 98.0,
                top: 98.0
            }
        );
    }

    #[test]
    fn height_fills_the_frame_height() {
        let place = left_top(XfaImageAspect::Height, 96.0);
        assert!(close(place.width, 80.0) && close(place.height, 80.0));
        assert!(close(place.x, 18.0) && close(place.y, 18.0));
    }

    #[test]
    fn width_fills_the_frame_width_and_is_clipped_in_height() {
        let place = left_top(XfaImageAspect::Width, 96.0);
        assert!(close(place.width, 425.0) && close(place.height, 425.0));
        assert!(close(place.x, 18.0) && close(place.y, 98.0 - 425.0));
        // The draw rect is 425 tall, but only the top 80 pt are visible.
        assert_eq!(
            place.clip,
            XfaBox {
                left: 18.0,
                bottom: 18.0,
                right: 443.0,
                top: 98.0
            }
        );
        assert!(close(place.clip.height(), 80.0));
    }

    #[test]
    fn none_draws_pixels_as_points() {
        let place = left_top(XfaImageAspect::None, 96.0);
        assert!(close(place.width, 120.0) && close(place.height, 120.0));
        assert!(close(place.x, 18.0) && close(place.y, 98.0 - 120.0));
        assert!(
            close(place.clip.height(), 80.0),
            "clipped to the 80pt frame"
        );
    }

    #[test]
    fn actual_uses_the_declared_dpi() {
        let place = left_top(XfaImageAspect::Actual, 96.0);
        assert!(close(place.width, 90.0) && close(place.height, 90.0));
        assert!(close(place.x, 18.0) && close(place.y, 8.0));
        assert!(close(place.clip.bottom, 18.0) && close(place.clip.height(), 80.0));
        // 72 dpi is the identity scale.
        let identity = left_top(XfaImageAspect::Actual, 72.0);
        assert!(close(identity.width, 120.0) && close(identity.height, 120.0));
        // A missing or bogus density falls back to 96 dpi.
        let fallback = left_top(XfaImageAspect::Actual, 0.0);
        assert!(close(fallback.width, 90.0) && close(fallback.height, 90.0));
    }

    #[test]
    fn alignment_offsets_inside_the_frame() {
        let horizontal = |align| {
            image_placement(
                frame(),
                120.0,
                120.0,
                XfaImageAspect::Fit,
                96.0,
                align,
                XfaVAlign::Top,
            )
            .expect("placement")
            .x
        };
        assert!(close(horizontal(XfaHAlign::Left), 18.0));
        assert!(close(
            horizontal(XfaHAlign::Center),
            18.0 + (425.0 - 80.0) / 2.0
        ));
        assert!(close(horizontal(XfaHAlign::Right), 443.0 - 80.0));

        let vertical = |align| {
            image_placement(
                frame(),
                120.0,
                120.0,
                XfaImageAspect::None,
                96.0,
                XfaHAlign::Left,
                align,
            )
            .expect("placement")
            .y
        };
        // A 120pt image in an 80pt frame: top edge on the frame top, centred
        // gap -20, or bottom edge on the frame bottom.
        assert!(close(vertical(XfaVAlign::Top), 98.0 - 120.0));
        assert!(close(
            vertical(XfaVAlign::Middle),
            18.0 + (80.0 - 120.0) / 2.0
        ));
        assert!(close(vertical(XfaVAlign::Bottom), 18.0));
    }

    #[test]
    fn degenerate_inputs_return_none() {
        let frame = frame();
        assert!(image_placement(
            frame,
            0.0,
            10.0,
            XfaImageAspect::Fit,
            96.0,
            XfaHAlign::Left,
            XfaVAlign::Top
        )
        .is_none());
        assert!(image_placement(
            frame,
            f64::NAN,
            10.0,
            XfaImageAspect::Fit,
            96.0,
            XfaHAlign::Left,
            XfaVAlign::Top
        )
        .is_none());
        let empty = XfaBox {
            left: 0.0,
            bottom: 0.0,
            right: 0.0,
            top: 10.0,
        };
        assert!(image_placement(
            empty,
            10.0,
            10.0,
            XfaImageAspect::Fit,
            96.0,
            XfaHAlign::Left,
            XfaVAlign::Top
        )
        .is_none());
    }

    #[test]
    fn jfif_density_is_read_in_dpi_and_dpcm() {
        let jpeg = |units: u8, density: u16| {
            let mut data = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
            data.extend_from_slice(b"JFIF\0");
            data.extend_from_slice(&[1, 2, units]);
            data.extend_from_slice(&density.to_be_bytes());
            data.extend_from_slice(&density.to_be_bytes());
            data.extend_from_slice(&[0, 0, 0xFF, 0xD9]);
            data
        };
        assert_eq!(jpeg_dpi(&jpeg(1, 300)), Some(300.0));
        assert_eq!(jpeg_dpi(&jpeg(2, 100)), Some(254.0));
        assert_eq!(jpeg_dpi(&jpeg(0, 1)), None, "units 0 is aspect ratio only");
        assert_eq!(jpeg_dpi(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
    }

    #[test]
    fn png_phys_density_is_read_in_pixels_per_metre() {
        // Signature + a pHYs chunk (9 bytes: x, y, unit) + IEND.
        let png = |x: u32, y: u32, unit: u8| {
            let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
            data.extend_from_slice(&9u32.to_be_bytes());
            data.extend_from_slice(b"pHYs");
            data.extend_from_slice(&x.to_be_bytes());
            data.extend_from_slice(&y.to_be_bytes());
            data.push(unit);
            data.extend_from_slice(&[0, 0, 0, 0]); // CRC
            data.extend_from_slice(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0, 0, 0, 0]);
            data
        };
        let dpi = png_dpi(&png(11811, 11811, 1)).expect("pHYs density");
        assert!((dpi - 300.0).abs() < 0.01, "dpi {dpi}");
        assert_eq!(png_dpi(&png(1, 1, 0)), None, "unit 0 is aspect ratio only");
        assert_eq!(png_dpi(&png(0, 0, 1)), None, "zero density is unusable");
        assert_eq!(png_dpi(b"\x89PNG\r\n\x1a\n"), None);
    }
}
