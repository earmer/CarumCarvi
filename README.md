# CarumCarvi

A minimal, flat desktop VNC viewer with first-class support for macOS Screen Sharing.

Open the app, enter a host, press Return. Once connected, the remote desktop fills the window.

- **Website:** https://carumcarvi.101application.com
- **Repository:** https://github.com/earmer/CarumCarvi
- **License:** AGPL-3.0-or-later

## Architecture

Three small crates with a hard seam between protocol logic and desktop UI:

| Crate | Responsibility |
|---|---|
| `crates/carumcarvi-hevc` | Portable statically linked `libde265` (1.1.3) decoder for 8-bit HEVC 4:2:0 and 4:4:4 |
| `crates/carumcarvi-session` | Headless session library: endpoint parsing, RFB 3.3/3.7/3.8, Apple ARD login (type 30), VNC password (type 2), ZRLE/Tight/Hextile/CopyRect/RRE/CoRRE/Raw decoding, text-only clipboard with loop suppression, input mapping, HPS probe boundary, and last-endpoint persistence |
| `crates/carumcarvi` | Thin GPUI (`0.3`) + GPUI Component (`1.1`) desktop viewer |

## Build

Requires Rust 1.92+ (edition 2024) and a C/C++ compiler for `libde265`.

```sh
cargo test --workspace --exclude carumcarvi
cargo build --release -p carumcarvi
```

To build without the optional HEVC decoder / HPS probe feature:

```sh
cargo test -p carumcarvi-session --no-default-features
```

To package a macOS arm64 release archive:

```sh
./scripts/package-macos.sh
```

## Regenerating icons

Icons are derived from `assets/carumcarvi.svg` (requires `rsvg-convert` and `python3`; `iconutil` on macOS):

```sh
./scripts/generate-icons.sh
```

## Release status (v0.1.0)

| Target | Build | Signing | Live testing | Executable | App bundle | Compressed download |
|---|---|---|---|---|---|---|
| macOS arm64 | Built and verified locally | Unsigned | Unit tests pass; `libde265` init verified | 16,614,096 B | 16,300 KiB | 7,255,608 B |
| Linux x64 | CI workflow provided | Unsigned | Untested | — | — | — |
| Windows x64 | CI workflow provided | Unsigned | Untested | — | — | — |

### Scope and known limits in v0.1.0

- **Standard VNC** is complete at the protocol layer (RFB 3.3/3.7/3.8, type 1/2/30 auth, ZRLE preferred with Hextile/CopyRect/Tight/JPEG/Zlib/RRE/CoRRE/Raw, cursor & resize handling, opt-in text clipboard with loop suppression).
- **High Performance (Apple RFB 3.889 / type 33)** performs greeting negotiation, verifies type 33 and UDP socket availability, and links/initializes the portable `libde265` decoder. Full SRTP/AVConference media streaming is not yet enabled in v0.1.0; selecting High Performance reports **High Performance unavailable** and offers **Use Standard**.
- Live testing against a physical macOS Screen Sharing peer and non-Apple VNC peer has not been performed on this build machine.

## Notices

See [LICENSE](LICENSE), [NOTICE](NOTICE), and `licenses/` for full license texts and third-party notices (MacCanvas, iShareScreen, libde265, GPUI Component).
