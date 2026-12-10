//! Replica-local application preferences (never synchronized as notebook content).
//!
//! Side-button action is a stable enum. Malformed, unknown, or missing files fail closed to
//! [`SideButtonAction::NavigationUndo`] (the shipped default).
//!
//! [`Experiments`] (FT.4D.2a) are opt-in switches for features compiled only into experimental
//! builds. They default to off, a file without them loads as all off, and older builds ignore
//! the field. Saving one preference keeps the others.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sync_local::DEFAULT_REPLICA_STATE_DIR;

pub const PREFERENCES_FILE: &str = "preferences.json";
const PREFERENCES_VERSION: u32 = 1;

/// What a BTN_STYLUS + Pen Down contact does on a notebook page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideButtonAction {
    /// Existing F2/F4 zone nav + center undo. Default for new and malformed installs.
    #[default]
    NavigationUndo,
    /// Capture the tap point and open the link-target picker.
    CreateLink,
}

/// Opt-in experiments. Each is honoured only by builds that compile the experiment in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Experiments {
    /// Ignite TV casting with Roku remote navigation (`experimental_roku_cast` builds).
    #[serde(default)]
    pub roku_cast: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PreferencesFile {
    v: u32,
    side_button: SideButtonAction,
    #[serde(default, skip_serializing_if = "is_default")]
    experiments: Experiments,
}

fn is_default(experiments: &Experiments) -> bool {
    *experiments == Experiments::default()
}

impl Default for PreferencesFile {
    fn default() -> Self {
        Self {
            v: PREFERENCES_VERSION,
            side_button: SideButtonAction::NavigationUndo,
            experiments: Experiments::default(),
        }
    }
}

/// Path for the replica-local preferences file.
///
/// `{sync-dir}/preferences.json` when outbound sync has a state dir, else
/// `{device-dir}/preferences.json` in product mode, else the Kindle app state directory.
pub fn preferences_path(sync_dir: Option<&Path>, device_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = sync_dir {
        return dir.join(PREFERENCES_FILE);
    }
    if let Some(dir) = device_dir {
        return dir.join(PREFERENCES_FILE);
    }
    PathBuf::from(DEFAULT_REPLICA_STATE_DIR).join(PREFERENCES_FILE)
}

/// Load the side-button action. Missing/unreadable/malformed → default.
pub fn load_side_button(path: &Path) -> SideButtonAction {
    load(path).side_button
}

fn load(path: &Path) -> PreferencesFile {
    let Ok(raw) = fs::read_to_string(path) else {
        return PreferencesFile::default();
    };
    parse_bytes(raw.as_bytes())
}

fn parse_bytes(raw: &[u8]) -> PreferencesFile {
    let Ok(file) = serde_json::from_slice::<PreferencesFile>(raw) else {
        return PreferencesFile::default();
    };
    if file.v != PREFERENCES_VERSION {
        return PreferencesFile::default();
    }
    file
}

/// Load the experiments. Missing/unreadable/malformed → all off.
pub fn load_experiments(path: &Path) -> Experiments {
    load(path).experiments
}

/// Persist `side_button`, keeping the other preferences.
pub fn save_side_button(path: &Path, action: SideButtonAction) -> Result<(), String> {
    save(
        path,
        PreferencesFile {
            side_button: action,
            ..load(path)
        },
    )
}

/// Persist `experiments`, keeping the other preferences.
pub fn save_experiments(path: &Path, experiments: Experiments) -> Result<(), String> {
    save(
        path,
        PreferencesFile {
            experiments,
            ..load(path)
        },
    )
}

/// Like [`apply_side_button`]: the active value changes only when the write succeeds.
pub fn apply_experiments(
    previous: Experiments,
    path: &Path,
    next: Experiments,
) -> (Experiments, Option<String>) {
    match save_experiments(path, next) {
        Ok(()) => (next, None),
        Err(e) => (previous, Some(e)),
    }
}

fn save(path: &Path, file: PreferencesFile) -> Result<(), String> {
    let file = PreferencesFile {
        v: PREFERENCES_VERSION,
        ..file
    };
    let bytes = serde_json::to_vec_pretty(&file).map_err(|e| e.to_string())?;
    let dir = path.parent().unwrap_or(path);
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!("{PREFERENCES_FILE}.tmp"));
    {
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Result of trying to make `next` the durable side-button action.
///
/// The active action changes only when the file write succeeds. A failure keeps
/// `previous` and carries the I/O error for the Settings error dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideButtonUpdate {
    pub action: SideButtonAction,
    pub error: Option<String>,
}

pub fn apply_side_button(
    previous: SideButtonAction,
    path: &Path,
    next: SideButtonAction,
) -> SideButtonUpdate {
    match save_side_button(path, next) {
        Ok(()) => SideButtonUpdate {
            action: next,
            error: None,
        },
        Err(e) => SideButtonUpdate {
            action: previous,
            error: Some(e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("scribe-prefs-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join(PREFERENCES_FILE)
    }

    #[test]
    fn missing_file_is_navigation_undo() {
        let p = temp_path("missing");
        assert_eq!(load_side_button(&p), SideButtonAction::NavigationUndo);
    }

    #[test]
    fn persist_round_trip_and_restore_default() {
        let p = temp_path("round");
        save_side_button(&p, SideButtonAction::CreateLink).unwrap();
        assert_eq!(load_side_button(&p), SideButtonAction::CreateLink);
        save_side_button(&p, SideButtonAction::NavigationUndo).unwrap();
        assert_eq!(load_side_button(&p), SideButtonAction::NavigationUndo);
        let _ = fs::remove_file(&p);
        let _ = fs::remove_dir(p.parent().unwrap());
    }

    #[test]
    fn malformed_and_unknown_fail_to_default() {
        assert_eq!(
            parse_bytes(b"not json").side_button,
            SideButtonAction::NavigationUndo
        );
        assert_eq!(
            parse_bytes(br#"{"v":1,"side_button":"teleport"}"#).side_button,
            SideButtonAction::NavigationUndo
        );
        assert_eq!(
            parse_bytes(br#"{"v":99,"side_button":"create_link"}"#).side_button,
            SideButtonAction::NavigationUndo
        );
        assert_eq!(
            parse_bytes(br#"{"v":1}"#).side_button,
            SideButtonAction::NavigationUndo
        );
    }

    #[test]
    fn persistence_failure_keeps_the_previous_action() {
        let dir =
            std::env::temp_dir().join(format!("scribe-prefs-{}-{}", std::process::id(), "fail"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let good = dir.join(PREFERENCES_FILE);
        save_side_button(&good, SideButtonAction::CreateLink).unwrap();
        let blocker = dir.join("not-a-directory");
        fs::write(&blocker, b"x").unwrap();
        let bad = blocker.join(PREFERENCES_FILE);
        let update = apply_side_button(
            SideButtonAction::CreateLink,
            &bad,
            SideButtonAction::NavigationUndo,
        );
        assert_eq!(update.action, SideButtonAction::CreateLink);
        assert!(update.error.is_some());
        assert_eq!(load_side_button(&good), SideButtonAction::CreateLink);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn experiments_default_off_and_survive_side_button_saves() {
        let p = temp_path("experiments");
        assert_eq!(load_experiments(&p), Experiments::default());
        assert!(!load_experiments(&p).roku_cast);
        // A file written by an earlier build (no experiments) loads as all off.
        fs::write(&p, br#"{"v":1,"side_button":"create_link"}"#).unwrap();
        assert!(!load_experiments(&p).roku_cast);
        assert_eq!(load_side_button(&p), SideButtonAction::CreateLink);
        let on = Experiments { roku_cast: true };
        save_experiments(&p, on).unwrap();
        assert_eq!(load_side_button(&p), SideButtonAction::CreateLink, "kept");
        save_side_button(&p, SideButtonAction::NavigationUndo).unwrap();
        assert_eq!(load_experiments(&p), on, "kept across a side-button save");
        // Earlier builds read the same version and ignore the extra field.
        let raw = fs::read(&p).unwrap();
        #[derive(Deserialize)]
        struct Earlier {
            v: u32,
            side_button: SideButtonAction,
        }
        let earlier: Earlier = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            (earlier.v, earlier.side_button),
            (1, SideButtonAction::NavigationUndo)
        );
        // Malformed experiments fail the whole file closed, like any malformed preference.
        assert_eq!(
            parse_bytes(
                br#"{"v":1,"side_button":"create_link","experiments":{"roku_cast":"yes"}}"#
            ),
            PreferencesFile::default()
        );
        // Turning the experiment off writes no experiments field at all.
        save_experiments(&p, Experiments::default()).unwrap();
        assert!(!String::from_utf8(fs::read(&p).unwrap())
            .unwrap()
            .contains("experiments"));
        let (kept, error) =
            apply_experiments(on, &p.join("not-a-dir").join("x"), Experiments::default());
        assert_eq!(kept, on);
        assert!(error.is_some());
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn path_prefers_sync_dir_then_device_dir() {
        let sync = Path::new("/tmp/sync");
        let device = Path::new("/tmp/device");
        assert_eq!(
            preferences_path(Some(sync), Some(device)),
            sync.join(PREFERENCES_FILE)
        );
        assert_eq!(
            preferences_path(None, Some(device)),
            device.join(PREFERENCES_FILE)
        );
        assert_eq!(
            preferences_path(None, None),
            PathBuf::from(DEFAULT_REPLICA_STATE_DIR).join(PREFERENCES_FILE)
        );
    }
}
