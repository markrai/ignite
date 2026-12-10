"""Synthetic Ignite TV sender (FT.4D.1): stands in for the Kindle on a computer on the same LAN.

    python3 synthetic_sender.py discover --interface 192.168.1.20
    python3 synthetic_sender.py send --receiver 192.168.1.50 [--pages 12] [--rtl]

`send` pairs on first use (type the code the TV shows), then shows numbered test pages. The Roku
remote's LEFT/RIGHT/REWIND/FAST FORWARD turn them; with --rtl, LEFT goes forward (manga order).
Ctrl+C clears the TV and ends the session. Only synthetic images are sent. Pairings are kept in
~/.config/ignite-tv/synthetic-sender.json (0600), outside the repository.
"""

import argparse
import ipaddress
import select
import socket
import sys
import time
from pathlib import Path

import igtv

STORE = Path.home() / ".config" / "ignite-tv" / "synthetic-sender.json"
# A Kindle Scribe page (1860 x 2480) fitted into the receiver's 1920 x 1080 box.
PAGE_SIZE = igtv.fit(1860, 2480)

FONT = {  # 5 x 7 bitmap glyphs, one string of 7 rows of 5 bits each
    "0": "01110100011001110101110011000101110", "1": "00100011000010000100001000010001110",
    "2": "01110100010000100010001000100011111", "3": "11111000100010000010000011000101110",
    "4": "00010001100101010010111110001000010", "5": "11111100001111000001000011000101110",
    "6": "00110010001000011110100011000101110", "7": "11111000010001000100010000100001000",
    "8": "01110100011000101110100011000101110", "9": "01110100011000101111000010001001100",
    "A": "01110100011000111111100011000110001", "D": "11100100101000110001100011001011100",
    "E": "11111100001000011110100001000011111", "F": "11111100001000011110100001000010000",
    "G": "01110100011000010111100011000101111", "I": "01110001000010000100001000010001110",
    "L": "10000100001000010000100001000011111", "M": "10001110111010110101100011000110001",
    "N": "10001100011100110101100111000110001", "O": "01110100011000110001100011000101110",
    "P": "11110100011000111110100001000010000", "R": "11110100011000111110101001001010001",
    "S": "01111100001000001110000010000111110", "T": "11111001000010000100001000010000100",
    "V": "10001100011000110001100010101000100", "Y": "10001100010101000100001000010000100",
    "<": "00010001000100010000010000010000010", ">": "01000001000001000001000100010001000",
    "/": "00001000010001000100010001000010000", " ": "0" * 35, "-": "00000000000111000000000000000000000",
}


def text_width(text, scale):
    return len(text) * 6 * scale - scale


def draw(canvas, width, x, y, text, scale, ink=0):
    for index, char in enumerate(text):
        glyph = FONT.get(char, FONT[" "])
        for bit, on in enumerate(glyph):
            if on != "1":
                continue
            gx = x + index * 6 * scale + (bit % 5) * scale
            gy = y + (bit // 5) * scale
            for row in range(gy, gy + scale):
                start = row * width + gx
                canvas[start:start + scale] = bytes([ink]) * scale


def synthetic_page(page, total, direction):
    """A test page: border, title, a large page number and the reading direction."""
    width, height = PAGE_SIZE
    canvas = bytearray([255]) * (width * height)
    for y in range(height):
        for x in (0, 1, width - 2, width - 1):
            canvas[y * width + x] = 0
    for y in (0, 1, height - 2, height - 1):
        canvas[y * width:(y + 1) * width] = bytes(width)
    lines = [
        ("IGNITE TV", 8, 90),
        ("SYNTHETIC TEST PAGE", 4, 220),
        (str(page + 1), 40, 380),
        (f"{page + 1} / {total}", 6, 760),
        ("RTL  < NEXT" if direction == "rtl" else "LTR  NEXT >", 5, 880),
    ]
    for text, scale, y in lines:
        draw(canvas, width, (width - text_width(text, scale)) // 2, y, text, scale)
    # A gray band proves the TV keeps gray levels.
    for y in range(1000, 1030):
        for x in range(60, width - 60):
            canvas[y * width + x] = 64 + (x - 60) * 160 // (width - 120)
    rows = [canvas[y * width:(y + 1) * width] for y in range(height)]
    return igtv.png_gray(width, height, rows)


class Pages:
    """The sender-side document state: which page is shown and what the keys do to it."""

    def __init__(self, total, direction):
        self.total = total
        self.direction = direction
        self.page = 0

    def apply(self, key):
        step = igtv.step_for(key, self.direction)
        target = min(max(self.page + step, 0), self.total - 1)
        changed = target != self.page
        self.page = target
        return changed


def run(session, pages, out=print, stop=lambda: False):
    """Sends pages and follows the remote until the session ends or `stop()` is true."""

    def send_page():
        body = synthetic_page(pages.page, pages.total, pages.direction)
        return session.send(igtv.PAGE, {
            "kind": "demo", "title": "Synthetic test", "page": pages.page, "total": pages.total,
            "direction": pages.direction, "format": "png",
            "width": PAGE_SIZE[0], "height": PAGE_SIZE[1],
        }, body)

    sent = send_page()
    last_send = last_receive = time.monotonic()
    while not stop():
        now = time.monotonic()
        if now - last_receive > igtv.SILENCE_LIMIT:
            raise ConnectionError("receiver silent for 30 s")
        if now - last_send >= igtv.IDLE_PING:
            session.send(igtv.PING, {})
            last_send = now
        readable, _, _ = select.select([session.sock], [], [], 0.5)
        if not readable:
            continue
        kind, header, _ = session.receive()
        last_receive = time.monotonic()
        if kind == igtv.KEY:
            key = header.get("key")
            if key not in igtv.keys_for(getattr(session, "nav1", False)):
                raise igtv.ProtocolError("bad key")
            if key in igtv.NAV1_KEYS:
                # Synthetic pages have no items to focus or open, and nowhere to go back to.
                out(f"{key}: no action for synthetic pages")
            elif pages.apply(key):
                sent = send_page()
                last_send = time.monotonic()
                out(f"{key}: page {pages.page + 1}/{pages.total}")
        elif kind == igtv.SHOWN:
            out(f"shown: page frame {header.get('page_seq')} (latest {sent})")
        elif kind == igtv.BYE:
            out("receiver ended the session: " + str(header.get("reason")))
            return
        elif kind not in (igtv.PING,):
            raise igtv.ProtocolError("unexpected " + igtv.NAMES.get(kind, str(kind)))


def ask_code(name):
    return input(f"Pairing code shown on {name}: ").strip()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="action", required=True)
    find = sub.add_parser("discover", help="List open Ignite TV receivers on this /24")
    find.add_argument("--interface", required=True, help="This computer's private LAN IPv4")
    send = sub.add_parser("send", help="Share synthetic pages with a receiver")
    send.add_argument("--receiver", required=True, help="The Roku's private LAN IPv4")
    send.add_argument("--pages", type=int, default=12)
    send.add_argument("--rtl", action="store_true", help="Right-to-left (manga) reading order")
    send.add_argument("--nav1", action="store_true",
                      help="Offer the nav1 capability: UP, DOWN, OK and BACK come to this sender")
    args = parser.parse_args(argv)
    if args.action == "discover":
        for hello in igtv.discover(args.interface):
            print(f"{hello['address']}  {hello['name']}  id {hello['receiver'][:8]}")
        return 0
    address = ipaddress.IPv4Address(args.receiver)
    if not any(address in network for network in igtv.PRIVATE):
        parser.error("the receiver must be a private LAN address")
    if not 1 <= args.pages <= 9999:
        parser.error("--pages must be 1..9999")
    store = igtv.PairingStore(STORE)
    session = igtv.connect(str(address), store, socket.gethostname()[:64] or "Synthetic sender", ask_code,
                           caps=(igtv.CAP_NAV1,) if args.nav1 else ())
    print(f"Sharing with {session.hello['name']}. Ctrl+C to stop.")
    try:
        run(session, Pages(args.pages, "rtl" if args.rtl else "ltr"))
    except KeyboardInterrupt:
        pass
    finally:
        try:
            session.send(igtv.CLEAR, {"reason": "stopped"})
            session.send(igtv.BYE, {"reason": "stopped"})
        except OSError:
            pass
        session.sock.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
