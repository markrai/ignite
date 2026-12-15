//! The Kindle's Ignite TV pairings: its sender id and one key per receiver id (never per
//! address). JSON, mode 0600, written atomically, bounded. Keys never reach a log or the TV.
//!
//! Each pairing also remembers the private-LAN address the receiver last answered on (FT.4D.2b),
//! only so the receiver list can offer it before (or without) discovery. The address is a hint:
//! keys are still chosen by the receiver id its HELLO announces.
//!
//! Storage (FT.4D RC): on the Kindle the file lives in [`PROTECTED_DIR`], root-only internal
//! storage outside `/mnt/us`, so it is never on USB-visible storage, in a data backup or in a sync
//! directory. The directory must be a real directory owned by this process's user with no group
//! or other access (it is created so, and tightened if it is ours); anything else is refused,
//! never followed. A pairing file left in the old location (the sync state directory on
//! `/mnt/us`) is moved once ([`PairingStore::migrate_from`]) and the USB copy deleted.
//!
//! Writers are serialized (FT.4D.2c): session workers can overlap while an earlier one retires,
//! so every change is a read-modify-write under one process-wide lock ([`PairingStore::update`])
//! and the sender id is created once under the same lock ([`PairingStore::sender_id`]). Readers
//! need no lock: the file is replaced by rename, so a read sees one whole version.

use std::fs;
use std::io::{Read, Write};
use std::net::SocketAddrV4;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::protocol::{hex, is_hex_id, unhex};

pub const PAIRINGS_FILE: &str = "ignite-tv-pairings.json";
/// Root-only internal storage for the pairing keys on the Kindle (not on `/mnt/us`).
pub const PROTECTED_DIR: &str = "/var/local/ignite-tv";
/// Ignite's state on the Kindle's USB-visible storage, where the keys lived before FT.4D RC.
pub const USB_STATE_ROOT: &str = "/mnt/us";
/// The production state directory tree whose pairings move to [`PROTECTED_DIR`].
pub const PRODUCTION_STATE_ROOT: &str = "/mnt/us/scribe-app/state";
const MAX_FILE: u64 = 64 * 1024;
const MAX_RECEIVERS: usize = 16;

/// Serializes every write to a pairing file (and its shared temporary name) in this process.
static WRITER: Mutex<()> = Mutex::new(());

#[derive(Clone, PartialEq, Eq)]
pub struct Pairing {
    pub receiver: String,
    pub name: String,
    pub key: [u8; 32],
    /// Where the receiver last answered (a hint for reconnecting; see the module docs).
    pub address: Option<SocketAddrV4>,
}

impl std::fmt::Debug for Pairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pairing")
            .field("receiver", &self.receiver)
            .field("name", &self.name)
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    key: String,
    name: String,
    #[serde(default)]
    address: Option<String>,
}

pub struct PairingStore {
    path: PathBuf,
}

/// Where the pairing keys of an app whose state lives in `state_dir` belong (FT.4D RC): the
/// production layout uses [`PROTECTED_DIR`]; another state directory on USB-visible storage
/// (a QA namespace) gets none, so it cannot pair; a host directory keeps a private subdirectory.
pub fn protected_dir_for(state_dir: &Path) -> Option<PathBuf> {
    if state_dir.starts_with(PRODUCTION_STATE_ROOT) {
        Some(PathBuf::from(PROTECTED_DIR))
    } else if state_dir.starts_with(USB_STATE_ROOT) {
        None
    } else {
        Some(state_dir.join("ignite-tv-protected"))
    }
}

/// What [`PairingStore::migrate_from`] did (never key material).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Migration {
    /// No pairing file in the old location.
    Nothing,
    /// The old file was moved into protected storage and deleted.
    Moved { receivers: usize },
    /// Protected storage already had pairings: the old copy was deleted unread.
    Discarded,
}

/// Checks (and with `create`, makes) the private directory: a real directory, owned by this
/// process's user, without group or other access. Ours but too open is tightened to 0700.
fn private_dir(dir: &Path, create: bool) -> Result<(), String> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(dir)
                .map_err(|e| format!("cannot create pairing storage: {e}"))?;
            fs::symlink_metadata(dir).map_err(|e| e.to_string())?
        }
        Err(e) => return Err(format!("pairing storage unavailable: {e}")),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("pairing storage is not a private directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        if meta.uid() != me {
            return Err("pairing storage belongs to another user".into());
        }
        if meta.mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("cannot protect pairing storage: {e}"))?;
        }
    }
    Ok(())
}

/// Loaded state: the sender id and pairings, least recently used first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pairings {
    pub sender: Option<String>,
    pub receivers: Vec<Pairing>,
}

impl Pairings {
    pub fn key_for(&self, receiver: &str) -> Option<[u8; 32]> {
        self.receivers
            .iter()
            .find(|p| p.receiver == receiver)
            .map(|p| p.key)
    }

    /// Records (or refreshes) a pairing as the most recently used; the oldest beyond the bound
    /// are forgotten.
    pub fn remember(&mut self, pairing: Pairing) {
        self.receivers.retain(|p| p.receiver != pairing.receiver);
        self.receivers.push(pairing);
        let excess = self.receivers.len().saturating_sub(MAX_RECEIVERS);
        self.receivers.drain(..excess);
    }

    pub fn forget(&mut self, receiver: &str) {
        self.receivers.retain(|p| p.receiver != receiver);
    }
}

impl PairingStore {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join(PAIRINGS_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Missing, oversized, symlinked or malformed files load as empty (pairing again is the only
    /// consequence). Malformed entries are skipped. So does a file in a directory that is not
    /// private (see the module docs).
    pub fn load(&self) -> Pairings {
        match self.path.parent() {
            Some(dir) if private_dir(dir, false).is_ok() => {}
            _ => return Pairings::default(),
        }
        Self::load_file(&self.path)
    }

    fn load_file(path: &Path) -> Pairings {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return Pairings::default();
        };
        if !meta.is_file() || meta.len() > MAX_FILE {
            return Pairings::default();
        }
        let mut raw = Vec::new();
        let Ok(file) = fs::File::open(path) else {
            return Pairings::default();
        };
        if file.take(MAX_FILE + 1).read_to_end(&mut raw).is_err() {
            return Pairings::default();
        }
        let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(&raw) else {
            return Pairings::default();
        };
        let sender = root
            .get("sender")
            .and_then(Value::as_str)
            .filter(|s| is_hex_id(s))
            .map(str::to_owned);
        let mut receivers = Vec::new();
        if let Some(Value::Array(items)) = root.get("receivers") {
            for item in items.iter().take(MAX_RECEIVERS) {
                let Some(receiver) = item.get("receiver").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(entry) = serde_json::from_value::<Entry>(item.clone()) else {
                    continue;
                };
                let Some(key) = unhex(&entry.key).and_then(|k| <[u8; 32]>::try_from(k).ok()) else {
                    continue;
                };
                if is_hex_id(receiver) {
                    // A malformed or non-private address is dropped, not the pairing.
                    let address = entry
                        .address
                        .and_then(|a| a.parse::<SocketAddrV4>().ok())
                        .filter(|a| super::is_private_lan((*a).into()));
                    receivers.push(Pairing {
                        receiver: receiver.to_owned(),
                        name: entry.name.chars().take(64).collect(),
                        key,
                        address,
                    });
                }
            }
        }
        Pairings { sender, receivers }
    }

    /// This Kindle's sender id, created and saved on first use. Concurrent first uses agree on
    /// one id, so a pairing made by any session matches the id the others present.
    pub fn sender_id(&self, fresh: impl FnOnce() -> Option<String>) -> Result<String, String> {
        let _writer = WRITER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut pairings = self.load();
        if let Some(sender) = &pairings.sender {
            return Ok(sender.clone());
        }
        let sender = fresh().filter(|s| is_hex_id(s)).ok_or("no sender id")?;
        pairings.sender = Some(sender.clone());
        self.write(&pairings)?;
        Ok(sender)
    }

    /// Applies `change` to the stored pairings as they are now (not as some earlier load saw
    /// them) and saves the result, all under the writer lock.
    pub fn update(&self, change: impl FnOnce(&mut Pairings)) -> Result<(), String> {
        let _writer = WRITER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut pairings = self.load();
        change(&mut pairings);
        self.write(&pairings)
    }

    /// Moves a pairing file from the old USB-visible location (`legacy_dir`) into this store,
    /// once: its pairings are kept only when this store has none yet; the old file (and a
    /// leftover temporary) is deleted either way, a symlink without following it.
    pub fn migrate_from(&self, legacy_dir: &Path) -> Result<Migration, String> {
        let legacy = legacy_dir.join(PAIRINGS_FILE);
        let leftover = legacy_dir.join(format!("{PAIRINGS_FILE}.tmp"));
        if legacy == self.path {
            return Ok(Migration::Nothing);
        }
        let _writer = WRITER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = fs::remove_file(&leftover);
        let Ok(meta) = fs::symlink_metadata(&legacy) else {
            return Ok(Migration::Nothing);
        };
        let outcome = if meta.is_file() {
            let current = self.load();
            if current.sender.is_some() || !current.receivers.is_empty() {
                Migration::Discarded
            } else {
                let old = Self::load_file(&legacy);
                let receivers = old.receivers.len();
                self.write(&old)?;
                Migration::Moved { receivers }
            }
        } else {
            Migration::Discarded
        };
        fs::remove_file(&legacy).map_err(|e| format!("cannot delete old pairing file: {e}"))?;
        Ok(outcome)
    }

    /// Replaces the whole file (tests and tools; sessions use [`Self::update`]).
    pub fn save(&self, pairings: &Pairings) -> Result<(), String> {
        let _writer = WRITER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.write(pairings)
    }

    fn write(&self, pairings: &Pairings) -> Result<(), String> {
        let dir = self.path.parent().ok_or("pairing store has no directory")?;
        private_dir(dir, true)?;
        let receivers: Vec<Value> = pairings
            .receivers
            .iter()
            .map(|p| {
                let mut m = Map::new();
                m.insert("receiver".into(), p.receiver.clone().into());
                m.insert("name".into(), p.name.clone().into());
                m.insert("key".into(), hex(&p.key).into());
                if let Some(address) = p.address {
                    m.insert("address".into(), address.to_string().into());
                }
                Value::Object(m)
            })
            .collect();
        let mut root = Map::new();
        if let Some(sender) = &pairings.sender {
            root.insert("sender".into(), sender.clone().into());
        }
        root.insert("receivers".into(), Value::Array(receivers));
        let bytes = serde_json::to_vec_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!("{PAIRINGS_FILE}.tmp"));
        let _ = fs::remove_file(&tmp);
        {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp).map_err(|e| e.to_string())?;
            file.write_all(&bytes).map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
        }
        fs::rename(&tmp, &self.path).map_err(|e| e.to_string())?;
        // The rename itself must survive power loss before the old copy is deleted.
        fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("ignite-cast-pair-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn pairing(n: u8) -> Pairing {
        Pairing {
            receiver: hex(&[n; 16]),
            name: format!("TV {n}"),
            key: [n; 32],
            address: Some(SocketAddrV4::new([192, 168, 1, n].into(), 8790)),
        }
    }

    #[test]
    fn round_trips_privately_and_bounds_receivers() {
        let d = dir("round");
        let store = PairingStore::new(&d);
        assert_eq!(store.load(), Pairings::default());
        let mut p = Pairings {
            sender: Some("ab".repeat(16)),
            receivers: Vec::new(),
        };
        for n in 0..20 {
            p.remember(pairing(n));
        }
        p.remember(pairing(5));
        assert_eq!(p.receivers.len(), MAX_RECEIVERS);
        assert_eq!(p.receivers.last().unwrap().receiver, hex(&[5; 16]));
        store.save(&p).unwrap();
        assert_eq!(store.load(), p);
        assert_eq!(store.load().key_for(&hex(&[19; 16])), Some([19; 32]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(
            !format!("{:?}", p).contains(&hex(&[5; 32])),
            "keys never print"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn addresses_are_optional_private_hints() {
        let d = dir("address");
        let store = PairingStore::new(&d);
        let key = "11".repeat(32);
        let id = "ab".repeat(16);
        fs::write(
            store.path(),
            format!(
                r#"{{"receivers":[
                {{"receiver":"{id}","name":"old","key":"{key}"}},
                {{"receiver":"{}","name":"public","key":"{key}","address":"8.8.8.8:8790"}},
                {{"receiver":"{}","name":"junk","key":"{key}","address":"nope"}},
                {{"receiver":"{}","name":"lan","key":"{key}","address":"10.0.0.7:8790"}}]}}"#,
                "cd".repeat(16),
                "ef".repeat(16),
                "01".repeat(16)
            ),
        )
        .unwrap();
        let loaded = store.load();
        assert_eq!(
            loaded.receivers.len(),
            4,
            "a bad address never drops a pairing"
        );
        let addresses: Vec<_> = loaded.receivers.iter().map(|p| p.address).collect();
        assert_eq!(
            addresses,
            vec![None, None, None, Some("10.0.0.7:8790".parse().unwrap())]
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn hostile_files_load_as_empty_or_skip_entries() {
        let d = dir("hostile");
        let store = PairingStore::new(&d);
        fs::write(store.path(), b"not json").unwrap();
        assert_eq!(store.load(), Pairings::default());
        fs::write(
            store.path(),
            br#"{"sender":"XYZ","receivers":[{"receiver":"00","name":"x","key":"00"},
                {"receiver":"0101010101010101010101010101010101","name":"x","key":"zz"}]}"#,
        )
        .unwrap();
        assert_eq!(store.load(), Pairings::default());
        fs::write(store.path(), vec![b' '; MAX_FILE as usize + 1]).unwrap();
        assert_eq!(store.load(), Pairings::default());
        #[cfg(unix)]
        {
            fs::remove_file(store.path()).unwrap();
            let target = d.join("elsewhere.json");
            PairingStore::new(&d)
                .save(&Pairings {
                    sender: None,
                    receivers: vec![pairing(1)],
                })
                .unwrap();
            fs::rename(store.path(), &target).unwrap();
            std::os::unix::fs::symlink(&target, store.path()).unwrap();
            assert_eq!(store.load(), Pairings::default(), "symlinks are refused");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn keys_live_only_in_a_private_directory() {
        let root = dir("private");
        let protected = root.join("ignite-tv");
        let store = PairingStore::new(&protected);
        let p = Pairings {
            sender: Some("ab".repeat(16)),
            receivers: vec![pairing(1)],
        };
        store.save(&p).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&protected), 0o700, "created root-only");
            assert_eq!(mode(store.path()), 0o600);
            // Ours but opened up: tightened again before use.
            fs::set_permissions(&protected, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(store.load(), p);
            assert_eq!(mode(&protected), 0o700);
            // A symlinked directory is refused: nothing read through it, nothing written.
            let elsewhere = root.join("elsewhere");
            fs::rename(&protected, &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &protected).unwrap();
            assert_eq!(store.load(), Pairings::default());
            assert!(store.save(&p).is_err());
            assert!(store.update(|p| p.forget("x")).is_err());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn old_usb_pairings_move_once_and_leave_no_copy() {
        let root = dir("migrate");
        let usb = root.join("state-sync");
        fs::create_dir_all(&usb).unwrap();
        let old = PairingStore::new(&usb);
        let p = Pairings {
            sender: Some("cd".repeat(16)),
            receivers: vec![pairing(3), pairing(4)],
        };
        old.save(&p).unwrap();
        fs::write(usb.join(format!("{PAIRINGS_FILE}.tmp")), b"partial").unwrap();
        let store = PairingStore::new(&root.join("protected"));
        assert_eq!(
            store.migrate_from(&usb).unwrap(),
            Migration::Moved { receivers: 2 }
        );
        assert_eq!(store.load(), p, "the same sender id and keys");
        assert!(!old.path().exists(), "no key left on USB storage");
        assert!(!usb.join(format!("{PAIRINGS_FILE}.tmp")).exists());
        assert_eq!(store.migrate_from(&usb).unwrap(), Migration::Nothing);

        // Protected storage wins: a stale USB copy is deleted unread.
        PairingStore::new(&usb)
            .save(&Pairings {
                sender: Some("ef".repeat(16)),
                receivers: vec![pairing(9)],
            })
            .unwrap();
        assert_eq!(store.migrate_from(&usb).unwrap(), Migration::Discarded);
        assert_eq!(store.load(), p);
        assert!(!old.path().exists());

        // A symlink in the old place is removed, never followed.
        #[cfg(unix)]
        {
            let target = root.join("target.json");
            fs::write(&target, b"{}").unwrap();
            std::os::unix::fs::symlink(&target, old.path()).unwrap();
            assert_eq!(store.migrate_from(&usb).unwrap(), Migration::Discarded);
            assert!(fs::symlink_metadata(old.path()).is_err());
            assert!(target.exists(), "the link's target is untouched");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn production_keys_go_to_internal_storage_and_qa_usb_state_cannot_pair() {
        assert_eq!(
            protected_dir_for(Path::new("/mnt/us/scribe-app/state/sync")),
            Some(PathBuf::from(PROTECTED_DIR))
        );
        assert_eq!(
            protected_dir_for(Path::new("/mnt/us/scribe-app/state")),
            Some(PathBuf::from(PROTECTED_DIR))
        );
        assert_eq!(
            protected_dir_for(Path::new("/mnt/us/ignite-qa/state")),
            None
        );
        assert_eq!(
            protected_dir_for(Path::new("/home/dev/state")),
            Some(PathBuf::from("/home/dev/state/ignite-tv-protected"))
        );
        assert!(!PROTECTED_DIR.starts_with(USB_STATE_ROOT));
    }

    #[test]
    fn overlapping_sessions_never_lose_a_pairing_or_split_the_sender_id() {
        // Sessions retiring while a new one pairs used to load, change and save the same file
        // (and temporary name) unsynchronized, so one could drop the other's pairing.
        let dir = dir("overlap");
        let store = PairingStore::new(&dir);
        let mut handles = Vec::new();
        for n in 0..12u8 {
            let dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                let store = PairingStore::new(&dir);
                let fresh = crate::cast::protocol::hex(&[n + 1; 16]);
                let sender = store.sender_id(|| Some(fresh)).unwrap();
                store
                    .update(|p| {
                        p.sender.get_or_insert(sender.clone());
                        p.remember(pairing(n));
                    })
                    .unwrap();
                let _ = store.load();
                sender
            }));
        }
        let senders: std::collections::BTreeSet<String> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(senders.len(), 1, "every session presents one sender id");
        let loaded = store.load();
        assert_eq!(loaded.sender.as_ref(), senders.iter().next());
        assert_eq!(loaded.receivers.len(), 12, "no pairing lost");
        assert!(!dir.join(format!("{PAIRINGS_FILE}.tmp")).exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
