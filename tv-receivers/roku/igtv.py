"""Reference implementation of the Ignite TV protocol: IGTV/1 frames, the IGTV/2 handshake
(capabilities and receiver limits bound into every handshake MAC), and the `nav1` capability
(see PROTOCOL.md).

Standard library only. Used by the synthetic sender and the tests, and the model for the Kindle
sender. Nothing here starts network activity on import.
"""

import hashlib
import hmac
import ipaddress
import json
import os
import re
import secrets
import socket
import struct
import tempfile
import threading
import zlib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

PORT = 8790
MAGIC = b"IGTV"
VERSION = 1
# The handshake version a receiver announces in HELLO `proto` (FT.4D RC: bound negotiation).
PROTO = 2
PREFIX = struct.Struct(">4sBBHII")
MAX_HEADER = 4096
MAX_BODY = 4 * 1024 * 1024
MAC_LEN = 32
FLAG_MAC = 1
MAX_WIDTH = 1920
MAX_HEIGHT = 1080
HANDSHAKE_TIMEOUT = 30.0
PAIRING_TIMEOUT = 120.0
IDLE_PING = 10.0
SILENCE_LIMIT = 30.0
MAX_TEXT = {"name": 64, "title": 120, "reason": 64, "message": 160, "code": 32}

HELLO, AUTH, PAIR, PAIR_PROOF, WELCOME, PAGE, CLEAR, KEY, PING, BYE, SHOWN, ERROR = range(1, 13)
NAMES = {
    HELLO: "HELLO", AUTH: "AUTH", PAIR: "PAIR", PAIR_PROOF: "PAIR_PROOF", WELCOME: "WELCOME",
    PAGE: "PAGE", CLEAR: "CLEAR", KEY: "KEY", PING: "PING", BYE: "BYE", SHOWN: "SHOWN",
    ERROR: "ERROR",
}
KEYS = ("left", "right", "rewind", "fastforward")
# FT.4D.2a: forwarded only when both sides name the `nav1` capability.
CAP_NAV1 = "nav1"
NAV1_KEYS = ("up", "down", "ok", "back")
MAX_CAPS = 8
# Capability and format names: canonical tokens, so the bound offers are unambiguous.
TOKEN = re.compile(r"[a-z0-9][a-z0-9._-]{0,15}")
HEX32 = re.compile(r"[0-9a-f]{32}")
HEX64 = re.compile(r"[0-9a-f]{64}")
PRIVATE = tuple(ipaddress.IPv4Network(n) for n in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"))


class ProtocolError(Exception):
    """The peer broke the protocol; the connection must end."""


def random_id():
    return secrets.token_hex(16)


def mac(key, *parts):
    digest = hmac.new(key, digestmod=hashlib.sha256)
    for part in parts:
        digest.update(part.encode("ascii") if isinstance(part, str) else part)
    return digest.digest()


def context(receiver, sender, nonce_r, nonce_s):
    return "|".join((receiver, sender, nonce_r, nonce_s))


def receiver_offer(hello):
    """The receiver's terms as both sides bind them: its HELLO `proto`, limits, formats, caps."""
    return "proto={};max_width={};max_height={};max_body={};formats={};caps={}".format(
        hello["proto"], hello["max_width"], hello["max_height"], hello["max_body"],
        ",".join(sorted(hello["formats"])), ",".join(sorted(hello.get("caps", []))))


def sender_offer(caps):
    """The sender's terms as both sides bind them: its AUTH or PAIR caps."""
    return "caps=" + ",".join(sorted(caps))


def bound(ctx, offer_r, offer_s):
    """The handshake context with both offers bound in (IGTV/2)."""
    return ctx + "|" + offer_r + "|" + offer_s


def auth_mac(key, bctx):
    return mac(key, "IGTV2|auth|" + bctx).hex()


def pair_proof(code, bctx):
    return mac(code.encode("ascii"), "IGTV2|pair|" + bctx).hex()


def pair_key(code, ctx):
    """Unchanged from IGTV/1 (over the plain context), so existing pairings stay valid."""
    return mac(code.encode("ascii"), "IGTV1|key|" + ctx)


def welcome_mac(key, bctx, session):
    return mac(key, "IGTV2|welcome|" + bctx + "|" + session).hex()


def valid_code(code):
    return isinstance(code, str) and re.fullmatch(r"[0-9]{6}", code) is not None


def encode(kind, header, body=b"", *, key=None, session=None):
    """One frame. With `key` and `session` the frame is MAC-authenticated."""
    raw = json.dumps(header, ensure_ascii=True, separators=(",", ":")).encode("ascii")
    if not 0 < len(raw) <= MAX_HEADER or len(body) > MAX_BODY:
        raise ValueError("frame exceeds protocol limits")
    flags = FLAG_MAC if key is not None else 0
    prefix = PREFIX.pack(MAGIC, VERSION, kind, flags, len(raw), len(body))
    frame = prefix + raw + body
    if key is not None:
        frame += mac(key, session, prefix, raw, body)
    return frame


def _read_exact(sock, size):
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(min(65536, size - len(data)))
        if not chunk:
            raise ConnectionError("connection closed")
        data += chunk
    return bytes(data)


def read_frame(sock, *, key=None, session=None):
    """Reads one frame; returns (type, header dict, body). Checks every framing rule."""
    prefix = _read_exact(sock, PREFIX.size)
    magic, version, kind, flags, header_len, body_len = PREFIX.unpack(prefix)
    if magic != MAGIC or version != VERSION or kind not in NAMES:
        raise ProtocolError("bad frame prefix")
    if flags not in (0, FLAG_MAC) or not 0 < header_len <= MAX_HEADER or body_len > MAX_BODY:
        raise ProtocolError("bad frame lengths")
    if body_len and kind != PAGE:
        raise ProtocolError("unexpected body")
    if (key is not None) != (flags == FLAG_MAC):
        raise ProtocolError("frame authentication does not match the session state")
    raw = _read_exact(sock, header_len)
    body = _read_exact(sock, body_len)
    if key is not None:
        tag = _read_exact(sock, MAC_LEN)
        if not hmac.compare_digest(tag, mac(key, session, prefix, raw, body)):
            raise ProtocolError("bad frame MAC")
    try:
        text = raw.decode("ascii")
        header = json.loads(text)
    except (UnicodeDecodeError, ValueError):
        raise ProtocolError("header is not ASCII JSON") from None
    if not isinstance(header, dict):
        raise ProtocolError("header is not an object")
    return kind, header, body


def text_field(header, name, *, required=True):
    value = header.get(name)
    if value is None and not required:
        return ""
    if not isinstance(value, str) or len(value) > MAX_TEXT.get(name, 64):
        raise ProtocolError("bad " + name)
    return value


def hex_field(header, name, pattern=HEX32):
    value = header.get(name)
    if not isinstance(value, str) or not pattern.fullmatch(value):
        raise ProtocolError("bad " + name)
    return value


def int_field(header, name, low, high):
    value = header.get(name)
    if not isinstance(value, int) or isinstance(value, bool) or not low <= value <= high:
        raise ProtocolError("bad " + name)
    return value


class Sequence:
    """Strictly increasing per-direction frame numbers (stale, duplicate and skipped rejected)."""

    def __init__(self):
        self.sent = 0
        self.received = 0

    def next(self):
        self.sent += 1
        return self.sent

    def accept(self, header):
        seq = int_field(header, "seq", 1, 2**31 - 1)
        if seq != self.received + 1:
            raise ProtocolError("frame out of sequence")
        self.received = seq
        return seq


def caps_field(header):
    """A peer's capabilities: absent is the IGTV/1 baseline, malformed ends the connection."""
    caps = header.get("caps")
    if caps is None:
        return []
    if (not isinstance(caps, list) or len(caps) > MAX_CAPS
            or not all(isinstance(c, str) and TOKEN.fullmatch(c) for c in caps)):
        raise ProtocolError("bad caps")
    return caps


def keys_for(nav1):
    """The keys a receiver may forward in a session."""
    return KEYS + NAV1_KEYS if nav1 else KEYS


def step_for(key, direction):
    """+1 (forward) or -1 (backward) in reading order for a navigation key."""
    if key == "fastforward":
        return 1
    if key == "rewind":
        return -1
    if key in ("left", "right"):
        forward = key == "right"
        return 1 if forward == (direction == "ltr") else -1
    raise ProtocolError("bad key")


# ----------------------------------------------------------------------------- pairing store


class PairingStore:
    """The sender's pairings: receiver id -> key. JSON, 0600, written atomically."""

    MAX = 16

    def __init__(self, path):
        self.path = Path(path)

    def load(self):
        try:
            if self.path.is_symlink():
                return {}
            with self.path.open("rb") as handle:
                raw = handle.read(64 * 1024 + 1)
        except FileNotFoundError:
            return {}
        if len(raw) > 64 * 1024:
            return {}
        try:
            data = json.loads(raw)
        except ValueError:
            return {}
        if not isinstance(data, dict) or not isinstance(data.get("receivers"), dict):
            return {}
        out = {}
        for receiver, entry in data["receivers"].items():
            if (HEX32.fullmatch(receiver) and isinstance(entry, dict)
                    and isinstance(entry.get("key"), str) and HEX64.fullmatch(entry["key"])):
                out[receiver] = {"key": entry["key"], "name": str(entry.get("name", ""))[:64]}
        return out

    def sender_id(self):
        try:
            data = json.loads(self.path.read_bytes()[: 64 * 1024])
            sender = data.get("sender")
            if isinstance(sender, str) and HEX32.fullmatch(sender):
                return sender
        except (OSError, ValueError, AttributeError):
            pass
        return None

    def save(self, sender, receivers):
        self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        items = list(receivers.items())[-self.MAX:]
        data = json.dumps({"sender": sender, "receivers": dict(items)}, indent=1)
        handle = tempfile.NamedTemporaryFile("w", dir=self.path.parent, delete=False)
        try:
            os.chmod(handle.name, 0o600)
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
            handle.close()
            os.replace(handle.name, self.path)
        finally:
            if os.path.exists(handle.name):
                os.unlink(handle.name)


# ----------------------------------------------------------------------------- client session


class Session:
    """A sender's authenticated session with one receiver."""

    def __init__(self, sock, hello, key, session_id, receiver, nav1=False):
        self.nav1 = nav1
        self.sock = sock
        self.hello = hello
        self.key = key
        self.id = session_id
        self.receiver = receiver
        self.seq = Sequence()
        self.lock = threading.Lock()

    def send(self, kind, header, body=b""):
        with self.lock:
            header = dict(header, seq=self.seq.next())
            self.sock.sendall(encode(kind, header, body, key=self.key, session=self.id))
            return header["seq"]

    def receive(self):
        kind, header, body = read_frame(self.sock, key=self.key, session=self.id)
        self.seq.accept(header)
        return kind, header, body


def read_hello(sock):
    kind, header, _ = read_frame(sock)
    if kind != HELLO:
        raise ProtocolError("expected HELLO")
    if header.get("proto") != PROTO:
        raise ProtocolError("receiver speaks an older handshake: update Ignite TV")
    hello = {
        "receiver": hex_field(header, "receiver"),
        "name": text_field(header, "name"),
        "nonce": hex_field(header, "nonce"),
        "max_width": int_field(header, "max_width", 1, MAX_WIDTH),
        "max_height": int_field(header, "max_height", 1, MAX_HEIGHT),
        "max_body": int_field(header, "max_body", 1, MAX_BODY),
    }
    formats = header.get("formats")
    if (not isinstance(formats, list) or len(formats) > MAX_CAPS
            or not all(isinstance(f, str) and TOKEN.fullmatch(f) for f in formats)):
        raise ProtocolError("bad formats")
    if "png" not in formats:
        raise ProtocolError("receiver offers no supported format")
    hello["proto"] = PROTO
    hello["formats"] = formats
    hello["caps"] = caps_field(header)
    return hello


def connect(address, store, name, ask_code, *, port=PORT, timeout=HANDSHAKE_TIMEOUT, caps=()):
    """Connects, authenticates (pairing with `ask_code()` when needed) and returns a Session.

    `caps` names the sender's capabilities; `Session.nav1` is true when both sides name `nav1`.
    """
    extra = {"caps": list(caps)} if caps else {}
    sock = socket.create_connection((address, port), timeout=timeout)
    try:
        sock.settimeout(timeout)
        hello = read_hello(sock)
        receiver = hello["receiver"]
        sender = store.sender_id() or random_id()
        pairings = store.load()
        nonce = random_id()
        ctx = context(receiver, sender, hello["nonce"], nonce)
        bctx = bound(ctx, receiver_offer(hello), sender_offer(caps))
        key = None
        paired = pairings.get(receiver)
        if paired:
            key = bytes.fromhex(paired["key"])
            sock.sendall(encode(AUTH, {"sender": sender, "name": name, "nonce": nonce,
                                       "mac": auth_mac(key, bctx), **extra}))
            kind, header, _ = read_frame(sock)
            if kind == ERROR and header.get("code") == "unpaired":
                key = None
            elif kind != WELCOME:
                raise ProtocolError("authentication refused: " + str(header.get("code")))
        if key is None:
            sock.sendall(encode(PAIR, {"sender": sender, "name": name, "nonce": nonce, **extra}))
            sock.settimeout(PAIRING_TIMEOUT)
            code = ask_code(hello["name"])
            if not valid_code(code):
                raise ProtocolError("pairing code must be 6 digits")
            sock.sendall(encode(PAIR_PROOF, {"mac": pair_proof(code, bctx)}))
            key = pair_key(code, ctx)
            kind, header, _ = read_frame(sock)
            if kind != WELCOME:
                raise ProtocolError("pairing refused: " + str(header.get("code")))
        session_id = hex_field(header, "session")
        if not hmac.compare_digest(hex_field(header, "mac", HEX64), welcome_mac(key, bctx, session_id)):
            raise ProtocolError("receiver failed to prove the pairing key")
        pairings.pop(receiver, None)
        pairings[receiver] = {"key": key.hex(), "name": hello["name"]}
        store.save(sender, pairings)
        sock.settimeout(SILENCE_LIMIT)
        nav1 = CAP_NAV1 in caps and CAP_NAV1 in hello["caps"]
        return Session(sock, hello, key, session_id, receiver, nav1)
    except BaseException:
        sock.close()
        raise


# ----------------------------------------------------------------------------- discovery


def probe(address, port=PORT, timeout=0.6):
    """The HELLO of a receiver at `address`, or None. Reads one frame and closes."""
    try:
        with socket.create_connection((address, port), timeout=timeout) as sock:
            sock.settimeout(timeout * 2)
            return dict(read_hello(sock), address=address)
    except (OSError, ProtocolError, ValueError):
        return None


def discover(interface_address, port=PORT, workers=32):
    """Receivers on the private IPv4 /24 of `interface_address` (bounded, one pass)."""
    address = ipaddress.IPv4Address(interface_address)
    if not any(address in network for network in PRIVATE):
        raise ValueError("discovery is limited to private IPv4 networks")
    network = ipaddress.IPv4Network(f"{address}/24", strict=False)
    hosts = [str(host) for host in network.hosts() if host != address]
    with ThreadPoolExecutor(max_workers=min(workers, 32)) as pool:
        found = [hello for hello in pool.map(lambda host: probe(host, port), hosts) if hello]
    return sorted(found, key=lambda hello: (hello["name"], hello["address"]))


# ----------------------------------------------------------------------------- images


def png_gray(width, height, rows):
    """An 8-bit grayscale PNG from `rows` (bytes of `width` pixels each)."""
    if not (0 < width <= MAX_WIDTH and 0 < height <= MAX_HEIGHT and len(rows) == height):
        raise ValueError("image exceeds the receiver box")

    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF))

    raw = b"".join(b"\x00" + bytes(row) for row in rows)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 6)) + chunk(b"IEND", b""))


def fit(width, height, box_w=MAX_WIDTH, box_h=MAX_HEIGHT):
    """The largest size of `width` x `height` inside the box, keeping the aspect ratio."""
    scale = min(box_w / width, box_h / height, 1.0)
    return max(1, int(width * scale)), max(1, int(height * scale))
