//! Semantic remote navigation (FT.4D.2a).
//!
//! A Roku key becomes a [`RemoteAction`], an intent such as "next in reading order" or "go back".
//! It never becomes a touch coordinate or a system key event. The [`CommandGate`] admits an action
//! only during an explicitly started, authenticated casting session, while Ignite owns the
//! display and input, and only when the key was pressed while the TV was showing the navigation
//! context that is still current on the Kindle. The admitted action then enters Ignite's own
//! navigation: the same reader [`Target`](crate::reader_engine::app::reader_ui::Target), notebook
//! [`UiCommand`] or library action that a local tap produces. So the Kindle stays the single
//! authority for the document, page, position and preferences, and local and remote navigation
//! cannot diverge.
//!
//! Remote actions are read-only with respect to notebook content: NEXT on the last notebook page
//! does not create a page (a local tap may), and nothing here deletes, edits or installs.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::app_ui::UiCommand;

/// A key the receiver forwards. HOME belongs to the Roku and is never forwarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RemoteKey {
    Left,
    Right,
    Rewind,
    FastForward,
    /// `nav1` only.
    Up,
    Down,
    Ok,
    Back,
}

impl RemoteKey {
    /// Parses a KEY frame's `key`. `nav1` keys are accepted only when the session negotiated it.
    pub fn parse(name: &str, nav1: bool) -> Option<Self> {
        let key = match name {
            "left" => Self::Left,
            "right" => Self::Right,
            "rewind" => Self::Rewind,
            "fastforward" => Self::FastForward,
            "up" => Self::Up,
            "down" => Self::Down,
            "ok" => Self::Ok,
            "back" => Self::Back,
            _ => return None,
        };
        (nav1 || !key.is_nav1()).then_some(key)
    }

    pub fn is_nav1(self) -> bool {
        matches!(self, Self::Up | Self::Down | Self::Ok | Self::Back)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    LeftToRight,
    RightToLeft,
}

/// What the user asked for, independent of the key and of the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteAction {
    /// Backward in reading order.
    Previous,
    /// Forward in reading order.
    Next,
    /// Move the focus among selectable items.
    FocusPrevious,
    FocusNext,
    /// Select or activate the focused item.
    Activate,
    /// Navigate back within Ignite.
    Back,
}

/// LEFT/RIGHT follow the reading direction; REWIND/FAST FORWARD are always reading order.
pub fn action_for(key: RemoteKey, direction: Direction) -> RemoteAction {
    let rtl = direction == Direction::RightToLeft;
    match key {
        RemoteKey::Rewind => RemoteAction::Previous,
        RemoteKey::FastForward => RemoteAction::Next,
        RemoteKey::Right if rtl => RemoteAction::Previous,
        RemoteKey::Right => RemoteAction::Next,
        RemoteKey::Left if rtl => RemoteAction::Next,
        RemoteKey::Left => RemoteAction::Previous,
        RemoteKey::Up => RemoteAction::FocusPrevious,
        RemoteKey::Down => RemoteAction::FocusNext,
        RemoteKey::Ok => RemoteAction::Activate,
        RemoteKey::Back => RemoteAction::Back,
    }
}

// ------------------------------------------------------------------------------- surfaces

/// The navigation context Ignite is showing. Its `epoch` changes whenever the context does
/// (another document, the library, a notebook, a different view), never on a page turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// An open book. `controls_open` is true while the reader's controls cover the page.
    Reader {
        direction: Direction,
        controls_open: bool,
    },
    /// An open notebook page (always left to right).
    Notebook { page: usize, page_count: usize },
    /// Books library.
    Library,
    /// Anything else (settings, sync, dialogs): never navigable remotely, never cast.
    Other,
}

impl Surface {
    pub fn direction(self) -> Direction {
        match self {
            Self::Reader { direction, .. } => direction,
            _ => Direction::LeftToRight,
        }
    }
}

/// An admitted action resolved against the current surface, ready for Ignite's navigation.
#[derive(Clone, Debug, PartialEq)]
pub enum Navigation {
    /// Reader: the target a local tap would activate.
    #[cfg(feature = "reader")]
    Reader(crate::reader_engine::app::reader_ui::Target),
    /// Notebook: the UI command a local tap would produce.
    Notebook(UiCommand),
    /// Library: the action a local tap would produce.
    #[cfg(feature = "reader")]
    Library(crate::reader_engine::app::library::LibraryAction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Casting is off (feature compiled out, experiment disabled or no session started).
    NoSession,
    /// The command came from another (ended or replaced) session.
    WrongSession,
    /// Ignite does not own the display and input (sleep, USB, another app in front).
    NoDisplayOwnership,
    /// The TV showed nothing, or something from an earlier navigation context.
    Stale,
    /// Too many commands are already waiting.
    QueueFull,
    /// The current surface has no remote meaning for this action yet.
    Unsupported,
    /// The action would change notebook content (e.g. NEXT creating a page).
    WouldModify,
    /// At the first or last page already.
    AtBoundary,
}

/// Maps an action onto the surface's own navigation. Pure: callers activate the result through
/// the same path as a local tap.
pub fn resolve(action: RemoteAction, surface: Surface) -> Result<Navigation, Refusal> {
    match surface {
        Surface::Other => Err(Refusal::Unsupported),
        Surface::Notebook { page, page_count } => match action {
            RemoteAction::Previous if page == 0 => Err(Refusal::AtBoundary),
            RemoteAction::Previous => Ok(Navigation::Notebook(UiCommand::PreviousPage)),
            // Local NEXT on the last page may create one; the remote is read-only.
            RemoteAction::Next if page + 1 >= page_count => Err(Refusal::WouldModify),
            RemoteAction::Next => Ok(Navigation::Notebook(UiCommand::NextPage)),
            RemoteAction::Back => Ok(Navigation::Notebook(UiCommand::GoHome)),
            RemoteAction::FocusPrevious | RemoteAction::FocusNext | RemoteAction::Activate => {
                Err(Refusal::Unsupported)
            }
        },
        #[cfg(feature = "reader")]
        Surface::Reader { controls_open, .. } => {
            use crate::reader_engine::app::reader_ui::Target;
            match (action, controls_open) {
                (RemoteAction::Previous, false) => Ok(Navigation::Reader(Target::TurnPrevious)),
                (RemoteAction::Next, false) => Ok(Navigation::Reader(Target::TurnNext)),
                // BACK first closes the controls, then returns to the library (position saved).
                (RemoteAction::Back, true) => Ok(Navigation::Reader(Target::Dismiss)),
                (RemoteAction::Back, false) => Ok(Navigation::Reader(Target::Books)),
                // Remote focus inside the reader controls is a later phase.
                _ => Err(Refusal::Unsupported),
            }
        }
        #[cfg(feature = "reader")]
        Surface::Library => {
            use crate::reader_engine::app::library::LibraryAction;
            match action {
                RemoteAction::Previous => Ok(Navigation::Library(LibraryAction::Previous)),
                RemoteAction::Next => Ok(Navigation::Library(LibraryAction::Next)),
                RemoteAction::Back => Ok(Navigation::Library(LibraryAction::Notebooks)),
                // Remote browsing (focus, open) needs a rendered TV surface: a later phase.
                _ => Err(Refusal::Unsupported),
            }
        }
        #[cfg(not(feature = "reader"))]
        Surface::Reader { .. } | Surface::Library => Err(Refusal::Unsupported),
    }
}

// ------------------------------------------------------------------------------- gate

/// A verified KEY frame from the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteCommand {
    /// The session the frame authenticated under.
    pub session: u64,
    pub key: RemoteKey,
    /// The `seq` of the PAGE the TV was showing when the key was pressed (0: none).
    pub shown: u32,
}

/// How many sent pages the gate remembers, to know which context the TV was showing.
const PAGE_MEMORY: usize = 16;
/// Admitted commands waiting for the UI loop; older ones are dropped beyond this.
pub const COMMAND_QUEUE: usize = 8;
/// A command older than this when the loop gets to it is stale.
pub const COMMAND_TTL: Duration = Duration::from_secs(2);

/// Admission state, owned by the UI thread. Local navigation calls [`Self::enter`] whenever the
/// navigation context changes, so commands pressed against the old context are refused.
#[derive(Debug)]
pub struct CommandGate {
    session: Option<u64>,
    epoch: u64,
    surface: Surface,
    owns_display: bool,
    /// (page seq, epoch) of recently sent pages.
    sent: VecDeque<(u32, u64)>,
    queue: VecDeque<(Instant, RemoteCommand)>,
}

impl Default for CommandGate {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandGate {
    pub fn new() -> Self {
        Self {
            session: None,
            epoch: 1,
            surface: Surface::Other,
            owns_display: false,
            sent: VecDeque::new(),
            queue: VecDeque::new(),
        }
    }

    /// An authenticated session the user explicitly started. Replaces any previous one.
    pub fn begin(&mut self, session: u64) {
        self.session = Some(session);
        self.sent.clear();
        self.queue.clear();
    }

    /// The session ended (BYE, error, timeout, user stop, Exit).
    pub fn end(&mut self) {
        self.session = None;
        self.sent.clear();
        self.queue.clear();
    }

    pub fn session(&self) -> Option<u64> {
        self.session
    }

    /// Display and input ownership. Losing it drops every waiting command.
    pub fn set_display_owned(&mut self, owned: bool) {
        if !owned {
            self.queue.clear();
        }
        self.owns_display = owned;
    }

    /// The navigation context changed (local or remote): commands from before are stale.
    pub fn enter(&mut self, surface: Surface) {
        self.epoch += 1;
        self.surface = surface;
        self.queue.clear();
    }

    /// The same context with updated details (notebook page, reader controls): no epoch change,
    /// so a run of page turns keeps working.
    pub fn update(&mut self, surface: Surface) {
        self.surface = surface;
    }

    pub fn owns_display(&self) -> bool {
        self.owns_display
    }

    pub fn surface(&self) -> Surface {
        self.surface
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Records a PAGE the transport sent with this `seq`, captured under `epoch` (the epoch when
    /// the page was submitted: a page from a context left meanwhile never admits keys).
    pub fn page_sent(&mut self, seq: u32, epoch: u64) {
        if self.sent.len() == PAGE_MEMORY {
            self.sent.pop_front();
        }
        self.sent.push_back((seq, epoch));
    }

    /// Checks a command and queues it for [`Self::next`].
    pub fn offer(&mut self, command: RemoteCommand, now: Instant) -> Result<(), Refusal> {
        self.check(command)?;
        if self.queue.len() >= COMMAND_QUEUE {
            return Err(Refusal::QueueFull);
        }
        self.queue.push_back((now, command));
        Ok(())
    }

    fn check(&self, command: RemoteCommand) -> Result<(), Refusal> {
        let Some(session) = self.session else {
            return Err(Refusal::NoSession);
        };
        if command.session != session {
            return Err(Refusal::WrongSession);
        }
        if !self.owns_display {
            return Err(Refusal::NoDisplayOwnership);
        }
        let seen = self
            .sent
            .iter()
            .rev()
            .find(|(seq, _)| *seq == command.shown)
            .map(|(_, epoch)| *epoch);
        if command.shown == 0 || seen != Some(self.epoch) {
            return Err(Refusal::Stale);
        }
        Ok(())
    }

    /// The next admitted action, resolved against the surface as it is now. Commands that went
    /// stale while waiting (context, session or ownership changed, or too old) are skipped.
    pub fn next(&mut self, now: Instant) -> Option<Result<Navigation, Refusal>> {
        let (at, command) = self.queue.pop_front()?;
        if now.saturating_duration_since(at) > COMMAND_TTL {
            return Some(Err(Refusal::Stale));
        }
        if let Err(refusal) = self.check(command) {
            return Some(Err(refusal));
        }
        let action = action_for(command.key, self.surface.direction());
        Some(resolve(action, self.surface))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [RemoteKey; 8] = [
        RemoteKey::Left,
        RemoteKey::Right,
        RemoteKey::Rewind,
        RemoteKey::FastForward,
        RemoteKey::Up,
        RemoteKey::Down,
        RemoteKey::Ok,
        RemoteKey::Back,
    ];

    #[test]
    fn keys_parse_and_nav1_keys_need_the_capability() {
        for (name, key) in [
            ("left", RemoteKey::Left),
            ("right", RemoteKey::Right),
            ("rewind", RemoteKey::Rewind),
            ("fastforward", RemoteKey::FastForward),
        ] {
            assert_eq!(RemoteKey::parse(name, false), Some(key));
            assert_eq!(RemoteKey::parse(name, true), Some(key));
        }
        for name in ["up", "down", "ok", "back"] {
            assert_eq!(RemoteKey::parse(name, false), None, "{name} without nav1");
            assert!(RemoteKey::parse(name, true).is_some(), "{name} with nav1");
        }
        for name in ["home", "OK", "", "select", "play"] {
            assert_eq!(RemoteKey::parse(name, true), None, "{name}");
        }
    }

    #[test]
    fn reading_direction_mirrors_left_and_right_only() {
        use RemoteAction::*;
        let ltr = Direction::LeftToRight;
        let rtl = Direction::RightToLeft;
        assert_eq!(action_for(RemoteKey::Right, ltr), Next);
        assert_eq!(action_for(RemoteKey::Left, ltr), Previous);
        assert_eq!(action_for(RemoteKey::Right, rtl), Previous);
        assert_eq!(action_for(RemoteKey::Left, rtl), Next);
        for direction in [ltr, rtl] {
            assert_eq!(action_for(RemoteKey::FastForward, direction), Next);
            assert_eq!(action_for(RemoteKey::Rewind, direction), Previous);
            assert_eq!(action_for(RemoteKey::Up, direction), FocusPrevious);
            assert_eq!(action_for(RemoteKey::Down, direction), FocusNext);
            assert_eq!(action_for(RemoteKey::Ok, direction), Activate);
            assert_eq!(action_for(RemoteKey::Back, direction), Back);
        }
    }

    #[test]
    fn notebook_navigation_is_read_only() {
        let middle = Surface::Notebook {
            page: 1,
            page_count: 3,
        };
        assert_eq!(
            resolve(RemoteAction::Next, middle),
            Ok(Navigation::Notebook(UiCommand::NextPage))
        );
        assert_eq!(
            resolve(RemoteAction::Previous, middle),
            Ok(Navigation::Notebook(UiCommand::PreviousPage))
        );
        assert_eq!(
            resolve(RemoteAction::Back, middle),
            Ok(Navigation::Notebook(UiCommand::GoHome))
        );
        let last = Surface::Notebook {
            page: 2,
            page_count: 3,
        };
        assert_eq!(resolve(RemoteAction::Next, last), Err(Refusal::WouldModify));
        let first = Surface::Notebook {
            page: 0,
            page_count: 3,
        };
        assert_eq!(
            resolve(RemoteAction::Previous, first),
            Err(Refusal::AtBoundary)
        );
        // No remote action on any surface yields a content-changing command.
        for surface in [middle, last, first, Surface::Other, Surface::Library] {
            for key in ALL {
                let action = action_for(key, Direction::LeftToRight);
                if let Ok(Navigation::Notebook(command)) = resolve(action, surface) {
                    assert!(
                        matches!(
                            command,
                            UiCommand::NextPage | UiCommand::PreviousPage | UiCommand::GoHome
                        ),
                        "{command:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn other_surfaces_are_never_remotely_navigable() {
        for key in ALL {
            assert_eq!(
                resolve(action_for(key, Direction::LeftToRight), Surface::Other),
                Err(Refusal::Unsupported)
            );
        }
    }

    #[cfg(feature = "reader")]
    #[test]
    fn reader_actions_are_the_targets_of_local_taps() {
        use crate::reader_engine::app::reader_ui::Target;
        let reading = |direction| Surface::Reader {
            direction,
            controls_open: false,
        };
        let ltr = reading(Direction::LeftToRight);
        let rtl = reading(Direction::RightToLeft);
        let target = |key, surface: Surface| resolve(action_for(key, surface.direction()), surface);
        assert_eq!(
            target(RemoteKey::Right, ltr),
            Ok(Navigation::Reader(Target::TurnNext))
        );
        assert_eq!(
            target(RemoteKey::Right, rtl),
            Ok(Navigation::Reader(Target::TurnPrevious))
        );
        assert_eq!(
            target(RemoteKey::Left, rtl),
            Ok(Navigation::Reader(Target::TurnNext))
        );
        assert_eq!(
            target(RemoteKey::FastForward, rtl),
            Ok(Navigation::Reader(Target::TurnNext))
        );
        assert_eq!(
            target(RemoteKey::Back, ltr),
            Ok(Navigation::Reader(Target::Books))
        );
        let controls = Surface::Reader {
            direction: Direction::LeftToRight,
            controls_open: true,
        };
        assert_eq!(
            target(RemoteKey::Back, controls),
            Ok(Navigation::Reader(Target::Dismiss))
        );
        // Turning pages under open controls would act on a page the user cannot see.
        assert_eq!(
            target(RemoteKey::Right, controls),
            Err(Refusal::Unsupported)
        );
        assert_eq!(target(RemoteKey::Ok, ltr), Err(Refusal::Unsupported));
        use crate::reader_engine::app::library::LibraryAction;
        assert_eq!(
            target(RemoteKey::Right, Surface::Library),
            Ok(Navigation::Library(LibraryAction::Next))
        );
        assert_eq!(
            target(RemoteKey::Back, Surface::Library),
            Ok(Navigation::Library(LibraryAction::Notebooks))
        );
        assert_eq!(
            target(RemoteKey::Ok, Surface::Library),
            Err(Refusal::Unsupported)
        );
    }

    fn reading_gate() -> (CommandGate, Instant) {
        let mut gate = CommandGate::new();
        gate.begin(7);
        gate.set_display_owned(true);
        gate.enter(Surface::Notebook {
            page: 1,
            page_count: 5,
        });
        gate.page_sent(1, gate.epoch());
        (gate, Instant::now())
    }

    fn command(key: RemoteKey, shown: u32) -> RemoteCommand {
        RemoteCommand {
            session: 7,
            key,
            shown,
        }
    }

    #[test]
    fn commands_need_a_session_ownership_and_the_current_context() {
        let now = Instant::now();
        let mut gate = CommandGate::new();
        assert_eq!(
            gate.offer(command(RemoteKey::Right, 1), now),
            Err(Refusal::NoSession)
        );
        let (mut gate, now) = reading_gate();
        assert_eq!(
            gate.offer(
                RemoteCommand {
                    session: 6,
                    ..command(RemoteKey::Right, 1)
                },
                now
            ),
            Err(Refusal::WrongSession)
        );
        assert_eq!(
            gate.offer(command(RemoteKey::Right, 0), now),
            Err(Refusal::Stale)
        );
        assert_eq!(
            gate.offer(command(RemoteKey::Right, 9), now),
            Err(Refusal::Stale)
        );
        gate.set_display_owned(false);
        assert_eq!(
            gate.offer(command(RemoteKey::Right, 1), now),
            Err(Refusal::NoDisplayOwnership)
        );
        gate.set_display_owned(true);
        assert_eq!(gate.offer(command(RemoteKey::Right, 1), now), Ok(()));
        assert_eq!(
            gate.next(now),
            Some(Ok(Navigation::Notebook(UiCommand::NextPage)))
        );
        assert_eq!(gate.next(now), None);
    }

    #[test]
    fn page_turns_stay_valid_across_pages_but_not_across_contexts() {
        let (mut gate, now) = reading_gate();
        // A local or remote page turn updates the details only: keys pressed on page 1 still apply.
        gate.update(Surface::Notebook {
            page: 2,
            page_count: 5,
        });
        gate.page_sent(2, gate.epoch());
        assert_eq!(gate.offer(command(RemoteKey::Right, 1), now), Ok(()));
        assert_eq!(gate.offer(command(RemoteKey::Right, 2), now), Ok(()));
        // The user taps BOOKS on the Kindle: queued and older commands are now stale.
        gate.enter(Surface::Other);
        assert_eq!(gate.next(now), None, "entering a context clears the queue");
        assert_eq!(
            gate.offer(command(RemoteKey::Right, 2), now),
            Err(Refusal::Stale)
        );
        // A command queued before ownership is lost never runs.
        gate.enter(Surface::Notebook {
            page: 0,
            page_count: 5,
        });
        gate.page_sent(3, gate.epoch());
        assert_eq!(gate.offer(command(RemoteKey::Right, 3), now), Ok(()));
        gate.set_display_owned(false);
        assert_eq!(gate.next(now), None);
    }

    #[test]
    fn a_new_session_rejects_the_previous_one_and_queues_are_bounded() {
        let (mut gate, now) = reading_gate();
        for _ in 0..COMMAND_QUEUE {
            assert_eq!(gate.offer(command(RemoteKey::Right, 1), now), Ok(()));
        }
        assert_eq!(
            gate.offer(command(RemoteKey::Right, 1), now),
            Err(Refusal::QueueFull)
        );
        gate.begin(8);
        assert_eq!(gate.next(now), None, "a new session starts empty");
        gate.page_sent(1, gate.epoch());
        assert_eq!(
            gate.offer(command(RemoteKey::Right, 1), now),
            Err(Refusal::WrongSession)
        );
        gate.end();
        assert_eq!(
            gate.offer(
                RemoteCommand {
                    session: 8,
                    ..command(RemoteKey::Right, 1)
                },
                now
            ),
            Err(Refusal::NoSession)
        );
    }

    #[test]
    fn commands_expire_while_waiting_and_resolve_against_the_current_surface() {
        let (mut gate, now) = reading_gate();
        assert_eq!(gate.offer(command(RemoteKey::Right, 1), now), Ok(()));
        assert_eq!(
            gate.next(now + COMMAND_TTL + Duration::from_millis(1)),
            Some(Err(Refusal::Stale))
        );
        // Two queued NEXTs; a local tap reached the last page in between: the second refuses
        // instead of creating a page.
        assert_eq!(gate.offer(command(RemoteKey::Right, 1), now), Ok(()));
        assert_eq!(gate.offer(command(RemoteKey::Right, 1), now), Ok(()));
        assert_eq!(
            gate.next(now),
            Some(Ok(Navigation::Notebook(UiCommand::NextPage)))
        );
        gate.update(Surface::Notebook {
            page: 4,
            page_count: 5,
        });
        assert_eq!(gate.next(now), Some(Err(Refusal::WouldModify)));
    }
}
