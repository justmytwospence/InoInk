//! The chip row at the bottom of Read later and the Archive, above the footer, as on Inoreader: status chips (All,
//! In progress, Finished; in the Archive All, Finished, Unfinished) and, in Read later, kind
//! chips (Articles, Videos, Podcasts), each with its count. The active chip is filled; tapping
//! it again turns it off.

use crate::color::{BLACK, GRAY08, GRAY10, WHITE};
use crate::context::Context;
use crate::device::CURRENT_DEVICE;
use crate::font::{font_from_style, Fonts, LIST_META, LIST_TITLE};
use crate::framebuffer::Framebuffer;
use crate::geom::{BorderSpec, CornerSpec, Point, Rectangle};
use crate::gesture::GestureEvent;
use crate::unit::scale_by_dpi;
use crate::view::inoink::actions::InoInkEntry;
use crate::view::{Bus, EntryId, Event, Hub, Id, RenderQueue, View, ID_FEEDER};
use std::cell::RefCell;

#[derive(Clone, Debug)]
pub struct Chip {
    pub label: String,
    pub count: Option<usize>,
    pub active: bool,
    pub entry: InoInkEntry,
    /// A divider comes before this chip (the first kind chip).
    pub group_start: bool,
}

impl Chip {
    fn text(&self, with_count: bool) -> String {
        match self.count {
            Some(n) if with_count => format!("{} {n}", self.label),
            _ => self.label.clone(),
        }
    }
}

pub struct ChipRow {
    id: Id,
    rect: Rectangle,
    children: Vec<Box<dyn View>>,
    chips: Vec<Chip>,
    /// Where each chip was drawn, for taps.
    hits: RefCell<Vec<Rectangle>>,
}

impl ChipRow {
    pub fn new(rect: Rectangle, chips: Vec<Chip>) -> ChipRow {
        ChipRow { id: ID_FEEDER.next(), rect, children: Vec::new(), chips, hits: RefCell::new(Vec::new()) }
    }

    /// The chips' text as drawn when everything fits.
    pub fn labels(&self) -> Vec<String> {
        self.chips.iter().map(|c| c.text(true)).collect()
    }

    /// The entry a tap on the `i`th chip sends.
    pub fn entry(&self, i: usize) -> Option<&InoInkEntry> {
        self.chips.get(i).map(|c| &c.entry)
    }

    /// Where the chips were last drawn.
    pub fn hit_rects(&self) -> Vec<Rectangle> {
        self.hits.borrow().clone()
    }
}

impl View for ChipRow {
    fn handle_event(&mut self, evt: &Event, _hub: &Hub, bus: &mut Bus, _rq: &mut RenderQueue, _context: &mut Context) -> bool {
        match *evt {
            Event::Gesture(GestureEvent::Tap(c)) if self.rect.includes(c) => {
                let hit = self.hits.borrow().iter().position(|r| r.includes(c));
                if let Some(i) = hit {
                    bus.push_back(Event::Select(EntryId::InoInk(self.chips[i].entry.clone())));
                }
                true
            }
            Event::Gesture(GestureEvent::HoldFingerShort(c, ..)) if self.rect.includes(c) => true,
            _ => false,
        }
    }

    fn render(&self, fb: &mut dyn Framebuffer, _rect: Rectangle, fonts: &mut Fonts) {
        let dpi = CURRENT_DEVICE.dpi;
        fb.draw_rectangle(&self.rect, WHITE);
        let padding = font_from_style(fonts, &LIST_TITLE, dpi).em() as i32;
        let font = font_from_style(fonts, &LIST_META, dpi);
        let em = font.em() as i32;
        let h = (self.rect.height() as i32 * 3 / 4).min(font.line_height() * 3 / 2);
        let y0 = self.rect.min.y + (self.rect.height() as i32 - h) / 2;
        let (pad_x, gap, divider) = (em * 2 / 3, em / 2, em * 3 / 2);
        let avail = self.rect.width() as i32 - 2 * padding;
        // Widths with the counts, then without the kind chips', then without any.
        let width_of = |font: &mut crate::font::Font, texts: &[String], chips: &[Chip]| -> i32 {
            let mut w = 0;
            for (i, (t, c)) in texts.iter().zip(chips).enumerate() {
                w += font.plan(t, None, None).width + 2 * pad_x;
                if i > 0 {
                    w += if c.group_start { divider } else { gap };
                }
            }
            w
        };
        let mut texts: Vec<String> = self.chips.iter().map(|c| c.text(true)).collect();
        if width_of(font, &texts, &self.chips) > avail {
            let mut seen_group = false;
            texts = self
                .chips
                .iter()
                .map(|c| {
                    seen_group |= c.group_start;
                    c.text(!seen_group)
                })
                .collect();
        }
        if width_of(font, &texts, &self.chips) > avail {
            texts = self.chips.iter().map(|c| c.text(false)).collect();
        }
        let natural = width_of(font, &texts, &self.chips);
        // Last resort: cut every label to its share of the room.
        let cut = if natural > avail { Some(((avail - self.chips.len() as i32 * (2 * pad_x + gap)) / self.chips.len().max(1) as i32).max(1)) } else { None };
        let mut hits = Vec::new();
        let mut x = self.rect.min.x + padding;
        let x_h = font.x_heights.0 as i32;
        for (i, (t, c)) in texts.iter().zip(&self.chips).enumerate() {
            if i > 0 {
                if c.group_start {
                    let dh = h * 6 / 10;
                    let dx = x + divider / 2;
                    let dy = y0 + (h - dh) / 2;
                    fb.draw_rectangle(&rect![dx, dy, dx + 1, dy + dh], GRAY10);
                    x += divider;
                } else {
                    x += gap;
                }
            }
            let plan = font.plan(t, cut, None);
            let w = plan.width + 2 * pad_x;
            let r = rect![x, y0, x + w, y0 + h];
            let radius = CornerSpec::Uniform(h / 2);
            let fg = if c.active {
                fb.draw_rounded_rectangle(&r, &radius, BLACK);
                WHITE
            } else {
                let border = BorderSpec { thickness: (scale_by_dpi(1.5, dpi) as u16).max(1), color: GRAY08 };
                fb.draw_rounded_rectangle_with_border(&r, &radius, &border, &WHITE);
                BLACK
            };
            font.render(fb, fg, &plan, Point::new(x + pad_x, y0 + (h + x_h) / 2));
            hits.push(r);
            x += w;
        }
        *self.hits.borrow_mut() = hits;
    }

    fn rect(&self) -> &Rectangle {
        &self.rect
    }

    fn rect_mut(&mut self) -> &mut Rectangle {
        &mut self.rect
    }

    fn children(&self) -> &Vec<Box<dyn View>> {
        &self.children
    }

    fn children_mut(&mut self) -> &mut Vec<Box<dyn View>> {
        &mut self.children
    }

    fn id(&self) -> Id {
        self.id
    }
}
