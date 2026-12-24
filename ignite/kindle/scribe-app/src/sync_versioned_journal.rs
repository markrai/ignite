use std::collections::{BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sync_engine::{
    project_pending, AuthoringHead, AuthoringVersion, EnvelopeIdentity, PendingEnvelope,
    PendingProjection, ProjectionState,
};
use sync_protocol::{OperationId, SyncEnvelopeV2, SyncOperationV2, NESTED_SNAPSHOT_VERSION};

use super::{read_json, sync_dir_fsync, SyncStateV1, LOCK_FILE, OUTBOX_FILE, STATE_FILE};

pub const VERSIONED_EPOCH: u32 = 3;
const RECORD_VERSION: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Op,
    Prep,
    Commit,
    Abort,
    Ack,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    v: u32,
    kind: Kind,
    seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    envelope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operation_id: Option<OperationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server_seq: Option<u64>,
}

impl Record {
    fn new(kind: Kind, seq: u64) -> Self {
        Self {
            v: RECORD_VERSION,
            kind,
            seq,
            envelope: None,
            operation_id: None,
            server_seq: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VersionedOp {
    pub envelope: SyncEnvelopeV2,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AcceptedVersionedOp {
    pub op: VersionedOp,
    pub server_seq: u64,
}

enum Change {
    Op(VersionedOp),
    Prep(VersionedOp),
    Commit,
    Abort,
    Ack(u64),
    Duplicate,
}

struct State {
    epoch: SyncStateV1,
    last_client: u64,
    acked: u64,
    last_server: u64,
    pending: VecDeque<VersionedOp>,
    accepted: Vec<AcceptedVersionedOp>,
    prep: Option<VersionedOp>,
    seen: BTreeSet<OperationId>,
}

impl State {
    fn new(epoch: SyncStateV1) -> Self {
        Self {
            last_client: epoch.acked_client_seq,
            acked: epoch.acked_client_seq,
            last_server: epoch.server_cursor,
            epoch,
            pending: VecDeque::new(),
            accepted: Vec::new(),
            prep: None,
            seen: BTreeSet::new(),
        }
    }

    fn decode(&self, record: &Record) -> Result<VersionedOp, String> {
        let bytes = record
            .envelope
            .as_ref()
            .ok_or("versioned outbox record missing envelope")?
            .as_bytes();
        let envelope = SyncEnvelopeV2::parse(bytes).map_err(|e| e.to_string())?;
        if envelope.to_canonical_bytes().map_err(|e| e.to_string())? != bytes
            || envelope.client_seq != record.seq
            || envelope.library_id != self.epoch.library_id
            || envelope.replica_id != self.epoch.replica_id
            || self.seen.contains(&envelope.operation_id)
        {
            return Err("invalid versioned outbox envelope identity or bytes".into());
        }
        Ok(VersionedOp {
            envelope,
            bytes: bytes.to_vec(),
        })
    }

    fn plan(&self, record: &Record) -> Result<Change, String> {
        if record.v != RECORD_VERSION || record.seq == 0 {
            return Err("unsupported versioned outbox record".into());
        }
        match record.kind {
            Kind::Op | Kind::Prep => {
                if self.prep.is_some()
                    || self.last_client.checked_add(1) != Some(record.seq)
                    || record.operation_id.is_some()
                    || record.server_seq.is_some()
                {
                    return Err("invalid versioned outbox operation order".into());
                }
                let op = self.decode(record)?;
                if record.kind == Kind::Op {
                    Ok(Change::Op(op))
                } else {
                    Ok(Change::Prep(op))
                }
            }
            Kind::Commit | Kind::Abort => {
                if self.prep.as_ref().map(|op| op.envelope.client_seq) != Some(record.seq)
                    || record.envelope.is_some()
                    || record.operation_id.is_some()
                    || record.server_seq.is_some()
                {
                    return Err("invalid versioned outbox prep resolution".into());
                }
                if record.kind == Kind::Commit {
                    Ok(Change::Commit)
                } else {
                    Ok(Change::Abort)
                }
            }
            Kind::Ack => {
                if record.envelope.is_some() {
                    return Err("unexpected envelope in ACK".into());
                }
                let id = record.operation_id.ok_or("ACK missing operation ID")?;
                let server = record.server_seq.ok_or("ACK missing server sequence")?;
                if record.seq <= self.acked {
                    let index = record
                        .seq
                        .checked_sub(self.epoch.acked_client_seq)
                        .and_then(|offset| offset.checked_sub(1))
                        .and_then(|offset| usize::try_from(offset).ok());
                    let prior = index.and_then(|i| self.accepted.get(i));
                    if prior.is_some_and(|a| {
                        a.op.envelope.operation_id == id
                            && a.op.envelope.client_seq == record.seq
                            && a.server_seq == server
                    }) {
                        return Ok(Change::Duplicate);
                    }
                    return Err("conflicting or unknown duplicate ACK".into());
                }
                if self.acked.checked_add(1) != Some(record.seq)
                    || server <= self.last_server
                    || !self.pending.front().is_some_and(|op| {
                        op.envelope.client_seq == record.seq && op.envelope.operation_id == id
                    })
                {
                    return Err("ACK does not match next versioned outbox operation".into());
                }
                Ok(Change::Ack(server))
            }
        }
    }

    fn publish_op(&mut self, op: VersionedOp) {
        self.last_client = op.envelope.client_seq;
        self.seen.insert(op.envelope.operation_id);
        self.pending.push_back(op);
    }

    fn apply(&mut self, change: Change) {
        match change {
            Change::Op(op) => self.publish_op(op),
            Change::Prep(op) => self.prep = Some(op),
            Change::Commit => {
                let op = self.prep.take().expect("validated prep");
                self.publish_op(op);
            }
            Change::Abort => self.prep = None,
            Change::Ack(server_seq) => {
                let op = self.pending.pop_front().expect("validated ACK");
                self.acked = op.envelope.client_seq;
                self.last_server = server_seq;
                self.accepted.push(AcceptedVersionedOp { op, server_seq });
            }
            Change::Duplicate => {}
        }
    }

    fn projection(
        &self,
        confirmed: &ProjectionState,
        through: u64,
    ) -> Result<PendingProjection, String> {
        if through < self.epoch.server_cursor || confirmed.library_id() != self.epoch.library_id {
            return Err("confirmed checkpoint does not match versioned epoch".into());
        }
        if confirmed.version() != NESTED_SNAPSHOT_VERSION
            && self.accepted.iter().any(|op| op.server_seq <= through)
        {
            return Err("confirmed checkpoint cannot downgrade accepted V2 history".into());
        }
        let rows: Vec<_> = self
            .accepted
            .iter()
            .map(|a| PendingEnvelope {
                bytes: &a.op.bytes,
                accepted_server_seq: Some(a.server_seq),
            })
            .chain(self.pending.iter().map(|op| PendingEnvelope {
                bytes: &op.bytes,
                accepted_server_seq: None,
            }))
            .collect();
        project_pending(confirmed, through, self.epoch.replica_id, &rows).map_err(|e| e.to_string())
    }
}

pub struct VersionedJournal {
    _lock: File,
    file: File,
    state: State,
    poisoned: bool,
}

impl VersionedJournal {
    fn lock_epoch(dir: &Path) -> Result<(File, State), String> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK_FILE))
            .map_err(|e| e.to_string())?;
        lock.try_lock().map_err(|e| e.to_string())?;
        if crate::sync_adopt::adoption_pending(dir) {
            return Err("library adoption is pending".into());
        }
        let epoch: SyncStateV1 = read_json(&dir.join(STATE_FILE))?;
        if epoch.v != VERSIONED_EPOCH
            || !epoch.genesis_uploaded
            || epoch.next_client_seq != epoch.acked_client_seq.checked_add(1).unwrap_or(0)
            || epoch.next_client_seq == 0
        {
            return Err("versioned journal requires a migrated, drained epoch".into());
        }
        Ok((lock, State::new(epoch)))
    }

    pub fn initialize(dir: &Path) -> Result<Self, String> {
        let (lock, state) = Self::lock_epoch(dir)?;
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(dir.join(OUTBOX_FILE))
            .map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        sync_dir_fsync(dir);
        Ok(Self {
            _lock: lock,
            file,
            state,
            poisoned: false,
        })
    }

    pub fn open(dir: &Path) -> Result<Self, String> {
        let (lock, mut state) = Self::lock_epoch(dir)?;
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(dir.join(OUTBOX_FILE))
            .map_err(|e| e.to_string())?;
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        let mut durable_len = 0u64;
        let torn = {
            let mut reader = BufReader::new(&file);
            let mut line = Vec::new();
            loop {
                line.clear();
                let n = reader
                    .read_until(b'\n', &mut line)
                    .map_err(|e| e.to_string())?;
                if n == 0 {
                    break false;
                }
                if line.last() != Some(&b'\n') {
                    break true;
                }
                let record: Record = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
                let change = state.plan(&record)?;
                state.apply(change);
                durable_len = durable_len
                    .checked_add(n as u64)
                    .ok_or("outbox length overflow")?;
            }
        };
        if torn {
            file.set_len(durable_len).map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
        }
        Ok(Self {
            _lock: lock,
            file,
            state,
            poisoned: false,
        })
    }

    pub(crate) fn epoch(&self) -> &SyncStateV1 {
        &self.state.epoch
    }

    pub fn next_client_seq(&self) -> Option<u64> {
        self.state.last_client.checked_add(1)
    }

    pub fn acked_client_seq(&self) -> u64 {
        self.state.acked
    }

    pub fn pending(&self) -> &VecDeque<VersionedOp> {
        &self.state.pending
    }

    pub fn accepted(&self) -> &[AcceptedVersionedOp] {
        &self.state.accepted
    }

    pub fn unresolved_prep(&self) -> Option<&VersionedOp> {
        self.state.prep.as_ref()
    }

    pub fn project(
        &self,
        confirmed: &ProjectionState,
        through: u64,
    ) -> Result<PendingProjection, String> {
        if self.poisoned || self.state.prep.is_some() {
            return Err("versioned outbox requires recovery".into());
        }
        self.state.projection(confirmed, through)
    }

    pub(crate) fn project_before(
        &self,
        confirmed: &ProjectionState,
        through: u64,
        before: u64,
    ) -> Result<PendingProjection, String> {
        if self.poisoned
            || self.state.prep.is_some()
            || through < self.state.epoch.server_cursor
            || confirmed.library_id() != self.state.epoch.library_id
            || before <= self.state.acked
        {
            return Err("invalid versioned capture prefix".into());
        }
        let rows: Vec<_> = self
            .state
            .accepted
            .iter()
            .map(|a| PendingEnvelope {
                bytes: &a.op.bytes,
                accepted_server_seq: Some(a.server_seq),
            })
            .chain(
                self.state
                    .pending
                    .iter()
                    .take_while(|op| op.envelope.client_seq < before)
                    .map(|op| PendingEnvelope {
                        bytes: &op.bytes,
                        accepted_server_seq: None,
                    }),
            )
            .collect();
        project_pending(confirmed, through, self.state.epoch.replica_id, &rows)
            .map_err(|e| e.to_string())
    }

    pub fn prepare_operation(
        &self,
        confirmed: &ProjectionState,
        through: u64,
        head: AuthoringHead,
        operation_id: OperationId,
        operation: SyncOperationV2,
    ) -> Result<Vec<u8>, String> {
        let projected = self.project(confirmed, through)?;
        let version =
            AuthoringVersion::select(confirmed, head, false, true).map_err(|e| e.to_string())?;
        let bytes = version
            .encode(
                EnvelopeIdentity {
                    operation_id,
                    library_id: self.state.epoch.library_id,
                    replica_id: self.state.epoch.replica_id,
                    client_seq: self.next_client_seq().ok_or("client sequence exhausted")?,
                },
                operation,
            )
            .map_err(|e| e.to_string())?;
        let env = SyncEnvelopeV2::parse(&bytes).map_err(|e| e.to_string())?;
        if self.state.seen.contains(&operation_id) {
            return Err("operation ID already committed".into());
        }
        let state = match projected.state {
            ProjectionState::V1(flat) => {
                sync_engine::LibraryStateV2::from_v1(flat).map_err(|e| e.to_string())?
            }
            ProjectionState::V2(nested) => nested,
        };
        state.apply(&env).map_err(|e| e.to_string())?;
        Ok(bytes)
    }

    fn append(&mut self, record: Record) -> Result<(), String> {
        if self.poisoned {
            return Err("versioned outbox requires reopening after write failure".into());
        }
        let change = self.state.plan(&record)?;
        if matches!(change, Change::Duplicate) {
            return Ok(());
        }
        let mut bytes = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        if let Err(e) = self
            .file
            .write_all(&bytes)
            .and_then(|_| self.file.sync_data())
        {
            self.poisoned = true;
            return Err(e.to_string());
        }
        self.state.apply(change);
        Ok(())
    }

    pub fn append_operation(&mut self, bytes: &[u8], prepared: bool) -> Result<(), String> {
        let seq = self.next_client_seq().ok_or("client sequence exhausted")?;
        let kind = if prepared { Kind::Prep } else { Kind::Op };
        let mut record = Record::new(kind, seq);
        record.envelope = Some(String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())?);
        self.append(record)
    }

    pub fn resolve_prep(&mut self, committed: bool) -> Result<(), String> {
        let seq = self
            .unresolved_prep()
            .ok_or("no unresolved prep")?
            .envelope
            .client_seq;
        let kind = if committed { Kind::Commit } else { Kind::Abort };
        self.append(Record::new(kind, seq))
    }

    pub fn acknowledge(
        &mut self,
        client_seq: u64,
        operation_id: OperationId,
        server_seq: u64,
    ) -> Result<(), String> {
        let mut record = Record::new(Kind::Ack, client_seq);
        record.operation_id = Some(operation_id);
        record.server_seq = Some(server_seq);
        self.append(record)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use sync_engine::testkit::{fd, genesis, library, replica, Author};
    use sync_engine::{LibraryState, Outcome};
    use sync_protocol::{snapshot_sha256, SyncOperationV1};

    use super::*;

    struct Fixture {
        dir: PathBuf,
        epoch: SyncStateV1,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = super::super::tests::tmp("versioned-outbox");
            fs::create_dir_all(&dir).unwrap();
            let epoch = SyncStateV1 {
                v: VERSIONED_EPOCH,
                library_id: library(),
                replica_id: replica(1),
                genesis_sha256: snapshot_sha256(&genesis()).unwrap(),
                genesis_uploaded: true,
                acked_client_seq: 0,
                next_client_seq: 1,
                server_base_url: None,
                server_cursor: 0,
                server_id: None,
            };
            super::super::write_json(&dir, STATE_FILE, &epoch).unwrap();
            Self { dir, epoch }
        }

        fn initialize(&self) -> VersionedJournal {
            VersionedJournal::initialize(&self.dir).unwrap()
        }

        fn reopen(&self) -> VersionedJournal {
            VersionedJournal::open(&self.dir).unwrap()
        }

        fn journal_bytes(&self) -> Vec<u8> {
            fs::read(self.dir.join(OUTBOX_FILE)).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn operation(author: &mut Author, id: u64, parent: Option<u64>) -> SyncEnvelopeV2 {
        let old = author.env(SyncOperationV1::CreateFolder {
            folder_id: fd(id),
            title: format!("Folder {id}"),
        });
        let mut env = SyncEnvelopeV2::from_v1(old).unwrap();
        env.operation = SyncOperationV2::CreateNestedFolder {
            folder_id: fd(id),
            title: format!("Folder {id}"),
            parent_folder_id: parent.map(fd),
        };
        env
    }

    fn flat() -> ProjectionState {
        ProjectionState::V1(LibraryState::genesis(genesis()).unwrap())
    }

    fn head() -> AuthoringHead {
        AuthoringHead {
            protocol_version: 2,
            snapshot_version: 1,
            nested_folders_active: false,
            accept_nested_folders: true,
        }
    }

    #[test]
    fn refuses_legacy_epoch_and_never_overwrites_existing_journal() {
        let f = Fixture::new();
        let mut legacy = f.epoch.clone();
        legacy.v = 2;
        super::super::write_json(&f.dir, STATE_FILE, &legacy).unwrap();
        assert!(VersionedJournal::initialize(&f.dir).is_err());
        assert!(!f.dir.join(OUTBOX_FILE).exists());
        super::super::write_json(&f.dir, STATE_FILE, &f.epoch).unwrap();
        fs::write(f.dir.join(OUTBOX_FILE), b"original journal").unwrap();
        assert!(VersionedJournal::initialize(&f.dir).is_err());
        assert_eq!(f.journal_bytes(), b"original journal");
    }

    #[test]
    fn durable_ack_replays_original_bytes_and_refuses_conflicting_duplicate() {
        let f = Fixture::new();
        let mut author = Author::new(replica(1));
        let first = operation(&mut author, 1, None);
        let second = operation(&mut author, 2, Some(1));
        let a = first.to_canonical_bytes().unwrap();
        let b = second.to_canonical_bytes().unwrap();
        {
            let mut journal = f.initialize();
            journal.append_operation(&a, false).unwrap();
            journal.append_operation(&b, false).unwrap();
            journal.acknowledge(1, first.operation_id, 5).unwrap();
            assert_eq!(journal.acked_client_seq(), 1);
        }
        let mut journal = f.reopen();
        assert_eq!(journal.next_client_seq(), Some(3));
        assert_eq!(journal.accepted()[0].op.bytes, a);
        assert_eq!(journal.pending()[0].bytes, b);
        let before = f.journal_bytes();
        journal.acknowledge(1, first.operation_id, 5).unwrap();
        assert!(journal.acknowledge(1, first.operation_id, 6).is_err());
        assert!(journal.acknowledge(2, first.operation_id, 6).is_err());
        assert_eq!(f.journal_bytes(), before);
        journal.acknowledge(2, second.operation_id, 7).unwrap();
        assert_eq!(journal.acked_client_seq(), 2);
        assert!(journal.pending().is_empty());
    }

    #[test]
    fn unresolved_prepare_survives_restart_and_abort_reuses_sequence() {
        let f = Fixture::new();
        let mut author = Author::new(replica(1));
        let first = operation(&mut author, 1, None);
        let bytes = first.to_canonical_bytes().unwrap();
        {
            let mut journal = f.initialize();
            journal.append_operation(&bytes, true).unwrap();
        }
        let mut journal = f.reopen();
        assert!(journal.pending().is_empty());
        assert_eq!(journal.unresolved_prep().unwrap().bytes, bytes);
        assert!(journal.project(&flat(), 0).is_err());
        assert!(journal.append_operation(&bytes, false).is_err());
        journal.resolve_prep(false).unwrap();
        assert_eq!(journal.next_client_seq(), Some(1));
        journal.append_operation(&bytes, true).unwrap();
        journal.resolve_prep(true).unwrap();
        drop(journal);
        let journal = f.reopen();
        assert!(journal.unresolved_prep().is_none());
        assert_eq!(journal.pending()[0].bytes, bytes);
        assert_eq!(journal.next_client_seq(), Some(2));
    }

    #[test]
    fn torn_tail_is_truncated_but_complete_corruption_is_preserved() {
        let f = Fixture::new();
        let mut author = Author::new(replica(1));
        let bytes = operation(&mut author, 1, None)
            .to_canonical_bytes()
            .unwrap();
        {
            let mut journal = f.initialize();
            journal.append_operation(&bytes, true).unwrap();
        }
        let intact = f.journal_bytes();
        let path = f.dir.join(OUTBOX_FILE);
        let mut torn = intact.clone();
        torn.extend_from_slice(b"{\"v\":2");
        fs::write(&path, torn).unwrap();
        let journal = f.reopen();
        assert_eq!(journal.unresolved_prep().unwrap().bytes, bytes);
        assert_eq!(f.journal_bytes(), intact);
        drop(journal);
        let mut corrupt = intact;
        corrupt.extend_from_slice(b"not json\n");
        fs::write(&path, &corrupt).unwrap();
        assert!(VersionedJournal::open(&f.dir).is_err());
        assert_eq!(f.journal_bytes(), corrupt);
    }

    #[test]
    fn refuses_noncanonical_foreign_and_gapped_operations_without_writing() {
        let f = Fixture::new();
        let mut journal = f.initialize();
        let mut author = Author::new(replica(1));
        let first = operation(&mut author, 1, None);
        let mut foreign = first.clone();
        foreign.replica_id = replica(2);
        assert!(journal
            .append_operation(&foreign.to_canonical_bytes().unwrap(), false)
            .is_err());
        let mut gap = first.clone();
        gap.client_seq = 2;
        assert!(journal
            .append_operation(&gap.to_canonical_bytes().unwrap(), false)
            .is_err());
        let mut noncanonical = first.to_canonical_bytes().unwrap();
        noncanonical.push(b' ');
        assert!(journal.append_operation(&noncanonical, false).is_err());
        assert!(f.journal_bytes().is_empty());
        assert_eq!(journal.next_client_seq(), Some(1));
    }

    #[test]
    fn projection_checks_hierarchy_gate_and_preserves_accepted_version() {
        let f = Fixture::new();
        let mut journal = f.initialize();
        let mut author = Author::new(replica(1));
        let parent = operation(&mut author, 1, None);
        let child = operation(&mut author, 2, Some(1));
        let mut denied = head();
        denied.accept_nested_folders = false;
        assert!(journal
            .prepare_operation(
                &flat(),
                0,
                denied,
                parent.operation_id,
                parent.operation.clone(),
            )
            .is_err());
        let a = journal
            .prepare_operation(&flat(), 0, head(), parent.operation_id, parent.operation)
            .unwrap();
        journal.append_operation(&a, false).unwrap();
        let b = journal
            .prepare_operation(&flat(), 0, head(), child.operation_id, child.operation)
            .unwrap();
        journal.append_operation(&b, false).unwrap();
        journal.acknowledge(1, parent.operation_id, 1).unwrap();
        let projected = journal.project(&flat(), 0).unwrap();
        assert_eq!(
            projected.outcomes,
            vec![Some(Outcome::Applied), Some(Outcome::Applied)]
        );
        let ProjectionState::V2(state) = projected.state else {
            panic!("expected V2");
        };
        assert_eq!(
            state.snapshot().unwrap().folders[1].parent_folder_id,
            Some(fd(1))
        );
        assert!(journal.project(&flat(), 1).is_err());
    }

    #[test]
    fn lock_excludes_a_second_writer_and_legacy_parser_refuses_v2_records() {
        let f = Fixture::new();
        let mut journal = f.initialize();
        assert!(VersionedJournal::open(&f.dir).is_err());
        let mut author = Author::new(replica(1));
        let bytes = operation(&mut author, 1, None)
            .to_canonical_bytes()
            .unwrap();
        journal.append_operation(&bytes, false).unwrap();
        assert!(super::super::parse_journal(&f.journal_bytes()).is_err());
        drop(journal);
        assert_eq!(f.reopen().pending()[0].bytes, bytes);
    }
}
