"""Protocol, pairing and sender tests (stdlib only; no Roku or network beyond loopback).

    python3 -m unittest discover -s tv-receivers/roku -p "test_*.py"

`FakeReceiver` follows the receiver rules of ReceiverTask.brs closely enough to exercise the
sender. It does not prove the BrightScript itself: that needs the physical acceptance in README.md.
"""

import os
import socket
import stat
import struct
import tempfile
import threading
import unittest
import zlib
from pathlib import Path

import igtv
import synthetic_sender

R = bytes(range(0, 16)).hex()
S = bytes(range(16, 32)).hex()
NR = bytes(range(32, 48)).hex()
NS = bytes(range(48, 64)).hex()
VECTORS = {
    "proof": "164fff06fd1e6bcdff56e76457a93f11d3af6dc0edb1d7a1ff363504b456936f",
    "key": "b1fe2984755f09792adca496a98596de5c1a438cd7c93c1f7a1c88523c615f52",
    "auth": "ef2ffd8a28e701f6d0e624b1f14c4e2d87d06414056d8505ba79717625130799",
    "welcome": "f47d606922d5bc16a18740a8f2af9fd9da2abf80acf3e3b0bf728343afc82fb4",
    "ping": "494754560109000100000009000000007b22736571223a317d"
            "7734c9bb9dfbca437b4ca1babda23c9df40f6748b919cf47d740e93c55064ea3",
}


class FakeReceiver:
    """One-connection-at-a-time receiver on loopback, mirroring ReceiverTask.brs."""

    def __init__(self, code="123456", *, keys=None, prove=True):
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(2)
        self.port = self.listener.getsockname()[1]
        self.id = igtv.random_id()
        self.code = code
        self.senders = dict(keys or {})
        self.prove = prove
        self.events = []
        self.keys_to_send = []
        self.sessions = []
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def serve(self):
        while True:
            try:
                sock, _ = self.listener.accept()
            except OSError:
                return
            with sock:
                sock.settimeout(5)
                try:
                    self.handle(sock)
                except (OSError, igtv.ProtocolError, ConnectionError) as error:
                    self.events.append(("ended", str(error)))

    def handle(self, sock):
        nonce = igtv.random_id()
        sock.sendall(igtv.encode(igtv.HELLO, {
            "proto": 1, "receiver": self.id, "name": "Ignite TV - Test", "nonce": nonce,
            "max_width": 1920, "max_height": 1080, "max_body": igtv.MAX_BODY, "formats": ["png", "jpeg"],
        }))
        key = None
        while key is None:
            kind, header, _ = igtv.read_frame(sock)
            ctx = igtv.context(self.id, header.get("sender", ""), nonce, header.get("nonce", ""))
            if kind == igtv.AUTH:
                known = self.senders.get(header["sender"])
                if known and igtv.auth_mac(known, ctx) == header["mac"]:
                    key = known
                else:
                    sock.sendall(igtv.encode(igtv.ERROR, {"code": "unpaired", "message": "pair"}))
            elif kind == igtv.PAIR:
                self.events.append(("pairing", header["name"]))
                pair_ctx = ctx
                kind, proof, _ = igtv.read_frame(sock)
                if kind != igtv.PAIR_PROOF or proof["mac"] != igtv.pair_proof(self.code, pair_ctx):
                    sock.sendall(igtv.encode(igtv.ERROR, {"code": "bad_proof", "message": "no"}))
                    raise igtv.ProtocolError("bad proof")
                key = igtv.pair_key(self.code, pair_ctx)
                self.senders[header["sender"]] = key
                ctx = pair_ctx
            else:
                raise igtv.ProtocolError("unexpected handshake frame")
        session = igtv.random_id()
        welcome_key = key if self.prove else os.urandom(32)
        sock.sendall(igtv.encode(igtv.WELCOME, {
            "session": session, "paired": False, "mac": igtv.welcome_mac(welcome_key, ctx, session)}))
        self.sessions.append((key, session))
        seq = igtv.Sequence()
        sock.settimeout(1)
        while True:
            if self.keys_to_send:
                item = self.keys_to_send.pop(0)
                if isinstance(item, bytes):
                    sock.sendall(item)
                else:
                    sock.sendall(igtv.encode(igtv.KEY, {"seq": seq.next(), "key": item, "shown": 0},
                                             key=key, session=session))
            try:
                kind, header, body = igtv.read_frame(sock, key=key, session=session)
            except socket.timeout:
                continue
            seq.accept(header)
            self.events.append((igtv.NAMES[kind], header.get("page"), len(body)))
            if kind == igtv.PAGE:
                sock.sendall(igtv.encode(igtv.SHOWN, {"seq": seq.next(), "page_seq": header["seq"]},
                                         key=key, session=session))
            if kind == igtv.BYE:
                return

    def close(self):
        self.listener.close()


class Store:
    def __init__(self):
        self.directory = tempfile.TemporaryDirectory()
        self.store = igtv.PairingStore(Path(self.directory.name) / "cfg" / "pairings.json")


def connect(receiver, store, code="123456"):
    return igtv.connect("127.0.0.1", store.store, "Test Kindle", lambda name: code, port=receiver.port)


class ProtocolTests(unittest.TestCase):
    def test_vectors(self):
        ctx = igtv.context(R, S, NR, NS)
        key = igtv.pair_key("123456", ctx)
        self.assertEqual(igtv.pair_proof("123456", ctx), VECTORS["proof"])
        self.assertEqual(key.hex(), VECTORS["key"])
        self.assertEqual(igtv.auth_mac(key, ctx), VECTORS["auth"])
        self.assertEqual(igtv.welcome_mac(key, ctx, "ab" * 16), VECTORS["welcome"])
        self.assertEqual(igtv.encode(igtv.PING, {"seq": 1}, key=key, session="ab" * 16).hex(),
                         VECTORS["ping"])

    def frames(self, data, **kw):
        a, b = socket.socketpair()
        with a, b:
            a.sendall(data)
            a.shutdown(socket.SHUT_WR)
            return igtv.read_frame(b, **kw)

    def test_framing_rules(self):
        key, session = os.urandom(32), "cd" * 16
        frame = igtv.encode(igtv.PAGE, {"seq": 1, "page": 3}, b"img", key=key, session=session)
        self.assertEqual(self.frames(frame, key=key, session=session), (igtv.PAGE, {"seq": 1, "page": 3}, b"img"))
        bad = [
            b"XGTV" + frame[4:],                           # magic
            frame[:4] + b"\x02" + frame[5:],               # version
            frame[:-1] + bytes([frame[-1] ^ 1]),           # MAC
            frame[:-40] + b"imh" + frame[-37:],            # body under the MAC
        ]
        for data in bad:
            with self.assertRaises(igtv.ProtocolError):
                self.frames(data, key=key, session=session)
        with self.assertRaises(igtv.ProtocolError, msg="another session's frame"):
            self.frames(frame, key=key, session="ef" * 16)
        with self.assertRaises(igtv.ProtocolError, msg="unauthenticated frame inside a session"):
            self.frames(igtv.encode(igtv.PING, {"seq": 1}), key=key, session=session)
        with self.assertRaises(igtv.ProtocolError, msg="a body on a non-page frame"):
            self.frames(struct.pack(">4sBBHII", b"IGTV", 1, igtv.PING, 0, 2, 1) + b"{}x")
        with self.assertRaises(igtv.ProtocolError, msg="oversized header"):
            self.frames(struct.pack(">4sBBHII", b"IGTV", 1, igtv.PING, 0, igtv.MAX_HEADER + 1, 0))
        with self.assertRaises(igtv.ProtocolError, msg="oversized body"):
            self.frames(struct.pack(">4sBBHII", b"IGTV", 1, igtv.PAGE, 0, 2, igtv.MAX_BODY + 1))
        with self.assertRaises(igtv.ProtocolError, msg="non-ASCII header"):
            self.frames(struct.pack(">4sBBHII", b"IGTV", 1, igtv.PING, 0, 3, 0) + "{é".encode())
        with self.assertRaises(ValueError):
            igtv.encode(igtv.PAGE, {"seq": 1}, b"x" * (igtv.MAX_BODY + 1))
        self.assertTrue(igtv.encode(igtv.PING, {"t": "é"}).endswith(b'{"t":"\\u00e9"}'))

    def test_sequence_rejects_stale_duplicate_and_skipped_frames(self):
        seq = igtv.Sequence()
        seq.accept({"seq": 1})
        for header in ({"seq": 1}, {"seq": 3}, {"seq": 0}, {"seq": True}, {"seq": "2"}, {}):
            with self.assertRaises(igtv.ProtocolError):
                seq.accept(header)
        self.assertEqual(seq.accept({"seq": 2}), 2)

    def test_keys_follow_reading_direction(self):
        self.assertEqual([igtv.step_for(k, "ltr") for k in igtv.KEYS], [-1, 1, -1, 1])
        self.assertEqual([igtv.step_for(k, "rtl") for k in igtv.KEYS], [1, -1, -1, 1])
        with self.assertRaises(igtv.ProtocolError):
            igtv.step_for("up", "ltr")

    def test_pages_are_bounded_png_keeping_aspect(self):
        self.assertEqual(igtv.fit(1860, 2480), (810, 1080))
        self.assertEqual(igtv.fit(2480, 1860), (1440, 1080))
        self.assertEqual(igtv.fit(400, 300), (400, 300), "never enlarged")
        png = synthetic_sender.synthetic_page(4, 12, "ltr")
        self.assertEqual(png[:8], b"\x89PNG\r\n\x1a\n")
        width, height, depth, color = struct.unpack(">IIBB", png[16:26])
        self.assertEqual((width, height, depth, color), (810, 1080, 8, 0))
        idat = png[png.index(b"IDAT") + 4:png.index(b"IEND") - 8]
        self.assertEqual(len(zlib.decompress(idat)), (810 + 1) * 1080)
        self.assertLess(len(png), igtv.MAX_BODY)
        with self.assertRaises(ValueError):
            igtv.png_gray(1921, 1, [b"\x00" * 1921])

    def test_pairing_store_is_private_bounded_and_refuses_links(self):
        holder = Store()
        self.addCleanup(holder.directory.cleanup)
        store = holder.store
        receivers = {igtv.random_id(): {"key": os.urandom(32).hex(), "name": f"TV {i}"} for i in range(20)}
        store.save(igtv.random_id(), receivers)
        self.assertEqual(stat.S_IMODE(store.path.stat().st_mode), 0o600)
        self.assertEqual(len(store.load()), igtv.PairingStore.MAX)
        link = store.path.with_name("link.json")
        link.symlink_to(store.path)
        self.assertEqual(igtv.PairingStore(link).load(), {})
        store.path.write_text("{not json")
        self.assertEqual(store.load(), {})


class SessionTests(unittest.TestCase):
    def setUp(self):
        self.receiver = FakeReceiver()
        self.store = Store()
        self.addCleanup(self.store.directory.cleanup)

    def tearDown(self):
        self.receiver.close()

    def test_first_connection_pairs_with_the_tv_code_then_reconnects_without_it(self):
        session = connect(self.receiver, self.store)
        self.assertEqual(self.receiver.events[0], ("pairing", "Test Kindle"))
        session.send(igtv.BYE, {"reason": "done"})
        session.sock.close()
        asked = []
        again = igtv.connect("127.0.0.1", self.store.store, "Test Kindle",
                             lambda name: asked.append(name) or "000000", port=self.receiver.port)
        self.assertEqual(asked, [], "a paired sender never asks again")
        self.assertEqual(len(self.store.store.load()), 1)
        again.sock.close()

    def test_discovery_probe_reads_the_greeting_only(self):
        hello = igtv.probe("127.0.0.1", self.receiver.port)
        self.assertEqual((hello["receiver"], hello["name"]), (self.receiver.id, "Ignite TV - Test"))
        self.assertIsNone(igtv.probe("127.0.0.1", 1), "nothing listening")
        with self.assertRaises(ValueError):
            igtv.discover("8.8.8.8")
        self.assertEqual(self.store.store.load(), {}, "probing never pairs")

    def test_wrong_code_is_refused_and_nothing_is_stored(self):
        with self.assertRaises(igtv.ProtocolError):
            connect(self.receiver, self.store, code="654321")
        self.assertEqual(self.store.store.load(), {})
        with self.assertRaises(igtv.ProtocolError):
            connect(self.receiver, self.store, code="12345")

    def test_a_receiver_without_the_key_cannot_complete_the_handshake(self):
        impostor = FakeReceiver(prove=False)
        try:
            with self.assertRaises(igtv.ProtocolError):
                connect(impostor, self.store)
            self.assertEqual(self.store.store.load(), {}, "nothing stored for an impostor")
        finally:
            impostor.close()

    def test_remote_keys_turn_pages_in_reading_order_and_stale_frames_end_the_session(self):
        session = connect(self.receiver, self.store)
        pages = synthetic_sender.Pages(5, "rtl")
        self.receiver.keys_to_send = ["left", "left", "right", "fastforward", "rewind", "rewind",
                                      "rewind", "rewind"]
        log = []
        thread = threading.Thread(target=lambda: self.run_until(session, pages, log, 9))
        thread.start()
        thread.join(15)
        shown = [event[1] for event in self.receiver.events if event[0] == "PAGE"]
        # Manga order: LEFT forward, RIGHT back; REWIND/FAST FORWARD by reading order; bounded.
        self.assertEqual(shown, [0, 1, 2, 1, 2, 1, 0])
        self.assertTrue(any(line.startswith("shown:") for line in log))
        # A replayed key frame of an earlier session, then a frame out of sequence: both end it.
        key, old_session = self.receiver.sessions[0]
        replay = igtv.encode(igtv.KEY, {"seq": 9, "key": "left", "shown": 0}, key=key, session="00" * 16)
        self.receiver.keys_to_send = [replay]
        with self.assertRaises(igtv.ProtocolError):
            synthetic_sender.run(session, pages, out=lambda line: None, stop=lambda: False)
        session.sock.close()

    def run_until(self, session, pages, log, frames):
        def stop():
            return len([e for e in self.receiver.events if e[0] == "PAGE"]) >= 7 and not self.receiver.keys_to_send
        try:
            synthetic_sender.run(session, pages, out=log.append, stop=stop)
        except (OSError, igtv.ProtocolError) as error:
            log.append(str(error))


if __name__ == "__main__":
    unittest.main()
