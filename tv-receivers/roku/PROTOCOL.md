# Ignite TV protocol, version 1 (`IGTV/1`)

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
  probe learns its identity and name, then closes.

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
| 1 | `HELLO` | R→S | `proto` 1, `receiver` (32 hex), `name` (≤64), `nonce` (32 hex), `max_width` 1920, `max_height` 1080, `max_body` 4194304, `formats` `["png","jpeg"]` |
| 2 | `AUTH` | S→R | `sender` (32 hex), `name` (≤64), `nonce` (32 hex), `mac` (64 hex) |
| 3 | `PAIR` | S→R | `sender`, `name`, `nonce` |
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
| 8 | `KEY` | R→S | `seq`, `key` (`left`, `right`, `rewind`, `fastforward`), `shown` (the `seq` of the `PAGE` on screen, 0 for none) | — |
| 9 | `PING` | either | `seq` | — |
| 10 | `BYE` | either | `seq`, `reason` (≤64) | — |
| 11 | `SHOWN` | R→S | `seq`, `page_seq` (the `PAGE` now displayed) | — |

- **Pages.** An image is at most `max_width` × `max_height` pixels and `max_body` bytes, in a format
  `HELLO` offered. The sender fits the page inside that box keeping its aspect ratio. It sends a page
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
  navigation, which stays authoritative. `OK`, `up`, `down` and `back` are handled on the TV
  (controls overlay, TV-only zoom, leaving the app).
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
