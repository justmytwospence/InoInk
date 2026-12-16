use std::path::PathBuf;
use crate::device::CURRENT_DEVICE;
use crate::document::{Location, open};
use crate::geom::Rectangle;
use crate::font::{Fonts, font_from_style, DISPLAY_STYLE};
use super::{View, Event, Hub, Bus, Id, ID_FEEDER, RenderQueue};
use crate::framebuffer::Framebuffer;
use crate::settings::{IntermKind, SleepScreen, LOGO_SPECIAL_PATH, COVER_SPECIAL_PATH};
use crate::color::{TEXT_NORMAL, TEXT_INVERTED_HARD};
use crate::context::Context;
use super::inoink::sleep::{self, ArticleCover, Picture, SleepStatus};
use super::reader::Reader;

pub struct Intermission {
    id: Id,
    rect: Rectangle,
    children: Vec<Box<dyn View>>,
    message: Message,
    halt: bool,
}

pub enum Message {
    Text(String),
    Image(PathBuf),
    Cover(PathBuf),
    /// InoInk's status card: the state, the counts, the last sync and the battery.
    Card(String, Box<SleepStatus>),
    /// The screen left as it was, with an optional picture and a small label over it.
    Page(Option<Box<Picture>>),
    /// The open article's magazine cover.
    Article(Box<ArticleCover>),
}

impl Intermission {
    /// The screen for sleeping, powering off or sharing. Sleep and power-off follow Settings >
    /// Sleep screen; sharing, and the Plato choice, use Plato's `intermissions`.
    pub fn new(rect: Rectangle, kind: IntermKind, context: &mut Context) -> Intermission {
        let choice = context.settings.inoink.sleep_screen;
        Self::with_screen(rect, kind, choice, context)
    }

    /// The screen for `kind` over `view`: sleeping in an article follows Settings > Article sleep
    /// screen when one is chosen; everything else is [`Intermission::new`].
    pub fn for_view(rect: Rectangle, kind: IntermKind, view: &dyn View, context: &mut Context) -> Intermission {
        let choice = context.settings.inoink.article_sleep_screen;
        let article = view.downcast_ref::<Reader>().and_then(|r| r.sleep_article()).map(|(id, p, s)| (id, p, s.to_vec()));
        match (kind, choice, article) {
            (IntermKind::Suspend, Some(SleepScreen::Magazine), Some((id, progress, sources))) => {
                match sleep::gather_article(context, &rect, id, progress, &sources) {
                    Some(cover) => Intermission { id: ID_FEEDER.next(), rect, children: Vec::new(), message: Message::Article(Box::new(cover)), halt: false },
                    None => Self::new(rect, kind, context),
                }
            },
            (IntermKind::Suspend, Some(choice), Some(_)) => Self::with_screen(rect, kind, choice, context),
            _ => Self::new(rect, kind, context),
        }
    }

    fn with_screen(rect: Rectangle, kind: IntermKind, choice: SleepScreen, context: &mut Context) -> Intermission {
        let message = match (kind, choice) {
            (IntermKind::Share, _) | (_, SleepScreen::Plato) => {
                let path = &context.settings.intermissions[kind];
                match path.to_str() {
                    Some(LOGO_SPECIAL_PATH) => Message::Text(kind.text().to_string()),
                    // InoInk has no book covers: the cover setting falls back to the logo text.
                    Some(COVER_SPECIAL_PATH) => Message::Text(kind.text().to_string()),
                    _ => Message::Image(path.clone()),
                }
            },
            // A page left on screen for days says nothing: powering off always shows the card.
            // Magazine needs an article: elsewhere it is the status card.
            (IntermKind::PowerOff, _) | (IntermKind::Suspend, SleepScreen::StatusCard | SleepScreen::Magazine) => {
                Message::Card(kind.text().to_string(), Box::new(SleepStatus::gather(context)))
            },
            (IntermKind::Suspend, SleepScreen::CurrentPage) => Message::Page(None),
            (IntermKind::Suspend, SleepScreen::Picture) => Message::Page(sleep::random_picture(context, &rect).map(Box::new)),
        };
        Intermission {
            id: ID_FEEDER.next(),
            rect,
            children: Vec::new(),
            message,
            halt: kind == IntermKind::PowerOff,
        }
    }
}

impl Intermission {
    /// A full-screen message with the logo, such as the screen shown while quitting.
    pub fn with_text(rect: Rectangle, text: String) -> Intermission {
        Intermission { id: ID_FEEDER.next(), rect, children: Vec::new(), message: Message::Text(text), halt: false }
    }
}

impl View for Intermission {
    fn handle_event(&mut self, _evt: &Event, _hub: &Hub, _bus: &mut Bus, _rq: &mut RenderQueue, _context: &mut Context) -> bool {
        true
    }

    fn render(&self, fb: &mut dyn Framebuffer, rect: Rectangle, fonts: &mut Fonts) {
        let scheme = if self.halt {
            TEXT_INVERTED_HARD
        } else {
            TEXT_NORMAL
        };

        match self.message {
            Message::Card(ref title, ref status) => {
                sleep::render_card(fb, fonts, &self.rect, title, status, self.halt);
                return;
            },
            Message::Article(ref cover) => {
                sleep::render_article_cover(fb, fonts, &self.rect, cover);
                return;
            },
            Message::Page(ref picture) => {
                if let Some(picture) = picture {
                    sleep::draw_picture(fb, picture, &self.rect, &rect);
                }
                sleep::render_label(fb, fonts, &self.rect, IntermKind::Suspend.text());
                return;
            },
            _ => (),
        }

        fb.draw_rectangle(&self.rect, scheme[0]);

        match self.message {
            Message::Text(ref text) => {
                let dpi = CURRENT_DEVICE.dpi;

                let font = font_from_style(fonts, &DISPLAY_STYLE, dpi);
                let padding = font.em() as i32;
                let max_width = self.rect.width() as i32 - 3 * padding;
                let mut plan = font.plan(text, None, None);

                if plan.width > max_width {
                    let scale = max_width as f32 / plan.width as f32;
                    let size = (scale * DISPLAY_STYLE.size as f32) as u32;
                    font.set_size(size, dpi);
                    plan = font.plan(text, None, None);
                }

                let x_height = font.x_heights.0 as i32;

                let dx = (self.rect.width() as i32 - plan.width) / 2;
                let dy = (self.rect.height() as i32) / 3;

                font.render(fb, scheme[1], &plan, pt!(dx, dy));

                let mut doc = open("icons/dodecahedron.svg").unwrap();
                let (width, height) = doc.dims(0).unwrap();
                let scale = (plan.width as f32 / width.max(height) as f32) / 4.0;
                let (pixmap, _) = doc.pixmap(Location::Exact(0), scale, 1).unwrap();
                let dx = (self.rect.width() as i32 - pixmap.width as i32) / 2;
                let dy = dy + 2 * x_height;
                let pt = self.rect.min + pt!(dx, dy);

                fb.draw_blended_pixmap(&pixmap, pt, scheme[1]);
            },
            Message::Image(ref path) => {
                if let Some(mut doc) = open(path) {
                    if let Some((width, height)) = doc.dims(0) {
                        let w_ratio = self.rect.width() as f32 / width;
                        let h_ratio = self.rect.height() as f32 / height;
                        let scale = w_ratio.min(h_ratio);
                        if let Some((pixmap, _)) = doc.pixmap(Location::Exact(0),
                                                              scale,
                                                              CURRENT_DEVICE.color_samples()) {
                            let dx = (self.rect.width() as i32 - pixmap.width as i32) / 2;
                            let dy = (self.rect.height() as i32 - pixmap.height as i32) / 2;
                            let pt = self.rect.min + pt!(dx, dy);
                            fb.draw_pixmap(&pixmap, pt);
                            if fb.inverted() {
                                let rect = pixmap.rect() + pt;
                                fb.invert_region(&rect);
                            }
                        }
                    }
                }
            },
            Message::Cover(ref path) => {
                if let Some(mut doc) = open(path) {
                    if let Some(pixmap) = doc.preview_pixmap(self.rect.width() as f32,
                                                             self.rect.height() as f32,
                                                             CURRENT_DEVICE.color_samples()) {
                        let dx = (self.rect.width() as i32 - pixmap.width as i32) / 2;
                        let dy = (self.rect.height() as i32 - pixmap.height as i32) / 2;
                        let pt = self.rect.min + pt!(dx, dy);
                        fb.draw_pixmap(&pixmap, pt);
                        if fb.inverted() {
                            let rect = pixmap.rect() + pt;
                            fb.invert_region(&rect);
                        }
                    }
                }
            },
            Message::Card(..) | Message::Page(..) | Message::Article(..) => (),
        }
    }

    fn might_rotate(&self) -> bool {
        false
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
