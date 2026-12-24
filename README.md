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
  <img src="https://img.shields.io/badge/platform-Windows_10_%2F_11_64--bit-333" alt="Platform">
  <img src="https://img.shields.io/badge/built_with-Rust-007ec6" alt="Built with">
  <img src="https://img.shields.io/badge/download_size-~1.9_MB-brightgreen" alt="Download size">
  <img src="https://img.shields.io/badge/license-MIT-333" alt="License">
</p>

<p align="center">
  <a href="https://www.youtube.com/@iK4w4"><img src="https://img.shields.io/badge/YouTube-@iK4w4-FF0000?logo=youtube&logoColor=white" alt="YouTube"></a>
  <a href="https://t.me/iK4w4"><img src="https://img.shields.io/badge/Telegram-@iK4w4-26A5E4?logo=telegram&logoColor=white" alt="Telegram"></a>
  <a href="https://t.me/AskKawaBot"><img src="https://img.shields.io/badge/Telegram_Bot-@AskKawaBot-26A5E4?logo=telegram&logoColor=white" alt="Telegram Bot"></a>
</p>

## Screenshots

![Apps — live speeds, Boost, Limit and Block](screenshots/apps.png)
*Apps — apps on the network, with live speeds and activity graphs, one boosted and one limited*

![Usage — 30 days of bytes per app, with a monthly budget](screenshots/usage.png)
*Usage — bytes per day and per app for 30 days, a monthly budget bar, and a one-click CSV export*

![Latency — ping, jitter, loss and the two-minute graph](screenshots/latency.png)
*Latency — ping graded and explained in plain words, with the last two minutes as a graph*

![Game Boost — five reversible tweaks](screenshots/game-boost.png)
*Game Boost — five reversible tweaks, each one saved first and restored exactly*

## Download

Get `Airo.exe` from the [Releases](https://github.com/iK4w4/Airo/releases)
page and run it on 64-bit Windows 10/11. Windows will ask for administrator rights (needed for
the firewall, traffic measurement and system tweaks). One portable
file — drop it in any folder you can write to. Its files live next to the exe (see [Where your data lives](#where-your-data-lives)).

## Features

Defaults: tray mode and Latency Guard on; Focus and auto-boost off.

| | |
|---|---|
| **Live app list** | Apps using the network, with download / upload speeds, session totals and a 24-second activity graph. Local (loopback) traffic is not shaped. An app with a rule stays listed after it closes, so the rule can still be changed or removed |
| **Boost** | A boosted app's traffic goes first |
| **Limit** | Cap any app, each way — one shared rate, or a rate of its own per app. Rates run from 10 to 100,000 KB/s; the shared rate starts at 100 KB/s |
| **Block** | Firewall block. Open IPv4 TCP connections are cut at once; UDP and IPv6 are blocked from then on, so a connection already open may take a little while to die. Blocked apps stay listed so you can always unblock them |
| **End process** | Right-click an app to end every process of it, children included (Explorer's children are left alone — they are the apps you opened) — after a confirm that says what will be lost. For the processes Windows itself cannot run without, End process is shown greyed out and cannot be used |
| **Focus** | Off by default. While it is on, background apps share one capped budget — fairly, with room to grow. What stays fast: if any app is Boosted, the Boosted apps are protected and the app in front is not; only when nothing is Boosted is the app in front protected |
| **Schedules** | Limit or Boost an app only during set hours and days; a window may run past midnight. One schedule per app. While a schedule is active it overrides the app's manual rule; a Block still wins over both |
| **Profiles** | Save the current rules under a name and apply them from the Profile button's menu (the button, then the profile — two clicks). The first one is saved from the ⋯ menu (**Save current rules as profile…**); after that a **Profile** button appears in the toolbar, named for the profile in force. Click it to apply another profile, save the current rules as one (saving under an existing name replaces it, whatever its letter case), or delete one — deleting asks you to type CONFIRM and never touches the rules in force; deleting the profile in force takes its name off the button. A profile captures Boost / Limit / Block, per-app and shared Limit rates, Focus, Latency Guard, auto-boost and schedules; changing any of those afterwards takes the profile's name off the button, since what is in force is no longer what it saved |
| **Connections** | Where each app is talking: TCP and UDP, host name when known (otherwise just the address), port, TCP state and AGE — how long Airo has seen the connection. Click an app name to show only that app. Listening sockets are not shown, and the list is capped at 1,000 rows |
| **Latency** | Ping with a grade and a plain verdict, jitter, loss, router ping and a two-minute graph |
| **Latency Guard** | On by default, but it only trims while Focus is on: it lowers the background budget when that traffic raises your ping, and gives it back when the line is clean |
| **Game Boost** | Five reversible Windows tweaks — adapter power saving, interrupt moderation, Game DVR, power plan, app priority. Tweaks are restored when Airo quits. The two adapter tweaks restart the network adapter when applied or restored, so the connection drops for a few seconds. App priority raises only Boosted apps |
| **Usage** | Bytes per day and per app for 30 days as a chart — hover any day's bar to see its date and download / upload split — share of total per app, and a monthly budget bar counted on the wire that reads used of budget, the percent spent, and how much is left (or how far over, past the budget); plus a one-click CSV export. Usage is counted only while Airo is running. Each day keeps its 40 busiest apps; the rest are folded into one Other row. The per-day chart appears once there is more than one day of history |
| **App details** | Six minutes of history for one app, its numbers, its rules and its schedule |
| **Diagnostics** | A plain-text report of exactly what Airo thinks is true, a drift check between your rules and the engine, and one-click copy or save |
| **Auto-boost a game** | Opt-in and off by default: boosts a known game while it is in front, without ever touching a rule you set — a manual rule, a schedule or a Block always wins. The list of known games is built in; there is no way to add your own |
| **Sort by column** | Click the APP, DOWN, UP, SESSION or ACTIVITY heading to sort by it — the arrow shows the direction, a second click reverses it. ACTIVITY (download and upload together, busiest first) is the default, and the choice is remembered when Airo closes |
| **Rows hold still** | The list never reorders under your pointer, so a click can't land on an app that just slid into place |
| **Search & keys** | Type on Apps, Connections or Usage to search. On Apps a state word works too — `blocked`, `boosted`, `limited`, `closed`, or `schedule` for a rule a schedule is holding — so one word lists every app a rule holds. On Connections the app, host name, address, protocol and state all match (`time wait`, `tcp established`, `udp`); on Usage, names and paths. Every shortcut is listed under [Keyboard](#keyboard) below |
| **Rules are kept** | If the rate driver can't load, your saved Boost and Limit rules stay saved and the rows say so; a Block Windows refuses is kept and retried until it lands |
| **Tray** | On by default ("Keep running in the tray when closed" in the ⋯ menu): closing or minimizing only hides Airo to the tray and your rules keep working — it has not quit. Click the tray icon to show or hide the window; right-click it for Open Airo, Remove all rules and Quit, plus a checked "Minimize to tray" item that turns tray mode itself on or off — it is a setting, not a minimize action. Turn tray mode off and close/minimize behave normally again. Launching Airo a second time just brings the running window back. The ⋯ menu also covers auto-boost, the monthly budget, zoom reset, opening Airo's folder, saving a profile, removing all rules and quit |
| **Remove all rules** | Clears every Boost / Limit / Block rule, per-app rates and schedules, and turns Focus and auto-boost off. Saved profiles, the shared Limit rate, the monthly budget, Latency Guard, tray mode, zoom and sort order stay as they are |

## Keyboard

| Keys | What they do |
|---|---|
| Type a letter | Start searching, on Apps, Connections or Usage |
| Ctrl+F | Jump to the search box (opens Apps from a view without one) |
| Ctrl+V | Paste into the search, the rate box or a name prompt (on a view with search, starts searching for the pasted text) |
| Ctrl+Backspace | Delete the previous word in the search, the rate box or a name prompt |
| Esc | Close a dialog or the app detail panel, clear the search, or — on Connections — clear the show-only-this-app filter |
| Enter / Tab in the rate box | Commit the typed Limit rate; Enter or Tab also leaves the search box |
| Tab / Shift+Tab | Move through the controls on screen (the schedule editor's too); Enter or Space presses the focused one, and its tip shows, like hovering it |
| Enter / Space | Activate the focused control |
| Shift+F10 or Menu key | Open the focused control's menu |
| Ctrl+1…6 | Switch view: Apps, Connections, Latency, Game Boost, Usage, Diagnostics |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous view |
| ↑ / ↓, Page Up / Page Down, Home / End | Scroll the list |
| Ctrl+wheel, Ctrl + +, Ctrl + − | Zoom in or out, from 80% to 200% |
| Ctrl+0 | Reset zoom to 100% |

## Right-click

Some commands live only in a right-click menu (Shift+F10 or the Menu
key opens the same menu for the focused control):

- **An app row** — Details, Boost, Limit, Block, Schedule, its own
  Limit rate, Show connections (jumps to Connections filtered to that
  app), Open file location, Copy path, and End process.
- **A connection row** — Copy address, Copy host name, Show only this app.

## Where your data lives

Airo's files sit next to the exe, so the folder is portable:

```
Airo.exe
airo.cfg            settings, your Boost / Limit / Block rules, profiles and schedules
airo.cfg.bak        a copy of a config that could not be read, kept before it was replaced
airo-usage.txt      bytes per day and per app, last 30 days
airo-usage.txt.bak  a copy of a usage history that could not be read, kept before it was replaced
airo-tweaks.bak     the original value of every Game Boost tweak, for exact restore
airo.log            a plain log; past 1 MB it moves to airo.log.1 (one older log is kept)
airo-crash.log      written only if Airo crashes; past 1 MB it moves to airo-crash.log.1
engine/             two packet-driver files (a DLL and a SYS), extracted from the exe the first time rate controls run
```

`airo-usage.csv` and `airo-diagnostics.txt` are written only when you
press Export or Save. A leftover `*.tmp` file is an interrupted save —
the real file beside it is the last complete one, and the `.tmp` is
safe to delete while Airo is closed. A leftover `airo.probe` file can also appear; it is a write test and safe to delete while Airo is closed.

No user data is sent anywhere. The one exception is the Latency
view's ping: small ICMP probes (the word `airo` as payload) go to
your router and to public ping reflectors, so Airo can measure
ping, jitter and loss. Nothing about you or your apps is in them.

To move Airo, move the whole folder, not just `Airo.exe` — your rules
live in `airo.cfg` beside it, so a lone exe starts fresh. Keep Airo in
a folder you can write to: in a read-only folder settings cannot be
saved (Airo says so in the window), and only the packet driver and the
Game Boost restore points fall back to `%LOCALAPPDATA%\Airo\`.

## Build from source

Pure Rust over native Windows APIs (ETW, WFP, IpHelper, ICMP,
registry, power, setupapi, GDI/GDI+, DWM, Shell, COM), plus the
embedded packet driver (a DLL and a SYS, extracted at runtime) —
no PowerShell and no command-line tools at runtime. You need Rust (stable, MSVC):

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
