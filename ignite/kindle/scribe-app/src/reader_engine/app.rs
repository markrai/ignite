use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use super::coordinator::{CoordinatorError, Event, ReaderCoordinator, SavePolicy};
use super::fixed::Frame;
use super::session::PageLayout;
use super::worker::{DisplayToken, PageRequestId};

pub const DEFAULT_READER_ROOT: &str = "/mnt/us/ignite-reader";

#[derive(Clone, Debug)]
pub struct ReaderPaths {
    books: PathBuf,
    positions: PathBuf,
}

impl ReaderPaths {
    pub fn new(root: &Path, protected: &[&Path]) -> Result<Self, String> {
        let root = checked_directory(root, false)?;
        for path in protected {
            let path = checked_directory(path, true)?;
            if root.starts_with(&path) || path.starts_with(&root) {
                return Err("reader root overlaps protected application storage".into());
            }
        }
        let books = checked_directory(&root.join("books"), false)?;
        let positions = checked_directory(&root.join("positions"), true)?;
        Ok(Self { books, positions })
    }

    pub fn book(&self, name: &Path) -> Result<PathBuf, String> {
        let mut components = name.components();
        let Some(Component::Normal(leaf)) = components.next() else {
            return Err("reader book must be a single filename".into());
        };
        if components.next().is_some() || name.as_os_str() != leaf {
            return Err("reader book must be a single filename".into());
        }
        Ok(self.books.join(leaf))
    }

    pub fn books(&self) -> &Path {
        &self.books
    }

    pub fn preferences_path(&self) -> Result<PathBuf, String> {
        let parent = self.books.parent().ok_or("missing reader root")?;
        let root = checked_directory(parent, false)?;
        Ok(root.join("reading-preferences-v1.json"))
    }

    pub fn preview_cache(&self) -> Result<PathBuf, String> {
        let parent = self.books.parent().ok_or("missing reader root")?;
        let cache = parent.join("preview-cache-v1");
        checked_directory(&cache, true)?;
        match fs::create_dir(&cache) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
        checked_directory(&cache, false)
    }

    pub fn positions(&self) -> &Path {
        &self.positions
    }
}

#[cfg(unix)]
pub(crate) fn validate_display_state_roots(
    device: Option<&Path>,
    sync: Option<&Path>,
    data: &Path,
    production: &[&Path],
) -> Result<(), String> {
    let device = device.ok_or("reader display requires an explicit --device-dir")?;
    let device = checked_directory(device, false)?;
    let mut protected = vec![checked_directory(data, true)?];
    for path in production {
        protected.push(checked_directory(path, true)?);
    }
    let overlaps = |path: &Path, other: &Path| path.starts_with(other) || other.starts_with(path);
    if protected.iter().any(|path| overlaps(&device, path)) {
        return Err("reader device directory overlaps protected storage".into());
    }
    if let Some(sync) = sync {
        let sync = checked_directory(sync, false)?;
        if overlaps(&sync, &device) || protected.iter().any(|path| overlaps(&sync, path)) {
            return Err("reader sync directory overlaps protected storage".into());
        }
    }
    Ok(())
}

fn checked_directory(path: &Path, may_be_missing: bool) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("reader and protected storage roots must be absolute".into());
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir | Component::CurDir => {
                return Err("storage root contains a relative component".into());
            }
            _ => current.push(component.as_os_str()),
        }
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Err(error) if may_be_missing && error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => return Err(format!("unsafe storage directory: {}", current.display())),
            Err(error) => return Err(format!("storage directory {}: {error}", current.display())),
        }
    }
    Ok(current)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeState {
    Closed,
    Opening,
    Active,
    Leaving,
    Faulted,
}

#[derive(Debug)]
pub enum ModeError {
    Path(String),
    Coordinator(CoordinatorError),
    InvalidState,
}

impl From<CoordinatorError> for ModeError {
    fn from(error: CoordinatorError) -> Self {
        Self::Coordinator(error)
    }
}

pub struct ReaderMode {
    paths: ReaderPaths,
    coordinator: ReaderCoordinator,
    state: ModeState,
}

impl ReaderMode {
    pub fn start(paths: ReaderPaths, policy: SavePolicy) -> std::io::Result<Self> {
        Ok(Self {
            paths,
            coordinator: ReaderCoordinator::start(policy)?,
            state: ModeState::Closed,
        })
    }

    pub fn state(&self) -> ModeState {
        self.state
    }

    pub fn enter(&mut self, name: &Path, layout: PageLayout) -> Result<(), ModeError> {
        if self.state != ModeState::Closed {
            return Err(ModeError::InvalidState);
        }
        let book = self.paths.book(name).map_err(ModeError::Path)?;
        self.coordinator
            .open(book, self.paths.positions().to_path_buf(), layout)?;
        self.state = ModeState::Opening;
        Ok(())
    }

    fn require_active(&self) -> Result<(), ModeError> {
        if self.state == ModeState::Active {
            Ok(())
        } else {
            Err(ModeError::InvalidState)
        }
    }

    pub fn request_page(
        &mut self,
        page: u32,
        width: u32,
        height: u32,
    ) -> Result<PageRequestId, ModeError> {
        self.request_framed_page(page, width, height, Frame::FIT)
    }

    /// Requests page `page` framed by `frame` (fixed layouts, FT.4B).
    pub fn request_framed_page(
        &mut self,
        page: u32,
        width: u32,
        height: u32,
        frame: Frame,
    ) -> Result<PageRequestId, ModeError> {
        self.require_active()?;
        Ok(self
            .coordinator
            .request_framed_page(page, width, height, frame)?)
    }

    /// Re-lays out the open book (see [`ReaderCoordinator::relayout`]); `Busy` until idle.
    pub fn relayout(&mut self, layout: PageLayout) -> Result<(), ModeError> {
        self.require_active()?;
        Ok(self.coordinator.relayout(layout)?)
    }

    /// Cancels outstanding page work and makes a pending position save due now.
    pub fn quiesce(&mut self) {
        self.coordinator.cancel_page();
        self.coordinator.request_flush();
    }

    pub fn suspend_work(&mut self) {
        self.coordinator.cancel_page();
        self.coordinator.request_flush();
    }

    pub fn abort(self) -> std::thread::Result<()> {
        self.coordinator.abort()
    }

    pub fn presented(&mut self, token: DisplayToken) -> Result<(), ModeError> {
        self.require_active()?;
        Ok(self.coordinator.presented(token)?)
    }

    pub fn discard(&mut self, token: DisplayToken) -> Result<(), ModeError> {
        self.require_active()?;
        Ok(self.coordinator.discard(token)?)
    }

    pub fn leave(&mut self) -> Result<(), ModeError> {
        match self.state {
            ModeState::Closed | ModeState::Leaving => return Ok(()),
            ModeState::Faulted => return Err(ModeError::InvalidState),
            ModeState::Opening => {}
            ModeState::Active => self.coordinator.request_close()?,
        }
        self.state = ModeState::Leaving;
        Ok(())
    }

    pub fn poll(&mut self, now: Duration) -> Result<Option<Event>, ModeError> {
        let event = match self.coordinator.poll(now) {
            Ok(event) => event,
            Err(error) => {
                if error != CoordinatorError::ClockReversed {
                    self.state = ModeState::Faulted;
                }
                return Err(error.into());
            }
        };
        match &event {
            Some(Event::Opened { .. }) if self.state == ModeState::Leaving => {
                if let Err(error) = self.coordinator.request_close() {
                    self.state = ModeState::Faulted;
                    return Err(error.into());
                }
            }
            Some(Event::Opened { .. }) => self.state = ModeState::Active,
            Some(Event::OpenFailed(_) | Event::Closed) => self.state = ModeState::Closed,
            Some(Event::AcknowledgeFailed(_) | Event::CloseFailed(_)) => {
                self.state = ModeState::Faulted;
            }
            _ => {}
        }
        Ok(event)
    }

    pub fn shutdown(self) -> Result<std::thread::Result<()>, Box<Self>> {
        if self.state != ModeState::Closed {
            return Err(Box::new(self));
        }
        match self.coordinator.shutdown() {
            Ok(result) => Ok(result),
            Err(coordinator) => Err(Box::new(Self {
                paths: self.paths,
                coordinator: *coordinator,
                state: ModeState::Faulted,
            })),
        }
    }
}

#[cfg(unix)]
pub mod diagnostic;
pub mod display;
pub mod gesture;
pub mod label;
pub mod library;
pub mod preferences;
pub mod reader_ui;
pub mod settings;

#[cfg(test)]
mod tests;
