"""Optional sideload of the Ignite TV package onto a Roku in developer mode (adapted from the
FITBAUS receiver installer; no runtime dependency on FITBAUS).

A Roku holds one sideloaded developer app. Refuse installation over an unrelated or unknown app;
require explicit confirmation when updating Ignite TV. Replacing an unrelated app needs the owner's
explicit authorization twice: its exact reported name passed as ``replace_app`` (``--replace-app``)
and the same name typed at the prompt. Without both, it is preserved. The developer password is read at a hidden
prompt and never stored, logged or passed on a command line; only the TV's address is remembered.
"""

import getpass
import ipaddress
import json
import re
import secrets
import tempfile
import warnings
from html.parser import HTMLParser
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import (
    HTTPDigestAuthHandler, HTTPPasswordMgrWithDefaultRealm, HTTPRedirectHandler,
    ProxyHandler, Request, build_opener,
)
from xml.etree import ElementTree

MAX_RESPONSE = 256 * 1024
MAX_ZIP = 16 * 1024 * 1024
PRIVATE = tuple(ipaddress.IPv4Network(n) for n in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"))


class InstallError(RuntimeError):
    pass


def lan_address(value):
    try:
        address = ipaddress.IPv4Address(str(value).strip())
    except ipaddress.AddressValueError:
        raise InstallError("Enter the Roku's private IPv4 LAN address.") from None
    if not any(address in network for network in PRIVATE):
        raise InstallError("Enter the Roku's private IPv4 LAN address.")
    return str(address)


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class InstallerText(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.parts = []
        self.ignored = None

    def handle_starttag(self, tag, attrs):
        if tag in ("script", "style"):
            self.ignored = tag

    def handle_endtag(self, tag):
        if tag == self.ignored:
            self.ignored = None

    def handle_data(self, data):
        if self.ignored is None:
            self.parts.append(data)


def confirm_success(body):
    parser = InstallerText()
    parser.feed(body.decode("utf-8", errors="replace"))
    text = " ".join(" ".join(parser.parts).split())
    failed = re.search(
        r"\b(?:install(?:ation)? (?:failed|failure|error)|compilation (?:failed|error)|compile error)\b",
        text, re.I)
    if not re.search(r"\bInstall Success\.?\b", text, re.I) or failed:
        raise InstallError("The Roku did not confirm Install Success. Check its installer page; "
                           "the ZIP is kept.")


def installed_developer_app(address, *, opener_factory=build_opener, timeout=4):
    """The name of the sideloaded developer app the Roku reports (ECP), '' for none, None if unknown."""
    opener = opener_factory(ProxyHandler({}), NoRedirect())
    try:
        with opener.open("http://" + lan_address(address) + ":8060/query/apps", timeout=timeout) as response:
            body = response.read(MAX_RESPONSE + 1)
        if len(body) > MAX_RESPONSE:
            return None
        root = ElementTree.fromstring(body)
    except (OSError, URLError, HTTPError, ElementTree.ParseError, InstallError):
        return None
    for app in root.iter("app"):
        if app.get("id") == "dev":
            return (app.text or "developer app").strip()[:80]
    return ""


def install(address, password, archive, *, opener_factory=build_opener):
    address = lan_address(address)
    if not password:
        raise InstallError("The developer password is required.")
    url = "http://" + address + "/plugin_install"
    with Path(archive).open("rb") as handle:
        payload = handle.read(MAX_ZIP + 1)
    if not payload or len(payload) > MAX_ZIP:
        raise InstallError("The package is empty or too large.")
    boundary = "ignite-tv-" + secrets.token_hex(24)
    prefix = (
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"mysubmit\"\r\n\r\nInstall\r\n"
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"passwd\"\r\n\r\n\r\n"
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"archive\"; filename=\"ignite-tv.zip\"\r\n"
        "Content-Type: application/zip\r\n\r\n"
    ).encode("ascii")
    body = prefix + payload + f"\r\n--{boundary}--\r\n".encode("ascii")
    manager = HTTPPasswordMgrWithDefaultRealm()
    manager.add_password(None, url, "rokudev", password)
    opener = opener_factory(ProxyHandler({}), NoRedirect(), HTTPDigestAuthHandler(manager))
    request = Request(url, data=body, headers={
        "Content-Type": "multipart/form-data; boundary=" + boundary, "Accept": "text/html",
    }, method="POST")
    try:
        with opener.open(request, timeout=60) as response:
            if response.status != 200:
                raise InstallError("Unexpected Roku installer HTTP status.")
            result = response.read(MAX_RESPONSE + 1)
    except HTTPError as error:
        if error.code == 401:
            raise InstallError("The Roku rejected the developer credentials.") from None
        raise InstallError(f"Roku installer HTTP {error.code}; check developer mode and the address.") from None
    except (URLError, OSError, ValueError):
        raise InstallError("The Roku installer connection failed or timed out; the outcome is unknown.") from None
    if len(result) > MAX_RESPONSE:
        raise InstallError("The Roku installer response exceeded the size limit.")
    confirm_success(result)


def remembered_address(path):
    try:
        with Path(path).open("rb") as handle:
            raw = handle.read(513)
        if len(raw) > 512:
            return ""
        return lan_address(json.loads(raw)["roku_ip"])
    except (OSError, ValueError, KeyError, TypeError, InstallError):
        return ""


def remember_address(path, address):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False, encoding="utf-8") as handle:
        handle.write(json.dumps({"roku_ip": address}) + "\n")
        temporary = Path(handle.name)
    try:
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)


def upload_prompt(archive, *, prompt=input, secret=getpass.getpass, installer=install,
                  query=installed_developer_app, roku_ip=None, replace_app=None):
    """Asks before anything is sent; returns True only after a confirmed installation."""
    if replace_app is not None:
        replace_app = replace_app.strip()
        if not replace_app or replace_app == "Ignite TV":
            raise InstallError("--replace-app needs the exact name of another installed app.")
        print(f"A Roku keeps ONE sideloaded developer app. Only {replace_app!r} may be replaced.")
    else:
        print("A Roku keeps ONE sideloaded developer app. Other apps will not be replaced.")
    if prompt("Install on a Roku now? [y/N]: ").strip().lower() not in ("y", "yes"):
        return False
    settings = Path(archive).parent / "roku-install.json"
    previous = remembered_address(settings)
    if roku_ip is not None:
        address = lan_address(roku_ip)
    elif previous:
        address = previous
        print(f"Using saved Roku IP: {address} (use --roku-ip to change it).")
    else:
        address = lan_address(prompt("Roku IP: "))
    current = query(address)
    if current is None:
        print("Cannot verify the installed developer app. Not installed. The ZIP is kept.")
        return False
    if current not in ("", "Ignite TV"):
        if current != replace_app:
            print(f"Preserving the installed developer app: {current}. Not installed. The ZIP is kept.")
            return False
        print(f"This REMOVES {current} from the Roku and installs Ignite TV in its place.")
        if prompt(f'Type "{current}" to replace it: ').strip() != current:
            print("Not installed. The ZIP is kept.")
            return False
    if current == "Ignite TV" and prompt('Type "replace" to update Ignite TV: ').strip() != "replace":
        print("Not installed. The ZIP is kept.")
        return False
    print("Use only your trusted private LAN: the developer installer uses HTTP Digest, not TLS.")
    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        password = secret("Roku developer password (user rokudev): ")
    if query(address) != current:
        print("The installed developer app changed or could not be verified. Not installed. The ZIP is kept.")
        return False
    print("Uploading Ignite TV to " + address + "...")
    installer(address, password, archive)
    try:
        remember_address(settings, address)
    except OSError:
        print("Installed, but the Roku address could not be remembered.")
    print("INSTALL SUCCESS")
    return True
