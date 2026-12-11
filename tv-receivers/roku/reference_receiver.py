"""Reference Ignite TV receiver on loopback (IGTV/1 with `nav1`), for interoperability tests.

Follows the receiver rules of PROTOCOL.md and ReceiverTask.brs for one connection: HELLO
(offering `nav1` with --nav1), pairing with a fixed code, WELCOME, SHOWN for every PAGE, then the
scripted remote keys after the first page is shown. A `nav1` key (up, down, ok, back) is forwarded
only when both sides named `nav1`, exactly as the Roku app does; otherwise it is withheld (the
Roku handles it on the TV).

    python3 -I reference_receiver.py --code 123456 [--nav1] [--keys left,ok,back]

Prints `listening <port>`, then one line per event (`pairing <name> caps=<caps>`,
`page <n> <w>x<h> png`, `key <name>`, `withheld <name>`, `clear`, `bye`) and `closed`. Loopback
only; not a receiver for real use (no image decoding, no screen).
"""

import argparse
import socket
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import igtv  # noqa: E402


def say(line):
    print(line, flush=True)


def serve(sock, code, nav1_offered, keys):
    receiver = igtv.random_id()
    nonce = igtv.random_id()
    hello = {
        "proto": igtv.PROTO, "receiver": receiver, "name": "Ignite TV - Reference", "nonce": nonce,
        "max_width": igtv.MAX_WIDTH, "max_height": igtv.MAX_HEIGHT, "max_body": igtv.MAX_BODY,
        "formats": ["png", "jpeg"],
    }
    if nav1_offered:
        hello["caps"] = [igtv.CAP_NAV1]
    sock.sendall(igtv.encode(igtv.HELLO, hello))
    kind, header, _ = igtv.read_frame(sock)
    if kind == igtv.AUTH:
        # This reference keeps no pairings across runs: every sender pairs.
        sock.sendall(igtv.encode(igtv.ERROR, {"code": "unpaired", "message": "Pair this sender first."}))
        kind, header, _ = igtv.read_frame(sock)
    if kind != igtv.PAIR:
        raise igtv.ProtocolError("expected PAIR")
    sender = igtv.hex_field(header, "sender")
    sender_nonce = igtv.hex_field(header, "nonce")
    caps = igtv.caps_field(header)
    say(f"pairing {igtv.text_field(header, 'name')} caps={','.join(caps)}")
    ctx = igtv.context(receiver, sender, nonce, sender_nonce)
    bctx = igtv.bound(ctx, igtv.receiver_offer(hello), igtv.sender_offer(caps))
    kind, proof, _ = igtv.read_frame(sock)
    if kind != igtv.PAIR_PROOF or proof.get("mac") != igtv.pair_proof(code, bctx):
        sock.sendall(igtv.encode(igtv.ERROR, {"code": "bad_proof", "message": "The pairing code did not match."}))
        raise igtv.ProtocolError("bad proof")
    key = igtv.pair_key(code, ctx)
    session = igtv.random_id()
    sock.sendall(igtv.encode(igtv.WELCOME, {
        "session": session, "paired": True, "mac": igtv.welcome_mac(key, bctx, session)}))
    nav1 = nav1_offered and igtv.CAP_NAV1 in caps
    allowed = igtv.keys_for(nav1)
    seq = igtv.Sequence()
    pending = list(keys)
    while True:
        kind, header, body = igtv.read_frame(sock, key=key, session=session)
        seq.accept(header)
        if kind == igtv.PAGE:
            page_seq = header["seq"]
            fmt = "png" if body.startswith(b"\x89PNG\r\n\x1a\n") else "unknown"
            say(f"page {header.get('page')} {header.get('width')}x{header.get('height')} {fmt}")
            sock.sendall(igtv.encode(igtv.SHOWN, {"seq": seq.next(), "page_seq": page_seq},
                                     key=key, session=session))
            for name in pending:
                if name in allowed:
                    sock.sendall(igtv.encode(igtv.KEY, {"seq": seq.next(), "key": name, "shown": page_seq},
                                             key=key, session=session))
                    say(f"key {name}")
                else:
                    say(f"withheld {name}")
            pending = []
        elif kind == igtv.CLEAR:
            say("clear")
        elif kind == igtv.BYE:
            say("bye")
            return
        elif kind != igtv.PING:
            raise igtv.ProtocolError("unexpected " + igtv.NAMES.get(kind, str(kind)))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--code", default="123456")
    parser.add_argument("--nav1", action="store_true")
    parser.add_argument("--keys", default="")
    args = parser.parse_args(argv)
    if not igtv.valid_code(args.code):
        parser.error("--code must be 6 digits")
    keys = [k for k in args.keys.split(",") if k]
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    listener.settimeout(30)
    say(f"listening {listener.getsockname()[1]}")
    try:
        sock, _ = listener.accept()
        with sock:
            sock.settimeout(30)
            serve(sock, args.code, args.nav1, keys)
    except (OSError, igtv.ProtocolError, ConnectionError) as error:
        say(f"ended {error}")
    finally:
        listener.close()
        say("closed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
