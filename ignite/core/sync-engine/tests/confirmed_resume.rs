use sync_engine::testkit::{fd, genesis, nb, replica, Author};
use sync_engine::{ConfirmedHead, ConfirmedReplay, LibraryState, LibraryStateV2};
use sync_protocol::{sha256_hex, SyncEnvelopeV2, SyncOperationV1, SyncOperationV2};

struct Fixture {
    genesis: Vec<u8>,
    envelopes: Vec<Vec<u8>>,
    heads: Vec<ConfirmedHead>,
}

impl Fixture {
    fn new() -> Self {
        let snapshot = genesis();
        let genesis = snapshot.to_canonical_bytes().unwrap();
        let library_id = snapshot.library_id;
        let genesis_sha256 = sha256_hex(&genesis);
        let mut heads = vec![ConfirmedHead {
            library_id,
            genesis_sha256: genesis_sha256.clone(),
            through_server_seq: 0,
            snapshot_version: 1,
            snapshot_sha256: genesis_sha256.clone(),
        }];
        let mut envelopes = Vec::new();
        let mut a = Author::new(replica(1));
        let mut b = Author::new(replica(2));
        let mut flat = LibraryState::genesis(snapshot).unwrap();
        for env in [
            a.env(SyncOperationV1::CreateFolder {
                folder_id: fd(1),
                title: "Parent".into(),
            }),
            b.env(SyncOperationV1::SetNotebookFolder {
                notebook_id: nb(1),
                folder_id: Some(fd(1)),
            }),
        ] {
            flat = flat.apply(&env).unwrap().0;
            envelopes.push(env.to_canonical_bytes().unwrap());
            heads.push(ConfirmedHead {
                library_id,
                genesis_sha256: genesis_sha256.clone(),
                through_server_seq: envelopes.len() as u64,
                snapshot_version: 1,
                snapshot_sha256: sha256_hex(&flat.snapshot.to_canonical_bytes().unwrap()),
            });
        }
        let mut nested = LibraryStateV2::from_v1(flat).unwrap();
        let mut create = SyncEnvelopeV2::from_v1(a.env(SyncOperationV1::CreateFolder {
            folder_id: fd(2),
            title: "Child".into(),
        }))
        .unwrap();
        create.operation = SyncOperationV2::CreateNestedFolder {
            folder_id: fd(2),
            title: "Child".into(),
            parent_folder_id: Some(fd(1)),
        };
        for env in [
            create,
            SyncEnvelopeV2::from_v1(b.env(SyncOperationV1::DeleteFolder { folder_id: fd(1) }))
                .unwrap(),
            SyncEnvelopeV2::from_v1(a.env(SyncOperationV1::RenameNotebook {
                notebook_id: nb(1),
                title: "New title".into(),
            }))
            .unwrap(),
        ] {
            nested = nested.apply(&env).unwrap().0;
            envelopes.push(env.to_canonical_bytes().unwrap());
            heads.push(ConfirmedHead {
                library_id,
                genesis_sha256: genesis_sha256.clone(),
                through_server_seq: envelopes.len() as u64,
                snapshot_version: 2,
                snapshot_sha256: sha256_hex(
                    &nested.snapshot().unwrap().to_canonical_bytes().unwrap(),
                ),
            });
        }
        Self {
            genesis,
            envelopes,
            heads,
        }
    }

    fn replay_to(&self, cut: usize) -> ConfirmedReplay {
        let mut replay = ConfirmedReplay::new(self.heads[cut].clone(), &self.genesis).unwrap();
        for (i, envelope) in self.envelopes[..cut].iter().enumerate() {
            replay = replay.advance(i as u64 + 1, envelope).unwrap();
        }
        replay
    }
}

#[test]
fn every_verified_cut_resumes_to_exact_full_state_and_identity() {
    let f = Fixture::new();
    let end = f.envelopes.len();
    let full = f.replay_to(end).finish_resumable().unwrap();
    for cut in 0..=end {
        let prefix = f.replay_to(cut).finish_resumable().unwrap();
        let mut replay = ConfirmedReplay::resume(prefix, f.heads[end].clone()).unwrap();
        assert_eq!(replay.through(), cut as u64);
        for (i, bytes) in f.envelopes.iter().enumerate().skip(cut) {
            replay = replay.advance(i as u64 + 1, bytes).unwrap();
        }
        let resumed = replay.finish_resumable().unwrap();
        assert_eq!(resumed.verified().head(), full.verified().head());
        assert_eq!(
            resumed.verified().snapshot_bytes().unwrap(),
            full.verified().snapshot_bytes().unwrap()
        );
        assert_eq!(
            resumed.verified().history_bytes().unwrap(),
            full.verified().history_bytes().unwrap()
        );
        assert_eq!(resumed.operation_ids(), full.operation_ids());
        assert_eq!(resumed.replica_sequences(), full.replica_sequences());
    }
}

#[test]
fn resumed_replay_rejects_cross_boundary_duplicates_and_sequence_gaps() {
    let f = Fixture::new();
    let resume = || {
        ConfirmedReplay::resume(
            f.replay_to(2).finish_resumable().unwrap(),
            f.heads[5].clone(),
        )
        .unwrap()
    };
    let mut next = SyncEnvelopeV2::parse(&f.envelopes[2]).unwrap();
    let original = next.clone();
    let prior = sync_protocol::SyncEnvelopeV1::parse(&f.envelopes[0]).unwrap();
    next.operation_id = prior.operation_id;
    assert!(resume()
        .advance(3, &next.to_canonical_bytes().unwrap())
        .is_err());
    next = original.clone();
    next.client_seq += 1;
    assert!(resume()
        .advance(3, &next.to_canonical_bytes().unwrap())
        .is_err());
    assert!(resume().advance(4, &f.envelopes[2]).is_err());
    assert!(resume().advance(3, &f.envelopes[0]).is_err());
    assert!(resume()
        .advance(3, &original.to_canonical_bytes().unwrap())
        .is_ok());
}

#[test]
fn target_mismatch_and_unfinished_replay_cannot_yield_resume_authority() {
    let f = Fixture::new();
    let prefix = || f.replay_to(3).finish_resumable().unwrap();
    assert!(ConfirmedReplay::resume(prefix(), f.heads[2].clone()).is_err());
    let mut wrong = f.heads[5].clone();
    wrong.genesis_sha256 = sha256_hex(b"another genesis");
    assert!(ConfirmedReplay::resume(prefix(), wrong).is_err());
    let mut wrong = f.heads[3].clone();
    wrong.snapshot_sha256 = sha256_hex(b"another snapshot");
    assert!(ConfirmedReplay::resume(prefix(), wrong).is_err());
    let mut wrong = f.heads[5].clone();
    wrong.snapshot_version = 1;
    assert!(ConfirmedReplay::resume(prefix(), wrong).is_err());
    let replay = ConfirmedReplay::resume(prefix(), f.heads[5].clone()).unwrap();
    assert!(replay.finish_resumable().is_err());
}

#[test]
fn durable_generations_round_trip_verified_and_staging_without_authority_confusion() {
    use std::collections::BTreeMap;
    let f = Fixture::new();
    let final_head = f.heads[5].clone();
    let full = f.replay_to(5).finish_resumable().unwrap();
    for cut in 0..=5 {
        let mut chunks = BTreeMap::new();
        let prefix = f.replay_to(cut).finish_resumable().unwrap();
        let manifest = prefix
            .write_generation(|hash, bytes| {
                chunks.insert(hash.clone(), bytes.to_vec());
                Ok(())
            })
            .unwrap();
        let hash = sha256_hex(&manifest);
        let read = |id: &sync_protocol::Sha256Hex, _: usize| {
            chunks
                .get(id)
                .cloned()
                .ok_or_else(|| "missing chunk".into())
        };
        let restored =
            sync_engine::ResumableCheckpoint::restore_generation(&manifest, &hash, read).unwrap();
        assert_eq!(restored.operation_ids(), prefix.operation_ids());
        assert_eq!(restored.replica_sequences(), prefix.replica_sequences());
        let mut replay = ConfirmedReplay::resume(restored, final_head.clone()).unwrap();
        let staging = replay
            .write_staging_generation(|hash, bytes| {
                chunks.insert(hash.clone(), bytes.to_vec());
                Ok(())
            })
            .unwrap();
        let staging_hash = sha256_hex(&staging);
        let read = |id: &sync_protocol::Sha256Hex, _: usize| {
            chunks
                .get(id)
                .cloned()
                .ok_or_else(|| "missing chunk".into())
        };
        assert!(sync_engine::ResumableCheckpoint::restore_generation(
            &staging,
            &staging_hash,
            read
        )
        .is_err());
        replay =
            ConfirmedReplay::restore_staging_generation(&staging, &staging_hash, &final_head, read)
                .unwrap();
        for (i, bytes) in f.envelopes.iter().enumerate().skip(cut) {
            replay = replay.advance(i as u64 + 1, bytes).unwrap();
        }
        let restored = replay.finish_resumable().unwrap();
        assert_eq!(
            restored.verified().snapshot_bytes().unwrap(),
            full.verified().snapshot_bytes().unwrap()
        );
        assert_eq!(
            restored.verified().history_bytes().unwrap(),
            full.verified().history_bytes().unwrap()
        );
        assert_eq!(restored.operation_ids(), full.operation_ids());
    }
}

#[test]
fn generation_restore_rejects_missing_corrupt_and_unbound_components() {
    use std::collections::BTreeMap;
    let f = Fixture::new();
    let mut chunks = BTreeMap::new();
    let manifest = f
        .replay_to(5)
        .finish_resumable()
        .unwrap()
        .write_generation(|hash, bytes| {
            chunks.insert(hash.clone(), bytes.to_vec());
            Ok(())
        })
        .unwrap();
    let digest = sha256_hex(&manifest);
    let read = |id: &sync_protocol::Sha256Hex, _: usize| {
        chunks
            .get(id)
            .cloned()
            .ok_or_else(|| "missing chunk".into())
    };
    assert!(sync_engine::ResumableCheckpoint::restore_generation(
        &manifest,
        &sha256_hex(b"other"),
        read
    )
    .is_err());
    for missing in chunks.keys() {
        assert!(sync_engine::ResumableCheckpoint::restore_generation(
            &manifest,
            &digest,
            |id, limit| {
                if id == missing {
                    Err("missing chunk".into())
                } else {
                    read(id, limit)
                }
            }
        )
        .is_err());
        assert!(sync_engine::ResumableCheckpoint::restore_generation(
            &manifest,
            &digest,
            |id, limit| {
                let mut bytes = read(id, limit)?;
                if id == missing {
                    bytes.push(0);
                }
                Ok(bytes)
            }
        )
        .is_err());
    }
}
