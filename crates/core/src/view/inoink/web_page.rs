//! The temporary frame for a link navigation, before it becomes a reader.

use crate::color::{BLACK, GRAY08, WHITE};
use crate::context::Context;
use crate::device::CURRENT_DEVICE;
use crate::font::{font_from_style, Fonts, LIST_TITLE, NORMAL_STYLE};
use crate::framebuffer::{Framebuffer, UpdateMode};
use crate::geom::{Point, Rectangle};
use crate::input::{ButtonCode, ButtonStatus, DeviceEvent};
use crate::unit::scale_by_dpi;
use crate::view::button::Button;
use crate::view::common::{locate_by_id, transfer_notifications};
use crate::view::menu::{Menu, MenuKind};
use crate::view::notification::show_notification;
use crate::view::reader::Reader;
use crate::view::{Bus, EntryId, Event, Hub, Id, RenderData, RenderQueue, View, ViewId, ID_FEEDER, SMALL_BAR_HEIGHT};
use inoink::web::{PageDocument, PageEvent, PageFailure, PageStage, RequestId};

use super::actions::{apply_link_action, handoff_url, link_host, link_menu_entries, InoInkEntry};
use super::article_bar::ArticleBar;
use super::navigation_footer::{footer_rect, FooterSlots};
use super::qr_view::QrView;

#[derive(Debug, PartialEq, Eq)]
pub enum PageState {
    Loading(PageStage),
    Failed(PageFailure),
}

pub struct PageView {
    id: Id,
    rect: Rectangle,
    children: Vec<Box<dyn View>>,
    controls: usize,
    requested_url: String,
    attempt: Option<(RequestId, u64)>,
    state: PageState,
}

/// Start a navigation frame, even when public-page requests are disabled or offline.
pub fn begin_page(context: &mut Context, rect: Rectangle, url: &str, hub: &Hub, rq: &mut RenderQueue) -> PageView {
    let mut frame = PageView {
        id: ID_FEEDER.next(),
        rect,
        children: Vec::new(),
        controls: 0,
        requested_url: url.to_owned(),
        attempt: None,
        state: PageState::Failed(PageFailure::Offline),
    };
    frame.start(context, hub);
    frame.refresh(rq, UpdateMode::Full);
    frame
}

/// Fold an event into the active frame. An accepted document replaces the frame, not its parent.
pub fn apply_page_event(view: &mut dyn View, event: &PageEvent, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) -> Option<Reader> {
    let frame = view.downcast_mut::<PageView>()?;
    if frame.invalidate_if_needed(context) {
        frame.refresh(rq, UpdateMode::Gui);
    }
    let (id, _) = frame.attempt?;
    match event {
        PageEvent::Progress(request, stage) if *request == id => {
            if matches!(&frame.state, PageState::Loading(current) if current == stage) {
                return None;
            }
            frame.state = PageState::Loading(stage.clone());
        }
        PageEvent::Failed(request, failure) if *request == id => frame.fail(*failure),
        PageEvent::Cancelled(request) if *request == id => frame.fail(PageFailure::Cancelled),
        PageEvent::Ready(request, page) if *request == id => {
            if let Some(reader) = frame.open(page, hub, rq, context) {
                return Some(reader);
            }
            frame.fail(PageFailure::RenderFailed);
        }
        _ => return None,
    }
    frame.refresh(rq, UpdateMode::Gui);
    None
}

const MAX_WEB_READERS: usize = 4;
const MAX_WEB_BYTES: u128 = 32 * 1024 * 1024;

/// Find only the oldest web readers that must be dropped, with indices in history order.
pub fn web_history_prune_indices(history: &[&dyn View], current: &dyn View) -> Vec<usize> {
    fn size(view: &dyn View) -> Option<usize> {
        view.downcast_ref::<Reader>()?.web_content_bytes()
    }
    let pages: Vec<_> = history.iter().enumerate().filter_map(|(i, view)| size(*view).map(|bytes| (i, bytes))).collect();
    let current = size(current);
    let mut count = pages.len() + usize::from(current.is_some());
    let mut bytes = current.unwrap_or(0) as u128 + pages.iter().map(|(_, b)| *b as u128).sum::<u128>();
    let mut remove = Vec::new();
    for (index, size) in pages {
        if count <= MAX_WEB_READERS && bytes <= MAX_WEB_BYTES {
            break;
        }
        count -= 1;
        bytes -= size as u128;
        remove.push(index);
    }
    remove
}

impl PageView {
    pub fn request_id(&self) -> Option<RequestId> {
        self.attempt.map(|(id, _)| id)
    }

    pub fn state(&self) -> &PageState {
        &self.state
    }

    fn start(&mut self, context: &mut Context, hub: &Hub) {
        if !context.inoink.sync_enabled || context.inoink.sandbox || !context.online {
            self.fail(PageFailure::Offline);
            return;
        }
        let generation = context.inoink.page_generation();
        let id = context.inoink.page_loader(hub).load(self.requested_url.clone());
        self.attempt = Some((id, generation));
        self.state = PageState::Loading(PageStage::Connecting);
        self.layout_controls();
    }

    fn fail(&mut self, failure: PageFailure) {
        self.attempt = None;
        self.state = PageState::Failed(failure);
        self.layout_controls();
    }

    fn invalidate_if_needed(&mut self, context: &Context) -> bool {
        let invalid = self.attempt.is_some_and(|(_, generation)| generation != context.inoink.page_generation());
        if invalid {
            self.fail(PageFailure::Cancelled);
        }
        invalid
    }

    /// Invalidate synchronously before leaving the frame or covering it with a QR code.
    pub fn cancel(&mut self, context: &Context) {
        if let Some(id) = self.request_id() {
            self.fail(PageFailure::Cancelled);
            if let Some(loader) = &context.inoink.page_loader {
                loader.cancel(id);
            }
        }
    }

    fn open(&mut self, page: &PageDocument, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) -> Option<Reader> {
        let mut reader = Reader::new_web_content(self.rect, page, hub, context)?;
        self.attempt = None;
        reader.handle_event(&Event::Update(UpdateMode::Full), hub, &mut Bus::new(), rq, context);
        transfer_notifications(self, &mut reader, rq, context);
        if page.missing_images > 0 {
            show_notification(&mut reader, "Some images are unavailable; text is ready.".into(), hub, rq, context);
        }
        Some(reader)
    }

    fn bar_height(&self) -> i32 {
        scale_by_dpi(SMALL_BAR_HEIGHT, CURRENT_DEVICE.dpi) as i32
    }

    fn footer(&self) -> Rectangle {
        footer_rect(self.rect, CURRENT_DEVICE.dpi)
    }

    fn top_bar(&self) -> Rectangle {
        let height = self.bar_height().min(self.footer().min.y - self.rect.min.y).min(self.rect.width() as i32 / 2);
        rect![self.rect.min.x, self.rect.min.y, self.rect.max.x, self.rect.min.y + height]
    }

    fn layout_controls(&mut self) {
        let slots = FooterSlots::new(self.footer(), false);
        let mut controls: Vec<Box<dyn View>> = vec![
            Box::new(ArticleBar::for_web(self.top_bar(), link_host(&self.requested_url))),
            Box::new(Button::new(slots.back, Event::Back, "← Back".into())),
        ];
        if matches!(self.state, PageState::Failed(_)) {
            let center = slots.center;
            let mid = center.center().x;
            let retry = rect![center.min.x, center.min.y, mid, center.max.y];
            let qr = rect![mid, center.min.y, center.max.x, center.max.y];
            controls.push(Box::new(Button::new(retry, Event::Select(EntryId::InoInk(InoInkEntry::RetryWebPage)), "Retry".into())));
            controls.push(Box::new(Button::new(qr, Event::Select(EntryId::InoInk(InoInkEntry::ShowQr(self.requested_url.clone()))), "Show QR code".into())
                .disabled(handoff_url(&self.requested_url).is_none())));
        }
        let count = controls.len();
        self.children.splice(..self.controls, controls);
        self.controls = count;
    }

    fn link_menu(&self, anchor: Rectangle, context: &mut Context) -> Menu {
        Menu::new(anchor, ViewId::LinkMenu, MenuKind::Contextual, link_menu_entries(&self.requested_url, false), context)
    }

    fn refresh(&self, rq: &mut RenderQueue, mode: UpdateMode) {
        rq.add(RenderData::new(self.id, self.rect, mode));
    }

    fn close_menu(&mut self, rq: &mut RenderQueue) -> bool {
        if let Some(index) = locate_by_id(self, ViewId::LinkMenu) {
            rq.add(RenderData::expose(*self.children.remove(index).rect(), UpdateMode::Gui));
            return true;
        }
        false
    }

    /// A Back action while scanning should return to the frame, not pop its parent.
    pub fn dismiss_qr(&mut self, rq: &mut RenderQueue) -> bool {
        if let Some(index) = locate_by_id(self, ViewId::QrView) {
            self.children.remove(index);
            self.refresh(rq, UpdateMode::Full);
            return true;
        }
        false
    }

    fn show_qr(&mut self, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        if handoff_url(&self.requested_url).is_none() || locate_by_id(self, ViewId::QrView).is_some() {
            return;
        }
        self.close_menu(rq);
        if let Some(qr) = QrView::with_caption(self.rect, &self.requested_url, &["Open it on another device."]) {
            self.cancel(context);
            rq.add(RenderData::new(qr.id(), self.rect, UpdateMode::Full));
            self.children.push(Box::new(qr));
        } else {
            show_notification(self, "This address is too long for a QR code".into(), hub, rq, context);
        }
    }
}

fn failure_lines(failure: PageFailure) -> &'static [&'static str] {
    match failure {
        PageFailure::Offline => &["Public pages need network access."],
        PageFailure::Cancelled => &["Page loading was cancelled."],
        PageFailure::Timeout => &["The site took too long to respond."],
        PageFailure::BlockedAddress => &["Only public web addresses can be opened here."],
        PageFailure::HttpsRequired => &["Only HTTPS pages can be opened here."],
        PageFailure::Refused => &["The site refused access.", "It may need a sign-in."],
        PageFailure::UnsupportedContent => &["This address did not return an HTML page."],
        PageFailure::TooLarge => &["The page is too large to open here."],
        PageFailure::NotReadable => &["Not enough readable text.", "This page may need JavaScript or a sign-in.", "Open it on another device."],
        PageFailure::RenderFailed => &["The page could not be displayed."],
        PageFailure::Other => &["The page could not be downloaded."],
    }
}

impl View for PageView {
    fn handle_event(&mut self, evt: &Event, hub: &Hub, bus: &mut Bus, rq: &mut RenderQueue, context: &mut Context) -> bool {
        match evt {
            Event::ToggleNear(ViewId::LinkMenu, rect) => {
                if !self.close_menu(rq) {
                    let menu = self.link_menu(*rect, context);
                    rq.add(RenderData::new(menu.id(), *menu.rect(), UpdateMode::Gui));
                    self.children.push(Box::new(menu));
                }
                true
            }
            Event::Close(ViewId::LinkMenu) => self.close_menu(rq),
            Event::Close(ViewId::QrView) => self.dismiss_qr(rq),
            Event::Select(EntryId::InoInk(InoInkEntry::RetryWebPage)) if matches!(self.state, PageState::Failed(_)) => {
                self.start(context, hub);
                self.refresh(rq, UpdateMode::Gui);
                true
            }
            Event::Select(EntryId::InoInk(InoInkEntry::ShowQr(url))) if *url == self.requested_url => {
                self.show_qr(hub, rq, context);
                true
            }
            Event::Select(EntryId::InoInk(action)) => {
                let url = match action {
                    InoInkEntry::ShareLink(url, _) | InoInkEntry::SaveWebPage(url) | InoInkEntry::SubscribeUrl(url) => url,
                    _ => return false,
                };
                if *url != self.requested_url || handoff_url(url).is_none() {
                    return false;
                }
                if let Some(message) = apply_link_action(context, action) {
                    self.close_menu(rq);
                    show_notification(self, message, hub, rq, context);
                }
                true
            }
            Event::Back | Event::Suspend => {
                self.cancel(context);
                false // The adapter still owns history and suspension.
            }
            Event::Device(DeviceEvent::Button { code: ButtonCode::Home, status: ButtonStatus::Pressed, .. }) => {
                self.cancel(context);
                bus.push_back(Event::Back);
                true
            }
            Event::Reseed => {
                self.invalidate_if_needed(context);
                self.refresh(rq, UpdateMode::Full);
                true
            }
            _ => false,
        }
    }

    fn render(&self, fb: &mut dyn Framebuffer, _rect: Rectangle, fonts: &mut Fonts) {
        fb.draw_rectangle(&self.rect, WHITE);
        let bar_end = self.top_bar().max.y;
        let footer = self.footer();
        for y in [bar_end, footer.min.y] {
            if y < self.rect.max.y {
                fb.draw_rectangle(&rect![self.rect.min.x, y, self.rect.max.x, y + 1], GRAY08);
            }
        }

        let detail;
        let mut loading_lines: Vec<&str> = Vec::new();
        let (title, lines): (&str, &[&str]) = match &self.state {
            PageState::Loading(stage) => {
                match stage {
                    PageStage::Connecting => (),
                    PageStage::Extracting => loading_lines.push("Extracting readable content"),
                    PageStage::Images { done, total } => {
                        detail = format!("Loading images ({done} of {total})");
                        loading_lines.push(&detail);
                    }
                }
                loading_lines.push("Back cancels loading.");
                ("Loading page", &loading_lines)
            }
            PageState::Failed(failure) => ("Could not open this page", failure_lines(*failure)),
        };
        let content_height = footer.min.y - bar_end;
        let count = lines.len() as i32 + 1;
        let spacing = (self.bar_height() / 2).min(content_height / count);
        let mut y = bar_end + (content_height - (count - 1) * spacing) / 2;
        let limit = self.rect.width() as i32 * 9 / 10;
        for (index, text) in std::iter::once(title).chain(lines.iter().copied()).enumerate() {
            let style = if index == 0 { &LIST_TITLE } else { &NORMAL_STYLE };
            let font = font_from_style(fonts, style, CURRENT_DEVICE.dpi);
            let baseline = y + font.x_heights.1 as i32 / 2;
            if baseline - font.ascender() > bar_end && baseline - font.descender() < footer.min.y {
                let plan = font.plan(text, Some(limit), None);
                font.render(fb, BLACK, &plan, Point::new(self.rect.center().x - plan.width / 2, baseline));
            }
            y += spacing;
        }
    }

    fn rect(&self) -> &Rectangle { &self.rect }
    fn rect_mut(&mut self) -> &mut Rectangle { &mut self.rect }
    fn children(&self) -> &Vec<Box<dyn View>> { &self.children }
    fn children_mut(&mut self) -> &mut Vec<Box<dyn View>> { &mut self.children }
    fn id(&self) -> Id { self.id }
    fn view_id(&self) -> Option<ViewId> { Some(ViewId::WebPage) }
    fn is_background(&self) -> bool { true }

    fn resize(&mut self, rect: Rectangle, hub: &Hub, rq: &mut RenderQueue, context: &mut Context) {
        self.rect = rect;
        self.layout_controls();
        // Keep an open More menu above the rebuilt controls, reanchored to the new top bar.
        let menu = locate_by_id(self, ViewId::LinkMenu);
        if let Some(index) = menu {
            let bar = self.top_bar();
            let anchor = rect![bar.max.x - bar.height() as i32, bar.min.y, bar.max.x, bar.max.y];
            self.children[index] = Box::new(self.link_menu(anchor, context));
        }
        for (index, overlay) in self.children.iter_mut().enumerate().skip(self.controls) {
            if Some(index) != menu {
                overlay.resize(rect, hub, rq, context);
            }
        }
        self.refresh(rq, UpdateMode::Full);
    }
}
