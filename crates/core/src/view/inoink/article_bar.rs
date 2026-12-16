//! The reader's title and actions, and its navigation footer.

use crate::context::Context;
use crate::framebuffer::{Framebuffer, Pixmap};
use crate::font::Fonts;
use crate::geom::{CycleDir, Rectangle};
use crate::gesture::GestureEvent;
use crate::input::{DeviceEvent, FingerStatus};
use crate::view::icon::{Icon, ICONS_PIXMAPS};
use crate::view::inoink::actions::{ArticleAction, DocKind, InoInkEntry};
use crate::view::inoink::navigation_footer::FooterSlots;
use crate::view::label::Label;
use crate::color::{BLACK, GRAY07, GRAY12, WHITE};
use crate::device::CURRENT_DEVICE;
use crate::font::{font_from_style, NORMAL_STYLE};
use crate::geom::Point;
use crate::unit::scale_by_dpi;
use crate::view::THICKNESS_SMALL;
use crate::view::{Align, Bus, EntryId, Event, Hub, Id, RenderData, RenderQueue, View, ViewId, ID_FEEDER};
use crate::framebuffer::UpdateMode;
use inoink::model::ArticleId;

pub struct ArticleBar {
    id: Id,
    rect: Rectangle,
    children: Vec<Box<dyn View>>,
    article: ArticleId,
}

fn title_left(bar: Rectangle, right: i32) -> i32 {
    (bar.min.x + scale_by_dpi(16.0, CURRENT_DEVICE.dpi) as i32).min(right)
}

fn title_label(bar: Rectangle, right: i32, text: String) -> Label {
    Label::new(rect![title_left(bar, right), bar.min.y, right, bar.max.y], text, Align::Left(0)).cap_centered().full_width()
}

impl ArticleBar {
    pub fn new(rect: Rectangle, article: ArticleId, title: String, starred: bool, switch: Option<(DocKind, Option<u32>)>, _context: &mut Context) -> ArticleBar {
        let id = ID_FEEDER.next();
        let side = rect.height() as i32;
        let mut children: Vec<Box<dyn View>> = Vec::new();
        let more_rect = rect![rect.max.x - side, rect.min.y, rect.max.x, rect.max.y];
        let done_rect = rect![rect.max.x - 2 * side, rect.min.y, rect.max.x - side, rect.max.y];
        let star_rect = rect![rect.max.x - 3 * side, rect.min.y, rect.max.x - 2 * side, rect.max.y];
        let aa_rect = rect![rect.max.x - 4 * side, rect.min.y, rect.max.x - 3 * side, rect.max.y];
        let comments_x = (aa_rect.min.x - side * 3 / 2).max(title_left(rect, aa_rect.min.x));
        let comments_button = switch.map(|(current, count)| {
            let comments_rect = rect![comments_x, rect.min.y, aa_rect.min.x, rect.max.y];
            CommentsButton::new(comments_rect, article, current, count)
        });
        let right = comments_button.as_ref().map_or(aa_rect.min.x, |button| button.rect().min.x);
        let text = if matches!(switch, Some((DocKind::Comments, _))) { "Comments".to_string() } else { title };
        children.push(Box::new(title_label(rect, right, text)));
        children.push(Box::new(Icon::new(if starred { "bookmark-filled" } else { "bookmark" }, star_rect, Event::ArticleAction(article, ArticleAction::ToggleStar))));
        children.push(Box::new(Icon::new("archive", done_rect, Event::ArticleAction(article, ArticleAction::Archive))));
        children.push(Box::new(Icon::new("more", more_rect, Event::ToggleNear(ViewId::ArticleMenu, more_rect))));
        children.push(Box::new(Label::new(aa_rect, "Aa".to_string(), Align::Center).cap_centered().event(Some(Event::Toggle(ViewId::TextPanel)))));
        if let Some(button) = comments_button {
            children.push(Box::new(button));
        }
        ArticleBar { id, rect, children, article }
    }

    /// The bar of a linked page: its address and the link menu.
    pub fn for_web(rect: Rectangle, title: String) -> ArticleBar {
        let side = rect.height() as i32;
        let more_rect = rect![rect.max.x - side, rect.min.y, rect.max.x, rect.max.y];
        let children: Vec<Box<dyn View>> = vec![
            Box::new(title_label(rect, more_rect.min.x, title)),
            Box::new(Icon::new("more", more_rect, Event::ToggleNear(ViewId::LinkMenu, more_rect))),
        ];
        ArticleBar { id: ID_FEEDER.next(), rect, children, article: ArticleId(0) }
    }

    pub fn article(&self) -> ArticleId {
        self.article
    }

    /// Updates the star icon after a change.
    pub fn set_starred(&mut self, starred: bool, rq: &mut RenderQueue) {
        let bookmark = self.children.iter_mut()
            .filter_map(|child| child.downcast_mut::<Icon>())
            .find(|icon| matches!(icon.name.as_str(), "bookmark" | "bookmark-filled"));
        if let Some(icon) = bookmark {
            let name = if starred { "bookmark-filled" } else { "bookmark" };
            if icon.name != name {
                icon.name = name.to_string();
                rq.add(RenderData::new(icon.id(), *icon.rect(), UpdateMode::Gui));
            }
        }
    }
}

impl View for ArticleBar {
    fn handle_event(&mut self, evt: &Event, _hub: &Hub, _bus: &mut Bus, _rq: &mut RenderQueue, _context: &mut Context) -> bool {
        match *evt {
            Event::Gesture(GestureEvent::Tap(c)) | Event::Gesture(GestureEvent::HoldFingerShort(c, ..)) if self.rect.includes(c) => true,
            Event::Gesture(GestureEvent::Swipe { start, end, .. }) if self.rect.includes(start) && self.rect.includes(end) => true,
            Event::Device(DeviceEvent::Finger { position, .. }) if self.rect.includes(position) => true,
            _ => false,
        }
    }

    fn is_background(&self) -> bool { true }

    fn render(&self, fb: &mut dyn Framebuffer, _rect: Rectangle, _fonts: &mut Fonts) {
        fb.draw_rectangle(&self.rect, WHITE);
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

#[cfg(test)]
mod tests {
    use super::comments_count_label;
    use crate::view::icon::ICONS_PIXMAPS;

    #[test]
    fn count_labels() {
        for (count, expected) in [(None, None), (Some(0), Some("0")), (Some(1), Some("1")), (Some(999), Some("999")), (Some(1000), Some("999+")), (Some(u32::MAX), Some("999+"))] {
            assert_eq!(comments_count_label(count).as_deref(), expected);
        }
    }

    #[test]
    fn tiny_footer_allocates_progress_before_controls_and_titles() {
        for height in [0, 12, 32, 140, 153, 217] {
            let rect = rect![0, 0, 600, height];
            let footer = super::ArticleFooter::new(rect, true, true, super::FooterStatus::default());
            let (row, progress) = footer.bands(300);
            assert_eq!(progress.height(), height.min(32) as u32);
            assert_eq!(row.height(), (height - 32).clamp(0, 121) as u32);
            assert!(rect.contains(&row) && rect.contains(&progress));
            assert_eq!(progress.max.y, row.min.y);
        }
    }

    #[test]
    fn comment_icons_resolve() {
        assert!(ICONS_PIXMAPS.contains_key("comments") && ICONS_PIXMAPS.contains_key("article"));
    }
}

pub(crate) fn comments_count_label(count: Option<u32>) -> Option<String> {
    count.map(|n| if n <= 999 { n.to_string() } else { "999+".to_string() })
}

/// On the article, the comments icon with its count opens the comments; on the comments, an
/// article icon returns to the article.
pub struct CommentsButton {
    id: Id,
    rect: Rectangle,
    children: Vec<Box<dyn View>>,
    article: ArticleId,
    current: DocKind,
    count: Option<u32>,
}

impl CommentsButton {
    pub fn new(rect: Rectangle, article: ArticleId, current: DocKind, count: Option<u32>) -> CommentsButton {
        CommentsButton { id: ID_FEEDER.next(), rect, children: Vec::new(), article, current, count }
    }
}

impl View for CommentsButton {
    fn handle_event(&mut self, evt: &Event, _hub: &Hub, bus: &mut Bus, _rq: &mut RenderQueue, _context: &mut Context) -> bool {
        match *evt {
            Event::Gesture(GestureEvent::Tap(c)) if self.rect.includes(c) => {
                let other = if self.current == DocKind::Comments { DocKind::Article } else { DocKind::Comments };
                bus.push_back(Event::ShowDocument(self.article, other));
                true
            }
            Event::Gesture(GestureEvent::HoldFingerShort(c, ..)) if self.rect.includes(c) => true,
            Event::Device(DeviceEvent::Finger { position, .. }) if self.rect.includes(position) => true,
            _ => false,
        }
    }

    fn render(&self, fb: &mut dyn Framebuffer, _rect: Rectangle, fonts: &mut Fonts) {
        let dpi = CURRENT_DEVICE.dpi;
        fb.draw_rectangle(&self.rect, WHITE);
        // On the comments the button returns to the article: an article icon, no count.
        let on_comments = self.current == DocKind::Comments;
        let Some(pixmap) = ICONS_PIXMAPS.get(if on_comments { "article" } else { "comments" }) else { return };
        let gap = scale_by_dpi(8.0, dpi) as i32;
        let font = font_from_style(fonts, &NORMAL_STYLE, dpi);
        let icon_w = pixmap.width as i32;
        let label = if on_comments { None } else { comments_count_label(self.count) };
        let plan = label.as_ref().map(|l| font.plan(l, Some((self.rect.width() as i32 - icon_w - gap).max(0)), None));
        let w = icon_w + plan.as_ref().map_or(0, |p| gap + p.width);
        let x0 = (self.rect.min.x + (self.rect.width() as i32 - w) / 2).max(self.rect.min.x);
        let y = self.rect.min.y + (self.rect.height() as i32 - pixmap.height as i32) / 2;
        fb.draw_blended_pixmap(pixmap, Point::new(x0, y), BLACK);
        if let Some(plan) = plan {
            let baseline = self.rect.min.y + (self.rect.height() as i32 + font.x_heights.1 as i32) / 2;
            font.render(fb, BLACK, &plan, Point::new(x0 + icon_w + gap, baseline));
        }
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

#[derive(Default, PartialEq)]
pub(crate) struct FooterStatus {
    pub primary: String,
    /// Keep the numeric position separate so only the queue label is elided.
    pub queue: Option<(String, String)>,
    /// Current page (0-based), page count, and fraction read.
    pub progress: Option<(usize, usize, f32)>,
    pub previous: bool,
    pub next: bool,
    pub titles: Option<(Option<String>, Option<String>)>,
}

/// The action row, full-width page progress, and optional queue titles above progress.
pub struct ArticleFooter {
    id: Id,
    rect: Rectangle,
    children: Vec<Box<dyn View>>,
    paired: bool,
    controls_visible: bool,
    status: FooterStatus,
}

impl ArticleFooter {
    pub(crate) fn new(rect: Rectangle, paired: bool, controls_visible: bool, status: FooterStatus) -> Self {
        Self { id: ID_FEEDER.next(), rect, children: Vec::new(), paired, controls_visible, status }
    }

    pub(crate) fn set_controls(&mut self, visible: bool, rect: Rectangle) {
        self.controls_visible = visible;
        self.rect = rect;
    }

    pub(crate) fn update(&mut self, status: FooterStatus) -> bool {
        if self.status == status {
            return false;
        }
        self.status = status;
        true
    }

    fn bands(&self, dpi: u16) -> (Rectangle, Rectangle) {
        let height = self.rect.height() as i32;
        let progress_height = (scale_by_dpi(32.0, dpi) as i32).min(height);
        let row_height = if self.controls_visible {
            (scale_by_dpi(crate::view::SMALL_BAR_HEIGHT, dpi) as i32).min(height - progress_height)
        } else { 0 };
        let row = rect![self.rect.min.x, self.rect.max.y - row_height, self.rect.max.x, self.rect.max.y];
        let progress = rect![self.rect.min.x, row.min.y - progress_height, self.rect.max.x, row.min.y];
        (row, progress)
    }

    fn slots(&self) -> FooterSlots {
        FooterSlots::new(self.bands(CURRENT_DEVICE.dpi).0, self.paired)
    }
}

impl View for ArticleFooter {
    fn handle_event(&mut self, evt: &Event, _hub: &Hub, bus: &mut Bus, _rq: &mut RenderQueue, _context: &mut Context) -> bool {
        let includes = |p| self.rect.includes(p);
        match *evt {
            Event::Gesture(GestureEvent::Tap(c)) if includes(c) => {
                if !self.controls_visible {
                    return true;
                }
                let slots = self.slots();
                if slots.back.includes(c) {
                    bus.push_back(Event::Back);
                } else if self.status.previous && slots.previous.is_some_and(|r| r.includes(c)) {
                    bus.push_back(Event::Select(EntryId::InoInk(InoInkEntry::QueueArticle(CycleDir::Previous))));
                } else if self.status.next && slots.next.is_some_and(|r| r.includes(c)) {
                    bus.push_back(Event::Select(EntryId::InoInk(InoInkEntry::QueueArticle(CycleDir::Next))));
                }
                true
            }
            Event::Gesture(GestureEvent::HoldFingerShort(c, ..) | GestureEvent::HoldFingerLong(c, ..)) => includes(c),
            Event::Gesture(GestureEvent::Swipe { start, .. } | GestureEvent::SlantedSwipe { start, .. }
                | GestureEvent::Arrow { start, .. } | GestureEvent::Corner { start, .. }) => includes(start),
            Event::Gesture(GestureEvent::MultiTap(starts) | GestureEvent::MultiSwipe { starts, .. }
                | GestureEvent::MultiArrow { starts, .. } | GestureEvent::MultiCorner { starts, .. }) =>
                starts.into_iter().any(includes),
            Event::Gesture(GestureEvent::Pinch { center, .. } | GestureEvent::Spread { center, .. }
                | GestureEvent::Rotate { center, .. } | GestureEvent::Cross(center) | GestureEvent::Diamond(center)) =>
                includes(center),
            // Motion and Up must reach the reader when a selection started in the document.
            Event::Device(DeviceEvent::Finger { status: FingerStatus::Down, position, .. }) => includes(position),
            _ => false,
        }
    }

    fn render(&self, fb: &mut dyn Framebuffer, _rect: Rectangle, fonts: &mut Fonts) {
        if self.rect.is_empty() {
            return;
        }
        let dpi = CURRENT_DEVICE.dpi;
        let (row, progress) = self.bands(dpi);
        let slots = self.slots();
        let thickness = (scale_by_dpi(THICKNESS_SMALL, dpi) as i32).max(1);
        let pad = scale_by_dpi(16.0, dpi) as i32;
        fb.draw_rectangle(&self.rect, WHITE);
        let font = font_from_style(fonts, &crate::font::LIST_META, dpi);
        if self.controls_visible {
            for y in [self.rect.min.y, row.min.y] {
                fb.draw_rectangle(&rect![row.min.x, y, row.max.x, (y + thickness).min(row.max.y)], GRAY12);
            }
            for cell in [Some(slots.center), slots.previous, slots.next].into_iter().flatten() {
                if !cell.is_empty() {
                    fb.draw_rectangle(&rect![cell.min.x, cell.min.y, (cell.min.x + thickness).min(cell.max.x), cell.max.y], GRAY12);
                }
            }

            let back = slots.back;
            if let Some(icon) = ICONS_PIXMAPS.get("back") {
                draw_footer_back(fb, font, back, icon);
            }
            for (enabled, cell, name) in [(self.status.previous, slots.previous, "angle-left"),
                                          (self.status.next, slots.next, "angle-right")] {
                if let (Some(cell), Some(icon)) = (cell, ICONS_PIXMAPS.get(name)) {
                    if icon.width <= cell.width() && icon.height <= cell.height() {
                        let color = if enabled { BLACK } else { GRAY07 };
                        fb.draw_blended_pixmap(icon, cell.center() - pt!(icon.width as i32 / 2, icon.height as i32 / 2), color);
                    }
                }
            }
        }
        if let Some((page, total, fraction)) = self.status.progress {
            let (left, right) = (progress.min.x + pad, progress.max.x - pad);
            if left < right && self.rect.contains(&progress) {
                crate::view::inoink::page_progress::draw(fb, left, right, progress.center().y,
                                                        page, total, fraction, true, dpi);
            }
        }

        let center = rect![slots.center.min.x + pad, row.min.y + thickness, slots.center.max.x - pad, row.max.y];
        if self.controls_visible && !center.is_empty() {
            let split = if self.status.queue.is_some() { center.center().y } else { center.max.y };
            draw_footer_line(fb, font, rect![center.min.x, center.min.y, center.max.x, split], &self.status.primary, None, Align::Center);
            if let Some((label, position)) = &self.status.queue {
                draw_footer_line(fb, font, rect![center.min.x, split, center.max.x, center.max.y], label, Some(position), Align::Center);
            }
        }

        if let Some((previous, next)) = &self.status.titles {
            let mid = self.rect.center().x;
            let top = self.rect.min.y + thickness;
            let bottom = progress.min.y;
            if let Some(title) = previous {
                draw_footer_line(fb, font, rect![row.min.x + pad, top, mid - pad, bottom], title, None, Align::Left(0));
            }
            if let Some(title) = next {
                draw_footer_line(fb, font, rect![mid + pad, top, row.max.x - pad, bottom], title, None, Align::Right(0));
            }
        }
    }

    fn resize(&mut self, rect: Rectangle, _hub: &Hub, _rq: &mut RenderQueue, _context: &mut Context) {
        self.rect = rect;
    }

    fn rect(&self) -> &Rectangle { &self.rect }
    fn rect_mut(&mut self) -> &mut Rectangle { &mut self.rect }
    fn children(&self) -> &Vec<Box<dyn View>> { &self.children }
    fn children_mut(&mut self) -> &mut Vec<Box<dyn View>> { &mut self.children }
    fn id(&self) -> Id { self.id }
    fn view_id(&self) -> Option<ViewId> { Some(ViewId::ArticleFooter) }
}

/// Center the actual ink of the arrow and label, ignoring the SVG canvas and font bearings.
fn draw_footer_back(fb: &mut dyn Framebuffer, font: &mut crate::font::Font, rect: Rectangle, icon: &Pixmap) {
    let plan = font.plan("Back", None, None);
    let margin = i32::from(font.em()).max(1);
    let mut label = Pixmap::new((plan.width + 2 * margin) as u32, (4 * margin) as u32, 1);
    font.render(&mut label, BLACK, &plan, pt!(margin, 2 * margin));
    let icon_ink = ink_bounds(icon);
    let label_ink = ink_bounds(&label);
    if icon_ink.is_empty() || label_ink.is_empty() {
        return;
    }

    let gap = (0.4 * f32::from(font.em())).round() as i32;
    let width = icon_ink.width() as i32 + gap + label_ink.width() as i32;
    if width > rect.width() as i32 || icon_ink.height().max(label_ink.height()) > rect.height() {
        return;
    }

    let x = rect.min.x + (rect.width() as i32 - width) / 2;
    let y = |ink: Rectangle| rect.min.y + (rect.height() as i32 - ink.height() as i32) / 2;
    fb.draw_framed_pixmap(icon, &icon_ink, pt!(x, y(icon_ink)));
    fb.draw_framed_pixmap(&label, &label_ink, pt!(x + icon_ink.width() as i32 + gap, y(label_ink)));
}

fn ink_bounds(pixmap: &Pixmap) -> Rectangle {
    let mut bounds = rect![pixmap.width as i32, pixmap.height as i32, 0, 0];
    for y in 0..pixmap.height as i32 {
        for x in 0..pixmap.width as i32 {
            if pixmap.get_pixel(x as u32, y as u32).gray() < 255 {
                bounds.min.x = bounds.min.x.min(x);
                bounds.min.y = bounds.min.y.min(y);
                bounds.max.x = bounds.max.x.max(x + 1);
                bounds.max.y = bounds.max.y.max(y + 1);
            }
        }
    }
    bounds
}

/// The shaping limit bounds the advance, not the glyph ink. Rasterizing in the line's own
/// rectangle also clips glyph overhangs and tall characters before drawing to the screen.
fn draw_footer_line(fb: &mut dyn Framebuffer, font: &mut crate::font::Font, rect: Rectangle, text: &str, suffix: Option<&str>, align: Align) {
    if rect.is_empty() {
        return;
    }
    let width = rect.width() as i32;
    let suffix = suffix.map(|s| font.plan(s, None, None));
    let gap = font.em() as i32 / 4;
    let available = match &suffix {
        Some(s) => width - s.width - gap,
        None => width,
    };
    let plan = if available > 0 { Some(font.plan(text, Some(available), None)) } else { None };
    let text_width = plan.as_ref().map_or(0, |p| if p.width <= available { p.width } else { 0 });
    let suffix_x = if text_width > 0 { text_width + gap } else { 0 };
    let full_width = suffix.as_ref().map_or(text_width, |s| suffix_x + s.width);
    let x = match align {
        Align::Left(_) => 0,
        Align::Right(_) => width - full_width,
        Align::Center => (width - full_width) / 2,
    }.max(0);
    let baseline = (rect.height() as i32 + font.x_heights.0 as i32) / 2;
    let mut line = Pixmap::new(rect.width(), rect.height(), 1);
    if let Some(plan) = plan.filter(|_| text_width > 0) {
        font.render(&mut line, BLACK, &plan, pt!(x, baseline));
    }
    if let Some(plan) = suffix {
        font.render(&mut line, BLACK, &plan, pt!(x + suffix_x, baseline));
    }
    fb.draw_pixmap(&line, rect.min);
}
