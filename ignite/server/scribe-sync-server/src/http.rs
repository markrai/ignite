//! Versioned HTTP API (`/v1`) over [`Store`]. Loopback only in S2A (no auth yet).
//!
//! ```text
//! POST /v1/libraries                                   canonical SyncSnapshotV1 genesis
//! GET  /v1/libraries/{id}                              {library_id, genesis_sha256, head_server_seq, snapshot_sha256, accept_set_page_background}
//! GET  /v1/libraries/{id}/genesis                      {library_id, genesis_sha256, snapshot}
//! POST /v1/libraries/{id}/operations                   {"envelopes":[SyncEnvelopeV1…]} (≤ MAX_BATCH)
//! GET  /v1/libraries/{id}/operations?after=N&limit=M   {library_id, head_server_seq, operations:[{server_seq, envelope}], next_after}
//! GET  /v1/libraries/{id}/snapshot                     {library_id, through_server_seq, snapshot_sha256, snapshot}
//! PUT  /v1/blobs/{sha256}                              raw bytes (content-addressed)
//! GET  /v1/blobs/{sha256}
//! ```
//!
//! Envelopes and snapshots are embedded as raw JSON: exactly the stored canonical bytes.
//!
//! Transport: `hyper` HTTP/1.1 on a `tokio` runtime. Every connection is its own task (keep-alive
//! connections can never starve one another), request bodies are size-limited while streaming,
//! and ledger work runs on `spawn_blocking`. (S2A first used `tiny_http`; its connection
//! `TaskPool` can strand a newly accepted keep-alive connection in its queue while every pool
//! thread serves a long-lived connection — observed on Linux as a client whose request was
//! never read. Routing below is transport-independent.)
//! Status codes: 200/201 success; 400 malformed/non-canonical/unknown fields/wrong version/
//! wrong library/oversized batch; 404 unknown library/blob/route; 405 method; 409 sequencing
//! or identity conflicts; 413 body too large; 422 semantic refusal or missing blobs; 500 storage.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sync_protocol::genesis_transfer::{GenesisTransferCapability, GenesisTransferManifest};
use tokio::sync::watch;

use crate::auth::TokenVerifier;
use crate::store::{Store, StoreError};
use crate::web::{StaticReply, WebRoot};

/// Largest JSON request body.
pub const MAX_JSON_BODY: usize = 4 * 1024 * 1024;
/// Largest blob body (Kindle backgrounds are ~4.6 MB).
pub const MAX_BLOB_BODY: usize = 32 * 1024 * 1024;
/// Most envelopes per submission.
pub const MAX_BATCH: usize = 100;
pub const DEFAULT_TAIL_LIMIT: i64 = 100;
pub const MAX_TAIL_LIMIT: i64 = 500;
/// Transport-independent response.
pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

fn json(status: u16, body: Vec<u8>) -> Reply {
    Reply {
        status,
        content_type: "application/json",
        body,
    }
}

fn error(status: u16, code: &str, message: impl std::fmt::Display) -> Reply {
    #[derive(Serialize)]
    struct E<'a> {
        error: &'a str,
        message: String,
    }
    json(
        status,
        serde_json::to_vec(&E {
            error: code,
            message: message.to_string(),
        })
        .unwrap(),
    )
}

fn store_error(e: StoreError) -> Reply {
    match e {
        StoreError::BadRequest { code, message } => error(400, code, message),
        StoreError::NotFound { code, message } => error(404, code, message),
        StoreError::Conflict { code, message } => error(409, code, message),
        StoreError::Semantic { index, error: se } => {
            #[derive(Serialize)]
            struct S<'a> {
                error: &'a str,
                semantic_code: &'a str,
                envelope_index: usize,
                message: String,
            }
            json(
                422,
                serde_json::to_vec(&S {
                    error: "semantic_refusal",
                    semantic_code: se.code.as_str(),
                    envelope_index: index,
                    message: se.message,
                })
                .unwrap(),
            )
        }
        StoreError::MissingBlobs(missing) => {
            #[derive(Serialize)]
            struct M {
                error: &'static str,
                missing_blobs: Vec<String>,
            }
            json(
                422,
                serde_json::to_vec(&M {
                    error: "missing_blobs",
                    missing_blobs: missing,
                })
                .unwrap(),
            )
        }
        StoreError::Internal(m) => error(500, "internal", m),
        StoreError::CommitUncertain(m) => error(500, "commit_uncertain", m),
    }
}

fn raw(bytes: Vec<u8>) -> Box<RawValue> {
    RawValue::from_string(String::from_utf8(bytes).expect("stored canonical JSON is UTF-8"))
        .expect("stored canonical JSON is valid")
}

/// Body limit for a request path.
fn body_limit(path: &str) -> usize {
    if path.starts_with("/v1/blobs/") {
        MAX_BLOB_BODY
    } else {
        MAX_JSON_BODY
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

/// Route one request (body already read and size-limited). Blocking: runs off the reactor.
pub fn route(store: &Store, method: &str, url: &str, body: &[u8]) -> Reply {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let protocol = if segs.starts_with(&["v1", "libraries"]) {
        let mut versions = query
            .split('&')
            .filter(|part| *part == "protocol" || part.starts_with("protocol="));
        match (versions.next(), versions.next()) {
            (None | Some("protocol=1"), None) => 1,
            (Some("protocol=2"), None) => 2,
            _ => return error(400, "invalid_query", "protocol must be 1 or 2, once"),
        }
    } else {
        1
    };
    match (segs.as_slice(), method) {
        (["v1", "genesis-transfer"], "GET") => json(
            200,
            serde_json::to_vec(&GenesisTransferCapability::default()).unwrap(),
        ),
        (["v1", "genesis-transfer"], "POST") => {
            let manifest: GenesisTransferManifest = match serde_json::from_slice(body) {
                Ok(manifest) => manifest,
                Err(e) => return error(400, "invalid_transfer", e),
            };
            match store.bootstrap_transfer(&manifest) {
                Ok((info, created)) => json(if created { 201 } else { 200 }, info_json(&info)),
                Err(e) => store_error(e),
            }
        }
        (["v1", "libraries", id, "genesis-transfer"], "GET") => {
            match store.genesis_transfer_info(id, protocol == 2) {
                Ok(info) => json(200, serde_json::to_vec(&info).unwrap()),
                Err(e) => store_error(e),
            }
        }
        (["v1", "libraries", id, "genesis-transfer", index], "GET") => {
            let index = match index.parse::<usize>() {
                Ok(index) => index,
                Err(e) => return error(400, "invalid_transfer", e),
            };
            let Some(hash) = query_param(query, "sha256") else {
                return error(400, "invalid_transfer", "genesis digest required");
            };
            let hash = match sync_protocol::Sha256Hex::parse(&hash) {
                Ok(hash) => hash,
                Err(e) => return error(400, "invalid_transfer", e),
            };
            match store.genesis_transfer_chunk(id, protocol == 2, &hash, index) {
                Ok(bytes) => Reply {
                    status: 200,
                    content_type: "application/octet-stream",
                    body: bytes,
                },
                Err(e) => store_error(e),
            }
        }
        (["v1", "libraries"], "POST") if protocol == 2 => {
            error(400, "unsupported_version", "bootstrap requires a V1 genesis")
        }
        (["v1", "libraries"], "GET") if protocol == 2 => match store.list_libraries_v2() {
            Ok(libs) => {
                let libraries: Vec<_> = libs
                    .into_iter()
                    .map(|(l, version)| {
                        serde_json::json!({
                            "library_id": l.library_id.to_string(),
                            "head_server_seq": l.head_server_seq,
                            "snapshot_sha256": l.snapshot_sha256,
                            "notebook_count": l.notebook_count,
                            "page_count": l.page_count,
                            "snapshot_version": version,
                        })
                    })
                    .collect();
                json(
                    200,
                    serde_json::to_vec(&serde_json::json!({
                        "v": 2,
                        "libraries": libraries,
                    }))
                    .unwrap(),
                )
            }
            Err(e) => store_error(e),
        },
        (["v1", "libraries", id], "GET") if protocol == 2 => match store.head_v2(id) {
            Ok((info, cur, version)) => json(
                200,
                serde_json::to_vec(&serde_json::json!({
                    "library_id": info.library_id.to_string(),
                    "genesis_sha256": info.genesis_sha256,
                    "head_server_seq": info.head_server_seq,
                    "snapshot_sha256": cur.snapshot_sha256,
                    "protocol_version": 2,
                    "snapshot_version": version,
                    "nested_folders_active": version == 2,
                    "accept_nested_folders": store.accept_nested_folders.load(Ordering::SeqCst),
                    "accept_set_page_background": store.accept_set_page_background.load(Ordering::SeqCst),
                    "accept_replace_stroke_lineages": store.accept_replace_stroke_lineages.load(Ordering::SeqCst),
                }))
                .unwrap(),
            ),
            Err(e) => store_error(e),
        },
        (["v1", "libraries", id, "genesis"], "GET") if protocol == 2 => {
            match store.genesis_v2(id) {
                Ok(bytes) => {
                    #[derive(Serialize)]
                    struct G<'a> {
                        library_id: &'a str,
                        genesis_sha256: String,
                        snapshot: Box<RawValue>,
                    }
                    json(
                        200,
                        serde_json::to_vec(&G {
                            library_id: id,
                            genesis_sha256: sync_protocol::sha256_hex(&bytes).to_string(),
                            snapshot: raw(bytes),
                        })
                        .unwrap(),
                    )
                }
                Err(e) => store_error(e),
            }
        }
        (["v1", "libraries"], "POST") => match store.bootstrap(body) {
            Ok((info, created)) => json(if created { 201 } else { 200 }, info_json(&info)),
            Err(e) => store_error(e),
        },
        (["v1", "libraries"], "GET") => match store.list_libraries() {
            Ok(libs) => {
                #[derive(Serialize)]
                struct L {
                    library_id: String,
                    head_server_seq: i64,
                    snapshot_sha256: String,
                    notebook_count: usize,
                    page_count: usize,
                }
                #[derive(Serialize)]
                struct Out {
                    v: u32,
                    libraries: Vec<L>,
                }
                json(
                    200,
                    serde_json::to_vec(&Out {
                        v: 1,
                        libraries: libs
                            .into_iter()
                            .map(|l| L {
                                library_id: l.library_id.to_string(),
                                head_server_seq: l.head_server_seq,
                                snapshot_sha256: l.snapshot_sha256,
                                notebook_count: l.notebook_count,
                                page_count: l.page_count,
                            })
                            .collect(),
                    })
                    .unwrap(),
                )
            }
            Err(e) => store_error(e),
        },
        (["v1", "libraries", id], "GET") => match store.head_v1(id) {
            Ok((info, cur, _)) => {
                // Omit the field while the gate is off so v0.9.22 Web (deny-unknown LibraryHead)
                // can keep polling. Include `true` only after the operator activates Change Paper.
                let mut body = serde_json::json!({
                    "library_id": info.library_id.to_string(),
                    "genesis_sha256": info.genesis_sha256,
                    "head_server_seq": info.head_server_seq,
                    "snapshot_sha256": cur.snapshot_sha256,
                });
                if store.accept_set_page_background.load(Ordering::SeqCst) {
                    body["accept_set_page_background"] = serde_json::Value::Bool(true);
                }
                json(200, serde_json::to_vec(&body).unwrap())
            }
            Err(e) => store_error(e),
        },
        (["v1", "libraries", id, "genesis"], "GET") => {
            match (store.library(id), store.genesis(id)) {
                (Ok(info), Ok(bytes)) => {
                    #[derive(Serialize)]
                    struct G {
                        library_id: String,
                        genesis_sha256: String,
                        snapshot: Box<RawValue>,
                    }
                    json(
                        200,
                        serde_json::to_vec(&G {
                            library_id: info.library_id.to_string(),
                            genesis_sha256: info.genesis_sha256,
                            snapshot: raw(bytes),
                        })
                        .unwrap(),
                    )
                }
                (Err(e), _) | (_, Err(e)) => store_error(e),
            }
        }
        (["v1", "libraries", id, "snapshot"], "GET") => match if protocol == 2 {
            store.snapshot_v2(id)
        } else {
            store.snapshot(id)
        } {
            Ok(cur) => {
                #[derive(Serialize)]
                struct S {
                    library_id: String,
                    through_server_seq: i64,
                    snapshot_sha256: String,
                    snapshot: Box<RawValue>,
                }
                json(
                    200,
                    serde_json::to_vec(&S {
                        library_id: id.to_string(),
                        through_server_seq: cur.through_server_seq,
                        snapshot_sha256: cur.snapshot_sha256,
                        snapshot: raw(cur.snapshot_bytes),
                    })
                    .unwrap(),
                )
            }
            Err(e) => store_error(e),
        },
        (["v1", "libraries", id, "operations"], "POST") => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Submit<'a> {
                #[serde(borrow)]
                envelopes: Vec<&'a RawValue>,
            }
            let sub: Submit<'_> = match serde_json::from_slice(body) {
                Ok(s) => s,
                Err(e) => return error(400, "invalid_json", e),
            };
            if sub.envelopes.is_empty() || sub.envelopes.len() > MAX_BATCH {
                return error(
                    400,
                    "invalid_batch_size",
                    format!(
                        "need 1..={MAX_BATCH} envelopes, got {}",
                        sub.envelopes.len()
                    ),
                );
            }
            let raws: Vec<Vec<u8>> = sub
                .envelopes
                .iter()
                .map(|r| r.get().as_bytes().to_vec())
                .collect();
            match if protocol == 2 {
                store.submit_v2(id, &raws)
            } else {
                store.submit(id, &raws)
            } {
                Ok((head, results)) => {
                    if store
                        .hooks
                        .fail_drop_response_after_commit
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        return error(500, "injected_dropped_ack", "response dropped after commit");
                    }
                    #[derive(Serialize)]
                    struct A {
                        operation_id: String,
                        server_seq: i64,
                        outcome: String,
                        duplicate: bool,
                    }
                    #[derive(Serialize)]
                    struct Out {
                        library_id: String,
                        head_server_seq: i64,
                        results: Vec<A>,
                    }
                    json(
                        200,
                        serde_json::to_vec(&Out {
                            library_id: id.to_string(),
                            head_server_seq: head,
                            results: results
                                .into_iter()
                                .map(|r| A {
                                    operation_id: r.operation_id,
                                    server_seq: r.server_seq,
                                    outcome: r.outcome,
                                    duplicate: r.duplicate,
                                })
                                .collect(),
                        })
                        .unwrap(),
                    )
                }
                Err(e) => store_error(e),
            }
        }
        (["v1", "libraries", id, "operations"], "GET") => {
            let after = match query_param(query, "after").map(|v| v.parse::<i64>()) {
                None => 0,
                Some(Ok(v)) if v >= 0 => v,
                _ => return error(400, "invalid_query", "after must be an integer >= 0"),
            };
            let limit = match query_param(query, "limit").map(|v| v.parse::<i64>()) {
                None => DEFAULT_TAIL_LIMIT,
                Some(Ok(v)) if (1..=MAX_TAIL_LIMIT).contains(&v) => v,
                _ => {
                    return error(
                        400,
                        "invalid_query",
                        format!("limit must be 1..={MAX_TAIL_LIMIT}"),
                    )
                }
            };
            match if protocol == 2 {
                store.tail_v2(id, after, limit)
            } else {
                store.tail(id, after, limit)
            } {
                Ok((head, entries)) => {
                    #[derive(Serialize)]
                    struct E {
                        server_seq: i64,
                        envelope: Box<RawValue>,
                    }
                    #[derive(Serialize)]
                    struct T {
                        library_id: String,
                        head_server_seq: i64,
                        operations: Vec<E>,
                        next_after: i64,
                    }
                    let next_after = entries.last().map_or(after, |e| e.server_seq);
                    json(
                        200,
                        serde_json::to_vec(&T {
                            library_id: id.to_string(),
                            head_server_seq: head,
                            operations: entries
                                .into_iter()
                                .map(|e| E {
                                    server_seq: e.server_seq,
                                    envelope: raw(e.envelope_bytes),
                                })
                                .collect(),
                            next_after,
                        })
                        .unwrap(),
                    )
                }
                Err(e) => store_error(e),
            }
        }
        (["v1", "blobs", sha], "PUT") => match store.put_blob(sha, body) {
            Ok(created) => {
                let out = serde_json::json!({
                    "sha256": sha, "byte_len": body.len(), "created": created
                });
                json(
                    if created { 201 } else { 200 },
                    serde_json::to_vec(&out).unwrap(),
                )
            }
            Err(e) => store_error(e),
        },
        (["v1", "blobs", sha], "GET") => match store.get_blob(sha) {
            Ok(bytes) => Reply {
                status: 200,
                content_type: "application/octet-stream",
                body: bytes,
            },
            Err(e) => store_error(e),
        },
        (["v1", "libraries"], _)
        | (["v1", "libraries", _], _)
        | (["v1", "genesis-transfer"], _)
        | (["v1", "libraries", _, "genesis-transfer", _], _)
        | (["v1", "libraries", _, "genesis" | "snapshot" | "operations" | "genesis-transfer"], _)
        | (["v1", "blobs", _], _) => error(405, "method_not_allowed", method),
        _ => error(404, "unknown_route", path),
    }
}

fn info_json(info: &crate::store::LibraryInfo) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "library_id": info.library_id.to_string(),
        "genesis_sha256": info.genesis_sha256,
        "head_server_seq": info.head_server_seq,
    }))
    .unwrap()
}

/// Server exposure + authentication (S2B).
#[derive(Clone, Default)]
pub struct ServerConfig {
    /// When set, every `/v1` request must carry `Authorization: Bearer <token>`.
    pub auth: Option<TokenVerifier>,
    /// S3A: serve the ignite-web bundle for non-`/v1` paths. `None` = no static behavior at all.
    pub web_root: Option<WebRoot>,
    /// D1 product mode: the control plane (`/control/*` routes + `/v1` authorization). When set
    /// it replaces `auth` for `/v1`; the sync routes themselves are unchanged.
    pub control: Option<Arc<dyn ControlPlane>>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("auth", &self.auth)
            .field("web_root", &self.web_root)
            .field("control", &self.control.as_ref().map(|_| "<control plane>"))
            .finish()
    }
}

/// Transport-independent view of one request for the control plane. Only the headers the
/// control plane needs are captured (never logged by this crate).
#[derive(Clone, Debug)]
pub struct RequestInfo {
    pub method: String,
    /// Path plus query, as received.
    pub url: String,
    pub peer: Option<SocketAddr>,
    pub authorization: Option<String>,
    pub cookie: Option<String>,
    pub origin: Option<String>,
    pub host: Option<String>,
    /// `X-Scribe-Request` (anti-CSRF marker: a custom header cross-origin pages cannot send
    /// without a CORS preflight, which this server never grants).
    pub scribe_request: Option<String>,
    pub user_agent: Option<String>,
    pub content_type: Option<String>,
    /// `Content-Length` as received (unparsed).
    pub content_length: Option<String>,
}

impl RequestInfo {
    fn from_parts(parts: &hyper::http::request::Parts, peer: Option<SocketAddr>) -> Self {
        let h = |name: &str| {
            parts
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        Self {
            method: parts.method.as_str().to_string(),
            url: parts.uri.path_and_query().map_or_else(
                || parts.uri.path().to_string(),
                |pq| pq.as_str().to_string(),
            ),
            peer,
            authorization: h("authorization"),
            cookie: h("cookie"),
            origin: h("origin"),
            host: h("host"),
            scribe_request: h("x-scribe-request"),
            user_agent: h("user-agent"),
            content_type: h("content-type"),
            content_length: h("content-length"),
        }
    }

    pub fn path(&self) -> &str {
        self.url.split_once('?').map_or(&self.url, |(p, _)| p)
    }
}

/// A control-plane response (JSON by convention) with optional extra headers (`Set-Cookie`).
#[derive(Clone, Debug)]
pub struct ControlReply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    pub headers: Vec<(&'static str, String)>,
}

/// D1 product control plane. Implementations are blocking (called off the reactor).
pub trait ControlPlane: Send + Sync + 'static {
    /// Handle a `/control/...` request. The body is already size-limited.
    fn handle(&self, store: &Store, req: &RequestInfo, body: &[u8]) -> ControlReply;
    /// Authorize one `/v1` request. `Err` carries the refusal (status + code + message).
    fn authorize_sync(&self, req: &RequestInfo) -> Result<(), (u16, &'static str, &'static str)>;
    /// D1.1 network boundary: may a TCP connection accepted on `local` from `peer` be served?
    /// `false` closes it before any HTTP is read. Default: accept (developer server unchanged).
    fn accept(&self, _local: SocketAddr, _peer: SocketAddr) -> bool {
        true
    }
    /// Is this `/control/...` request a streaming upload (instead of the 64 KiB in-memory
    /// path)? Headers only, no I/O. Default: no streaming routes.
    fn upload_route(&self, _req: &RequestInfo) -> bool {
        false
    }
    /// Authorize and prepare a streaming upload. Blocking; called before any body byte is
    /// read. An `Err` reply is sent with `Connection: close` and the body is never read (so an
    /// `Expect: 100-continue` client is never told to send it).
    fn begin_upload(&self, _store: &Store, _req: &RequestInfo) -> Result<UploadSlot, ControlReply> {
        Err(control_error(404, "not_found", "unknown control route"))
    }
    /// The whole body was written to the slot's sink and flushed; the sink is closed. Blocking.
    fn finish_upload(
        &self,
        _store: &Store,
        _req: &RequestInfo,
        _ticket: UploadTicket,
        _body: UploadedBody,
    ) -> ControlReply {
        control_error(404, "not_found", "unknown control route")
    }
    /// Is this `/control/...` request a streamed file download? Headers only, no I/O.
    /// Default: no download routes.
    fn download_route(&self, _req: &RequestInfo) -> bool {
        false
    }
    /// Authorize and open a download. Blocking. An `Err` reply is sent as an ordinary
    /// control reply (JSON); nothing of the file is sent.
    fn begin_download(
        &self,
        _store: &Store,
        _req: &RequestInfo,
    ) -> Result<DownloadSlot, ControlReply> {
        Err(control_error(404, "not_found", "unknown control route"))
    }
}

/// A file the plane has authorized for download, already open. The transport sends exactly
/// `length` bytes from its start in chunks of at most `chunk` bytes, then drops `ticket`
/// (also when the client disconnects early), which closes nothing else.
pub struct DownloadSlot {
    pub file: std::fs::File,
    pub length: u64,
    pub content_type: &'static str,
    /// Extra response headers (e.g. `Content-Disposition`), chosen by the plane.
    pub headers: Vec<(&'static str, String)>,
    pub chunk: usize,
    /// Plane-owned state held for as long as the file is being sent.
    pub ticket: Box<dyn std::any::Any + Send>,
}

/// Plane-owned state of one streaming upload (e.g. the private file's cleanup guard and the
/// concurrency permit). The transport drops it on every failure path, after the sink.
pub type UploadTicket = Box<dyn std::any::Any + Send>;

/// A streaming upload accepted by [`ControlPlane::begin_upload`].
pub struct UploadSlot {
    /// Where the body goes (written off the reactor, in arrival order).
    pub sink: Box<dyn std::io::Write + Send>,
    /// Refused (413) as soon as more bytes than this arrive, whatever `Content-Length` said.
    pub max_bytes: u64,
    /// Longest wait for the next body frame.
    pub idle_timeout: Duration,
    /// Longest whole transfer (including waiting for a slow sink).
    pub deadline: Duration,
    pub ticket: UploadTicket,
}

/// A completely received upload body.
#[derive(Clone, Debug)]
pub struct UploadedBody {
    pub bytes: u64,
    pub sha256: sync_protocol::Sha256Hex,
}

/// Chunks queued between the connection task and the blocking writer (backpressure: the
/// connection stops reading while the queue is full).
const UPLOAD_QUEUE: usize = 8;
/// Largest queued chunk. Each body frame (whatever size hyper hands over) is copied into
/// chunks of at most this size, so a queued chunk never keeps a larger frame buffer alive.
pub const UPLOAD_CHUNK: usize = 64 * 1024;
/// Most upload payload bytes ever waiting in the queue: 512 KiB. Besides the queue, one
/// upload holds at most the frame being split (bounded by hyper's read buffer), the chunk
/// the writer is writing, and the plane's sink buffer.
pub const MAX_QUEUED_UPLOAD_BYTES: usize = UPLOAD_QUEUE * UPLOAD_CHUNK;

/// `data` as owned chunks of at most `max` bytes, in order.
fn bounded_chunks(data: &[u8], max: usize) -> impl Iterator<Item = Bytes> + '_ {
    data.chunks(max).map(Bytes::copy_from_slice)
}

/// Largest control-plane request body.
pub const MAX_CONTROL_BODY: usize = 64 * 1024;

/// Chunks queued between a download's file reader and its connection (backpressure: the
/// reader stops while the connection has not taken them).
const DOWNLOAD_QUEUE: usize = 2;

/// The body of every response: an in-memory buffer (every ordinary reply, unchanged) or a
/// streamed file (control-plane downloads only).
pub enum ResponseBody {
    Full(Full<Bytes>),
    File(FileBody),
}

impl hyper::body::Body for ResponseBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, std::io::Error>>> {
        match self.get_mut() {
            Self::Full(b) => std::pin::Pin::new(b)
                .poll_frame(cx)
                .map(|f| f.map(|r| r.map_err(|never| match never {}))),
            Self::File(f) => std::pin::Pin::new(f).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Full(b) => b.is_end_stream(),
            Self::File(f) => f.remaining == 0,
        }
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        match self {
            Self::Full(b) => b.size_hint(),
            Self::File(f) => hyper::body::SizeHint::with_exact(f.remaining),
        }
    }
}

/// A file sent in bounded chunks. A separate task reads each chunk with a short
/// `spawn_blocking` call (no thread is held while the client is slow) and hands it over a
/// bounded queue. Dropping the body (the client went away) closes the queue: the reader task
/// stops, closing the file and dropping the plane's ticket.
pub struct FileBody {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>,
    remaining: u64,
}

impl FileBody {
    /// Start sending `slot`'s file (must be called inside the runtime).
    fn spawn(slot: DownloadSlot) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(DOWNLOAD_QUEUE);
        let DownloadSlot {
            file,
            length,
            chunk,
            ticket,
            ..
        } = slot;
        let chunk = chunk.max(1) as u64;
        tokio::spawn(async move {
            let _ticket = ticket;
            let mut file = Some(file);
            let mut left = length;
            while left > 0 {
                let n = left.min(chunk) as usize;
                let f = file.take().expect("file is returned after each read");
                let read = tokio::task::spawn_blocking(move || {
                    let mut f = f;
                    let mut buf = vec![0u8; n];
                    let r = std::io::Read::read_exact(&mut f, &mut buf).map(|()| buf);
                    (f, r)
                })
                .await;
                let Ok((f, r)) = read else { break };
                file = Some(f);
                match r {
                    Ok(buf) => {
                        left -= n as u64;
                        if tx.send(Ok(Bytes::from(buf))).await.is_err() {
                            break; // the client is gone
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                }
            }
        });
        Self {
            rx,
            remaining: length,
        }
    }
}

impl hyper::body::Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, std::io::Error>>> {
        if self.remaining == 0 {
            return std::task::Poll::Ready(None);
        }
        let error = match self.rx.poll_recv(cx) {
            std::task::Poll::Ready(Some(Ok(b))) => {
                self.remaining = self.remaining.saturating_sub(b.len() as u64);
                return std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(b))));
            }
            std::task::Poll::Ready(Some(Err(e))) => e,
            // The reader stopped early: the response is cut short (never padded or faked).
            std::task::Poll::Ready(None) => std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "download source ended early",
            ),
            std::task::Poll::Pending => return std::task::Poll::Pending,
        };
        // Terminal: the error is reported once, later polls see the end, and closing the queue
        // stops the reader task (which closes the file and drops the plane's ticket).
        self.remaining = 0;
        self.rx.close();
        std::task::Poll::Ready(Some(Err(error)))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        hyper::body::SizeHint::with_exact(self.remaining)
    }
}

/// A control-plane download: authorize and open (off the reactor), then stream the file.
async fn serve_download(
    control: Arc<dyn ControlPlane>,
    store: Arc<Store>,
    info: RequestInfo,
) -> hyper::Response<ResponseBody> {
    let begin = tokio::task::spawn_blocking(move || control.begin_download(&store, &info)).await;
    let slot = match begin {
        Ok(Ok(slot)) => slot,
        Ok(Err(reply)) => return respond_control(reply).map(ResponseBody::Full),
        Err(_) => {
            return respond_control(control_error(500, "internal", "download failed"))
                .map(ResponseBody::Full)
        }
    };
    let mut b = hyper::Response::builder()
        .status(200)
        .header(hyper::header::CONTENT_TYPE, slot.content_type)
        .header(hyper::header::CONTENT_LENGTH, slot.length)
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer")
        // Ranges are not supported: always the whole verified file.
        .header(hyper::header::ACCEPT_RANGES, "none");
    for (k, v) in &slot.headers {
        b = b.header(*k, v.as_str());
    }
    b.body(ResponseBody::File(FileBody::spawn(slot)))
        .expect("download response parts are valid")
}

/// Every connection's service: control-plane downloads are streamed; everything else is
/// [`serve_request`], unchanged (an in-memory body).
async fn serve(
    store: Arc<Store>,
    config: Arc<ServerConfig>,
    peer: Option<SocketAddr>,
    req: hyper::Request<Incoming>,
) -> Result<hyper::Response<ResponseBody>, Infallible> {
    if let Some(control) = &config.control {
        let path = req.uri().path();
        if path.starts_with("/control/") {
            let (parts, body) = req.into_parts();
            let info = RequestInfo::from_parts(&parts, peer);
            if control.download_route(&info) {
                return Ok(serve_download(Arc::clone(control), store, info).await);
            }
            let req = hyper::Request::from_parts(parts, body);
            return serve_request(store, config, peer, req)
                .await
                .map(|r| r.map(ResponseBody::Full));
        }
    }
    serve_request(store, config, peer, req)
        .await
        .map(|r| r.map(ResponseBody::Full))
}

fn control_error(status: u16, code: &str, message: &str) -> ControlReply {
    ControlReply {
        status,
        content_type: "application/json",
        body: serde_json::to_vec(&serde_json::json!({ "error": code, "message": message }))
            .expect("serializable"),
        headers: Vec::new(),
    }
}

/// A reply sent before or while an upload body is unread: the connection is closed afterwards
/// instead of reading (draining) what is left of a possibly enormous body.
fn closing(mut reply: ControlReply) -> hyper::Response<Full<Bytes>> {
    reply.headers.push(("Connection", "close".into()));
    respond_control(reply)
}

enum Chunk {
    Data(Bytes),
    End,
}

enum StreamFailure {
    TooLarge,
    Body,
    Idle,
    Deadline,
    WriterGone,
}

/// Read body frames into the writer queue, enforcing the byte cap, idle timeout and deadline.
async fn stream_body(
    body: &mut Incoming,
    tx: &tokio::sync::mpsc::Sender<Chunk>,
    max: u64,
    idle: Duration,
    deadline: tokio::time::Instant,
) -> Result<(), StreamFailure> {
    let mut total = 0u64;
    loop {
        let now = tokio::time::Instant::now();
        let wait = idle.min(deadline.saturating_duration_since(now));
        let frame = match tokio::time::timeout(wait, body.frame()).await {
            Err(_) if tokio::time::Instant::now() >= deadline => {
                return Err(StreamFailure::Deadline)
            }
            Err(_) => return Err(StreamFailure::Idle),
            Ok(None) => break,
            Ok(Some(Err(_))) => return Err(StreamFailure::Body),
            Ok(Some(Ok(f))) => f,
        };
        let Ok(data) = frame.into_data() else {
            continue; // trailers carry no content
        };
        total = total.saturating_add(data.len() as u64);
        if total > max {
            return Err(StreamFailure::TooLarge);
        }
        for chunk in bounded_chunks(&data, UPLOAD_CHUNK) {
            match tokio::time::timeout_at(deadline, tx.send(Chunk::Data(chunk))).await {
                Err(_) => return Err(StreamFailure::Deadline),
                Ok(Err(_)) => return Err(StreamFailure::WriterGone),
                Ok(Ok(())) => {}
            }
        }
    }
    match tokio::time::timeout_at(deadline, tx.send(Chunk::End)).await {
        Err(_) => Err(StreamFailure::Deadline),
        Ok(Err(_)) => Err(StreamFailure::WriterGone),
        Ok(Ok(())) => Ok(()),
    }
}

/// Blocking writer: drains the queue into the sink while hashing. A closed queue without
/// `End` (connection dropped, limit, timeout) is an abort. The sink is always closed before
/// the ticket is released, so the plane's cleanup never races an open file.
fn write_upload(
    mut sink: Box<dyn std::io::Write + Send>,
    ticket: UploadTicket,
    mut rx: tokio::sync::mpsc::Receiver<Chunk>,
) -> Result<(UploadedBody, UploadTicket), Option<std::io::Error>> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut bytes = 0u64;
    let result = loop {
        match rx.blocking_recv() {
            Some(Chunk::Data(b)) => {
                if let Err(e) = sink.write_all(&b) {
                    break Err(Some(e));
                }
                h.update(&b);
                bytes += b.len() as u64;
            }
            Some(Chunk::End) => break sink.flush().map_err(Some),
            None => break Err(None),
        }
    };
    drop(rx);
    drop(sink);
    match result {
        Ok(()) => {
            let d: [u8; 32] = h.finalize().into();
            Ok((
                UploadedBody {
                    bytes,
                    sha256: sync_protocol::Sha256Hex::from_digest(&d),
                },
                ticket,
            ))
        }
        Err(e) => {
            drop(ticket);
            Err(e)
        }
    }
}

fn storage_full(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::StorageFull
        || e.kind() == std::io::ErrorKind::QuotaExceeded
        || matches!(e.raw_os_error(), Some(28) if cfg!(unix))
        || matches!(e.raw_os_error(), Some(39 | 112) if cfg!(windows))
}

/// A streaming control upload: authorize from headers, then stream the body to the plane's
/// sink through a bounded queue and a blocking writer, then let the plane finish it.
async fn serve_upload(
    control: Arc<dyn ControlPlane>,
    store: Arc<Store>,
    info: RequestInfo,
    mut body: Incoming,
) -> hyper::Response<Full<Bytes>> {
    let internal = || control_error(500, "internal", "upload failed");
    let begin = {
        let (control, store, info) = (Arc::clone(&control), Arc::clone(&store), info.clone());
        tokio::task::spawn_blocking(move || control.begin_upload(&store, &info)).await
    };
    let slot = match begin {
        Ok(Ok(slot)) => slot,
        Ok(Err(reply)) => return closing(reply),
        Err(_) => return closing(internal()),
    };
    let UploadSlot {
        sink,
        max_bytes,
        idle_timeout,
        deadline,
        ticket,
    } = slot;
    let deadline = tokio::time::Instant::now() + deadline;
    let (tx, rx) = tokio::sync::mpsc::channel(UPLOAD_QUEUE);
    // If this future is dropped (client gone), `tx` is dropped with it and the writer aborts
    // on its own: it never outlives the queue.
    let writer = tokio::task::spawn_blocking(move || write_upload(sink, ticket, rx));
    let streamed = stream_body(&mut body, &tx, max_bytes, idle_timeout, deadline).await;
    drop(tx);
    let written = writer.await;
    let failure = match (streamed, written) {
        (Ok(()), Ok(Ok((uploaded, ticket)))) => {
            let reply = tokio::task::spawn_blocking(move || {
                control.finish_upload(&store, &info, ticket, uploaded)
            })
            .await
            .unwrap_or_else(|_| internal());
            return respond_control(reply);
        }
        (_, Ok(Err(Some(e)))) if storage_full(&e) => control_error(
            507,
            "insufficient_storage",
            "not enough space to store the upload",
        ),
        (_, Ok(Err(Some(_)))) | (Err(StreamFailure::WriterGone), _) => internal(),
        (Err(StreamFailure::TooLarge), _) => {
            control_error(413, "body_too_large", &format!("limit {max_bytes} bytes"))
        }
        (Err(StreamFailure::Body), _) => {
            control_error(400, "bad_body", "the request body could not be read")
        }
        (Err(StreamFailure::Idle), _) => {
            control_error(408, "upload_idle_timeout", "no upload data arrived in time")
        }
        (Err(StreamFailure::Deadline), _) => {
            control_error(408, "upload_deadline", "the upload took too long")
        }
        _ => internal(),
    };
    closing(failure)
}

fn respond_control(reply: ControlReply) -> hyper::Response<Full<Bytes>> {
    let mut b = hyper::Response::builder()
        .status(reply.status)
        .header(hyper::header::CONTENT_TYPE, reply.content_type)
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer");
    for (k, v) in reply.headers {
        b = b.header(k, v);
    }
    b.body(Full::new(Bytes::from(reply.body)))
        .expect("control response parts are valid")
}

fn respond_static(reply: StaticReply, head: bool) -> hyper::Response<Full<Bytes>> {
    let mut b = hyper::Response::builder()
        .status(reply.status)
        .header(hyper::header::CONTENT_TYPE, reply.content_type)
        .header(hyper::header::CACHE_CONTROL, reply.cache_control)
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer");
    if reply.content_type.starts_with("text/html") {
        b = b
            .header(
                "Content-Security-Policy",
                concat!(
                    "default-src 'self'; ",
                    // S3B: 'wasm-unsafe-eval' permits compiling the same-origin protocol bridge
                    // (WebAssembly only). Generic 'unsafe-eval' stays forbidden.
                    "script-src 'self' 'wasm-unsafe-eval'; ",
                    // Lifecycle-only /sw.js (update toast). No fetch handler; not an offline shell.
                    "worker-src 'self'; ",
                    "style-src 'self'; img-src 'self' data: blob:; connect-src 'self'; ",
                    "object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
                ),
            )
            .header("X-Frame-Options", "DENY");
    }
    let body = if head { Vec::new() } else { reply.body };
    b.body(Full::new(Bytes::from(body)))
        .expect("static response parts are valid")
}

fn respond(reply: Reply) -> hyper::Response<Full<Bytes>> {
    let mut b = hyper::Response::builder()
        .status(reply.status)
        .header(hyper::header::CONTENT_TYPE, reply.content_type);
    if reply.status == 401 {
        b = b.header(hyper::header::WWW_AUTHENTICATE, "Bearer");
    }
    b.body(Full::new(Bytes::from(reply.body)))
        .expect("static response parts are valid")
}

async fn serve_request(
    store: Arc<Store>,
    config: Arc<ServerConfig>,
    peer: Option<SocketAddr>,
    req: hyper::Request<Incoming>,
) -> Result<hyper::Response<Full<Bytes>>, Infallible> {
    // D1: the product control plane owns `/control/*` and `/v1` authorization.
    if let Some(control) = &config.control {
        let path = req.uri().path();
        if path == "/control" || path.starts_with("/control/") {
            let (parts, body) = req.into_parts();
            let info = RequestInfo::from_parts(&parts, peer);
            if control.upload_route(&info) {
                let control = Arc::clone(control);
                return Ok(serve_upload(control, store, info, body).await);
            }
            let body = match Limited::new(body, MAX_CONTROL_BODY).collect().await {
                Ok(c) => c.to_bytes(),
                Err(_) => {
                    return Ok(respond(error(
                        413,
                        "body_too_large",
                        format!("limit {MAX_CONTROL_BODY} bytes"),
                    )))
                }
            };
            let control = Arc::clone(control);
            let store = Arc::clone(&store);
            let reply = tokio::task::spawn_blocking(move || control.handle(&store, &info, &body))
                .await
                .unwrap_or_else(|_| ControlReply {
                    status: 500,
                    content_type: "application/json",
                    body: br#"{"error":"internal","message":"control handler panicked"}"#.to_vec(),
                    headers: Vec::new(),
                });
            return Ok(respond_control(reply));
        }
    }
    // S3A: everything outside `/v1` is the public static bundle (only when configured).
    if let Some(web) = &config.web_root {
        let path = req.uri().path();
        if path != "/v1" && !path.starts_with("/v1/") {
            let method = req.method().as_str();
            return Ok(respond_static(web.serve(method, path), method == "HEAD"));
        }
    }
    if let Some(control) = &config.control {
        let (parts, body) = req.into_parts();
        let info = RequestInfo::from_parts(&parts, peer);
        let control = Arc::clone(control);
        let decision = tokio::task::spawn_blocking(move || control.authorize_sync(&info))
            .await
            .unwrap_or(Err((500, "internal", "authorization failed")));
        if let Err((status, code, message)) = decision {
            let limit = body_limit(parts.uri.path());
            let _ = Limited::new(body, limit).collect().await;
            return Ok(respond(error(status, code, message)));
        }
        return Ok(serve_authorized(store, hyper::Request::from_parts(parts, body)).await);
    }
    if let Some(verifier) = &config.auth {
        let header = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if !verifier.verify_header(header) {
            // Drain the (size-limited) body first: replying mid-upload would make the client
            // see a connection reset instead of a definitive 401 (then it would retry).
            let limit = body_limit(req.uri().path());
            let _ = Limited::new(req.into_body(), limit).collect().await;
            // Never echo the presented credential.
            return Ok(respond(error(
                401,
                "unauthorized",
                "missing or invalid bearer token",
            )));
        }
    }
    Ok(serve_authorized(store, req).await)
}

/// Read the (size-limited) body and route an already-authorized `/v1` request.
async fn serve_authorized(
    store: Arc<Store>,
    req: hyper::Request<Incoming>,
) -> hyper::Response<Full<Bytes>> {
    let method = req.method().as_str().to_string();
    let url = req.uri().path_and_query().map_or_else(
        || req.uri().path().to_string(),
        |pq| pq.as_str().to_string(),
    );
    let limit = body_limit(req.uri().path());
    let declared = req
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let reply = if declared.is_some_and(|n| n > limit as u64) {
        error(413, "body_too_large", format!("limit {limit} bytes"))
    } else {
        match Limited::new(req.into_body(), limit).collect().await {
            Err(e)
                if e.downcast_ref::<http_body_util::LengthLimitError>()
                    .is_some() =>
            {
                error(413, "body_too_large", format!("limit {limit} bytes"))
            }
            Err(e) => error(400, "bad_body", e),
            Ok(collected) => {
                let body = collected.to_bytes();
                tokio::task::spawn_blocking(move || route(&store, &method, &url, &body))
                    .await
                    .unwrap_or_else(|e| error(500, "internal", format!("handler panicked: {e}")))
            }
        }
    };
    respond(reply)
}

/// A running server. Dropping it (or [`ServerHandle::shutdown`]) stops accepting, then shuts
/// the runtime down (bounded wait for in-flight ledger work) and releases the store.
pub struct ServerHandle {
    addr: SocketAddr,
    stop: Option<watch::Sender<bool>>,
    runtime: Option<tokio::runtime::Runtime>,
    pub store: Arc<Store>,
}

impl ServerHandle {
    /// Loopback, unauthenticated development server (S2A behavior).
    pub fn start(addr: SocketAddr, store: Store) -> Result<Self, String> {
        Self::start_with(addr, store, ServerConfig::default())
    }

    /// Bind `addr` and serve `store`. Invariant: a non-loopback bind **without** auth is refused
    /// (an unauthenticated ledger is never exposed to the LAN). With auth configured, every
    /// request — loopback or not — must authenticate.
    pub fn start_with(
        addr: SocketAddr,
        store: Store,
        config: ServerConfig,
    ) -> Result<Self, String> {
        if !addr.ip().is_loopback() && config.auth.is_none() && config.control.is_none() {
            return Err(format!(
                "REFUSE: non-loopback bind {addr} requires authentication (--token-verifier-file)"
            ));
        }
        let config = Arc::new(config);
        let std_listener =
            std::net::TcpListener::bind(addr).map_err(|e| format!("bind {addr}: {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("nonblocking: {e}"))?;
        let addr = std_listener
            .local_addr()
            .map_err(|e| format!("local addr: {e}"))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("scribe-sync-server")
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let store = Arc::new(store);
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let listener = {
            let _guard = runtime.enter();
            tokio::net::TcpListener::from_std(std_listener).map_err(|e| format!("listener: {e}"))?
        };
        let accept_store = Arc::clone(&store);
        let accept_config = Arc::clone(&config);
        runtime.spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, peer)) = accepted else { continue };
                        // D1.1: product-mode network boundary (closes non-LAN connections).
                        if let Some(control) = &accept_config.control {
                            match stream.local_addr() {
                                Ok(local) if control.accept(local, peer) => {}
                                _ => continue,
                            }
                        }
                        let store = Arc::clone(&accept_store);
                        let config = Arc::clone(&accept_config);
                        tokio::spawn(async move {
                            let service = service_fn(move |req| {
                                serve(Arc::clone(&store), Arc::clone(&config), Some(peer), req)
                            });
                            let _ = http1::Builder::new()
                                .keep_alive(true)
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        });
                    }
                }
            }
        });
        Ok(Self {
            addr,
            stop: Some(stop_tx),
            runtime: Some(runtime),
            store,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(true);
        }
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(10));
        }
    }

    /// Block the calling thread until the process is terminated (binary use).
    pub fn join(self) -> ! {
        loop {
            std::thread::park();
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// Records every write the upload writer makes.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<Vec<u8>>>>);

    impl std::io::Write for Recorder {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().push(buf.to_vec());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn frames_are_split_into_bounded_chunks_in_order() {
        assert_eq!(MAX_QUEUED_UPLOAD_BYTES, 512 * 1024);
        for n in [
            0,
            1,
            UPLOAD_CHUNK - 1,
            UPLOAD_CHUNK,
            UPLOAD_CHUNK + 1,
            3 * UPLOAD_CHUNK + 17,
        ] {
            let d = data(n);
            let chunks: Vec<Bytes> = bounded_chunks(&d, UPLOAD_CHUNK).collect();
            assert_eq!(chunks.len(), n.div_ceil(UPLOAD_CHUNK), "{n}");
            assert!(chunks
                .iter()
                .all(|c| !c.is_empty() && c.len() <= UPLOAD_CHUNK));
            assert_eq!(chunks.concat(), d, "{n}: order and content preserved");
        }
    }

    /// Run the blocking writer on its own thread and feed it `frames`, split as the connection
    /// task splits them; `end` sends the end marker, otherwise the queue is just dropped.
    type Written = Result<(UploadedBody, UploadTicket), Option<std::io::Error>>;

    fn run_writer(frames: &[Vec<u8>], end: bool) -> (Written, Recorder, Arc<AtomicBool>) {
        let rec = Recorder::default();
        let released = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::mpsc::channel(UPLOAD_QUEUE);
        let sink = Box::new(rec.clone());
        let ticket: UploadTicket = Box::new(DropFlag(Arc::clone(&released)));
        let writer = std::thread::spawn(move || write_upload(sink, ticket, rx));
        for f in frames {
            for c in bounded_chunks(f, UPLOAD_CHUNK) {
                tx.blocking_send(Chunk::Data(c)).ok().unwrap();
            }
        }
        if end {
            tx.blocking_send(Chunk::End).ok().unwrap();
        }
        drop(tx);
        (writer.join().unwrap(), rec, released)
    }

    #[test]
    fn the_writer_receives_bounded_chunks_and_hashes_exactly_the_body() {
        // One frame far larger than a chunk, then small and odd-sized ones.
        let frames = vec![data(5 * UPLOAD_CHUNK + 3), data(10), data(UPLOAD_CHUNK + 1)];
        let body = frames.concat();
        let (r, rec, released) = run_writer(&frames, true);
        let (uploaded, ticket) = r.unwrap();
        assert_eq!(uploaded.bytes, body.len() as u64);
        assert_eq!(uploaded.sha256, sync_protocol::sha256_hex(&body));
        let writes = rec.0.lock().unwrap();
        assert!(writes.iter().all(|w| w.len() <= UPLOAD_CHUNK));
        assert_eq!(writes.concat(), body, "every byte, in order");
        assert!(
            !released.load(Ordering::SeqCst),
            "the ticket goes to finish_upload"
        );
        drop(ticket);
        assert!(released.load(Ordering::SeqCst));
    }

    #[test]
    fn a_queue_closed_without_the_end_marker_is_an_abort() {
        let (r, _, released) = run_writer(&[data(3 * UPLOAD_CHUNK)], false);
        assert!(matches!(r, Err(None)));
        assert!(released.load(Ordering::SeqCst), "the ticket's cleanup ran");
    }
}

#[cfg(test)]
mod download_tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::io::ErrorKind;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    /// The next frame's data or error; `None` at the end. A body that neither yields nor ends
    /// within a second fails the test (it must never hang after an error).
    async fn next(b: &mut FileBody) -> Option<Result<Bytes, std::io::Error>> {
        tokio::time::timeout(Duration::from_secs(1), b.frame())
            .await
            .expect("the body answered")
            .map(|r| r.map(|f| f.into_data().expect("data frame")))
    }

    fn temp_file(label: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "file-body-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn slot(path: &std::path::Path, length: u64, chunk: usize) -> (DownloadSlot, Arc<AtomicBool>) {
        let released = Arc::new(AtomicBool::new(false));
        let slot = DownloadSlot {
            file: std::fs::File::open(path).unwrap(),
            length,
            content_type: "application/zip",
            headers: Vec::new(),
            chunk,
            ticket: Box::new(DropFlag(Arc::clone(&released))),
        };
        (slot, released)
    }

    async fn released(flag: &AtomicBool) {
        for _ in 0..200 {
            if flag.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the download ticket was never released");
    }

    #[test]
    fn a_reader_error_is_reported_once_then_the_body_ends() {
        rt().block_on(async {
            let (tx, rx) = tokio::sync::mpsc::channel(DOWNLOAD_QUEUE);
            let mut body = FileBody { rx, remaining: 10 };
            tx.send(Ok(Bytes::from_static(b"abc"))).await.unwrap();
            tx.send(Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "read refused",
            )))
            .await
            .unwrap();
            assert_eq!(next(&mut body).await.unwrap().unwrap(), &b"abc"[..]);
            let e = next(&mut body).await.unwrap().unwrap_err();
            assert_eq!(
                (e.kind(), e.to_string()),
                (ErrorKind::PermissionDenied, "read refused".into())
            );
            // Terminal: no second error, no hang, even though the producer is still there.
            assert!(next(&mut body).await.is_none());
            assert!(next(&mut body).await.is_none());
            assert!(hyper::body::Body::is_end_stream(&body));
            assert_eq!(hyper::body::Body::size_hint(&body).exact(), Some(0));
            // The producer is told to stop.
            assert!(tx.send(Ok(Bytes::from_static(b"more"))).await.is_err());
        });
    }

    #[test]
    fn a_producer_that_ends_early_is_one_unexpected_eof_then_the_end() {
        rt().block_on(async {
            let (tx, rx) = tokio::sync::mpsc::channel(DOWNLOAD_QUEUE);
            let mut body = FileBody { rx, remaining: 10 };
            tx.send(Ok(Bytes::from_static(b"abc"))).await.unwrap();
            drop(tx);
            assert_eq!(next(&mut body).await.unwrap().unwrap(), &b"abc"[..]);
            let e = next(&mut body).await.unwrap().unwrap_err();
            assert_eq!(e.kind(), ErrorKind::UnexpectedEof);
            assert!(next(&mut body).await.is_none());
            assert!(next(&mut body).await.is_none());
            assert!(hyper::body::Body::is_end_stream(&body));
        });
    }

    #[test]
    fn a_file_shorter_than_advertised_sends_only_real_bytes_then_ends() {
        let path = temp_file("short", b"0123456789");
        rt().block_on(async {
            let (slot, flag) = slot(&path, 16, 4);
            let mut body = FileBody::spawn(slot);
            let mut got = Vec::new();
            let e = loop {
                match next(&mut body).await.expect("an error before the end") {
                    Ok(b) => got.extend_from_slice(&b),
                    Err(e) => break e,
                }
            };
            assert_eq!(e.kind(), ErrorKind::UnexpectedEof);
            assert_eq!(
                got, b"01234567",
                "whole chunks of the real file only, never padding"
            );
            assert!(next(&mut body).await.is_none());
            assert!(next(&mut body).await.is_none());
            released(&flag).await;
        });
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_complete_file_is_sent_exactly_with_its_length() {
        let path = temp_file("full", b"0123456789");
        rt().block_on(async {
            let (slot, flag) = slot(&path, 10, 4);
            let mut body = FileBody::spawn(slot);
            assert_eq!(hyper::body::Body::size_hint(&body).exact(), Some(10));
            let mut sizes = Vec::new();
            let mut got = Vec::new();
            while let Some(b) = next(&mut body).await {
                let b = b.unwrap();
                sizes.push(b.len());
                got.extend_from_slice(&b);
            }
            assert_eq!(sizes, vec![4, 4, 2]);
            assert_eq!(got, b"0123456789");
            assert!(hyper::body::Body::is_end_stream(&body));
            released(&flag).await;
        });
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_dropped_body_stops_the_reader_and_releases_the_ticket() {
        let path = temp_file("dropped", &[7u8; 64]);
        rt().block_on(async {
            let (slot, flag) = slot(&path, 64, 4);
            let mut body = FileBody::spawn(slot);
            assert_eq!(next(&mut body).await.unwrap().unwrap().len(), 4);
            drop(body);
            released(&flag).await;
        });
        let _ = std::fs::remove_file(&path);
    }
}
