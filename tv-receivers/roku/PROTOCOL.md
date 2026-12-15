# Ignite TV protocol: `IGTV/1` frames, the `IGTV/2` handshake, and the `nav1` capability

Since FT.4D RC the handshake is version 2: everything negotiated is bound into the handshake MACs,
and a receiver announcing the version 1 handshake is refused, never downgraded. Frames are
unchanged (frame `version` stays `1`).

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
| 1 | `HELLO` | R→S | `proto` 2, `receiver` (32 hex), `name` (≤64), `nonce` (32 hex), `max_width` 1920, `max_height` 1080, `max_body` 4194304, `formats` `["png","jpeg"]`, optional `caps` |
| 2 | `AUTH` | S→R | `sender` (32 hex), `name` (≤64), `nonce` (32 hex), `mac` (64 hex), optional `caps` |
| 3 | `PAIR` | S→R | `sender`, `name`, `nonce`, optional `caps` |
| 4 | `PAIR_PROOF` | S→R | `mac` |
| 5 | `WELCOME` | R→S | `session` (32 hex), `mac` (64 hex), `paired` (bool, true after a new pairing) |
| 12 | `ERROR` | either | `code` (`unpaired`, `bad_proof`, `busy`, `timeout`, `protocol`), `message` |

Identifiers and nonces are 16 random bytes in lowercase hex. Let
`ctx = receiver + "|" + sender + "|" + nonce_r + "|" + nonce_s` (ASCII; `nonce_r` from `HELLO`,
`nonce_s` from `AUTH` or `PAIR`). All MACs are HMAC-SHA256, written as lowercase hex in headers.

**Bound negotiation (IGTV/2).** Both sides bind what was offered into every handshake MAC:

- `offer_r = "proto=2;max_width=" + W + ";max_height=" + H + ";max_body=" + B + ";formats=" + F + ";caps=" + C`,
  from the receiver's `HELLO` (decimal integers; `F` and `C` the `formats` and `caps` sorted
  bytewise and joined with `,`, empty when absent);
- `offer_s = "caps=" + C_s`, the sender's `AUTH` or `PAIR` `caps`, sorted and joined the same way;
- `bctx = ctx + "|" + offer_r + "|" + offer_s`.

The receiver computes `offer_r` from what it sent and `offer_s` from what it received; the sender
the reverse. If anything was changed on the way (a capability stripped or added, a limit or format
altered, `proto` rewritten), the two sides compute different `bctx` and the handshake fails.
Capability and format names are tokens, `[a-z0-9][a-z0-9._-]{0,15}`, so the joined form is
unambiguous; anything else ends the connection. A sender refuses a `HELLO` whose `proto` is not 2
("update Ignite TV") and sends nothing further.

**Known sender.** The sender holds a 32-byte key for this receiver and sends
`AUTH.mac = HMAC(key, "IGTV2|auth|" + bctx)`. If the receiver knows the sender and the MAC is
right, it answers `WELCOME`. Otherwise it answers `ERROR unpaired`, and the sender may pair on the
same connection.

**Pairing (explicit authorization).** After `PAIR`, the receiver shows a fresh 6-digit code on the
TV. The user types it on the Kindle, which sends `PAIR_PROOF.mac = HMAC(code, "IGTV2|pair|" + bctx)`,
with the code's ASCII digits as the HMAC key. On success both sides store
`key = HMAC(code, "IGTV1|key|" + ctx)` (32 bytes; unchanged from IGTV/1 and over the plain `ctx`,
so pairings made before IGTV/2 stay valid) for this receiver/sender pair, and the receiver answers
`WELCOME` with `paired: true`. A wrong proof is answered `ERROR bad_proof` and ends the
connection, and with it that code. The code is shown for at most 120 s.

**Welcome.** `WELCOME.mac = HMAC(key, "IGTV2|welcome|" + bctx + "|" + session)`. The sender
verifies it, which proves the receiver holds the key and saw the same offers, and only then sends
content. `session` is fresh per connection.

The handshake must complete within 30 s (or within the 120 s pairing window).

The receiver keeps at most 8 paired senders (least recently used dropped first). A sender keeps its
pairings locally, keyed by receiver id, never by address.

## Capabilities

Additions that older peers cannot interpret are negotiated, never assumed. `HELLO`, `AUTH` and
`PAIR` may carry `caps`, an array of at most 8 tokens. A missing `caps` is the baseline; a `caps`
that is not such an array ends the connection; unknown names are ignored (but still bound). A
capability is in force for a session only when **both** the receiver's `HELLO` and the sender's
`AUTH` or `PAIR` name it. Both lists are inside the handshake MACs (IGTV/2), so neither can be
stripped or added on the way.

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
- **Revocation.** A sender that forgets a receiver deletes its key, and if a session with that
  receiver is open, closes it with `BYE` reason `forgotten`. The receiver then deletes its pairing
  with that sender. `BYE` is MAC-authenticated, so only a holder of the key can revoke it. The
  receiver can also forget every sender at once (Roku: OPTIONS on the waiting screen, then OK),
  offered only while no sender is connected. A revoked key fails at the next handshake
  (`ERROR unpaired`), and pairing needs a new code.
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
- The Kindle keeps its pairing keys in root-only internal storage, `/var/local/ignite-tv/`
  (directory 0700, file 0600, refused if it is a symlink or another user's), outside the
  USB-visible `/mnt/us`, outside Ignite's data backup and outside every sync directory. A file
  left in the old location (`/mnt/us/scribe-app/state/sync/ignite-tv-pairings.json`) is moved
  there once and deleted. A setup whose state is elsewhere on `/mnt/us` (a QA namespace) cannot
  pair rather than keep keys on USB storage. Uninstalling Ignite leaves the keys in place, like
  the rest of its state; "Forget TV" deletes them.

### Hardening requirements

Ignite TV remains an experimental, trusted-LAN-only boundary. Status (FT.4D RC):

1. **Authenticated capability negotiation: done (IGTV/2).** Offers and caps are bound into every
   handshake MAC; IGTV/1 receivers are refused, not downgraded.
2. **Pairing revocation: done.** Kindle: CAST → FORGET TV (confirmed) deletes the key and revokes
   it on a connected TV (`BYE forgotten`). Roku: OPTIONS → OK forgets every Kindle.
3. **Stronger pairing: open (assessed below).** A 6-digit code with an HMAC proof is still
   brute-forceable offline (10⁶ candidates) from one captured pairing exchange.
4. **Transport confidentiality: open (assessed below).** Pages and keys still cross the LAN in
   clear (MAC-authenticated only).
5. **Pairing key storage: done.** Root-only internal storage with one-time migration (above).

### Assessment: stronger pairing and confidentiality (not implemented)

What the receiver can use: BrightScript exposes HMAC (`roHMAC`), digests (`roEVPDigest`,
SHA-256/512) and symmetric ciphers (`roEVPCipher`, OpenSSL cipher names such as AES-CBC/CTR), but
no public-key or key-agreement primitive (no ECDH, X25519 or RSA key exchange), and no AEAD tag
interface. That rules out TLS with pinned keys and makes a PAKE (SPAKE2, CPace) a hand-written
elliptic-curve implementation in interpreted BrightScript: slow on a TV processor and unreviewed,
so not recommended.

Recommended next protocol version (IGTV/3), all within those primitives:

- **Pairing:** a longer code shown on the TV (for example 10 characters of a 32-symbol alphabet,
  about 50 bits, typed once per pairing) and a slow key derivation (PBKDF2-HMAC-SHA256 over the
  code with both nonces as salt, iterations sized so the Roku finishes in about a second). This
  raises the cost of brute-forcing a captured exchange from 10⁶ HMACs to about 2⁵⁰ slow
  derivations. It does not give a PAKE's guarantee against an active attacker present during
  pairing, which the short window and the on-TV code limit.
- **Confidentiality:** encrypt each session frame's header and body with AES-CTR under a key
  derived per session (HKDF-style, with `roHMAC`) from the pairing key and both nonces, keeping the
  existing per-frame HMAC over the ciphertext (encrypt-then-MAC) and the sequence numbers. This
  protects page images and keys from passive LAN observers who did not capture the pairing.
- **Before committing to it:** confirm on the Roku which `roEVPCipher` modes the current OS
  provides and how fast it handles a 300 KB page, and measure PBKDF2 iteration cost there. Both
  need receiver work, matching Kindle and reference changes, and new vectors.

## Test vectors

Receiver `000102…0f`, sender `101112…1f`, `nonce_r` `202122…2f`, `nonce_s` `303132…3f` (16 bytes
each, as hex), code `123456`, session `abab…ab` (32 characters). `test_igtv.py` checks them; the Kindle
implementation must reproduce them.

With `offer_r = proto=2;max_width=1920;max_height=1080;max_body=4194304;formats=jpeg,png;caps=nav1`
and `offer_s = caps=nav1`:

| Value | Hex |
|---|---|
| `PAIR_PROOF.mac` | `e797cbced333d78f31aaafc61e5817e0d23516660d049d96d13e4b1d21cc3615` |
| pairing key | `b1fe2984755f09792adca496a98596de5c1a438cd7c93c1f7a1c88523c615f52` |
| `AUTH.mac` (with that key) | `b63daada1fa260eb491cc6340fed3f30f4c8f96191b4d173b3a2f8ae37717d31` |
| `AUTH.mac` with `offer_s = caps=` (caps stripped) | `30682bfa34f6362bb9241edf9d73b3e44768ee618227c85f9fba457b3451242e` |
| `WELCOME.mac` | `8f30788e1f4a8e078a0994d848c74f2bd5e7f3aac123daec339b2d42dfd51c00` |
| `PING {"seq":1}` frame | `494754560109000100000009000000007b22736571223a317d` + MAC `7734c9bb9dfbca437b4ca1babda23c9df40f6748b919cf47d740e93c55064ea3` |

The Kindle implementation (`ignite/kindle/scribe-app/src/cast/protocol.rs`) reproduces these
vectors, and its session tests interoperate with `reference_receiver.py`, a loopback receiver
written to the rules above.
