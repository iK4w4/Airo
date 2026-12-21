# Changelog

## What's different since 0.3.1

### Fixed

- **Scrollbar no longer paints over values** in Usage and Diagnostics: both views reserve a scrollbar gutter, and the thumb is wider with a visible track and a proper minimum size.
- **Alignment pass across every view**: usage chart bars reach the card edge exactly, stat tiles sit flush with their cards, the banner dismiss button is centered inside its card, hover bands clear the scrollbar, and empty-state, search and status marks are truly centered.
- **Panels stay inside the window** on small screens: detail, schedule and prompt panels clamp to the body instead of painting over the header or status bar.
- **Tooltips stay inside the window** even for a long spaceless path, and the app detail title strips the extension the same way the Apps list does.

## What's different since 0.3.0

A deep audit of the whole app, then the fixes and the remaster it
called for. The theme is the same as always: Airo must never take
the machine offline, never strand a system change, and never show
a state that is not true.

### Added
- **Per-app Limit rates** — every app can carry its own rate (detail panel or right-click menu); the toolbar rate stays the shared default.
- **Keyboard operation** — Tab moves focus through the controls with a visible ring, Enter/Space activates, Ctrl+Tab cycles views.
- **Usage chart** — 30 days as bars with the busiest day named, share of total per app, row click opens the app, budget set/edit inline.
- **Whole-row click** opens the app detail; hand and I-beam cursors where they belong.
- **Draggable scrollbar** with track-click jump, and a search box that shows the tail of a long query.

### Changed
- **Usage and the budget count wire bytes** — behind a VPN the same bytes no longer count twice; per-app rows still show what the app moved.
- **Zoom resizes the window** with the layout instead of squeezing it until columns overlap.
- **Schedule-driven Boost/Limit buttons** wear an outline style and say so; the click no longer pretends to stop a schedule.
- **Banners wrap to two lines** instead of truncating; faint text is readable again.
- **Invalid input explains itself** in the prompt instead of silently doing nothing.

### Fixed
- **An engine fault can no longer blackhole the machine** — the capture is closed and the session restarts; sampler and probe threads are supervised the same way.
- **Focus/auto-boost with the driver down** no longer oscillates the policy and retries the driver every second.
- **Usage history stopped eating itself** — the daily fold is idempotent, and a corrupt history file is backed up before anything overwrites it.
- **Tweak restore points are saved before the first write**, failed rollbacks keep their record, power-plan restore is verified, and a failed adapter restart no longer reads as restored.
- **Block rules survive transient firewall failures** — kept, marked unenforced, retried until Windows accepts; removal is only believed when proven.
- **A long Game Boost status no longer clips its left edge**, and right-aligned text ellipsizes instead of eating its first characters.
- **Dual-stack traffic classification, down-adapter targeting, and recycled-PID attribution** — the wrong adapter and the wrong app are no longer shaped.
- **Config paths with capitals** match their rows again; stale restore-point copies no longer win over newer ones.
- **Hover and tooltips stay off controls buried under dialogs**; Focus and auto-boost toggles read live state; latency LOSS dashes when the probe is dead.
- **A settings save that fails says so in the window** instead of silently forgetting rules at next launch; diagnostics report thread restarts.
- **Second full debugging pass** — profile applies no longer resurrect stale Block retries, the engine never runs a policy published while it was opening, dropped packets no longer charge the pacer, Focus shares sum to the budget exactly, upgrade day keeps its counted bytes, control and engine threads are supervised, diagnostics drift compares against the policy the session actually runs, session totals stop double-counting VPN traffic, profiles capture per-app rates, duplicate power plans and second-adapter tweaks keep their restore points, keyboard focus follows its control and never replays into a prompt it just opened, and the detail panel and schedule editor swallow their own clicks.

## What's different since 0.2.0

A major step: the engine's honesty and the config's safety were
tightened, and Airo gained the four things a per-app network tool
is asked for most — schedules, profiles, usage history and a
self-check. Version 0.3.0 because the scope is a feature release,
not a patch: new views, new config keys, new commands.

### Added
- **Schedules** — limit or boost an app only during set hours and days, with a window that may wrap past midnight.
- **Profiles** — save the current rules under a name and apply them in one click from the toolbar.
- **Usage history** — bytes per day and per app for 30 days, kept in airo-usage.txt beside the exe.
- **Usage export** — one click writes airo-usage.csv, one row per app per day, with paths quoted safely.
- **Monthly budget** — an optional MB budget with a bar in the Usage view and a warning colour past 80%.
- **App detail panel** — six minutes of history for one app, its numbers, its rules and its schedule.
- **Diagnostics view** — a plain-text report of exactly what Airo thinks is true, plus a drift check between your rules and the engine.
- **Copy or save the report** — one click to the clipboard, or airo-diagnostics.txt beside the exe; nothing is sent anywhere.
- **Auto-boost a foreground game** — opt-in, default off; boosts a known game while it is in front, without ever touching a rule you set.
- **Type-to-confirm** — removing all rules, ending a process and deleting a profile now require typing CONFIRM.
- **Unknown-key preservation** — lines in airo.cfg this build does not understand are kept verbatim and written back.
- **Corrupt-config recovery** — an unreadable or unusable airo.cfg is copied to airo.cfg.bak before anything overwrites it.
- **Benchmark binary** — cargo run --release --bin bench prints the per-op cost of the pure hot paths.

### Changed
- **Burst is bounded by the cap** — a 10 KB/s Limit no longer releases an 8 KB instant burst; the burst is about 10 ms of the rate.
- **The engine reports Running only once its reader exists**, and a clean session end sets Idle instead of leaving Running over a closed capture.
- **A zero Focus share is never sent as a cap** — it would have meant "no cap" to the engine.
- **A saved Block that the firewall is not enforcing now says so** in the row and in a banner, instead of reading as Blocked.
- **Block rules that fail to re-apply at startup are reported** in a banner with the count, not only in the log.
- **Quitting restores a tweak whose earlier restore failed** — any tweak with a saved snapshot is restored, not only those marked On.
- **The DNS event handler caches pid to path** instead of opening the process twice per lookup.
- **Win32 table buffers are 8-byte aligned** (AlignedBuf) instead of casting a Vec<u8> to struct pointers.
- **The config is read once at startup**, not twice.
- **The show-event waiter thread exits when the window is gone**, instead of posting to a destroyed handle forever.
- **The toolbar carries the profile chip** and the header carries six tabs; Ctrl+1…6 and Tab cycle them.
- **The status bar names an active schedule** before Focus, so the most specific rule is the one you see.

### Fixed
- **A tooltip could attach to the wrong control** when a button or heading had zero width and skipped its region.
- **A WFP engine handle leaked** when the sublayer add failed.
- **The usage hot path was O(days x apps) per call**; a last-touched hint makes the common case O(1) (44.8 ns to 22.1 ns per call).
- **The schedule editor and detail panel** close on a click outside and ignore clicks behind them.
- **A tray "Remove all rules"** now shows the window first, because the confirm is drawn in it.

## 0.2.0

A full deep audit of every module — user interface, traffic
engine, tweaks, registry, persistence — with every finding
checked against the code before it was fixed.

### Fixed
- **Turning on Limit or Boost could take the whole PC offline.**
  With the rate engine running, every packet on the machine
  passes through it, and the old capture loop could wedge with
  the capture still open — traffic went in and never came out.
  The engine is rebuilt around a simple blocking reader plus a
  scheduler, and it now fails open by design: the driver queues
  are set with the correct parameters, a watchdog ends the
  session if the scheduler ever stalls, repeated send failures
  close the capture at once, and a full queue reinjects instead
  of dropping. Any engine failure now costs the shaping, never
  the connection.
- **The power plan's original could be lost.** Applying the
  Game Boost power plan twice overwrote the saved original
  with the plan Airo itself had set, so turning it off
  "restored" High Performance and left the PC on it. The
  first capture now wins, like every other tweak.
- **Remove all rules could leave blocks behind.** The filter
  sweep deleted entries while paging through them, which
  skipped everything past the first page (about 64 blocked
  apps). It now collects every key first, then deletes.
- **Fragmented IPv4 traffic lost its ports.** A first
  fragment (offset zero, More-Fragments set) was read as
  "no ports", so that traffic escaped attribution. Only a
  nonzero offset means port-less now.
- **Boost marking corrupted IPv6 ECN bits.** The new traffic
  class took its low bits from the flow label instead of the
  old ECN. EF still lands; the ECN now survives.
- **A rate edit leaked across views.** Starting a Limit edit
  and jumping views with Ctrl+1–4 left the edit open in the
  background: navigation keys died, typed digits went into an
  invisible buffer, and Enter could commit a rate never seen.
  Switching views now closes the edit.
- **Half-scrolled rows answered clicks above the list.** Row
  and card hit regions were pushed unclipped while painting
  was clipped: clicks on the column headings' lower edge were
  swallowed by the row below, and a mostly-hidden Game Boost
  card could be toggled by clicking the intro text. Hit
  regions are now clipped to the visible list, like the paint.
- **Session totals reset** for an app that had been closed
  for a minute and ran again. Totals are cumulative for the
  whole run now; only zero-byte entries age out.
- **The latency baseline adapted up far too slowly** after a
  route or VPN change (0.1% per probe — a quarter of an hour
  of phantom "added by load"). It now rises at 1% per probe
  and re-baselines in about a minute.
- **Latency Guard kept old cuts across Focus sessions.** Its
  ring and multiplier now reset when Focus turns off, so a
  new session starts from a clean budget.
- **A hand-edited config could crash startup.** A malformed
  unicode token in a saved path made the hex decoder slice a
  character in half and panic. Decoding is byte-based now,
  and an empty path token is rejected instead of becoming a
  phantom rule.
- **The Router tile kept its last value** after the default
  gateway went away. No gateway, no router reading.
- **Tweak restore points could be silently lost** when Airo
  runs from a read-only folder: tweaks applied with no
  snapshot saved, so a crash left them in place forever.
  They now fall back to %LOCALAPPDATA%\Airo, and a total
  failure is written to the log.
- **Adapter off-values are written in the driver's declared
  type.** A numeric property used to get a string "0", which
  the driver ignored while Airo's read-back still passed.
- **End process re-verifies identity at kill time.** A pid
  recycled between the match and the kill is no longer
  terminated by mistake.
- **Quitting mid-tweak could leave the tweak applied.** The
  control thread is now drained and joined before the
  restore-everything pass runs.
- **Traffic and name sessions stop** when their consumer
  cannot open, instead of running undrained until exit.
- **Size races are retried** when reading the registry and
  the socket/adapter tables, instead of failing or reading
  as empty for a cycle.
- **A second launch in the startup gap** could exit without
  showing the running window. The show event now exists
  before the instance mutex.

## 0.1.0

First release. Airo is a per-app internet priority app for
Windows 10 and 11: one portable exe that lives in the tray and
keeps its settings beside itself. Two full debugging passes went
into this build before it shipped — every thread and hot path
traced, with a focus on wasted work, accuracy and standard
behaviour.

- The icon's mark sits at the exact centre of its tile (it was
  drawn 38 px low), and the same icon is used everywhere: the
  exe file, Explorer, Task Manager, the taskbar, the window and
  the tray.

### Fixed
- **Focus could starve apps for good.** Each background app was
  capped at the speed it had just measured, and a capped app always
  measures its cap, so it could never speed up again; an app at
  0 B/s got no cap at all. Shares are now max-min fair with
  headroom, sum exactly to the budget, never go to zero, and leave
  room for every app to grow.
- **Focus protected Airo itself.** While you looked at Airo's
  window, Airo counted as "the app you are using" and the game
  behind it was capped. Airo is now ignored; the last app you used
  stays protected.
- **Blocked apps could become impossible to unblock.** They
  dropped off the list a minute after going quiet. Every app with
  a saved rule now stays listed, marked Closed when it is not running.
- **Block didn't cut existing connections.** The firewall only
  stops new ones; open IPv4 TCP connections are now reset too.
- **Blocked apps got a moment of network access at every start.**
  Startup removed all filters and then re-added them; now only
  stale filters are removed.
- **The rate engine wiped saved rules.** If the driver failed to
  load even once (antivirus, a pending update), every Boost and
  Limit rule and Focus was permanently erased. Rules are now kept,
  and rows say "Boost paused · rate controls are off".
- **The engine could spin a CPU core** when the driver kept failing
  right after opening; it now backs off.
- **Limits leaked through the small-packet lane.** Small packets
  and DNS skipped the pacer entirely, so an app made of small
  packets (games, calls) ignored a low limit. They still skip the
  queue but now count toward the limit.
- Quitting from a menu destroyed the window while its own handler
  was still using it; quitting is now posted.
- Two threads saving settings at once shared one temp file.
- Adapter tweaks restored after a crash took effect only at the
  next reboot; the adapter is now restarted right away.
- If traffic measurement failed to start or stopped, the Apps list
  sat empty and said "no network activity yet". Now a banner
  explains why.

### Faster
- The engine deep-copied the whole socket table on every pass of
  its packet loop (every batch and every 50 ms). It now swaps a
  shared pointer only when the table changes.
- Per packet, the engine copied the app's path string and
  scanned the rule lists; it now uses shared keys and one hash
  lookup.
- Blocks alone no longer load the packet driver and route every
  packet on the machine through it: the firewall already enforces
  them.
- The window repaints only when there is new data, not on every
  timer tick.
- The snapshot is published as one shared pointer instead of being
  deep-copied by the UI on every paint and every click.
- The router lookup (all adapters plus the route table) is cached
  for 30 s instead of being repeated every few seconds.
- The trace session flushes every 250 ms instead of every second,
  so speeds follow reality without one-second bursts.
- The flow tracker's process cache no longer grows forever.

### More accurate
- Kernel traffic (pid 4: file sharing, some updates) is listed as
  "System", so the rows add up to the header totals.
- Totals use the same decimal units as speeds (1 KB = 1000 B);
  values never show four digits ("1000 KB/s" becomes "1.00 MB/s").
- The log uses readable UTC timestamps instead of raw seconds.

### Interface
- Tooltips on every control, explaining what it does and its state
  (for example "Limited to 100 KB/s each way. Click to remove.").
- A ⋯ menu in the header: keep running in the tray, reset zoom,
  open Airo's folder, remove all rules (confirmed) and quit. Quit
  used to be reachable only from the tray.
- The Apps count shows how many apps have rules.
- System has no actions (it is not a file the firewall can match).

### Code
- The policy builder moved into the pure core with tests; budget,
  units and timestamp logic gained tests (51 in total).
- Host builds are warning-free; Windows builds pass
  `clippy --all-targets -D warnings`.

### Interface
- **Simpler layout** — the view tabs moved into the header beside
  the live totals, freeing a whole row; a slim status bar replaces
  the footer and says in words what Airo is doing ("Focus on Steam ·
  others share 250 KB/s").
- **Quieter rows** — one row per app with its icon, name, speeds,
  session total and a 24-second activity graph. A second line
  appears only when the app has a state (Boosted, Limited to
  100 KB/s each way, Blocked, Focus share, Closed); ".exe" is
  dropped from names.
- **Three actions and a menu** — Boost, Limit and Block stay on
  each row; everything else lives behind "⋯" (or right-click):
  Show connections, Open file location, Copy path, End process.
- **Safer kill** — End process now always asks first, naming the
  app; the old one-click ✕ beside Block is gone.
- **Rows hold still under the pointer** — the list no longer
  reorders while you aim, so a click can't land on an app that
  just slid into place.
- **Limit in one field** — the five preset buttons became a single
  "Limit [100 KB/s ▾]" field: click to type, ▾ for presets
  (50 KB/s to 10 MB/s, each shown in readable units).
- **Search** — type anywhere on Apps or Connections to start
  searching; each view keeps its own search; a clear (✕) button;
  Esc clears.
- **Connections** — host names first with the address beside
  them, TCP state when it is not plain Established, click an app
  to show only that app, right-click to copy an address or name.
- **Latency** — ping in large type with its grade and a plain
  verdict ("Great for gaming, calls and streaming"), a row of
  Idle / Added by load / Jitter / Loss / Router, and a graph of
  the last two minutes that scrolls with time and fills the
  window.
- **Game Boost** — calmer cards, "Applying…" while Windows works,
  and the reason when a tweak fails.
- **Keyboard** — Ctrl+1…4 jump to a view, Shift+Tab goes back,
  Page Up/Down, Home and End scroll.
- Antialiased rounded controls and dots; glows removed; one accent.
- Empty states that explain what to expect.

### Accuracy
- Header totals count wire traffic only, so VPN traffic is no
  longer counted twice.
- An app's session total no longer drops when one of its
  processes exits, and traffic that arrives just after a process
  exits still counts for its app.
- Speeds of an app that went quiet or closed now fall to zero
  instead of freezing at their last value for a minute.
- Jitter is measured between samples of the same test server; it
  used to measure the distance between different servers.
- The latency graph puts every server's samples on one scale (no
  more saw-tooth), and lost probes break the line instead of
  being bridged.
- A newly swapped-in test server could read as 0 ms ping and an
  A+ grade until it answered; it now waits for real replies.
- Packet loss covers the last minute, not the whole session.
- "Under load" marks on the graph now work with Focus off too.
- Ping uses the system's millisecond reading to correct the
  timer instead of capping it half a millisecond low.
- The router ping targets the default route of the adapter in use.
- Host names now appear for IPv4 connections (the DNS client
  reports them as mapped IPv6 addresses, which never matched) and
  for IPv6 connections (address formats didn't match); a name seen
  by any app is used when the app's own lookup was not seen.
- Rate engine attribution: flow addresses from the packet driver
  are byte-reversed host order and never matched packets; sockets
  bound to 0.0.0.0 or "::" (most UDP apps, dual-stack apps) now
  attribute too.
- Turning the Latency Guard off now really gives Focus its full
  budget back.
- Apps with equal values (every idle app) keep a stable order.

### Fixed
- The rate engine re-issued an overlapped read on every timeout,
  stacking reads into one buffer with an OVERLAPPED that had gone
  out of scope; one read is now kept in flight and cancelled
  cleanly on shutdown.
- The engine policy was rebuilt from hash-map order and looked
  "changed" on every tick; it is now canonical.
- Turning a Game Boost tweak on or off froze the window for
  seconds (the UI and sampler waited on the tweak lock during
  the adapter restart).
- Re-applying a tweak after a failed restore could overwrite the
  saved original values.
- Adapter tweaks never saw the driver's own option labels (they
  are registry values, not subkeys), and an option without a
  "Disabled" choice could be written to "0"; such options are now
  left alone.
- Adapter restart treated a failed device-key open as success.
- App icons could be destroyed while the window still drew them.
- Icons were fetched without COM initialized on the worker thread.
- Launching without elevation could start nothing: the elevated
  copy found the exiting copy's single-instance lock and quit.
- The tray icon vanished when the portable exe was moved, never
  came back after Explorer restarted, and right-click opened its
  menu twice.
- Double-click on a row toggled Boost even when the clicks were
  meant for another button.
- Touchpad scrolling with small steps did nothing.
- Hover stayed lit after the pointer left the window.
- At high zoom the minimum window size could exceed the screen.
- The rate field accepted some non-digit characters as digits.
- Clipboard memory leaked when copying failed.
- Engine shapers of apps that were no longer limited were kept
  forever.

### Added
- **Speed sparklines** — every app row now carries a 24-second
  mini graph of its total rate, violet while boosted, otherwise
  the dominant direction's color. Trends at a glance, no extra
  clicks.
- **Full column sorting** — DOWN, UP, LINKS and NAME all sort
  the Apps list now (click the header again to reverse); the
  comparator is one pure, tested function.
- **Search everywhere** — the search box now lives on the
  Connections view too, filtering by app, remote name, address
  or protocol; the Apps search also matches full paths. Ctrl+F
  focuses it wherever you are.
- **Keyboard navigation** — Tab cycles the four views; Up/Down
  arrows scroll the active list; editors keep their keys.
- **Live counts** — the toolbar shows how many apps (or
  connections) are being watched.
- **Calibrated latency graph** — quarter gridlines and a
  top-right scale label so the line has units; the idle baseline
  is dashed; samples under load draw 2px.
- **Latency readout** — jitter, loss and router hop in one line
  beside the verdicts.
- **Clickable boost cards** — the whole Game Boost card toggles
  now, not just the switch; cards light up on hover.
- **Row hover** — Apps rows highlight under the cursor; right
  click works across the whole row, not just the name column.
- **Smarter empty states** — "No apps match “x”" when a filter
  is active instead of the plain empty-list message.
- **Rounded window corners** on Windows 11 (ignored gracefully
  on 10), on top of the existing dark title bar.

### Changed
- Deeper charcoal + violet theme with a single elevation scale
  (background < row < panel < hover) and hairline borders;
  segmented pill tabs replace the underline strip; buttons,
  toggles, presets and the banner (now with a severity bar)
  were restyled to match.

### Fixed
- Row icons no longer go blank after the process cache passes
  256 apps: the cache empties safely — a handle is only ever
  used inside the paint that fetched it, and rows re-fetch
  every paint.
- Unconnected UDP sockets (remote 0.0.0.0:0) no longer show as
  fake "connections"; they still count as links and still
  attribute engine traffic.
- The shutdown path no longer calls DestroyWindow on a window
  that the quit path already destroyed.

### Added
- **Live per-app view** — apps using the network right now, with smooth
  per-app download and upload speeds, session totals and open-link counts.
  Speeds come from a private ETW session on the kernel network provider;
  loopback is excluded and VPN legs are counted once.
- **Boost** — an app's traffic goes first and is marked for expedited
  forwarding (DSCP EF).
- **Limit** — cap an app to a set rate in KB/s, uploads and downloads,
  with a global rate and quick presets.
- **Block** — cut an app from the network entirely via persistent Windows
  Filtering Platform filters keyed by app path; survives restarts.
- **Kill** — end an app and its child processes, with a two-step confirm
  and a protected-system list.
- **Focus mode** — while one app is boosted (or the foreground app is
  protected), every other background app shares one capped budget, split
  by measured demand.
- **Latency view** — live round-trip, idle baseline, extra delay and a grade,
  with a sample graph and Gaming / Calls / Streaming verdicts.
- **Latency Guard** — while Focus is on, automatically trims the background
  budget when load inflates ping, and restores it when the line is clean.
- **Connections view** — where each app is talking, with resolved names
  (per-app DNS), protocol, ports and age; filter to a single app.
- **Game Boost** — five reversible system tweaks: adapter power saving,
  interrupt moderation, Game DVR, power plan and app priority. Each is
  snapshotted first, applied, read back from Windows, and restored to the
  exact original on failure, on toggle-off, and on quit; a crash is healed
  on the next launch.
- **Tray** — minimize and close to tray, left-click toggle, right-click menu
  (open, minimize-to-tray, remove all rules, quit); single-instance with
  show-on-second-launch.
- Flat slate + violet interface, fixed-width number slots, computed layout,
  virtual scrolling, double-buffered painting, per-monitor DPI awareness.
- **Zoom** — Ctrl+mouse wheel, Ctrl+plus and Ctrl+minus scale the whole
  interface from 80% to 200% (Ctrl+0 resets); the level is remembered
  between runs and combines with the screen's own DPI scaling.
- Footer brand icons render exactly as drawn: the Telegram plane is a
  cut-out inside its circle, and samples taken under load are marked in
  violet on the latency graph, matching its caption.
- Fixed a crash when opening Game Boost at high zoom: the rows' switches
  carry an empty label, and an empty text buffer's pointer is the
  dangling address 2, which the Windows text draw reads even at length
  zero. Empty text is now skipped, as it draws nothing anyway.
- Fixed names overlapping in the Apps and Connections lists: when the
  list is scrolled, the first row is shifted up by the scroll remainder
  and painted straight over the column headers. Rows are now clipped
  to the list area. The Connections columns also keep every slot on
  narrow windows — the remote column used to vanish entirely.
- App logos are crisp now: rows used the shell's 16x16 small icon,
  stretched over 50 pixels at high zoom. They now come from the
  shell's 48x48 extra-large list, with the 32x32 icon as fallback.
- Footer credit © 2026 iK4w4 with Telegram and GitHub buttons.

### Notes
- Rate controls (Boost, Limit, Focus, Guard) use an embedded
  signed packet driver, isolated in one module. If the driver cannot load,
  the app runs fully without it and those controls are hidden; Block, Kill,
  monitoring, Latency, Connections and Game Boost still work.
- If the app ever crashes, it writes what happened to airo-crash.log
  beside the exe before it goes down.
- Requires administrator rights (requested at launch).
