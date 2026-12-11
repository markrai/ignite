//! The Kindle's Ignite TV pairings: its sender id and one key per receiver id (never per
//! address). JSON, mode 0600, written atomically, bounded. Keys never reach a log or the TV.
//!
//! Each pairing also remembers the private-LAN address the receiver last answered on (FT.4D.2b),
//! only so the receiver list can offer it before (or without) discovery. The address is a hint:
//! keys are still chosen by the receiver id its HELLO announces.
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
    /// consequence). Malformed entries are skipped.
    pub fn load(&self) -> Pairings {
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            return Pairings::default();
        };
        if !meta.is_file() || meta.len() > MAX_FILE {
            return Pairings::default();
        }
        let mut raw = Vec::new();
        let Ok(file) = fs::File::open(&self.path) else {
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

    /// Replaces the whole file (tests and tools; sessions use [`Self::update`]).
    pub fn save(&self, pairings: &Pairings) -> Result<(), String> {
        let _writer = WRITER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.write(pairings)
    }

    fn write(&self, pairings: &Pairings) -> Result<(), String> {
        let dir = self.path.parent().ok_or("pairing store has no directory")?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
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
        fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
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
