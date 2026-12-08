# Airo

Per-app internet priority for Windows 10 and 11. See what is using the
network right now, then **Boost**, **Limit**, **Block** or **Kill** any app.
One portable exe, lives in the tray, keeps its settings beside itself.

[![Release](https://img.shields.io/github/v/release/iK4w4/Airo)](https://github.com/iK4w4/Airo/releases) ![Platform](https://img.shields.io/badge/platform-Windows_10_%2F_11-333) ![Built with](https://img.shields.io/badge/built_with-Rust-007ec6) ![Download](https://img.shields.io/badge/download-0.35_MB-333) ![License](https://img.shields.io/badge/license-MIT-333)

[![YouTube](https://img.shields.io/badge/YouTube-@iK4w4-FF0000?logo=youtube&logoColor=white)](https://www.youtube.com/@iK4w4)
[![Telegram](https://img.shields.io/badge/Telegram-@iK4w4-26A5E4?logo=telegram&logoColor=white)](https://t.me/iK4w4)
[![Telegram Bot](https://img.shields.io/badge/Telegram_Bot-@AskKawaBot-26A5E4?logo=telegram&logoColor=white)](https://t.me/AskKawaBot)

![Airo](assets/airo.png)

## Features
- **Apps** — live per-app download / upload speeds, session totals and a
  24-second activity graph. Boost (traffic goes first), Limit (cap it,
  each way), Block (firewall); more in the ⋯ menu: show connections,
  open file location, copy path, end process (always confirmed).
- **Focus** — while it is on, background apps share one capped budget
  so the app you are using (or the boosted one) stays fast.
- **Connections** — where each app is talking, by host name.
- **Latency** — ping now with a grade and plain verdict, jitter, loss,
  router ping, a two-minute graph, and the Latency Guard, which trims
  background traffic when it raises your ping.
- **Game Boost** — five reversible system tweaks, each snapshotted and
  restored exactly.

## Use
- Type anywhere on Apps or Connections to search; Esc clears.
- Ctrl+1…4 switch views (Tab / Shift+Tab cycle); Ctrl+F focuses search.
- Ctrl+wheel or Ctrl+plus / minus zooms (Ctrl+0 resets).
- Right-click a row for its menu. The list holds still under the
  pointer so a click never lands on a row that just moved.

## Run
Download `Airo.exe` and run it. Windows will ask for administrator rights
(needed for the firewall, traffic measurement and system tweaks). Nothing
is installed; settings live next to the exe in `airo.cfg`, and tweak
backups in `airo-tweaks.bak`.

The packet driver used by rate controls is embedded in the exe and extracted
to an `engine` folder on first use. If it cannot load (antivirus, memory
integrity, non-admin), Airo runs fully without it and hides only the rate
controls.

## Build
Pure Rust, no command-line tools and no PowerShell at runtime — native
Windows APIs only (ETW, WFP, IpHelper, ICMP, registry, power, setupapi, and a
dynamically loaded packet driver for shaping).

```
cargo build --release --target x86_64-pc-windows-msvc
```

Requires the MSVC toolchain (or cross-compilation via `cargo-xwin`). The
embedded icon and administrator manifest are compiled by `build.rs`.

### Verify
```
cargo check  --target x86_64-pc-windows-msvc
cargo clippy --target x86_64-pc-windows-msvc --all-targets -- -D warnings
cargo test   --target x86_64-pc-windows-msvc --no-run
cargo test   # pure-logic unit tests, runs on any host
```

On a host without a Windows resource compiler, set `AIRO_SKIP_RC=1` to
check or build without the embedded icon, manifest and version info (the
app then sets DPI awareness itself and asks for elevation on launch).

## Layout
- `src/core/` — pure, host-testable logic: rates, shaping, guard,
  settings, formatting, layout, packet parsing, glyph paths.
- `src/sys/` — one Windows module per job: ETW, processes, WFP, tables, DNS,
  ICMP, registry, NIC, tweaks, packet driver + engine, persistence, tray,
  single instance.
- `src/ui/` — Win32 window, theme, GDI painting, views, chrome.
- `src/app.rs`, `src/sample.rs`, `src/main.rs` — wiring and worker threads.
- `vendor/`, `licenses/` — the third-party packet driver and its license.

## License
MIT (see `LICENSE`). The bundled packet driver is under its own license;
see `licenses/PACKET-DRIVER-LICENSE.txt`.

© 2026 iK4w4