# Ignite TV protocol, version 1 (`IGTV/1`), with the `nav1` capability

Ignite TV shows the page open on a Kindle running Ignite on a Roku on the same LAN, and returns
the Roku remote's navigation keys to the Kindle. This document is the contract between the Roku
receiver (`components/ReceiverTask.brs`), the reference sender (`igtv.py`) and the Kindle
implementation (FT.4D.2 onwards).

## Transport and roles

- The **receiver** (the Ignite TV Roku app) listens on **TCP 8790** while it is open, and only then.
- The **sender** (the Kindle) connects out to it. The Kindle firewall drops unsolicited inbound
  traffic, so the Kindle never listens and needs no firewall change. No relay or server is involved.
- One TCP connection is one **session**. The receiver shows at most one authenticated session; a
  newly authenticated session replaces the previous one. At most 3 connections are open at once
  (handshakes included); further connections are closed immediately.
- Discovery is a sender-side, bounded TCP probe of its own private IPv4 /24 for port 8790, run only
  while the user is choosing a receiver. Every receiver greets a connection with `HELLO`, so the
  probe learns its identity and name, then closes. A probe sends nothing; the receiver treats it as
  an abandoned connection (no state change on the TV). The Kindle's probe (FT.4D.2b,
  `cast/discovery.rs`) uses at most 16 concurrent attempts, 400 ms per connect, 1.5 s for the
  greeting, at most 16 results and 12 s per round; it is cancellable and never runs in the
  background, and there is no broadcast, multicast or listener. A typed private IPv4 address is the
  fallback. Repeated Refresh cannot pile up probes (FT.4D.2c): at most 32 probe threads exist,
  a cancelled round's included, and a new round waits for free threads rather than adding them.
- On the Kindle, stopping or replacing a session never waits on the network, and at most 3 session
  threads exist, sessions still closing included. A worker still writing after the 2 s stop budget
  has its socket shut; a new connection beyond the bound is refused at once ("still closing").

## Framing

Every message is one frame, all integers big-endian:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | magic `IGTV` |
| 4 | 1 | version, `1` |
| 5 | 1 | type (below) |
| 6 | 2 | flags: bit 0 = a 32-byte MAC trails the frame; other bits zero |
| 8 | 4 | header length H, 1..=4096 |
| 12 | 4 | body length B, 0..=4194304 (non-zero only for `PAGE`) |
| 16 | H | header: one JSON object, **ASCII only** (non-ASCII escaped as `\uXXXX`) |
| 16+H | B | body |
| 16+H+B | 32 | MAC, when flag bit 0 is set |

A frame that breaks any rule (magic, version, flags, lengths, JSON object, a field's type or
bounds, MAC, sequence) ends the connection. Neither side buffers more than one frame.

## Handshake

| Type | Name | Direction | Header fields |
|---|---|---|---|
| 1 | `HELLO` | R→S | `proto` 1, `receiver` (32 hex), `name` (≤64), `nonce` (32 hex), `max_width` 1920, `max_height` 1080, `max_body` 4194304, `formats` `["png","jpeg"]`, optional `caps` |
| 2 | `AUTH` | S→R | `sender` (32 hex), `name` (≤64), `nonce` (32 hex), `mac` (64 hex), optional `caps` |
| 3 | `PAIR` | S→R | `sender`, `name`, `nonce`, optional `caps` |
| 4 | `PAIR_PROOF` | S→R | `mac` |
| 5 | `WELCOME` | R→S | `session` (32 hex), `mac` (64 hex), `paired` (bool, true after a new pairing) |
| 12 | `ERROR` | either | `code` (`unpaired`, `bad_proof`, `busy`, `timeout`, `protocol`), `message` |

Identifiers and nonces are 16 random bytes in lowercase hex. Let
`ctx = receiver + "|" + sender + "|" + nonce_r + "|" + nonce_s` (ASCII; `nonce_r` from `HELLO`,
`nonce_s` from `AUTH` or `PAIR`). All MACs are HMAC-SHA256, written as lowercase hex in headers.

**Known sender.** The sender holds a 32-byte key for this receiver and sends
`AUTH.mac = HMAC(key, "IGTV1|auth|" + ctx)`. If the receiver knows the sender and the MAC is right,
it answers `WELCOME`. Otherwise it answers `ERROR unpaired`, and the sender may pair on the same
connection.

**Pairing (explicit authorization).** After `PAIR`, the receiver shows a fresh 6-digit code on the
TV. The user types it on the Kindle, which sends `PAIR_PROOF.mac = HMAC(code, "IGTV1|pair|" + ctx)`,
with the code's ASCII digits as the HMAC key. On success both sides store
`key = HMAC(code, "IGTV1|key|" + ctx)` (32 bytes) for this receiver/sender pair, and the receiver
answers `WELCOME` with `paired: true`. A wrong proof is answered `ERROR bad_proof` and ends the
connection, and with it that code. The code is shown for at most 120 s.

**Welcome.** `WELCOME.mac = HMAC(key, "IGTV1|welcome|" + ctx + "|" + session)`. The sender
verifies it, which proves the receiver holds the key too, and only then sends content. `session`
is fresh per connection.

The handshake must complete within 30 s (or within the 120 s pairing window).

The receiver keeps at most 8 paired senders (least recently used dropped first). A sender keeps its
pairings locally, keyed by receiver id, never by address.

## Capabilities

Additions that older peers cannot interpret are negotiated, never assumed. `HELLO`, `AUTH` and
`PAIR` may carry `caps`, an array of at most 8 ASCII strings of 1 to 16 characters. A missing
`caps` is the IGTV/1 baseline; a `caps` that is not such an array ends the connection; unknown
names are ignored. A capability is in force for a session only when **both** the receiver's
`HELLO` and the sender's `AUTH` or `PAIR` name it. `caps` is not covered by the handshake MACs
(which are unchanged from IGTV/1), so it only ever enables behaviour both ends already
authenticate per frame; it never weakens a check.

| Name | Since | Effect when both sides name it |
|---|---|---|
| `nav1` | FT.4D.2a | `KEY` may also carry `up`, `down`, `ok` and `back` (see Keys). |

Peers without a capability behave exactly as IGTV/1, so an IGTV/1 receiver and a `nav1` sender
(or the reverse) interoperate with page-turn keys only. A change that cannot be expressed as an
optional capability gets a new frame `version`.

## Session frames

Every frame after `WELCOME`, in both directions, sets flag bit 0 and carries
`MAC = HMAC(key, session + frame[0:16] + header + body)` (session as its 32 ASCII hex characters).
Each direction numbers its frames with `seq`, starting at 1 and increasing by exactly 1. A
repeated, skipped or out-of-order `seq`, or a bad MAC, ends the session. Frames of another session
cannot verify, so stale and replayed frames are rejected.

| Type | Name | Direction | Header fields | Body |
|---|---|---|---|---|
| 6 | `PAGE` | S→R | `seq`, `kind` (`book`, `notebook`, `demo`), `title` (≤120), `page` (0-based), `total` (≥1), `direction` (`ltr`, `rtl`), `format` (`png`, `jpeg`), `width`, `height` | the image |
| 7 | `CLEAR` | S→R | `seq`, `reason` (≤64) | — |
| 8 | `KEY` | R→S | `seq`, `key` (`left`, `right`, `rewind`, `fastforward`; with `nav1` also `up`, `down`, `ok`, `back`), `shown` (the `seq` of the `PAGE` on screen, 0 for none) | — |
| 9 | `PING` | either | `seq` | — |
| 10 | `BYE` | either | `seq`, `reason` (≤64) | — |
| 11 | `SHOWN` | R→S | `seq`, `page_seq` (the `PAGE` now displayed) | — |

- **Pages.** An image is at most `max_width` × `max_height` pixels and `max_body` bytes, in a format
  `HELLO` offered. The sender fits the page inside that box keeping its aspect ratio. The Roku
  receiver shows pages in its action-safe area (93%, 1784 × 1004 at 1080p, clear of overscan), so
  the Kindle (FT.4D.2d) renders pages for exactly that size, in colour from the document: PDF and
  CBZ pages whole and uninverted, EPUB laid out for the TV in landscape columns in the Kindle's
  theme; PNG for text, JPEG for artwork when `HELLO` offers it. It sends a page
  only when the content shown changes, and has at most one `PAGE` awaiting `SHOWN`; a newer page
  replaces one not yet sent. `SHOWN` reports the page displayed. A page that cannot be decoded is
  answered `ERROR protocol`, and the receiver shows nothing rather than a stale page.
- **Clearing.** `CLEAR` removes the page from the TV (the sender closed a document or stopped
  sharing). `BYE` ends the session. In both cases, and whenever a session ends for any other reason,
  the receiver removes the page and the images it stored.
- **Keys.** The receiver forwards only presses of the four navigation keys, at most 10 per second.
  The sender decides what they mean: `rewind` is always backward and `fastforward` always forward
  in reading order; `left` and `right` follow the reading direction (`right` goes forward in `ltr`,
  backward in `rtl`). The receiver never changes the document: keys enter the sender's own
  navigation, which stays authoritative. Without `nav1`, `OK`, `up`, `down` and `back` are handled
  on the TV (controls overlay, TV-only zoom, leaving the app).
- **Remote navigation (`nav1`).** The receiver also forwards `up` and `down` (move the focus among
  selectable items), `ok` (select or activate the focused item) and `back` (go back within the
  sender's application), within the same 10 per second. The sender's controls overlay moves to the
  Roku OPTIONS key, and HOME, which always belongs to the Roku, leaves the app. A sender that did
  not name `nav1` never receives these keys; a receiver that sends one anyway breaks the protocol.
  The sender treats keys as requests: it acts on one only while the user is sharing, while it owns
  its own display and input, and only when `shown` names a `PAGE` it sent for the navigation
  context still current (an open document, the library, a notebook). A key pressed against a page
  from an earlier context, or with `shown` 0, is ignored, never applied to whatever is now open.
  Keys never edit, delete or create content on the sender.
- **Reserved.** `PAGE.kind` values other than `book`, `notebook` and `demo` (for rendered
  navigation surfaces such as a library) are reserved for a future capability; a receiver that
  does not name it must never receive them.
- **Liveness.** Each side sends `PING` after 10 s without sending anything, and ends the session
  after 30 s without receiving a valid frame. The sender does this only while a session is open:
  nothing runs on the network when the user is not sharing.

## Security notes

- The protocol protects against a LAN device that never saw a pairing code: it cannot read a
  sender's pages by posing as a receiver (no `WELCOME` MAC), command a Kindle (no session MAC), or
  put content on a TV. Everything after pairing is authenticated per frame.
- It does **not** encrypt. Pages cross the LAN in clear, and someone who captures the pairing
  exchange can recover the key by trying all 10⁶ codes. Use it on a trusted private network only.
  BrightScript offers no key agreement primitive; a transport-level upgrade would be a new version.
- MAC comparisons on the receiver are not constant time (BrightScript string comparison).
- The Kindle remembers, per receiver id, the private address it last answered on, only to list it
  again without discovery. Keys are still chosen by the id the receiver's `HELLO` announces.
- The Kindle's pairing file sits beside `preferences.json` in Ignite's sync state directory on
  `/mnt/us` (`/mnt/us/scribe-app/state/sync/`). Sync never uploads it and restoring from the server
  does not carry it, but that storage is the Kindle's USB-visible user storage, where file modes
  do not protect it: anyone with USB access to the Kindle can copy the pairing keys.

### Hardening requirements (open)

IGTV/1 with `nav1` is an experimental, trusted-LAN-only boundary. It makes no claim of
confidentiality or of resistance to a captured pairing exchange. Before any non-experimental use,
these must be addressed (each needs a new protocol version or capability, plus receiver work):

1. **Authenticated capability negotiation.** `caps` is outside the handshake MACs, so an on-path
   attacker can strip or add `nav1`. Today that only changes which keys a receiver forwards (each
   KEY is still MAC-checked and gated by the Kindle), but capabilities must be bound into the
   `AUTH`/`PAIR`/`WELCOME` MACs before any capability carries authority.
2. **Pairing revocation.** Neither side can list or revoke pairings from its UI: the Kindle's
   `ignite-tv-pairings.json` and the Roku registry section `ignite_tv` are cleared only by deleting
   them. Users need "Forget this TV" / "Forget this Kindle", and a revoked key must stop working
   at the next handshake.
3. **Stronger pairing.** A 6-digit code with an HMAC proof is brute-forceable offline (10⁶
   candidates) from one captured exchange. Pairing needs a PAKE (e.g. SPAKE2/CPace) or a longer,
   higher-entropy code with a slow KDF.
4. **Transport confidentiality.** Pages and keys cross the LAN in clear (MAC-authenticated only).
   A confidential transport (an AEAD keyed from the pairing, or TLS with pinned pairing keys) is
   required, within what BrightScript can implement.
5. **Pairing key storage.** The Kindle keeps pairing keys on USB-visible user storage (see above).
   They belong in root-only internal storage (outside `/mnt/us`), or must be wrapped by a key that
   is not on `/mnt/us`.

## Test vectors

Receiver `000102…0f`, sender `101112…1f`, `nonce_r` `202122…2f`, `nonce_s` `303132…3f` (16 bytes
each, as hex), code `123456`, session `abab…ab` (32 characters). `test_igtv.py` checks them; the Kindle
implementation must reproduce them.

| Value | Hex |
|---|---|
| `PAIR_PROOF.mac` | `164fff06fd1e6bcdff56e76457a93f11d3af6dc0edb1d7a1ff363504b456936f` |
| pairing key | `b1fe2984755f09792adca496a98596de5c1a438cd7c93c1f7a1c88523c615f52` |
| `AUTH.mac` (with that key) | `ef2ffd8a28e701f6d0e624b1f14c4e2d87d06414056d8505ba79717625130799` |
| `WELCOME.mac` | `f47d606922d5bc16a18740a8f2af9fd9da2abf80acf3e3b0bf728343afc82fb4` |
| `PING {"seq":1}` frame | `494754560109000100000009000000007b22736571223a317d` + MAC `7734c9bb9dfbca437b4ca1babda23c9df40f6748b919cf47d740e93c55064ea3` |

The Kindle implementation (`ignite/kindle/scribe-app/src/cast/protocol.rs`) reproduces these
vectors, and its session tests interoperate with `reference_receiver.py`, a loopback receiver
written to the rules above.
