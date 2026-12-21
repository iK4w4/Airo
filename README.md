<p align="center">
  <img src="assets/airo.png" width="120" alt="Airo icon">
</p>

<h1 align="center">Airo</h1>

<p align="center">
  Per-app internet priority for Windows.<br>
  See what is using the network right now, then Boost, Limit, Block or Kill any app.<br>
  One portable exe — no installer, no accounts, no cloud.
</p>

<p align="center">
  <a href="https://github.com/iK4w4/Airo/releases"><img src="https://img.shields.io/github/v/release/iK4w4/Airo" alt="Release"></a>
  <img src="https://img.shields.io/badge/platform-Windows_10_%2F_11-333" alt="Platform">
  <img src="https://img.shields.io/badge/built_with-Rust-007ec6" alt="Built with">
  <img src="https://img.shields.io/badge/download_size-~1.6_MB-brightgreen" alt="Download size">
  <img src="https://img.shields.io/badge/license-MIT-333" alt="License">
</p>

<p align="center">
  <a href="https://www.youtube.com/@iK4w4"><img src="https://img.shields.io/badge/YouTube-@iK4w4-FF0000?logo=youtube&logoColor=white" alt="YouTube"></a>
  <a href="https://t.me/iK4w4"><img src="https://img.shields.io/badge/Telegram-@iK4w4-26A5E4?logo=telegram&logoColor=white" alt="Telegram"></a>
  <a href="https://t.me/AskKawaBot"><img src="https://img.shields.io/badge/Telegram_Bot-@AskKawaBot-26A5E4?logo=telegram&logoColor=white" alt="Telegram Bot"></a>
</p>

## Screenshots

![Apps — live speeds, Boost, Limit and Block](screenshots/apps.png)
*Apps — every app on the network, with live speeds and activity graphs; Discord boosted, Steam limited*

![Usage — 30 days of bytes per app, with a monthly budget](screenshots/usage.png)
*Usage — bytes per day and per app for 30 days, a monthly budget bar, and a one-click CSV export*

![Latency — ping, jitter, loss and the two-minute graph](screenshots/latency.png)
*Latency — ping graded and explained in plain words, with the last two minutes as a graph*

![Game Boost — five reversible tweaks](screenshots/game-boost.png)
*Game Boost — five reversible tweaks, each one saved first and restored exactly*

## Download

Get `Airo.exe` from the [Releases](https://github.com/iK4w4/Airo/releases)
page and run it. Windows will ask for administrator rights (needed for
the firewall, traffic measurement and system tweaks). One portable
file — drop it in any folder. Everything it needs lives next to the exe.

## Features

| | |
|---|---|
| **Live app list** | Every app using the network, with download / upload speeds, session totals and a 24-second activity graph |
| **Boost** | A boosted app's traffic goes first |
| **Limit** | Cap any app, each way — one shared rate, or a rate of its own per app |
| **Block** | Firewall block that also cuts the app's open connections; blocked apps stay listed so you can always unblock them |
| **Focus** | While it is on, background apps share one capped budget — fairly, with room to grow — so the app you are using stays fast |
| **Schedules** | Limit or Boost an app only during set hours and days; a window may run past midnight |
| **Profiles** | Save the current rules under a name and apply them in one click |
| **Connections** | Where each app is talking, by host name, with TCP state |
| **Latency** | Ping with a grade and a plain verdict, jitter, loss, router ping and a two-minute graph |
| **Latency Guard** | Trims background traffic when it raises your ping |
| **Game Boost** | Five reversible Windows tweaks — adapter power saving, interrupt moderation, Game DVR, power plan, app priority |
| **Usage** | Bytes per day and per app for 30 days as a chart, share of total per app, a monthly budget bar counted on the wire, and a one-click CSV export |
| **App details** | Six minutes of history for one app, its numbers, its rules and its schedule |
| **Diagnostics** | A plain-text report of exactly what Airo thinks is true, a drift check between your rules and the engine, and one-click copy or save |
| **Auto-boost a game** | Opt-in and off by default: boosts a known game while it is in front, without ever touching a rule you set |
| **Rows hold still** | The list never reorders under your pointer, so a click can't land on an app that just slid into place |
| **Search & keys** | Type anywhere to search; Tab moves through controls, Enter activates; Ctrl+1…6 switch views; Ctrl+wheel zooms |
| **Rules are kept** | If the rate driver can't load, your saved Boost and Limit rules stay saved and the rows say so; a Block Windows refuses is kept and retried until it lands |
| **Tray** | Lives in the tray; the ⋯ menu covers tray mode, zoom reset, removing all rules and quit |

## Where your data lives

Everything sits next to the exe — the app is fully portable:

```
Airo.exe
airo.cfg            settings, your Boost / Limit / Block rules, profiles and schedules
airo.cfg.bak        a copy of a config that could not be read, kept before it was replaced
airo-usage.txt      bytes per day and per app, last 30 days
airo-tweaks.bak     the original value of every Game Boost tweak, for exact restore
airo.log            a plain log (the previous one is kept as airo.log.1)
engine/             the packet driver, extracted from the exe the first time rate controls run
```

`airo-usage.csv` and `airo-diagnostics.txt` are written only when you
press Export or Save. Nothing is ever sent anywhere.

## Build from source

Pure Rust, native Windows APIs only (ETW, WFP, IpHelper, ICMP,
registry, power, setupapi) — no PowerShell and no command-line tools
at runtime. You need Rust (stable, MSVC):

```bash
cargo build --release --target x86_64-pc-windows-msvc
```

Cross-compiling from Linux works with `cargo-xwin`, using the same
command. The embedded icon and administrator manifest are compiled
by `build.rs`.

```bash
cargo clippy --target x86_64-pc-windows-msvc --all-targets -- -D warnings
cargo test   # pure-logic unit tests, runs on any host
cargo run --release --bin bench   # per-op cost of the pure hot paths
```

## Security

Airo is a local tool: it measures and shapes traffic on your own PC
and stores everything as plain files you own. See
[SECURITY.md](SECURITY.md) for how to report a vulnerability.

**Airo runs as administrator.** The firewall, traffic measurement
and system tweaks need it. Only run a copy you trust — check the
SHA-256 printed on the release page against your download.

**Rate controls load a packet driver.** It is embedded in the exe
and extracted to the `engine` folder on first use; it is signed and
ships under its own license (see `licenses/`). If it can't load
(antivirus, memory integrity), Airo runs fully without it and hides
only the rate controls — Block, Kill and monitoring still work.

## Credits

Created by **iK4w4** —
[GitHub](https://github.com/iK4w4) ·
[YouTube](https://www.youtube.com/@iK4w4) ·
Telegram [@AskKawaBot](https://t.me/AskKawaBot)

## License

MIT — see [LICENSE](LICENSE). The bundled packet driver is under its
own license; see `licenses/PACKET-DRIVER-LICENSE.txt`.
