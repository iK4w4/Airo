<p align="center">
  <img src="assets/airo.png" width="120" alt="Airo icon">
</p>

<h1 align="center">Airo</h1>

<p align="center">
  Per-app internet priority for Windows.<br>
  See what is using the network right now, then Boost, Limit, Block or Kill any app.<br>
  One portable exe — no installer, no accounts. Your data stays in its folder;
  the only requests Airo makes are its ping test and, unless you turn it off,
  a GitHub update check.
</p>

<p align="center">
  <a href="https://github.com/iK4w4/Airo/releases"><img src="https://img.shields.io/github/v/release/iK4w4/Airo" alt="Release"></a>
  <img src="https://img.shields.io/badge/platform-Windows_10_%2F_11_64--bit-333" alt="Platform">
  <img src="https://img.shields.io/badge/built_with-Rust-007ec6" alt="Built with">
  <img src="https://img.shields.io/badge/download_size-~2.8_MB-brightgreen" alt="Download size">
  <img src="https://img.shields.io/badge/license-MIT-333" alt="License">
</p>

<p align="center">
  <a href="https://www.youtube.com/@iK4w4"><img src="https://img.shields.io/badge/YouTube-@iK4w4-FF0000?logo=youtube&logoColor=white" alt="YouTube"></a>
  <a href="https://t.me/iK4w4"><img src="https://img.shields.io/badge/Telegram-@iK4w4-26A5E4?logo=telegram&logoColor=white" alt="Telegram"></a>
  <a href="https://t.me/AskKawaBot"><img src="https://img.shields.io/badge/Telegram_Bot-@AskKawaBot-26A5E4?logo=telegram&logoColor=white" alt="Telegram Bot"></a>
</p>

## Screenshots

![Apps — live speeds, Boost, Limit and Block](screenshots/apps.jpg?v=20261230g)
*Apps — apps on the network, with live speeds and activity graphs, one boosted and one limited*

![Usage — 31 days of bytes per app, with a monthly budget](screenshots/usage.jpg?v=20261230g)
*Usage — bytes per day and per app for 31 days, a monthly budget bar, and a one-click CSV export*

![Latency — ping, jitter, loss and the two-minute graph](screenshots/latency.jpg?v=20261230g)
*Latency — ping graded and explained in plain words, with the last two minutes as a graph*

![Game Boost — five reversible tweaks](screenshots/game-boost.jpg?v=20261230g)
*Game Boost — five reversible tweaks, each one saved first and restored exactly*

## Download

Get `Airo.exe` from the [Releases](https://github.com/iK4w4/Airo/releases)
page and run it on 64-bit Windows 10/11. Windows will ask for administrator rights (needed for
the firewall, traffic measurement and system tweaks). One portable
file — drop it in any folder you can write to. Its files live next to the exe (see [Where your data lives](#where-your-data-lives)).

## Features

Defaults: tray mode, Latency Guard and automatic update checks on; Focus and auto-boost off.

| | |
|---|---|
| **Live app list** | Apps using the network, with download / upload speeds, session totals and a 24-second activity graph. Local (loopback) traffic is not shaped. An app with a rule stays listed after it closes, so the rule can still be changed or removed |
| **Boost** | A boosted app's traffic goes first |
| **Limit** | Cap any app, each way — one shared rate, or a rate of its own per app. Rates run from 10 to 100,000 KB/s; the shared rate starts at 100 KB/s |
| **Block** | Firewall block. Open IPv4 TCP connections are cut at once; UDP and IPv6 are blocked from then on, so a connection already open may take a little while to die. Blocked apps stay listed so you can always unblock them |
| **End process** | Right-click an app to end every process of it, children included (Explorer's children are left alone — they are the apps you opened) — after you type CONFIRM in a dialog that says what will be lost. For the processes Windows itself cannot run without, End process is shown greyed out and cannot be used |
| **Focus** | Off by default. While it is on, background apps share one capped budget — fairly, with room to grow. What stays fast: if any app is Boosted, the Boosted apps are protected and the app in front is not; only when nothing is Boosted is the app in front protected |
| **Schedules** | Limit or Boost an app only during set hours and days; a window may run past midnight. One schedule per app. While a schedule is active it overrides the app's manual rule; a Block still wins over both |
| **Profiles** | Save the current rules under a name and apply them from the Profile button's menu (the button, then the profile — two clicks). The first one is saved from the ⋯ menu (**Save current rules as profile…**); after that a **Profile** button appears in the toolbar, named for the profile in force. Click it to apply another profile, save the current rules as one (saving under an existing name replaces it, whatever its letter case), or delete one — deleting asks you to type CONFIRM and never touches the rules in force; deleting the profile in force takes its name off the button. A profile captures Boost / Limit / Block, per-app and shared Limit rates, Focus, Latency Guard, auto-boost and schedules; changing any of those afterwards takes the profile's name off the button, since what is in force is no longer what it saved |
| **Connections** | Where each app is talking: TCP and UDP, host name when known (otherwise just the address), port, TCP state and AGE — how long Airo has seen the connection. Click an app name to show only that app. Listening sockets are not shown, and the list is capped at 1,000 rows |
| **Latency** | Ping with a grade and a plain verdict, jitter, loss, router ping and a two-minute graph |
| **Latency Guard** | On by default, but it only trims while Focus is on: it lowers the background budget when that traffic raises your ping, and gives it back when the line is clean |
| **Game Boost** | Five reversible Windows tweaks — adapter power saving, interrupt moderation, Game DVR, power plan, app priority. Tweaks are restored when Airo quits. The two adapter tweaks restart the network adapter when applied or restored, so the connection drops for a few seconds. App priority raises only Boosted apps |
| **Usage** | Bytes per day and per app for 31 days as a chart — hover any day's bar — or Tab to the chart and use ← / → — to see its date and download / upload split — share of total per app, and a monthly budget bar counted on the wire that reads used of budget, the percent spent, and how much is left (or how far over, past the budget); plus a one-click CSV export. Usage is counted only while Airo is running. Each day keeps its 40 busiest apps; the rest are folded into one Other row. The per-day chart appears once there is more than one day of history |
| **App details** | Six minutes of history for one app, its numbers, its rules and its schedule |
| **Diagnostics** | A plain-text report of exactly what Airo thinks is true, a drift check between your rules and the engine, and one-click copy or save |
| **Auto-boost a game** | Opt-in and off by default: boosts a known game while it is in front, without ever touching a rule you set — a manual rule, a schedule or a Block always wins. Known games are recognised by name, and anything running from the usual game folders (Steam, Epic, GOG, Riot, Xbox, EA and Ubisoft libraries) counts too; launchers never count, and there is no way to add your own |
| **Sort by column** | Click the APP, DOWN, UP, SESSION or ACTIVITY heading to sort by it — the arrow shows the direction, a second click reverses it. ACTIVITY (download and upload together, busiest first) is the default, and the choice is remembered when Airo closes |
| **Rows hold still** | The list never reorders under your pointer, so a click can't land on an app that just slid into place |
| **Search & keys** | Type on Apps, Connections or Usage to search. On Apps a state word works too — `blocked`, `boosted`, `limited`, `closed`, or `schedule` for a rule a schedule is holding — so one word lists every app a rule holds. On Connections the app, host name, address, protocol and state all match (`time wait`, `tcp established`, `udp`); on Usage, names and paths. Every shortcut is listed under [Keyboard](#keyboard) below |
| **Rules are kept** | If the rate driver can't load, your saved Boost and Limit rules stay saved and the rows say so; a Block Windows refuses is kept and retried until it lands. A rule for an app on a network or relative path, or one past what the settings file can carry, applies only until Airo closes — and Airo warns you instead of letting it vanish silently at the next launch |
| **Tray** | On by default ("Keep running in the tray when closed" in the ⋯ menu): closing or minimizing only hides Airo to the tray and your rules keep working — it has not quit. Click the tray icon to show or hide the window; right-click it for Open Airo, Remove all rules and Quit, plus a checked "Keep running in the tray when closed" item that turns tray mode on or off. Turn tray mode off and close/minimize behave normally again. Launching Airo a second time just brings the running window back. The ⋯ menu has ten items: keep running in the tray, auto-boost a foreground game, the monthly budget, reset zoom, open Airo's folder, check for updates (or open the waiting update), check for updates automatically, save current rules as a profile, remove all rules, and quit |
| **Auto-update** | On by default: Airo checks GitHub for a newer release at most once every 6 hours (turn it off with **Check for updates automatically** in the ⋯ menu; **Check for updates** there asks by hand and makes one extra request even if automatic checks are off or a check just ran — unless a check or download is already running; a waiting update is refreshed, so a newer release replaces it). A newer version shows as a banner and a dot on the ⋯ button — never a forced window, and nothing downloads until you click **Install** in the update dialog, which shows the release notes first. Prerelease versions (a `-beta`-style suffix counts, even if GitHub does not flag it) are never offered to a stable copy. The plain `Airo.exe` from the release is downloaded over HTTPS from GitHub hosts only and must match its SHA-256 checksum or it is thrown away. Installing saves your settings and usage, hands held packets back (a blocked app's held packets are dropped, as Block requires), restores Game Boost tweaks — **Game Boost stays off after the update** — swaps only the exe (your settings, usage, tweaks file, logs and `engine/` are untouched; Block filters stay in force) and reopens Airo. The previous exe is kept until the new copy has started cleanly and run for a few seconds; if it cannot start after three real attempts, Airo rolls back to it and stops offering that version automatically — checking by hand with **Check for updates** offers it again, so a fixed release or a second try is never locked out. **Later** (or the banner's ✕) is remembered: the banner returns next launch, even inside the 6 hours and even with automatic checks off. **Dismiss** never offers that version again — no banner, no dot, and the menu goes back to plain **Check for updates**; a manual check only reports that it was dismissed. A read-only folder cannot update in place — Airo says so and does not replace the exe |
| **Remove all rules** | Asks you to type CONFIRM first, then clears every Boost / Limit / Block rule, per-app rates and schedules, and turns Focus and auto-boost off. Saved profiles, the shared Limit rate, the monthly budget, Latency Guard, tray mode, zoom, sort order and the update settings (automatic checks, dismissed and Later versions, last-check time) stay as they are |

## Keyboard

| Keys | What they do |
|---|---|
| Type a letter | Start searching, on Apps, Connections or Usage |
| Ctrl+F | Jump to the search box (opens Apps from a view without one) |
| In a text field | The search box, the rate box and dialog fields edit like any Windows text box: ← / →, Home / End, Delete and Backspace move and erase at the caret, Shift with arrows or Home / End selects, Ctrl+← / → jump by word, Ctrl+Backspace / Ctrl+Delete erase by word, Ctrl+A selects all, Ctrl+C / Ctrl+X / Ctrl+V copy, cut and paste (first line only; the rate box keeps digits only), and clicking or dragging in the field places the caret or selects. The one exception is the type-CONFIRM field: paste never works there, every letter is typed |
| Ctrl+V | Paste into the search, the rate box or a name prompt (on a view with search, starts searching for the pasted text) |
| Esc | Close a dialog or the app detail panel, clear the search, or — on Connections — clear the show-only-this-app filter. In the update dialog Esc cancels a check or download in flight and stays in the dialog, acts as **Later** on a waiting update, and does nothing while installing |
| Enter / Tab in the rate box | Commit the typed Limit rate; Enter or Tab also leaves the search box |
| Tab / Shift+Tab | Move through the controls on screen (the schedule editor's too), scrolling lists to follow focus below the fold; explained tiles and headings are stops too, Enter or Space presses the focused control, and its tip shows, like hovering it |
| Enter / Space | Activate the focused control |
| Shift+F10 or Menu key | Open the focused control's menu |
| Ctrl+1…6 | Switch view: Apps, Connections, Latency, Game Boost, Usage, Diagnostics |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous view |
| ← / → | Step along a row of controls; on the view tabs, switch view; on the Usage chart, walk the days; in a text field, move the caret |
| ↑ / ↓ | Move to the same control one row over while a list control has focus (Down also leaves the search box for its results); otherwise scroll the list |
| Page Up / Page Down, Home / End | Scroll the list; in a text field, jump the caret to its start or end |
| Ctrl+wheel, Ctrl + +, Ctrl + − | Zoom in or out, from 80% to 200% |
| Ctrl+0 | Reset zoom to 100% |
| While a dialog or the schedule editor is open | Only Tab / Shift+Tab, ← / →, Enter / Space, Esc and the field's own edit keys work it — view, search and zoom shortcuts do nothing behind it. In the update dialog, ↑ / ↓, Page Up / Page Down and Home / End scroll the release notes |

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
airo-usage.txt      bytes per day and per app, last 31 days
airo-usage.txt.bak  a copy of a usage history that could not be read, kept before it was replaced
airo-tweaks.bak     the original value of every Game Boost tweak, for exact restore
airo.log            a plain log; past 1 MB it moves to airo.log.1 (one older log is kept)
airo-crash.log      written only if Airo crashes, each entry stamped with the time; past 1 MB it moves to airo-crash.log.1
engine/             two packet-driver files (a DLL and a SYS), extracted from the exe the first time rate controls run
airo-update.txt     the pending-update record, only while an update is proving it can start
Airo.exe.old        the previous exe, kept until an update starts cleanly, then removed
Airo.exe.old.marker marks Airo.exe.old as Airo's own, so rollback never touches a stranger's file
Airo-new.exe        the verified new exe, staged beside Airo.exe during the swap (transient)
airo-update.lock    update lock file, while an update step runs (a killed step's lock is broken once its holder is proven gone)
Airo-update/        staging folder for a downloading update, removed after install or on the next start
Airo.exe.failed     a new exe that could not start, kept aside after a rollback (numbered if needed)
airo-update.txt.corrupt  an unreadable pending-update record, kept aside (numbered if needed)
airo-update.offer   a waiting update, remembered so the banner returns next launch
airo-update.attempts  backup count of failed starts, only if the pending record cannot be written
airo-update.new.marker  marks a staged Airo-new.exe as Airo's own, like the .old marker
```

`airo-usage.csv` and `airo-diagnostics.txt` are written only when you
press Export or Save. A leftover temporary file — a name ending in
`.tmp`, or `.tmp-` followed by numbers, like
`airo-update.txt.tmp-1234-1` — is an interrupted save or update
step: the real file beside it is the last complete one, and the
temporary file is safe to delete while Airo is closed. A leftover `airo.probe` file can also appear (or a numbered variant like `airo.1.probe`, if that name was blocked); it is a write test and safe to delete while Airo is closed. The same stepping-over applies to the rotated logs: if `airo.log.1` is blocked, the older log lands under a numbered variant like `airo.log.1.1` instead.

No user data is sent anywhere. Two exceptions, neither carrying
anything about you or your apps: the ping test (small ICMP probes
with the word `airo` as payload, to your router and to public
ping reflectors, running while the window is showing or the rate
engine is on, and paused while Airo is hidden or minimized with
the engine off), and the update check — a plain HTTPS
request to GitHub's public release list naming only Airo and its
version, at most once every 6 hours while automatic checks are
on, plus one extra request when you check by hand, and the
`Airo.exe` download itself when you click Install.
No account, no identifier, no telemetry.

To move Airo, move the whole folder, not just `Airo.exe` — your rules
live in `airo.cfg` beside it, so a lone exe starts fresh. Keep Airo in
a folder you can write to: in a read-only folder settings cannot be
saved (Airo says so in the window). If Airo cannot learn its own
folder at all, it reads, writes and deletes nothing in the working
folder it inherited — settings saving stays blocked rather than obeying a
settings file planted there — and only the packet driver and the
Game Boost restore points fall back to `%LOCALAPPDATA%\Airo\` (the
driver also falls back there if extracting beside the exe fails, so a
copy can exist in both places; moving the folder does not move it).

If power dies in the middle of an update swap and `Airo.exe` is
missing, launch `Airo-new.exe` in the same folder: it puts a
verified exe back (or restores `Airo.exe.old`) from the update
record, then reopens Airo. Renaming `Airo.exe.old` back to
`Airo.exe` by hand also works.

## Build from source

Pure Rust over native Windows APIs (ETW, WFP, IpHelper, ICMP,
WinHTTP, registry, power, setupapi, GDI/GDI+, DWM, Shell, COM), plus the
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
