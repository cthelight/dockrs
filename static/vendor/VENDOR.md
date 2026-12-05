# Vendored third-party assets

This directory holds third-party browser assets copied verbatim into the
repository (served by `dockrs` from `static/`, compiled into the binary via
rust-embed). They are **not** npm dependencies — nothing here is resolved or
fetched at build time. Every file below is an **unmodified dist file** from
the official npm tarball; the only edits ever made are the `LICENSE` copies
kept next to each asset.

## `xterm/` — xterm.js (terminal emulator)

- Package: `@xterm/xterm` (npm)
- Version: **6.0.0**
- Upstream: https://github.com/xtermjs/xterm.js (xterm.js monorepo; the
  package is built from this repo)
- Upstream commit this version was built from:
  `f447274f430fd22513f6adbf9862d19524471c04` (git tag `6.0.0`)
- Tarball: https://registry.npmjs.org/@xterm/xterm/-/xterm-6.0.0.tgz
- npm shasum (sha1): `93637b0f2ee3a70718b5746a27c9c506af16745b`
- Downloaded tarball sha256:
  `908e66e04af6c8dc6b00dd3b54de088e2e81e5ed866284fd6c2fb3c2d1c7a3f6`
- Files taken from the tarball (paths inside the tarball in parentheses):
  - `xterm.js` (`package/lib/xterm.js`) — UMD bundle exposing the global
    `Terminal`; minified dist build
  - `xterm.css` (`package/css/xterm.css`)
  - `LICENSE` (`package/LICENSE`) — MIT, "Copyright (c) 2017-2019, The
    xterm.js authors" (plus SourceLair Inc. and Christopher Jeffrey, per the
    file)

## `addon-fit/` — @xterm/addon-fit (fit-to-container add-on)

- Package: `@xterm/addon-fit` (npm)
- Version: **0.11.0**
- Upstream: same monorepo as xterm.js above
  (https://github.com/xtermjs/xterm.js, package dir `addons/addon-fit`)
- Upstream commit this version was built from:
  `f447274f430fd22513f6adbf9862d19524471c04` (same release as xterm 6.0.0)
- Tarball: https://registry.npmjs.org/@xterm/addon-fit/-/addon-fit-0.11.0.tgz
- npm shasum (sha1): `ba4778b69fcc9044a060c2176bbe077657d7b37e`
- Downloaded tarball sha256:
  `26003b4517a132b64e4ff228fd88a5fda3fff5e606c76093f6dcff772e9ecec0`
- Files taken from the tarball (paths inside the tarball in parentheses):
  - `addon-fit.js` (`package/lib/addon-fit.js`) — UMD bundle exposing the
    global `FitAddon`; minified dist build
  - `LICENSE` (`package/LICENSE`) — MIT, "Copyright (c) 2019, The xterm.js
    authors"

## Notes

- Both packages are MIT-licensed; the full license texts are the `LICENSE`
  files kept next to each asset.
- The UMD builds expect to be loaded as classic `<script>` tags; `dockrs`
  lazy-loads them on first terminal use (see `static/app.js`).
- To update: re-download the new npm tarballs, replace the dist files
  byte-for-byte, and refresh every hash/version/commit recorded above.
