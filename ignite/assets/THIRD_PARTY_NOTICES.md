# Third-party notices

Ignite first-party software is licensed under **AGPL-3.0-only** (see root `LICENSE`
and `NOTICE`).

This file lists third-party material that is redistributed with Ignite source or
fetched/built as part of packaging. Each remains under its own license.

---

## Fonts (bundled in source; some embedded in the Kindle binary)

### Source Sans 3 Regular (`default-sans-v1`)

| | |
|---|---|
| Distributed file | `assets/typography/default-sans-v1.ttf` |
| Family / style | Source Sans 3 Regular |
| Protocol face token | `default-sans-v1` (Ignite/Scribe text contract; not a CSS family name) |
| Copyright | Copyright 2010-2024 Adobe (http://www.adobe.com/), with Reserved Font Name 'Source' |
| License | SIL Open Font License 1.1 |
| Full license text | `assets/typography/OFL.txt` |
| Upstream | Adobe Source Sans 3 / Source Sans Pro family |
| Unchanged | Yes (SHA-256 `4644C81B86EC9CAAA76B634889968ED3C4F4F52F054855933ACC7C2B21E53B0F`) |

Reserved Font Name **Source** applies. Do not release modified versions under that name.

Wrap/metrics contract for this face: `assets/typography/README.md`.

### Noto Emoji (monochrome variable)

| | |
|---|---|
| Distributed file | `assets/typography/noto-emoji/NotoEmoji[wght].ttf` |
| Family / style | Noto Emoji (monochrome / black-and-white, variable `wght`) |
| Role | Kindle cmap fallback only when `default-sans-v1` has no glyph (or base+U+FE0F) |
| Copyright | Copyright 2013 Google LLC |
| License | SIL Open Font License 1.1 |
| Full license text | `licenses/noto-emoji/OFL.txt` |
| Additional notices | `licenses/noto-emoji/README.md`, `DESCRIPTION.en_us.html`, `upstream_info.md` |
| Upstream | Google Fonts Noto Emoji / [googlefonts/emoji-bw](https://github.com/googlefonts/emoji-bw) (documented as 3.002 in source provenance) |
| Unchanged | Yes (SHA-256 `DE6C18832938AFC99CAF132B39D6A30A19BAC7F2E812E28DB2535B4608D27551`) |

The Noto Emoji OFL text is also compile-time embedded via `include_str!` from
`licenses/noto-emoji/OFL.txt`. Device packaging installs that notice under
`/mnt/us/scribe-app/assets/licenses/noto-emoji/` at install time; the font binary
itself is embedded in the executable and is not required as a separate runtime file
for painting.

---

## Dropbear SSH client (built at package time; not AGPL)

Ignite’s Kindle recovery transport optionally packages a **client-only**
`dropbearmulti` (dbclient) binary for ARMv7hf. Source is **not vendored** in this
repository. Packaging scripts download a pinned upstream tarball, verify
signatures/digests, and cross-compile.

| | |
|---|---|
| Upstream | [Dropbear SSH](https://matt.ucc.asn.au/dropbear/dropbear.html) |
| Pinned version | 2024.85 (see `tools/dropbear/PINNED.txt`) |
| Build scripts | `tools/dropbear/build-armv7hf-client.sh`, `verify-source.sh` |
| Upstream license | Dropbear’s LICENSE (MIT-style / permissive; see tarball `LICENSE`) |
| Copyright | Matt Johnston and contributors (see upstream) |
| Redistribution | Allowed under Dropbear’s upstream terms; **do not claim Dropbear is AGPL** |
| Compile image | Digest-pinned `rust:1-bullseye` (same pin as Kindle ARMv7hf Rust). Debian bookworm in `PINNED.txt` `signing_key_sources` is GPG-key provenance only. |
| Packaged ELF digest (Kindle) | SHA-256 `d20b510a58b59ff5bf482bb5fcc66768d4c4c51705855b9f5c9e47ffaaf3d1e9` |

The customer Scriptlet may include the verified client under a recovery path.
Ordinary notebook use does not activate recovery networking. Live recovery POST
remains disabled in product code (`LIVE_NON_LOOPBACK_POST_ENABLED = false`).

---

## MuPDF reader engine (official Kindle builds)

The Books reader (EPUB, PDF, CBZ) links MuPDF statically into `scribe-app`. The official Kindle
build (`tools/docker_build_armv7hf.sh`) enables the `reader` feature; developer and host builds
without that feature contain none of the components in this section
(`tools/ci/check_reader_production.sh`).

| | |
|---|---|
| Upstream | [MuPDF](https://mupdf.com/), Artifex Software, Inc. |
| Version | 1.28.6, commit `da5f5eb890d7b3fb76903160b5f7f48ba1301492` (submodule `vendor/mupdf-sys/mupdf`, with its recorded third-party submodules) |
| Copyright | Copyright (c) 2006-2026 Artifex Software, Inc. |
| License | GNU Affero General Public License v3 or later (`vendor/mupdf-sys/mupdf/COPYING`); used by Ignite under AGPL-3.0 |
| Modifications | None to the native sources. The build applies verified patches to a build copy only (font fallback, store reaping, a CVE-2026-112036 backport, gzip handler gating); see `vendor/README.md` and `vendor/mupdf-sys/build.rs` |

**Rust bindings.** `vendor/mupdf` and `vendor/mupdf-sys` are modified forks of the `mupdf` and
`mupdf-sys` 0.8.0 crates (`messense/mupdf-rs` commit `deaacc87c4cea6a2146e90e00e0d5658c911277b`),
licensed AGPL-3.0 (`vendor/mupdf/LICENSE`). Ignite's changes are listed in `vendor/README.md`.

**Components compiled into MuPDF for Ignite** (from the submodule's `thirdparty/` and
`resources/` directories; each keeps its own license file there):

| Component | License | License file |
|---|---|---|
| FreeType | FreeType License (FTL). Portions of this software are copyright © The FreeType Project (www.freetype.org). All rights reserved. | `thirdparty/freetype/LICENSE.TXT` |
| HarfBuzz | "Old MIT" | `thirdparty/harfbuzz/COPYING` |
| Gumbo HTML parser | Apache-2.0 | `thirdparty/gumbo-parser/COPYING` |
| jbig2dec | AGPL-3.0-or-later (Artifex) | `thirdparty/jbig2dec/LICENSE` |
| Little CMS (lcms2mt) | MIT | `thirdparty/lcms2/LICENSE` |
| OpenJPEG | BSD-2-Clause | `thirdparty/openjpeg/LICENSE` |
| zlib | zlib License | `thirdparty/zlib/LICENSE` |
| libjpeg (IJG) | IJG License. This software is based in part on the work of the Independent JPEG Group. | `thirdparty/libjpeg/README` |
| URW base-14 fonts (Nimbus, Dingbats, Standard Symbols) | SIL Open Font License 1.1, copyright (URW)++ Design & Development | `resources/fonts/urw/OFL.txt` |

MuPDF's other optional components (Brotli, MuJS, extract, Tesseract, Leptonica, zxing-cpp, zint,
cmark-gfm, curl, freeglut, CJK/Noto/emoji/SIL fonts) are disabled in the build and not
distributed.

**Corresponding source.** Every release is accompanied by its complete corresponding source,
`ignite-<version>-source.tar.gz` (built and verified by `tools/release/corresponding_source.py`):
the repository and every submodule, including MuPDF and its recursive third-party submodules at
the recorded revisions, the build scripts and the build-time patches. GitHub's automatic source
archives omit submodules and are not the corresponding source; see `docs/release-packaging.md`.

**On the Kindle.** The installer places Ignite's `LICENSE` and `NOTICES.txt` in
`/mnt/us/scribe-app/assets/licenses/ignite/`. `NOTICES.txt` is generated for each release by
`deployment/kindle/release_notices.py`: Ignite's NOTICE, this file, and the full license texts of
every component listed here and of every Rust crate linked into the shipped executables.

---

## Rust / Cargo dependencies

Workspace crates pull crates.io dependencies declared in `Cargo.toml` /
`Cargo.lock`. Typical licenses include MIT, Apache-2.0, BSD, and Unicode license
texts. Regenerating a full SPDX bill of materials:

```bash
cargo install cargo-license   # optional
cargo license -d
```

The Kindle payload's `NOTICES.txt` carries the license files of every crate in the linked
(normal, non-proc-macro) dependency closure of `scribe-app` and `scribe-lifecycle`; packaging fails
if a linked crate ships no license file. CI does not judge license compatibility; review
`Cargo.lock` updates before release.

---

## Python packaging / installer tests

Installer validation uses the host Python standard library plus pytest (dev
dependency for contributors). No Python runtime is shipped to the Kindle.

---

## Amazon Kindle platform

Ignite runs on a prepared (jailbroken / community-tooling) Kindle Scribe and
registers with Amazon’s app manager using the historical handler id
`com.markrai.ignite` (legacy installs may still show `com.markrai.scribe` until
upgraded). Amazon trademarks and Kindle firmware remain Amazon’s.
Ignite does not redistribute Kindle firmware or proprietary Amazon libraries.
