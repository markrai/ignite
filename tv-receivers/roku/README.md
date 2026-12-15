# Ignite TV (Roku receiver)

Ignite TV shows the page open in Ignite on a Kindle (an EPUB, PDF or CBZ page, or a notebook page)
on a Roku TV on the same local network, and lets the Roku remote turn pages. This directory holds
the native Roku app, the protocol it speaks ([PROTOCOL.md](PROTOCOL.md)), a synthetic sender that
stands in for the Kindle, and the packaging tools.

Status: **FT.4D.2b**. The receiver, protocol, pairing, synthetic sender and packaging are complete
and tested on the host. The receiver and protocol offer the `nav1` capability (remote navigation:
UP, DOWN, OK and BACK reach the Kindle). The Kindle sender is built behind the off-by-default
`experimental_roku_cast` Cargo feature (`ignite/kindle/scribe-app/src/cast`) and is in no release:
with the experiment on (Preferences → Experiments), CAST in the reader's controls opens a TV list
(discovery on request, manual address entry, paired TVs remembered), pairs with the code shown on
the TV, casts the open page and accepts remote page turns. The BrightScript compiles with a pinned
toolchain and its key logic runs in an interpreter, but nothing has run on a Roku: everything below
under "Physical acceptance" is still to do.

## Architecture (FT.4D.1 audit)

**Direct LAN, Kindle connects out.** The Roku app listens on TCP 8790 while it is open; the Kindle
connects to it. There is no relay and no server.

- The Kindle firewall drops unsolicited inbound traffic (`discovery.rs` documents it and opens a
  narrow, temporary mDNS rule for Ignite Server discovery). Outbound TCP already works (sync uses
  it). So the Kindle never listens, exposes no document endpoint, and needs no firewall change.
- FITBAUS has the Roku poll an HTTP relay (Transcriber). Copying that would have meant either the
  Kindle serving HTTP (a firewall hole on the Kindle while casting) or a mandatory relay. Ignite
  Server could relay, but it is optional for Ignite, and pages would then cross a server for no
  benefit. It is not needed.
- The Roku keeps the remote's keys on the same connection, so navigation needs no second channel
  and no polling. A sender keeps a connection only while the user is sharing.
- **Discovery**: the Kindle probes its own private /24 for port 8790, in one bounded pass, only while
  the user is choosing a TV. Each open receiver answers with its name and id. Roku's own discovery
  (SSDP) and mDNS answer by UDP, which the Kindle firewall drops without a new rule; they are not
  used. A receiver must be open on the TV to be found, which is also when it can show pages.
- **Authorization**: the first connection from a Kindle shows a 6-digit code on the TV, typed once on
  the Kindle. Both keep a key for that pair; later connections authenticate silently. Every frame
  after the handshake is MAC-authenticated and sequence-numbered (stale, duplicate, replayed and
  other-session frames end the session). No account, cloud service or repeated login.
- **Pages, not video**: the Kindle sends a page image only when what it shows changes: grayscale
  PNG, at most 1920 × 1080 and 4 MiB, fitted with its aspect ratio. Never the framebuffer, never
  chrome or menus.

What is reused from FITBAUS: the SceneGraph scene and Task split, the `Video.disableScreenSaver`
keep-awake technique (no media loaded), the prompted sideload with Digest authentication and an
explicit "Install Success" check, private-LAN-only addresses, and the Windows launcher pattern.
Ignite TV has no runtime dependency on FITBAUS.

## Build and install

```sh
python3 tv-receivers/roku/package.py                  # target/ignite-tv/ignite-tv.zip (deterministic)
tv-receivers/roku/generate-ignite-tv.sh               # Linux: build, then offer a prompted sideload
tv-receivers\roku\generate-ignite-tv.bat              # Windows: the same; --zip-only skips the prompt
```

From the repository root on Windows:

```bat
deploy-roku.bat
deploy-roku.bat --zip-only
deploy-roku.bat --roku-ip 192.168.1.50
```

The launcher rebuilds the package and offers installation. Enter the Roku IP on the first
installation; after a confirmed successful upload, subsequent runs reuse that IP without
prompting for it. Use `--roku-ip` to change the destination. The developer password is
requested each time; it is never saved. The existing installation confirmations and
unrelated-app refusal remain in effect.

The package contains no credentials or configuration; pairing happens at runtime.

Ignite TV is a standalone Roku app with its own package and identity. FITBAUS remains a separate
application. **Roku development mode permits only one sideloaded app per device.** The optional
installer defaults to No and checks Roku ECP `/query/apps`. It refuses to install if another
sideloaded app is present or the current app cannot be determined. Updating an existing Ignite TV
sideload requires typing `replace`. Replacing a different sideloaded app is possible only when its
owner authorizes it twice: `--upload-prompt --replace-app "<exact name ECP reports>"`, then typing
that same name at the prompt; any other or unknown app is still preserved. Use a separate development Roku or a separately distributed
channel for coexistence; this package is not yet a published channel. The developer password (user `rokudev`)
is read at a hidden prompt and never stored; only the TV's address is remembered, in
`target/ignite-tv/roku-install.json`. The developer installer uses HTTP Digest, not TLS: trusted LAN
only. Manual installation at `http://<roku-ip>` (Development Application Installer) bypasses this
protection and must not be used on a device whose existing sideload is to be retained.

The HD (290 × 218) and FHD (540 × 405) channel icons use the original pixel-art logo extracted
from `tools/kindle_launcher/assets/scribe-icon.png`, with white lettering on a black background.
The Kindle asset and in-app wordmark remain unchanged.

## Synthetic sender

```sh
python3 tv-receivers/roku/synthetic_sender.py discover --interface <this computer's LAN IPv4>
python3 tv-receivers/roku/synthetic_sender.py send --receiver <roku IPv4> [--pages 12] [--rtl] [--nav1]
```

Open Ignite TV on the Roku first. On the first `send`, type the code the TV shows. Test pages have a
large page number, the reading direction and a gray band. Ctrl+C clears the TV and ends the session.
Pairings are kept in `~/.config/ignite-tv/synthetic-sender.json` (mode 0600).

## Remote

| Key | Effect |
|---|---|
| RIGHT / LEFT | next / previous page; mirrored for right-to-left (manga) books |
| FAST FORWARD / REWIND | next / previous in reading order, whatever the direction |
| OK | show or hide the title and page overlay (`nav1` sender: select on the Kindle) |
| UP / DOWN | nothing (`nav1` sender: move the selection on the Kindle) |
| BACK | leave Ignite TV normally (`nav1` sender: go back within Ignite on the Kindle) |
| OPTIONS (*) | `nav1` sender: show or hide the overlay. On the waiting screen with paired Kindles: "Forget all Kindles" (OK forgets, BACK cancels) |
| HOME | always the Roku's: leaves the app |

Keys go to the Kindle, which navigates through its own navigation and sends the new page; the TV
never changes a document. At most 10 keys per second are forwarded. A Kindle acts on a key only
while it is sharing and owns its display, and only if the key was pressed on a page from what is
still open there; remote keys never edit, delete or create notebook content. With a sender that
does not name `nav1` (the synthetic sender without `--nav1`), OK and BACK behave as before.

## Lifecycle

- The receiver listens only while the app is open; leaving it closes every connection.
- When a session ends (the Kindle stops sharing or sleeps, Wi-Fi drops, 30 s of silence, a protocol
  error), the TV removes the page and its stored images and returns to the waiting screen.
- The screensaver is suppressed only while a page is on screen, and released when the session ends.
- A newly authenticated Kindle replaces the current session. At most 3 connections at once; at most
  8 paired Kindles are remembered (registry `ignite_tv`). The waiting screen shows how many are
  paired; OPTIONS then OK forgets them all, and each needs a new code to cast again. A Kindle that
  forgets this TV while casting also makes the TV delete its pairing (`BYE forgotten`).
- The handshake is IGTV/2 (FT.4D RC): what each side offered is inside the handshake MACs. A Kindle
  with this build refuses an older Ignite TV ("Update Ignite TV on the Roku"), and an older Kindle
  build cannot connect to this receiver; update both together. Existing pairings stay valid.

## Tests

```sh
python3 -B tv-receivers/roku/tools/brightscript/check_brightscript.py   # pinned compile + logic tests
python3 -m unittest discover -s tv-receivers/roku -p "test_*.py"
```

`tools/brightscript/` pins the BrightScript toolchain exactly (`package.json` and an
integrity-locked `package-lock.json`, installed with `npm ci --ignore-scripts`; Node.js 18+):
brighterscript 0.73.8 (`bsc`) compiles every file `package.py` ships with full scope and SceneGraph
validation and must report no diagnostics, and @rokucommunity/brs 0.47.6 runs
`receiver_task_test.brs` and `scene_test.brs` (caps/`nav1` negotiation, which keys reach which
sender, and every remote-key action of the scene). Two negative controls (a syntax error, and a
`nav1` key leaking to a baseline sender) must be caught, so the gate cannot pass vacuously. Once
installed, `test_package.py` also compiles with the pinned `bsc` (or `IGNITE_TV_BSC`). The
interpreter has no `roHMAC` or sockets: cryptography and networking are covered by the Python and
Rust tests against `reference_receiver.py`, and only a Roku proves the rest.

`reference_receiver.py` is a loopback receiver written to the same rules (with `nav1`); the Python
tests and the Kindle's Rust session tests (`cargo test -p scribe-app --lib --features
experimental_roku_cast cast::`) both run against it.

They cover the protocol vectors, framing limits and MACs, sequence rules, key mapping by direction,
`nav1` negotiation (both sides must name it; baseline peers never see the new keys),
pairing (right code, wrong code, impostor receiver, reconnect without a code), replayed frames from
another session, discovery probes, page images, the private pairing store, deterministic packaging,
manifest and icons, the absence of credentials and FITBAUS references, launchers and the installer
prompts. The sender is exercised against a loopback receiver written to the same rules as
`ReceiverTask.brs`; that does not prove the BrightScript, which only a Roku can.

## Physical acceptance (pending)

Use an available development Roku with no unrelated sideloaded app, or replace one only with its
owner's explicit authorization (`--replace-app`).
Then, with the synthetic sender:

1. Ignite TV opens, shows the wordmark, the TV's name, address and id; BACK leaves.
2. `discover` lists the TV. `send` shows a 6-digit code on the TV; a wrong code is refused and nothing
   is shown; the right code shows page 1.
3. RIGHT/LEFT and FAST FORWARD/REWIND turn pages; `--rtl` mirrors LEFT/RIGHT only. Fast repeated
   presses are all followed. The page fills the height, sharp and with the gray band intact.
4. OK toggles the overlay. Leave the TV untouched past its screensaver delay: the page stays.
5. A second `send` connects without a code. Ctrl+C: the TV clears at once. Kill the sender
   (`kill -9`) or unplug the computer's network: the TV clears within about 30 s, then the
   screensaver is allowed again.
6. Reopen the app after leaving it: it waits again and the previous pairing still works.

Record the Roku model, OS version and anything unexpected.

## Kindle side (FT.4D.2b, experimental builds only)

- **CAST** appears in the reader's bottom button row only while Preferences → Experiments → Ignite
  TV is on. It opens a full-screen panel (in the style of CONTENTS and GO TO): the TVs found, paired
  TVs at their last address (connect without a code), REFRESH, ENTER ADDRESS (a keypad for a
  private IPv4 address) and STOP CASTING. States: Searching, Connecting, Pairing (a keypad for the
  6-digit code shown on the TV), Casting and Disconnected. Nothing stays on screen while reading; a
  session that drops mid-book shows "Ignite TV disconnected" in the status line until the next page.
- Opening CAST starts discovery (when not already casting); closing the panel cancels it. Nothing
  connects or shares at startup, there is no listener and no firewall change, and turning the
  experiment off stops discovery and any session at once.
- The session belongs to the app, not the book: it survives closing one book and opening another.
  The library and other screens are never sent (the TV shows its waiting screen); opening a book
  sends its displayed page, and a newly connected TV gets the displayed page at once (the reader
  presents it again). Kindle taps and Roku keys go through the same reader targets, page state and
  saved position.
- **TV-native pages (FT.4D.2d).** The TV is never sent the Kindle's grayscale page. While a TV is
  connected, a render thread opens its own copy of the book (the Kindle's document is not re-laid
  out) and renders for the TV's action-safe area (1784 × 1004 at 1080p; the receiver shows pages
  there, clear of overscan):
  - PDF and CBZ: the original page in colour, whole, aspect kept, never inverted (comic inversion
    and the Kindle's dark mode are Kindle display settings). JPEG for comics, PNG for PDF pages.
  - EPUB: laid out for the TV as two landscape columns at a couch size that follows the Kindle's
    font setting, with the Kindle's typography and its effective theme (system dark mode, read from
    `com.lab126.winmgr epdcMode`: white on black, images keep their colours). Words too long for a
    column are broken, and anything still wider is drawn smaller, never cut.
  - The two EPUB layouts meet by text, not page numbers: the TV shows the spread sharing text with
    the Kindle's page. The remote turns the TV's spread; when the TV passes the Kindle's page, the
    Kindle turns (with its own page turns) until its page holds the start of the TV spread. The
    Kindle's position is what is saved.
  - Frames without colour (text spreads in either theme) go as 8-bit grayscale PNG, the same
    pixels at a third of the data (FT.4D RC); colour frames as RGB PNG or JPEG.
- **Pairing keys (FT.4D RC)** are in root-only internal storage (`/var/local/ignite-tv/`), not on
  the USB-visible `/mnt/us`, in backups or in sync; an older build's key file is moved there once.
  CAST → FORGET TV (confirmed) deletes a TV's key, and a TV being cast to deletes its key too.
- **Resources (FT.4D RC).** With the experiment off, casting starts no thread or socket and does
  no work in the reader loop. A stopped TV renderer and a closed book hand their memory back to the
  system (glibc `malloc_trim` on the worker thread).
- **Diagnostics (FT.4D RC).** Each session ends with one `cast_session_summary` line (end reason,
  duration, frames, PNG/JPEG counts, bytes, render failures, Kindle turns; no names, addresses,
  titles, paths or keys). Like all of Ignite's output it is kept in RAM, bounded, and copied to
  `/mnt/us/scribe-app/logs` only after Ignite stops, never during a USB transition.

## Not established

- Roku behaviour of the listening socket, PNG and JPEG decoding, `disableScreenSaver` without media,
  and display timing were exercised by the FT.4D.2c smoke test; FT.4D.2d's colour and landscape
  pages are not yet physically accepted.
- No encryption: pages cross the LAN in clear, and a captured pairing exchange can be brute-forced
  (10⁶ codes). Trusted private networks only. Negotiation is now authenticated and pairings can be
  revoked; stronger pairing and transport confidentiality remain open (PROTOCOL.md assesses them).
- IGTV/2, Forget TV, Forget all Kindles and grayscale pages are not yet physically accepted.
- The receiver accepts connections from any address that reaches it; only paired senders can show
  anything. Do not forward port 8790.
