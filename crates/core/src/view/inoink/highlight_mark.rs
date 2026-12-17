//! How a highlight is drawn over the page: shading (a tint on colour screens), an underline or a
//! dotted underline. Grayscale screens draw every colour as gray. Underlines skip the ink of
//! descenders, as the page's own underlines do.

use crate::document::html::layout::skip_ink_segments;
use crate::font::INK_THRESHOLD;
use crate::framebuffer::{Framebuffer, Pixmap};
use crate::geom::{Point, Rectangle};
use inoink::highlight::{HighlightColor, HighlightStyle};

/// Gray shading of a plain highlight on grayscale screens.
pub const HIGHLIGHT_DRIFT: u8 = 0x22;
/// Gray shading of a highlight with a note: darker.
pub const ANNOTATION_DRIFT: u8 = 0x44;

/// The look of one highlight.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Mark {
    pub style: HighlightStyle,
    pub color: HighlightColor,
    /// It has a note (shading is darker).
    pub noted: bool,
}

/// How new highlights look: the last style and colour chosen. Without a chosen colour, yellow on
/// colour screens and gray on others.
pub fn defaults(settings: &crate::settings::InoInkSettings, colour: bool) -> (HighlightStyle, HighlightColor) {
    let fallback = if colour { HighlightColor::Yellow } else { HighlightColor::Gray };
    (settings.highlight_style, settings.highlight_color.unwrap_or(fallback))
}

/// The thickness of an underline under words `height` pixels tall.
pub fn line_thickness(height: i32) -> i32 {
    (height / 12).max(3)
}

/// The columns of `[x0, x1)` with ink between `y0` and `y1` (screen coordinates), read from
/// `page`, the page as rendered before any marks, at `offset` from the screen.
fn ink_spans(page: &Pixmap, offset: Point, x0: i32, x1: i32, y0: i32, y1: i32) -> Vec<(i32, i32)> {
    let (w, h) = (page.width as i32, page.height as i32);
    let (ya, yb) = ((y0 + offset.y).max(0), (y1 + offset.y).min(h));
    let inked = |x: i32| {
        let px = x + offset.x;
        px >= 0 && px < w && (ya..yb).any(|py| 255 - page.get_pixel(px as u32, py as u32).gray() >= INK_THRESHOLD)
    };
    let mut spans = Vec::new();
    let mut start: Option<i32> = None;
    for x in x0..x1 {
        match (inked(x), start) {
            (true, None) => start = Some(x),
            (false, Some(a)) => {
                spans.push((a, x));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(a) = start {
        spans.push((a, x1));
    }
    spans
}

/// Draws `mark` over `rects` (the words and the spaces between them, in screen coordinates),
/// clipped to `clip`. `colour` says whether the screen shows colour. `page` is the page as
/// rendered, `offset` from the screen, where underlines look for the ink they skip.
pub fn draw(fb: &mut dyn Framebuffer, rects: &[Rectangle], clip: &Rectangle, mark: Mark, colour: bool, page: &Pixmap, offset: Point) {
    match mark.style {
        HighlightStyle::Shaded => {
            for r in rects.iter().filter_map(|r| r.intersection(clip)) {
                if colour && mark.color != HighlightColor::Gray {
                    fb.tint_region(&r, mark.color.tint());
                    if mark.noted {
                        fb.shift_region(&r, HIGHLIGHT_DRIFT);
                    }
                } else {
                    fb.shift_region(&r, if mark.noted { ANNOTATION_DRIFT } else { HIGHLIGHT_DRIFT });
                }
            }
        }
        HighlightStyle::Underline | HighlightStyle::Dotted => {
            // One thickness for the whole passage, from its tallest word.
            let height = rects.iter().map(|r| r.height() as i32).max().unwrap_or(0);
            let t = line_thickness(height);
            let ink = if colour { mark.color.ink() } else { [0, 0, 0] };
            let color = crate::color::Color::Rgb(ink[0], ink[1], ink[2]);
            for r in rects {
                let line = rect![r.min.x, r.max.y - t, r.max.x, r.max.y];
                // The whole line is measured, whatever part is redrawn, so a partial redraw
                // breaks it in the same places.
                let ink = ink_spans(page, offset, line.min.x, line.max.x, line.min.y - t, line.max.y + t);
                for (a, b) in skip_ink_segments(line.min.x, line.max.x, &ink, t, 2 * t) {
                    if mark.style == HighlightStyle::Underline {
                        if let Some(l) = rect![a, line.min.y, b, line.max.y].intersection(clip) {
                            fb.draw_rectangle(&l, color);
                        }
                    } else {
                        // Dots aligned to the page, so neighbouring words share one pattern; a
                        // dot that would touch a gap is left out.
                        let period = 3 * t;
                        let mut x = line.min.x - line.min.x.rem_euclid(period);
                        while x < b {
                            if x >= a && x + t <= b {
                                if let Some(d) = rect![x, line.min.y, x + t, line.max.y].intersection(clip) {
                                    fb.draw_rectangle(&d, color);
                                }
                            }
                            x += period;
                        }
                    }
                }
            }
        }
    }
}
