use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::PathBuf;

use serde::Deserialize;
use sync_protocol::{OperationId, SyncOperationV2};

use crate::sync_outbound::{read_config, versioned_checkpoint, DeviceGeometry};

const FLAG: &str = "--nested-sync-maintenance";
const MAX_OPERATION_BYTES: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Migrate,
    Sync(DeviceGeometry),
    Apply(DeviceGeometry),
    Author(DeviceGeometry, PathBuf),
    AuthorOffline(DeviceGeometry, PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    root: PathBuf,
    dir: PathBuf,
    action: Action,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderRequest {
    operation_id: OperationId,
    operation: SyncOperationV2,
}

pub fn parse_command(args: &[String]) -> Result<Option<Command>, String> {
    if !args
        .iter()
        .any(|arg| arg == FLAG || arg.starts_with("--nested-sync-maintenance="))
    {
        return Ok(None);
    }
    if args.first().map(String::as_str) != Some(FLAG) {
        return Err("nested sync maintenance must be a standalone command".into());
    }
    let action = args
        .get(1)
        .ok_or("missing nested sync maintenance action")?;
    let mut flags = BTreeMap::new();
    let mut chunks = args[2..].chunks_exact(2);
    for pair in &mut chunks {
        if !matches!(
            pair[0].as_str(),
            "--data-dir" | "--sync-dir" | "--width" | "--height" | "--stride" | "--operation-file"
        ) || pair[1].is_empty()
            || pair[1].starts_with("--")
            || flags.insert(pair[0].as_str(), pair[1].as_str()).is_some()
        {
            return Err("invalid or duplicate nested sync maintenance flag".into());
        }
    }
    if !chunks.remainder().is_empty() {
        return Err("missing nested sync maintenance flag value".into());
    }
    let root = PathBuf::from(flags.remove("--data-dir").ok_or("missing --data-dir")?);
    let dir = PathBuf::from(flags.remove("--sync-dir").ok_or("missing --sync-dir")?);
    if !root.is_absolute() || !dir.is_absolute() {
        return Err("nested sync maintenance requires absolute paths".into());
    }
    let action = if action == "migrate" {
        Action::Migrate
    } else {
        let mut number = |flag| {
            flags
                .remove(flag)
                .ok_or("missing maintenance geometry")?
                .parse::<u32>()
                .map_err(|_| "invalid maintenance geometry")
        };
        let width = number("--width")?;
        let height = number("--height")?;
        let line_length = number("--stride")?;
        if width == 0
            || height == 0
            || line_length < width
            || u64::from(line_length) * u64::from(height) > 32 * 1024 * 1024
        {
            return Err("invalid maintenance geometry".into());
        }
        let device = DeviceGeometry {
            width,
            height,
            line_length,
        };
        match action.as_str() {
            "sync" => Action::Sync(device),
            "apply" => Action::Apply(device),
            "author" | "author-offline" => {
                let path = PathBuf::from(
                    flags
                        .remove("--operation-file")
                        .ok_or("missing --operation-file")?,
                );
                if !path.is_absolute() {
                    return Err("operation file path must be absolute".into());
                }
                if action == "author-offline" {
                    Action::AuthorOffline(device, path)
                } else {
                    Action::Author(device, path)
                }
            }
            _ => return Err("unknown nested sync maintenance action".into()),
        }
    };
    if !flags.is_empty() {
        return Err("unexpected flag for nested sync maintenance action".into());
    }
    Ok(Some(Command { root, dir, action }))
}

fn read_request(path: PathBuf) -> Result<FolderRequest, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_OPERATION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_OPERATION_BYTES {
        return Err("nested sync operation file exceeds byte limit".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

impl Command {
    pub fn run(self) -> Result<(), String> {
        let Self { root, dir, action } = self;
        match action {
            Action::Migrate => {
                let cfg = read_config(&dir)?;
                let epoch = versioned_checkpoint::migrate_verified(&root, &dir, &cfg)?;
                println!("nested_sync_migrated epoch={}", epoch.v);
            }
            Action::Sync(device) => {
                let cfg = read_config(&dir)?;
                let report = versioned_checkpoint::synchronize_once(&root, &dir, device, &cfg)?;
                println!(
                    "nested_sync_complete through={} uploaded={} pending={} gate={}",
                    report.through, report.uploaded, report.pending, report.accept_nested_folders
                );
            }
            Action::Apply(device) => {
                let report = versioned_checkpoint::apply_checkpoint(&root, &dir, device, None)?;
                println!("nested_sync_apply_complete changed={}", report.changed());
            }
            Action::Author(device, path) => {
                let request = read_request(path)?;
                let cfg = read_config(&dir)?;
                match versioned_checkpoint::author_folder(
                    &root,
                    &dir,
                    device,
                    &cfg,
                    request.operation_id,
                    request.operation,
                )? {
                    versioned_checkpoint::FolderAuthorResult::Materialized => {
                        println!("nested_sync_author_materialized");
                    }
                    versioned_checkpoint::FolderAuthorResult::JournaledNeedsRecovery(error) => {
                        return Err(format!(
                            "nested_sync_author_journaled_needs_recovery: {error}"
                        ));
                    }
                }
            }
            Action::AuthorOffline(device, path) => {
                let request = read_request(path)?;
                use versioned_checkpoint::OfflineAuthorResult;
                match versioned_checkpoint::author_offline(
                    &root,
                    &dir,
                    device,
                    request.operation_id,
                    request.operation,
                )? {
                    OfflineAuthorResult::Materialized => {
                        println!("nested_sync_offline_author_materialized");
                    }
                    OfflineAuthorResult::AlreadyJournaled => {
                        println!("nested_sync_offline_author_already_journaled");
                    }
                    OfflineAuthorResult::JournaledNeedsRecovery(error) => {
                        return Err(format!(
                            "nested_sync_offline_author_journaled_needs_recovery: {error}"
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<Command>, String> {
        parse_command(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn maintenance_is_explicit_and_strict() {
        assert!(parse(&["--confirm-write"]).unwrap().is_none());
        let args = [
            FLAG,
            "migrate",
            "--data-dir",
            "/library",
            "--sync-dir",
            "/sync",
        ];
        assert!(matches!(
            parse(&args).unwrap().unwrap().action,
            Action::Migrate
        ));
        assert!(parse(&[FLAG, "migrate", "--data-dir", "/library"]).is_err());
        let mut extra = args.to_vec();
        extra.extend(["--confirm-write", "yes"]);
        assert!(parse(&extra).is_err());
        assert!(parse(&["--confirm-write", FLAG, "migrate"]).is_err());
        let mut duplicate = args.to_vec();
        duplicate.extend(["--data-dir", "/other"]);
        assert!(parse(&duplicate).is_err());
    }

    #[test]
    fn geometry_and_author_request_are_required() {
        let args = [
            FLAG,
            "sync",
            "--data-dir",
            "/library",
            "--sync-dir",
            "/sync",
            "--width",
            "200",
            "--height",
            "160",
            "--stride",
            "208",
        ];
        assert!(matches!(
            parse(&args).unwrap().unwrap().action,
            Action::Sync(_)
        ));
        let mut wrong = args;
        wrong[11] = "199";
        assert!(parse(&wrong).is_err());
        let mut author = args;
        author[1] = "author";
        assert!(parse(&author).is_err());
        let mut request = author.to_vec();
        request.extend(["--operation-file", "/request.json"]);
        assert!(matches!(
            parse(&request).unwrap().unwrap().action,
            Action::Author(_, _)
        ));
        request[1] = "author-offline";
        assert!(matches!(
            parse(&request).unwrap().unwrap().action,
            Action::AuthorOffline(_, _)
        ));
    }
}
