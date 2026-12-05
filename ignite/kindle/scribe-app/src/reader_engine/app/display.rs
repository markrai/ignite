use std::time::Duration;

use kindle_platform::FbGeometry;

use super::gesture::Gesture;
use super::preferences::Margins;
use super::{ModeError, ModeState, ReaderMode};
use crate::reader_engine::coordinator::{CoordinatorError, Event};
use crate::reader_engine::session::SaveStatus;
use crate::reader_engine::worker::{PagePixels, PageRequestId};
use crate::ui_gfx::{Canvas, Rect, BLACK, GRAY, WHITE};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Previous,
    Home,
    Next,
}

#[derive(Clone, Copy, Debug)]
pub struct Viewport {
    width: u32,
    height: u32,
    bar: u32,
    margins: Margins,
    invert: bool,
}

impl Viewport {
    pub fn new(geo: &FbGeometry) -> Result<Self, String> {
        if geo.xres < 60 || geo.yres < 56 {
            return Err("reader viewport is too small".into());
        }
        Ok(Self {
            width: geo.xres,
            height: geo.yres,
            bar: (geo.yres / 8).min(130),
            margins: Margins::Default,
            invert: false,
        })
    }

    pub fn with_margins(mut self, margins: Margins) -> Self {
        self.margins = margins;
        self
    }

    /// Draws rendered page pixels as their negative (the reader chrome is unaffected).
    pub fn with_inverted_pages(mut self, invert: bool) -> Self {
        self.invert = invert;
        self
    }

    pub fn render_box(self) -> (u32, u32) {
        let height = self.height - self.bar;
        let percent = self.margins.percent();
        (
            self.width - 2 * (self.width / 100 * percent + self.width % 100 * percent / 100),
            height - 2 * (height / 100 * percent + height % 100 * percent / 100),
        )
    }

    pub fn gesture(self, gesture: Gesture) -> Option<Action> {
        let content =
            |p: crate::ui_gfx::UiPoint| p.x < self.width && p.y >= self.bar && p.y < self.height;
        let tap = |p: crate::ui_gfx::UiPoint| {
            if let Some(action) = self.action(p.x, p.y) {
                return Some(action);
            }
            if !content(p) {
                return None;
            }
            if p.x < self.width / 3 {
                Some(Action::Previous)
            } else if p.x >= self.width - self.width / 3 {
                Some(Action::Next)
            } else {
                None
            }
        };
        match gesture {
            Gesture::Tap { start, end } => {
                let action = tap(start)?;
                (tap(end) == Some(action)).then_some(action)
            }
            Gesture::Swipe { start, end } => {
                let edge = self.width * 8 / 100;
                if !content(start)
                    || !content(end)
                    || start.x < edge
                    || start.x >= self.width - edge
                {
                    return None;
                }
                if end.x < start.x {
                    Some(Action::Next)
                } else if end.x > start.x {
                    Some(Action::Previous)
                } else {
                    None
                }
            }
        }
    }

    pub fn action(self, x: u32, y: u32) -> Option<Action> {
        if x >= self.width || y >= self.bar {
            return None;
        }
        if x < self.width / 3 {
            Some(Action::Previous)
        } else if x < (self.width / 3) * 2 {
            Some(Action::Home)
        } else {
            Some(Action::Next)
        }
    }
}

pub fn compose(
    fb: &mut [u8],
    geo: &FbGeometry,
    page: &PagePixels,
    total: u32,
) -> Result<(), String> {
    compose_with_view(fb, geo, page, total, Viewport::new(geo)?)
}

pub fn compose_with_view(
    fb: &mut [u8],
    geo: &FbGeometry,
    page: &PagePixels,
    total: u32,
    view: Viewport,
) -> Result<(), String> {
    if view.width != geo.xres || view.height != geo.yres {
        return Err("reader viewport does not match framebuffer".into());
    }
    let (width, height) = view.render_box();
    let expected = (page.width as usize)
        .checked_mul(page.height as usize)
        .ok_or("reader pixels overflow")?;
    if page.width == 0
        || page.height == 0
        || page.width > width
        || page.height > height
        || page.pixels.len() != expected
        || page.page >= total
    {
        return Err("invalid reader page pixels".into());
    }
    if geo.xoffset.checked_add(geo.xres).is_none() || geo.yoffset.checked_add(geo.yres).is_none() {
        return Err("reader framebuffer geometry overflow".into());
    }
    {
        let mut canvas = Canvas::new(fb, geo)?;
        canvas.fill_all(WHITE);
        let third = view.width / 3;
        let scale = (view.bar / 14).clamp(1, 8);
        let previous_ink = if page.page == 0 { GRAY } else { BLACK };
        let next_ink = if page.page + 1 == total { GRAY } else { BLACK };
        canvas.text_centered(
            Rect::new(0, 0, third, view.bar),
            scale,
            "PREV",
            previous_ink,
        );
        let label = format!("BACK {}/{}", page.page + 1, total);
        canvas.text_centered(Rect::new(third, 0, third, view.bar), scale, &label, BLACK);
        canvas.text_centered(
            Rect::new(third * 2, 0, view.width - third * 2, view.bar),
            scale,
            "NEXT",
            next_ink,
        );
    }
    let x = geo.xoffset + (view.width - page.width) / 2;
    let y = geo.yoffset + view.bar + (view.height - view.bar - page.height) / 2;
    for (row, pixels) in page.pixels.chunks_exact(page.width as usize).enumerate() {
        let start = (y as usize + row) * geo.line_length as usize + x as usize;
        let target = &mut fb[start..start + pixels.len()];
        if view.invert {
            for (out, &value) in target.iter_mut().zip(pixels) {
                *out = !value;
            }
        } else {
            target.copy_from_slice(pixels);
        }
    }
    Ok(())
}

#[derive(Debug)]
pub enum Notice {
    OpenFailed(String),
    RenderFailed(String),
    DisplayFailed(String),
    SaveFailed(String),
    CloseExhausted(String),
    SaveComplete(SaveStatus),
    Closed,
}

#[derive(Debug)]
pub enum Presentation {
    Presented,
    Interrupted,
    Failed(String),
}

const MAX_CLOSE_SAVE_FAILURES: u8 = 3;

pub struct ReaderScreen {
    mode: ReaderMode,
    view: Viewport,
    total: u32,
    desired: Option<u32>,
    pending: Option<u32>,
    expected: Option<PageRequestId>,
    leaving: bool,
    suspended: bool,
    confirmed: Option<u32>,
    initial: Option<u32>,
    acknowledging: Option<u32>,
    close_failures: u8,
}

impl ReaderScreen {
    pub fn new(mode: ReaderMode, view: Viewport) -> Self {
        Self {
            mode,
            view,
            total: 0,
            desired: None,
            pending: None,
            expected: None,
            leaving: false,
            suspended: false,
            confirmed: None,
            initial: None,
            acknowledging: None,
            close_failures: 0,
        }
    }

    pub fn action(&mut self, action: Action) -> Result<(), ModeError> {
        if self.suspended {
            return Ok(());
        }
        if action == Action::Home {
            return self.leave();
        }
        if self.leaving || self.mode.state() != ModeState::Active {
            return Ok(());
        }
        let Some(current) = self.desired else {
            return Ok(());
        };
        let target = match action {
            Action::Previous => current.saturating_sub(1),
            Action::Next => current.saturating_add(1).min(self.total.saturating_sub(1)),
            Action::Home => unreachable!(),
        };
        if target != current {
            self.desired = Some(target);
            self.pending = Some(target);
        }
        Ok(())
    }

    pub fn suspend(&mut self) {
        self.suspended = true;
        self.pending = None;
        self.expected = None;
        self.mode.suspend_work();
    }

    pub fn resume(&mut self) {
        if !self.suspended || self.leaving {
            return;
        }
        self.suspended = false;
        self.desired = self.acknowledging.or(self.confirmed).or(self.initial);
        self.pending = self.desired;
    }

    pub fn leave(&mut self) -> Result<(), ModeError> {
        self.mode.leave()?;
        self.leaving = true;
        self.pending = None;
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.mode.state() == ModeState::Closed
    }

    fn dispatch(&mut self) -> Result<(), ModeError> {
        let Some(page) = self.pending else {
            return Ok(());
        };
        if self.leaving || self.suspended {
            return Ok(());
        }
        let (width, height) = self.view.render_box();
        match self.mode.request_page(page, width, height) {
            Ok(request) => {
                self.expected = Some(request);
                self.pending = None;
            }
            Err(ModeError::Coordinator(CoordinatorError::Busy)) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub fn tick(
        &mut self,
        now: Duration,
        mut present: impl FnMut(&PagePixels, u32) -> Result<(), String>,
    ) -> Result<Option<Notice>, ModeError> {
        self.tick_with(now, |pixels, total| match present(pixels, total) {
            Ok(()) => Presentation::Presented,
            Err(error) => Presentation::Failed(error),
        })
    }

    pub fn tick_with(
        &mut self,
        now: Duration,
        mut present: impl FnMut(&PagePixels, u32) -> Presentation,
    ) -> Result<Option<Notice>, ModeError> {
        self.dispatch()?;
        match self.mode.poll(now)? {
            Some(Event::Opened {
                selected_page,
                page_count,
                ..
            }) if !self.leaving => {
                self.total = page_count;
                self.initial = selected_page;
                self.desired = selected_page;
                self.pending = if self.suspended { None } else { selected_page };
                if selected_page.is_none() {
                    self.leave()?;
                    return Ok(Some(Notice::OpenFailed("no safe resume page".into())));
                }
            }
            Some(Event::PageReady { request, pixels }) => {
                if self.leaving
                    || self.suspended
                    || self.expected != Some(request)
                    || self.pending.is_some()
                    || self.desired != Some(pixels.page)
                {
                    self.mode.discard(pixels.token)?;
                } else {
                    match present(&pixels, self.total) {
                        Presentation::Presented => {
                            self.mode.presented(pixels.token)?;
                            self.acknowledging = Some(pixels.page);
                        }
                        Presentation::Interrupted => {
                            self.mode.discard(pixels.token)?;
                            self.suspend();
                        }
                        Presentation::Failed(error) => {
                            self.mode.discard(pixels.token)?;
                            self.leave()?;
                            return Ok(Some(Notice::DisplayFailed(error)));
                        }
                    }
                }
            }
            Some(Event::OpenFailed(error)) => {
                return Ok(Some(Notice::OpenFailed(format!("{error:?}"))));
            }
            Some(Event::RenderFailed { request, error }) if self.expected == Some(request) => {
                if self.pending.is_none() {
                    self.leave()?;
                    return Ok(Some(Notice::RenderFailed(format!("{error:?}"))));
                }
            }
            Some(Event::Presented) => {
                self.confirmed = self.acknowledging.take();
            }
            Some(Event::SaveFailed(error)) => {
                let detail = format!("{error:?}");
                if self.leaving {
                    self.close_failures = self.close_failures.saturating_add(1);
                    if self.close_failures >= MAX_CLOSE_SAVE_FAILURES {
                        return Ok(Some(Notice::CloseExhausted(detail)));
                    }
                }
                return Ok(Some(Notice::SaveFailed(detail)));
            }
            Some(Event::SaveComplete(status)) => {
                self.close_failures = 0;
                return Ok(Some(Notice::SaveComplete(status)));
            }
            Some(Event::Closed) => return Ok(Some(Notice::Closed)),
            Some(Event::AcknowledgeFailed(_) | Event::CloseFailed(_)) => {
                return Err(ModeError::InvalidState);
            }
            _ => {}
        }
        self.dispatch()?;
        Ok(None)
    }

    pub fn abort(self) -> Result<(), String> {
        self.mode
            .abort()
            .map_err(|_| "reader worker panicked during abort".to_owned())
    }

    pub fn shutdown(self) -> Result<(), String> {
        self.mode
            .shutdown()
            .map_err(|_| "reader screen did not close".to_owned())?
            .map_err(|_| "reader worker panicked".to_owned())
    }
}

#[cfg(test)]
mod tests;
