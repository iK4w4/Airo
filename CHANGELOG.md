# Changelog

## What's different since 0.5.3

### Changed

- **A small Limit now holds at its rate**: every admitted packet is charged its whole cost, so a sustained flood of large packets at a small cap can no longer release at its arrival rate instead of the cap, and changing the cap no longer forgives part of the debt.
- **Rate and budget prompts refuse out-of-range values in place**: typing a per-app rate or a monthly budget outside the range the hint states now keeps the prompt open with the valid range, instead of closing on a silently clamped value.

### Fixed

- **The tray icon answers a left click again**: on the current Windows shell the icon's mouse selection arrives as its own event, and Airo now answers it alongside keyboard selection and the older shell's click.
- **Minimizing can no longer strand Airo**: minimize hides the window only when the tray icon provably exists, and a tray add request that lands while a failed add is finishing its retries is picked up instead of dropped.
- **Applying a profile cannot strand an app blocked**: when the filter engine is unavailable, Block rules the profile removed now queue their filter removal exactly as removing all rules does, so quitting cannot leave the app blocked with no removal left.
- **Block enforcement cannot be starved by activity**: the retry that re-asserts Block rules, sweeps orphaned filters and removes queued ones now runs on a deadline, so a steady stream of commands no longer postpones it.
- **Cancelling an update always wins**: the install is claimed in one step before anything is saved, so a cancel or quit landing while the update is being staged can no longer be overwritten and install anyway.
- **A lost update lock stops the swap**: if another copy takes over the update lock, the holder now notices before moving the exe and aborts with nothing installed, and a lock whose token could not be written is never reported as held.
- **A failed rollback keeps its recovery record**: if neither the previous nor the current exe could be put back, the update record stays pending so launching a copy in the folder finishes the recovery, instead of the folder being left with no exe and no record.
- **Damaged update records are quarantined safely**: the corrupt file is rechecked and removed through one handle, so a fresh valid record swapped in at the same moment is never deleted, and the fallback rename can no longer replace a file created in the gap.
- **Restore points survive running from the fallback folder**: when Airo's own folder is the fallback folder, writing a tweak restore point no longer deletes the file it just wrote as though it were the stale copy in the other home.
- **A failed adapter restart keeps its restore point**: when a Game Boost adapter tweak is rolled back because the driver rewrote the setting, the restore point now drops only after the rollback restart also proves clean, and the failure says so.
- **Killing an app tree cannot hit a stranger**: a child claim now rechecks the recorded parent's identity, so a same-named process under a replacement parent whose pid was recycled is left alone.
- **Fragmented traffic cannot slip past a rule**: IPv6 fragments behind Destination Options or AH headers now share one fragment key, so later fragments are shaped and blocked with the rest of their datagram instead of riding past.
- **Stopping the engine cannot race a new capture**: the final stop check and the live-session mark are serialized, so a stop that lands in between can no longer return success and then watch a capture open anyway.
- **Overflow traffic respects a fresh Block sooner**: while a Block rule is cached, the attribution snapshot behind overflow hand-back refreshes on table changes at a short cadence instead of waiting out the full clock.
- **Ending a blocked app's connections retries honestly**: a failed owner lookup during the connection reset now counts as unknown and keeps the reset queued for retry, instead of reading as another app's connection and reporting success.
- **Block filter keys ignore path casing**: the same app path in any casing now maps to the same filter, so removal always finds the rule that was added.
- **Crashed sessions are cleaned up**: trace sessions a crashed earlier Airo left behind are swept at startup when their process is provably gone, while a live copy's sessions are never touched.
- **Profile names match across case spellings**: long s and sharp s now fold to their case equivalents, so a profile is found, replaced and deleted under any spelling of its name.
- **Long release notes stay responsive**: one very long unbroken word in the update notes is now measured forward to the first overflow instead of re-measuring the whole remainder for every line.
- **Oversized update data is refused before it is copied**: a string past the size cap in the update list is rejected on its length first, so the cap bounds the memory actually used.
- **The budget share never wraps**: an enormous usage total over a tiny budget now saturates the percentage instead of wrapping round to a small-looking share.

## What's different since 0.5.2

### Added

- **Arrow keys move through the window**: Left and Right step along a row of controls, switch the view tabs, and walk the days in the Usage chart, while Up and Down move to the same control one row over in a list instead of only scrolling.
- **Explanations work from the keyboard**: tiles, headings and other explained parts of the window are now Tab stops, so their tips show on keyboard focus exactly as they do on hover, with no mouse needed.
- **Rules that cannot survive a restart say so**: a rule for an app on a network or relative path, or one past what the settings file can carry, now warns that it applies only until Airo closes instead of vanishing silently at the next launch.
- **Crash entries carry the time**: each entry in the crash log is stamped like a normal log line, so a crash can be matched against the log around it instead of guessed at.
- **Text fields edit like standard Windows fields**: search, rate and prompt fields now have a real caret with selection and clipboard shortcuts, so text can be placed, selected, copied and pasted in place; type-to-confirm still accepts typed letters only, never a paste.

### Changed

- **Usage day bars are readable**: the bars for past days were nearly invisible against the card and are now clearly visible while today still stands out, and the quietest hint text was lifted to the same readability standard on every surface.
- **Large lists cost less**: saving settings and usage history, reading the update list, ranking the busiest apps and exporting usage all do far less repeated work, so big rule sets and a full month of history stay light.
- **Damaged files are mutation-tested**: the settings, usage history and update data readers are now tested against thousands of mutated copies, and every one must read without crashing and settle into a stable form.
- **Built on refreshed libraries, with matching notes**: the bundled library versions were brought current, and the readme and security notes were brought back in line with the keyboard, update recovery and folder behaviour described here.
- **The core is soak-tested**: layout, packet reading, the limiter, settings, usage history, file recovery and update decisions now run through large generated grids and long random runs, and every case must keep its bounds, round-trip cleanly and never crash.

### Fixed

- **Installing an update can no longer make Airo vanish**: if the window closes for the install at the same moment the install gives up waiting, exactly one of the two wins, so Airo either installs and reopens or stays open with a retryable message, never neither.
- **Airo comes to the front when it should**: a relaunched copy after an update, a second launch and a tray click now bring the window forward instead of only flashing the taskbar button or opening behind whatever was clicked meanwhile.
- **The tray menu opens once, in the right place**: a keyboard-opened menu appears at the tray icon instead of wherever the mouse is parked, one right-click no longer opens it twice, and it still opens on shells that use the older tray event.
- **The tray icon is loaded once**: repeated tray adds and removals no longer pile up system handles for the same icon.
- **A failed adapter restart strands nothing**: when a Game Boost adapter tweak cannot restart the adapter, the original values are put back and the restart is tried again, and the restore point is kept whenever that cannot be proven clean, so the adapter is never left disabled or tweaked with no way back.
- **A Limit holds for small packets too**: the fast lane for small packets and DNS no longer leaks past a full limit, so an app made of small packets cannot ignore a low cap.
- **Healing restarts the adapter once**: restoring tweaks left over from a previous run no longer restarts the adapter a second time, and a heal that needed that second restart no longer repeats at every launch.
- **Busy listeners cannot grow Airo without bound**: the connection-tracking tables are capped even when many connections share one listening port, the oldest claims make room first, and the protection that keeps a shared port from being credited to the wrong app is kept while they do.
- **No duplicate power plans pile up**: a duplicate High performance plan left on record is reused or removed only when it is proven to be Airo's own, a failed apply never leaks a new one, and applying the tweak again while it is already on no longer tears the working tweak down.
- **Tab follows focus below the fold**: Tab and Shift+Tab now walk every row in a list, scrolling the next row into view, instead of wrapping back to the header and leaving rows under the fold unreachable by keyboard.
- **The focus ring hugs the exact control**: the ring now outlines the switch, name or label itself instead of running around a whole row, card or banner over its text, and a half-scrolled row no longer shows a sliced ring.
- **An unknown folder is never guessed**: if Airo cannot learn its own folder, it reads, writes and deletes nothing in the working folder it happened to inherit, so a settings file planted there is never obeyed and saving stays blocked instead.
- **Usage totals never wrap**: planted or damaged usage rows with enormous byte counts now stop at the largest value instead of wrapping round to a small total that hides them.
- **Log lines cannot be forged**: error text carrying its own line breaks is flattened into the one stamped log line it belongs to, instead of creating extra lines that look like real entries.
- **Diagnostics reports the folder as it is now**: whether the folder can be written to is rechecked for the report instead of repeating the answer from when Airo started.
- **This round's fixes were cross-checked**: the changes above were rechecked against each other and the regressions that checking found were fixed before release, rather than shipped for the next round to find.
- **An interrupted update hands over to the installed copy**: if the swap had already landed before a crash, launching the staged copy now marks the update landed and reopens the installed Airo instead of running as the staged copy with its start attempts never counted.
- **Recovery checks the exe that actually landed**: putting the new or previous exe back during update recovery now verifies the file in place afterwards, and a file swapped in between the check and the move is refused and the previous exe restored instead of being launched unverified.
- **An empty update lock clears quickly**: a lock left empty by a kill in the moment it was created is broken after a short wait instead of blocking recovery and installs for the full stale window while telling you to close copies that are already gone.
- **Control packets and fragments cannot outrun a Limit**: handshakes, bare ACKs and split packets now queue under the same debt bound as data instead of piling up to the queue-room floor and flushing as seconds of budget at once, and one sent straight through for lack of queue room is charged its whole cost, so it cannot repeat at a multiple of the cap while other apps hold the room.
- **Held packets are never sent stale**: a packet kept past its stale bound by a stall now drops instead of being flushed late with the whole queue, however long ago it came due.
- **Oversize packets cannot borrow the DNS lane**: the fast lane takes DNS up to ordinary answer size only, so one jumbo packet to port 53 can no longer spend the lane's whole credit and leave later small packets queued behind bulk traffic.
- **Packet headers are read only where they really are**: ports and payload are bounded by the packet's own length field instead of padding past it, a second IPv6 fragment header no longer seeds attribution for a datagram the system will drop, and a whole unfragmented IPv6 packet carrying a fragment header no longer lends its ports to a later fragment reusing its ID.
- **App names survive a slow trace start**: the name lookup retries opening its trace a few times like the traffic measurement already did, instead of tearing the session down and restarting it for a momentary refusal.
- **Blocking resets every open connection**: the connection reset now reads as many rows as the table really holds instead of stopping at a fixed count, so a blocked app with very many connections no longer keeps the ones past the cutoff alive while the reset reports success.
- **Old delay evidence cannot cut the budget**: if delay probes go quiet for over ten seconds, the samples from before the gap are forgotten, so the first sample back cannot cut the background budget on a network that may no longer exist.
- **Sharing the Focus budget cannot hang**: trimming oversized shares back to the budget is now bounded by the app count, so a share far past the budget can no longer leave the sampler decrementing it one step at a time.
- **Focus returns to where you were**: closing the detail panel, the schedule editor or a prompt now puts keyboard focus back on the control that opened it, even when they were stacked, instead of dropping you at the header to Tab the whole way again.
- **Panels fit a small window at high zoom**: the detail panel, schedule editor and prompts now compress their gaps and rows to the room they get, so nothing paints under the status bar or past the window edge when the window is clamped short.
- **Tooltips stay inside the window**: a tip now wraps at the width its bubble can really have, long paths break instead of running off, and a tip too tall for the window ends with an ellipsis instead of painting past the bottom edge or cutting every line short.
- **Usage rows never promise a dead click**: an app known only from history, with no live rules to show, no longer acts like a clickable detail row that silently does nothing, and its tip now says plainly that it has not been seen this session.
- **Extreme values stop at the edge**: planted usage days and totals, window geometry at the screen edge and the share and total shown for a row now stop at the largest value instead of overflowing or wrapping round to a small number.

## What's different since 0.5.1

### Changed

- **The window always opens on screen**: Airo now opens centred in the visible work area and checks its position on every show — tray click, second launch, zoom, display or DPI change — pulling itself back onto a real monitor if it ever lands off-screen, instead of reopening in the same unreachable spot forever.
- **A rolled-back version can be retried by hand**: automatic checks still never re-offer a version that failed to start, but **Check for updates** in the ⋯ menu offers it again and Install accepts it, so one bad update can no longer lock out every later try.
- **Update failures reopen Airo first, then tell you**: the previous copy is relaunched before any message appears (unless the traffic engine did not stop, where the message comes first so two copies never divert at once), and the message itself now comes to the front instead of sitting unseen behind other windows while Airo looks windowless.

### Fixed

- **In-app update can no longer strand a windowless process**: installing no longer waits behind unbounded shutdown work — the restore steps get a bounded window, then the swap proceeds and the new copy opens, so the app never sits alive with no window and no tray icon, closable only from Task Manager.
- **A new copy that starts hidden or minimized still proves itself**: the healthy-start proof is now liveness — window created and measurements advancing for a few seconds — instead of requiring painted frames a hidden window cannot produce, so a good update is no longer rolled back for never painting, and the proof no longer gives up after 30 minutes.
- **Close and tray clicks rescue instead of hiding**: closing while already hidden to the tray, or while the tray icon is missing, quits for real; clicking the tray icon while the window is visible but off-screen brings it back on screen instead of hiding it.
- **A killed update recovers cleanly**: the update lock breaks at once when its owner process is dead instead of blocking for three minutes, a missing exe beside a held lock waits and then names the lock instead of running as `Airo-new.exe`, and a kill during rollback restores the previous exe instead of leaving no runnable file.
- **The rollback copy survives until the swap lands**: the previous exe is no longer deleted before the new one is verified in place, an interrupted install puts it back, and updating from a copy named `Airo-new.exe` is refused with a clear message instead of failing mid-swap.
- **Every update step is written to the log**: attempts counted, install landed, healthy confirmed, rollback and block are all recorded in `airo.log`, so a failed update explains itself instead of needing a guess.
- **A maximized window stays maximized**: it is no longer judged off-screen for overhanging the work area by its frame border, so showing it, clicking the tray icon, zooming, or a display/DPI change never un-maximizes it, a tray click hides it like any visible window, and a display change while it is hidden to the tray never surfaces it unprompted.
- **A hand-retried update killed mid-swap still lands**: recovery now tells a manual retry's install journal (verified staged copy beside it) from an interrupted rollback, so the retry installs instead of restoring the old exe or stranding the folder.
- **A slow shutdown cannot write over the new copy**: stop is set before the shutdown joins, and once the install/relaunch is decided — or a bounded restore times out — this copy's state writes, queued commands, filter removals and tweak restores are sealed, so a wedged thread finishing late cannot overwrite the new copy's settings or undo its heal; when the engine did not stop, the message comes before the reopen so two copies never divert traffic at once.
- **Update proof and lock tell the truth**: a copy whose window died no longer confirms itself healthy from a stale handle, the update-lock heartbeat retries transient failures instead of dying and letting a live install be stale-broken, stale locks are broken by handle so a fresh lock can never be stranded aside, and settings saves now really flush their folder to disk.
- **Duplicate launches and stray icons settle quietly**: a second launch that waited through a shutdown signals the copy that won and exits without a false "still closing" error, the tray retry never re-adds its icon behind a quit, a second-launch show request never posts to a destroyed window, and the traffic watchdog can no longer shut down a later session's capture through a reused handle.
- **Window creation failure says so**: if Airo cannot create its window it logs the error and shows a message in the foreground instead of exiting silently, and zoom/minimum-size clamps now use the monitor the window is actually on.

## What's different since 0.5.0

### Changed

- **Tab order follows the screen**: Tab moves top to bottom, left to right through visible controls only, half-clipped rows are no longer Tab stops, and opening or closing a panel seeds focus on the layer underneath.
- **Disabled and unavailable states read true**: disabled buttons look disabled, Focus and Latency Guard stay visible with their state when the engine is off, and Diagnostics says "Cannot verify" in amber instead of showing green when Block is not enforced.
- **Usage covers the whole month**: the budget keeps 31 days so the 31st no longer loses the 1st, the heading says "LAST 31 DAYS", compact columns fit clamped windows, and share percentages never show a false 0 or 100.
- **Labels say what they do**: the tray item is named for the setting it controls, the driver banner speaks plainly with no impossible admin hint, auto-boost tips and state lines never claim "Click to stop" under the overlay, and Latency shows "No replies" plus LOSS when probes stop answering.
- **A duplicate Game Boost plan is never called clean**: if a duplicate power plan cannot be proven deleted, the restore record is kept and retried instead of reporting success, so the plan is never leaked without a record.
- **A staged update link is never trusted**: if `Airo-new.exe` beside the exe is a link instead of a plain file, it is refused and left in place for you to move, never verified, reused or installed.

### Fixed

- **A crash mid-update can no longer strand you without Airo**: a missing exe after an interrupted swap or rollback is recovered from the staged or previous copy, the previous exe is deleted only after the update record lands, and recovery re-decides under the update lock before touching anything.
- **Update records survive damage honestly**: a corrupt or oversize journal is quarantined without overwriting anything and its blocked version is salvaged, a healthy start is never confirmed from an unreadable journal, and the update lock heartbeat can no longer be stolen by a check-then-act race or a future timestamp.
- **Installing and dismissing updates stopped losing state**: a copy-fallback partial exe is recognised, a failed install keeps the waiting offer, the dismiss race is closed, a stable hotfix is no longer hidden by a higher release, and the rollback copy is verified before it is trusted.
- **Mapped IPv6 traffic obeys the rules**: IPv4-mapped IPv6 flows no longer leak past Limit and Block, shared ports cannot steal another app's rule, and flow claims no longer leak or vanish all at once under pressure.
- **The engine always fails open**: a wedged reader or scheduler is caught by an independent watchdog that shuts capture down, joins are bounded so shutdown cannot hang on the engine, a stale Block still drops its held packets in the final flush, and intermittent send failures now trip the breaker instead of only consecutive ones.
- **Planted restore data cannot aim Game Boost**: planted priority and plan lines can no longer raise an app to HIGH, delete your own power plan, or strand you on the high-performance plan, and a failed reset is logged and retried instead of claimed clean.
- **Shutdown restore cannot be undone**: in-flight workers re-check the stop signal inside the tweaks lock, settings persist before anything that can wait, the tweaks lock wait is bounded, and pending unblocks get a final attempt on quit and on session end.
- **Quitting no longer drops commands or hangs**: tray Quit drains queued commands in order, the control thread is joined with a bound, and a clean quit no longer restarts the control thread and re-asserts every Block for ten seconds.
- **The tray icon comes back**: if Explorer refuses the icon after a restart, Airo retries for about 15 seconds instead of giving up after one attempt, and it still refuses to hide while no icon exists.
- **Relaunching during shutdown works**: a second launch while Airo is closing waits and becomes the running copy instead of being swallowed, and update check/download threads survive a panic instead of dying silently.
- **Firewall housekeeping cannot deadlock**: a drifted filter sublayer no longer blocks unblock or remove-all across restarts, partial-block cleanup failures are named in the error, and sweeps cover all layers.
- **Focus shares and Guard load are exact**: Focus fair shares, the 2x weighting and Latency Guard load are computed from the real traffic, and wire versus tunnel bytes are classified correctly.
- **Dialogs work from the keyboard**: dialogs answer Tab and Space, Ctrl+V pastes in the schedule time prompt while type-to-confirm still cannot be pasted, and the update dialog re-seeds focus when its phase changes.
- **Geometry is exact at every size**: the compact scrollbar grab no longer eats the menu button edge, thumb size and contrast are exact, the tab underline is no longer painted over, the profile chip hides instead of starving search, and the update banner grows to four lines with a tooltip when capped.
- **Text stays readable**: every text pair measures at least 4.67:1 contrast, Connections always shows the address, an `.exe` name is never blank, and the detail peak label and budget label say what they count.
- **Data is never silently erased**: kept config lines that overflow are backed up instead of dropped, a UI panic no longer skips the shutdown save, over-cap rules dropped on save are logged and shown once, and a deleted restore point stays deleted across a power cut.
- **Errors are honest**: a declined elevation prompt now shows a message instead of exiting silently, usage-save failures are logged, and the session-end log no longer claims a clean restore when parts failed.
- **Measurement sessions heal themselves**: traffic and name-lookup sessions get unique names and restart after a panic with backoff instead of staying dead until relaunch.

## What's different since 0.4.0

### Added

- **Auto-update**: Airo checks GitHub for a newer release at most once every 6 hours (⋯ menu toggle, on by default), shows the release notes before anything downloads, and installs only on your click after the download matches its SHA-256 checksum — settings, rules and Block filters carry over, Game Boost stays off after the update, and a copy that cannot start rolls back to the previous exe.
- **Waiting update is remembered**: a found update is saved, so the banner returns next time Airo opens without checking again, and the banner now shows a › open affordance beside its ✕.

### Changed

- **Update checks stay fresh**: a waiting update is checked again every 6 hours and by hand from the ⋯ menu, so a newer release or a replaced download replaces the stale offer instead of it sitting there.
- **Later means later**: putting an update off — Later button or the banner's ✕ — reminds you next time Airo opens, even with automatic checks off; never offering a version again is only the dialog's explicit Dismiss.
- **New connections are named faster**: traffic on a fresh port is attributed within about 200 ms instead of waiting out the 2-second socket scan, so short-lived connections no longer slip past a Limit.
- **Limit debt survives toggling**: turning a Limit off and back on resumes its pacer and small-packet lane debt instead of granting a fresh burst.
- **Boost marking is outbound only**: inbound packets are no longer stamped with the priority mark they cannot use.
- **Short windows stop overlapping**: Latency scrolls in order, Usage and Diagnostics cards compress and the chart yields, header tabs and toolbar search shrink instead of painting over the menu or the Focus switch, and the Apps name column keeps readable width at 200% on a small window.
- **Focus ring hugs the exact control**: the switch, app name, banner chevron and tab label — never the whole row, card, banner or tab, and never over text.
- **Update notes page by their own box**: Page Up and Page Down move one notes page with a line of overlap instead of jumping half the window.
- **Docs caught up**: README and SECURITY.md describe the update files, download hosts, checksum rule, exe swap and rollback exactly as built, the ⋯ menu list is complete, and the download-size badge matches the real exe.

### Fixed

- **Update install works on a fresh folder**: installing no longer fails because the staging folder was swept away before the download could start, and folder writability is proven before anything downloads.
- **Later no longer sticks forever**: installing, dismissing or closing a finished offer clears the reminder, so Airo stops checking on every launch.
- **A broken update rolls back instead of looping**: failed starts are counted reliably even when the update record cannot be written, the lock cannot be stolen from a live install, a staged exe left by a crash is recognised as Airo's own, and a copy only counts as healthy after its window paints and measurements advance for two seconds — minimizing it right away no longer burns an attempt.
- **Update dialog stays readable at large text sizes**: the error and at least two lines of release notes stay visible in a clamped window, the progress label is never clipped, text is measured at the width it is drawn, and the notes scrollbar thumb and drag behave in a short box.
- **Checksum and prerelease verdicts are judged in order**: a dismissed, blocked or older release no longer reports a checksum error, two checksum lines no longer refuse a download the release digest proves, and a dismissed prerelease no longer hides an older installable one.
- **Cancel means cancel**: cancelling a check or download cannot be undone by the next flow starting, an oversize update record is kept aside instead of stranding updates, and a failed copy leaves no partial exe behind.
- **A fault can no longer blackhole the machine**: if the traffic engine faults outside its packet loop, the capture closes fail-open instead of staying open and diverting traffic into a dead queue on restart.
- **Tiny first fragments obey the rules**: a datagram split so its first piece is too small to name ports is still attributed, limited or blocked as a whole instead of riding past the engine.
- **Block lands immediately everywhere**: manual Block, applying a profile and removing all rules reach the running engine at once instead of on the next sampler tick, and a port two apps share can no longer take another app's rule through a flow claim.
- **Attribution survives pressure**: the flow-claim table evicts its oldest half instead of wiping every claim and shared-port warning at once, and overflow hand-back no longer clones whole tables in the reader.
- **Fail-open timing is exact**: the watchdog fires before the driver drops queued packets, reader successes no longer mask a broken send path from the breaker, and Windows session end stops the engine and hands held packets back alongside the tweak restore.
- **Firewall housekeeping is clean**: the filter sweep no longer leaks its list buffer, stale-filter repair has no unblocked window, and removing all rules also removes the empty filter group it leaves behind.
- **Measurement survives its own faults**: a panic in the traffic or name-lookup consumer restarts it instead of leaving measurement dead until relaunch.
- **Focus tips told the wrong story**: Boosted apps are protected first; the app in front is protected only when nothing is Boosted.
- **Update badge dot sat on the menu corner**: it is inset inside the button now.

## What's different since 0.3.2

### Added

- **The diagnostics report tells the whole story**: it now starts with its UTC time and carries counted usage for today and the month, the full latency picture (idle, added by load, jitter, loss, router, Guard share), the active profile, schedules holding apps, and the app Focus protects.
- **The budget bar and Usage chart say what is left**: the bar reads used, percent spent and remaining (or how far over), and hovering any day bar names its date with the download/upload split, near-zero days included.
- **The schedule editor works from the keyboard**: Tab and Shift+Tab move through its controls only, Enter or Space presses the focused one, and keyboard focus elsewhere now shows the same tip hovering does, after the same short rest.
- **Searching Apps by state lists just those apps**: "blocked", "limited", "boosted", "closed" (and the button forms) match the state line, and a rule a schedule drives also answers to "schedule".
- **The app list remembers its sort order**: the column and direction save together and return as left, with busiest-first still the first-run default.
- **Ctrl+V and Ctrl+Backspace work like every Windows text box**: search, the Limit rate box and name prompts paste (first line only, bounded, rate box keeps digits) and delete the previous word; type-to-confirm still has to be typed letter by letter.

### Changed

- **Headings, status bar and detail numbers explain themselves**: hovering Apps, Usage and Connections headings, status states, detail tiles and Latency numbers says in plain words what each counts; an empty Connections tab now says why it is empty.
- **Limit rates speak Mbps too**: presets and the rate box show the Mbps equivalent (100 KB/s = 0.8 Mbps), and the budget prompt now says it counts download plus upload.
- **README truth pass**: profiles, tray-close, search matches, menus (all eight ⋯ items), files beside the exe (airo.probe included), keyboard shortcuts, moving Airo, read-only folders, Focus/Guard and ping rules, 64-bit and stated limits are now written down correctly.
- **Dead code removed**: unused code and unused build features are gone, so what ships is only what runs.

### Fixed

- **Profiles restore everything they captured**: schedules, auto-boost, Focus, Latency Guard, the shared Limit rate and per-app rates come back with the rules, and older profiles keep whatever they never captured instead of clearing it.
- **The profile label never lies**: changing rules, schedules, switches or rates after applying a profile ends its label, and saving a name replaces its case-variant twin instead of keeping both.
- **Remove all rules removes all of them**: auto-boost turns off too (named in the confirm), disabled stale block filters are swept, and if the firewall cannot list or remove filters the removals stay queued and keep retrying instead of reading as done.
- **Block no longer leaks**: held Limit packets drop the moment Block lands, ending the rate engine never hands a blocked app its packets back, reader-channel overflow under load drops blocked traffic, and blocking cuts existing connections on startup, profile apply and retry too, not only manual Block.
- **Firewall and driver damage self-heals**: externally deleted or disabled filters are re-asserted, a dead firewall handle reopens, stale or disabled filters are replaced and verified, unblocking deletes only Airo's own filters, and a deleted or quarantined driver file is re-extracted.
- **A busy firewall no longer freezes Airo**: Block changes wait at most two seconds for the filter-engine lock instead of fifteen, fail fast, and stay queued for retry rather than half-applying.
- **Rate changes apply at once**: raising or lowering a Limit rescales the backlog and held packets to the new rate immediately, un-capping flushes held packets, and lowering never stretches waits past the stale-drop point.
- **Ending or faulting the rate engine costs no traffic**: packets already taken from the driver are reinjected when the last Limit/Boost goes away or the scheduler faults, blocked apps excepted, and a failing capture backs off instead of reopening every two seconds forever.
- **A flooded Limit stays paced**: a full debt refuses newcomers uncharged instead of releasing seconds of budget in one burst, and download and upload each hold their own queue room so one direction cannot starve the other.
- **The small-packet lane is exact**: it is sized to the cap, credited per direction, charges the same wire bytes as the pacer, refills without losing fractions, and a full bucket lets one big DNS answer through at a tiny Limit, repaid from the refill.
- **Fragmented traffic is shaped like whole datagrams**: fragments are attributed and paced the same way, and control packets are charged instead of riding free.
- **Unattributable traffic never borrows a rule**: a port whose owner cannot be named, or that two apps share, attributes to neither and passes unshaped; TIME_WAIT leftovers claim nothing, and one connection ending no longer un-attributes the rest of its port.
- **Recycled process IDs cannot steal identity**: name, path and start time come from one handle, kill and priority are proven on the handle acted on, End process re-checks claimed children, and a recycled ID's bytes never land on the previous app.
- **Attribution survives restarts and failures**: flow claims roll back when the engine session ends so a reused port inherits nothing, a socket-table failure keeps the last known attribution instead of wiping it, and DNS-name and flow attribution restart themselves after failure.
- **Measurement sessions restart themselves**: traffic and host-name sessions recover if Windows ends them or they fail at launch, a dead consumer stops its session instead of discarding buffers undrained, and faulting worker threads back off instead of restarting every second forever.
- **Buffer pools grow before events drop**: dropped-event recovery polls once a second regardless of tray state, pools grow on pressure and on loss up to a ceiling, growth follows the ceiling Windows actually granted, never shrinks the pool, and never switches real-time delivery off; the warning clears a minute after drops stop.
- **Diagnostics never claim what is not true**: dropped traffic and name-lookup counters (unknown, not zero, when unanswerable), real host-name state, drift checks for cap amount and stale blocks, flattened fields that cannot forge lines, and redacted paths.
- **Latency numbers cover the time they claim**: the graph holds the last two real minutes, loss is the last 60 seconds, added-by-load no longer fades on a loaded line, ping and jitter weight by real spacing, and a pause over 10 seconds starts measurement fresh.
- **Speeds and graphs read true**: first samples are real instead of fake zero, hidden-window history follows the clock without backdating, ownerless traffic stays unattributed instead of landing on a random app, and Focus caps every background app however many there are.
- **Search finds what is on screen**: Usage search covers every recorded app with shares of the whole 30 days, Connections matches state words and bracketed or expanded IPv6 addresses, and capitals in folders and host names match.
- **One busy app cannot hide the rest**: the Connections cap is shared round-robin so every app keeps its first connections before any app keeps more.
- **End process cannot take down Windows**: logonui and svchost are protected and greyed out, Explorer ends alone without its opened apps, and the guard sits inside the kill path itself, not only in the menu.
- **Keyboard focus is exact**: holding Enter or Space presses once, focus survives scrolling and follows the mouse, Shift+F10/Menu open the focused control's menu at the control, the focus ring hugs the exact control, and stacked panels answer keyboard and hover only on top.
- **Everything sits dead-center**: hero card, tiles, switches, icons, graphs, dots, legends, banner text and Game Boost text center as blocks at 100-200% scaling, stat tiles are truly equal, per-day bars span edge to edge, and faint text clears 4.5:1 contrast on hovered cards.
- **Panels fit and text never clips**: panels fit clamped windows, the schedule summary no longer overlaps buttons at minimum height, confirm text never clips, and grabbing the scrollbar no longer eats the row edge.
- **Copy actually copies**: the diagnostics report, Copy path, Copy address and Copy host name all reach the clipboard (report with Windows line breaks), and a failed copy says so and points at Save report.
- **Planted links are never written through**: config, usage, logs, crash diary, probe, driver and state files refuse symlinks and junctions instead of truncating or reading back whatever they point at, and Open file location runs only the real Explorer.
- **Planted restore points cannot aim Game Boost**: restore lines heal only in the exact recorded shape, can no longer switch or delete power plans or set realtime priority, registry snapshots are type-checked, never create missing keys, duplicates heal, and tweaks never apply unless the restore point saved first.
- **Unreadable files are never erased**: config, usage history and restore points that cannot be read or backed up block saves and stay untouched, backups are written crash-safely, mistyped values change nothing, and unknown or extra-field lines are kept verbatim for downgrade safety.
- **Planted oversize files cannot hang startup**: state files are read under a cap, profile/rule/row counts are capped, a folder at a save's temp name is stepped over, log rotation survives planted folders, and the crash diary rotates past 1 MB like the main log.
- **Rules name only real programs**: System and relative names are kept in the file but never enforced, and UNC rule paths are kept but never enforced either.
- **Startup and shutdown leave nothing stranded**: shutting Windows down restores Game Boost and saves usage without prompting, single-instance squatting fails loudly instead of silently exiting, and the fallback folder comes from the Windows known-folder, never the environment.
- **The usage CSV cannot open as a formula**: app names starting with =, +, - or @ export as plain text, so Excel and Calc show the name instead of running it.
- **Less repeated work every tick**: hovering no longer searches quadratically, and profiles, histories, process records, names and paths are no longer re-copied twice a second when unchanged.
- **Hot paths stop allocating**: sorting compares in place, each speed history is stored once, wire-byte charging shares one remembered place, and the packet engine checks a version counter instead of locking a table per packet.

## What's different since 0.3.1

### Fixed

- **Scrollbar no longer paints over values** in Usage and Diagnostics: both views reserve a scrollbar gutter, and the thumb is wider with a visible track and a proper minimum size.
- **Alignment pass across every view**: usage chart bars reach the card edge exactly, stat tiles sit flush with their cards, the banner dismiss button is centered inside its card, hover bands clear the scrollbar, and empty-state, search and status marks are truly centered.
- **Panels stay inside the window** on small screens: detail, schedule and prompt panels clamp to the body instead of painting over the header or status bar.
- **Tooltips stay inside the window** even for a long spaceless path, and the app detail title strips the extension the same way the Apps list does.

## What's different since 0.3.0

A deep audit of the whole app, then the fixes and the remaster it called for. The theme is the same as always: Airo must never take the machine offline, never strand a system change, and never show a state that is not true.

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

A major step: the engine's honesty and the config's safety were tightened, and Airo gained the four things a per-app network tool is asked for most — schedules, profiles, usage history and a self-check. Version 0.3.0 because the scope is a feature release, not a patch: new views, new config keys, new commands.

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

A full deep audit of every module — user interface, traffic engine, tweaks, registry, persistence — with every finding checked against the code before it was fixed.

### Fixed
- **Turning on Limit or Boost could take the whole PC offline.** With the rate engine running, every packet on the machine passes through it, and the old capture loop could wedge with the capture still open — traffic went in and never came out. The engine is rebuilt around a simple blocking reader plus a scheduler, and it now fails open by design: the driver queues are set with the correct parameters, a watchdog ends the session if the scheduler ever stalls, repeated send failures close the capture at once, and a full queue reinjects instead of dropping. Any engine failure now costs the shaping, never the connection.
- **The power plan's original could be lost.** Applying the Game Boost power plan twice overwrote the saved original with the plan Airo itself had set, so turning it off "restored" High Performance and left the PC on it. The first capture now wins, like every other tweak.
- **Remove all rules could leave blocks behind.** The filter sweep deleted entries while paging through them, which skipped everything past the first page (about 64 blocked apps). It now collects every key first, then deletes.
- **Fragmented IPv4 traffic lost its ports.** A first fragment (offset zero, More-Fragments set) was read as "no ports", so that traffic escaped attribution. Only a nonzero offset means port-less now.
- **Boost marking corrupted IPv6 ECN bits.** The new traffic class took its low bits from the flow label instead of the old ECN. EF still lands; the ECN now survives.
- **A rate edit leaked across views.** Starting a Limit edit and jumping views with Ctrl+1–4 left the edit open in the background: navigation keys died, typed digits went into an invisible buffer, and Enter could commit a rate never seen. Switching views now closes the edit.
- **Half-scrolled rows answered clicks above the list.** Row and card hit regions were pushed unclipped while painting was clipped: clicks on the column headings' lower edge were swallowed by the row below, and a mostly-hidden Game Boost card could be toggled by clicking the intro text. Hit regions are now clipped to the visible list, like the paint.
- **Session totals reset** for an app that had been closed for a minute and ran again. Totals are cumulative for the whole run now; only zero-byte entries age out.
- **The latency baseline adapted up far too slowly** after a route or VPN change (0.1% per probe — a quarter of an hour of phantom "added by load"). It now rises at 1% per probe and re-baselines in about a minute.
- **Latency Guard kept old cuts across Focus sessions.** Its ring and multiplier now reset when Focus turns off, so a new session starts from a clean budget.
- **A hand-edited config could crash startup.** A malformed unicode token in a saved path made the hex decoder slice a character in half and panic. Decoding is byte-based now, and an empty path token is rejected instead of becoming a phantom rule.
- **The Router tile kept its last value** after the default gateway went away. No gateway, no router reading.
- **Tweak restore points could be silently lost** when Airo runs from a read-only folder: tweaks applied with no snapshot saved, so a crash left them in place forever. They now fall back to %LOCALAPPDATA%\Airo, and a total failure is written to the log.
- **Adapter off-values are written in the driver's declared type.** A numeric property used to get a string "0", which the driver ignored while Airo's read-back still passed.
- **End process re-verifies identity at kill time.** A pid recycled between the match and the kill is no longer terminated by mistake.
- **Quitting mid-tweak could leave the tweak applied.** The control thread is now drained and joined before the restore-everything pass runs.
- **Traffic and name sessions stop** when their consumer cannot open, instead of running undrained until exit.
- **Size races are retried** when reading the registry and the socket/adapter tables, instead of failing or reading as empty for a cycle.
- **A second launch in the startup gap** could exit without showing the running window. The show event now exists before the instance mutex.

## 0.1.0

First release. Airo is a per-app internet priority app for Windows 10 and 11: one portable exe that lives in the tray and keeps its settings beside itself. Two full debugging passes went into this build before it shipped — every thread and hot path traced, with a focus on wasted work, accuracy and standard behaviour.

- The icon's mark sits at the exact centre of its tile (it was drawn 38 px low), and the same icon is used everywhere: the exe file, Explorer, Task Manager, the taskbar, the window and the tray.

### Fixed
- **Focus could starve apps for good.** Each background app was capped at the speed it had just measured, and a capped app always measures its cap, so it could never speed up again; an app at 0 B/s got no cap at all. Shares are now max-min fair with headroom, sum exactly to the budget, never go to zero, and leave room for every app to grow.
- **Focus protected Airo itself.** While you looked at Airo's window, Airo counted as "the app you are using" and the game behind it was capped. Airo is now ignored; the last app you used stays protected.
- **Blocked apps could become impossible to unblock.** They dropped off the list a minute after going quiet. Every app with a saved rule now stays listed, marked Closed when it is not running.
- **Block didn't cut existing connections.** The firewall only stops new ones; open IPv4 TCP connections are now reset too.
- **Blocked apps got a moment of network access at every start.** Startup removed all filters and then re-added them; now only stale filters are removed.
- **The rate engine wiped saved rules.** If the driver failed to load even once (antivirus, a pending update), every Boost and Limit rule and Focus was permanently erased. Rules are now kept, and rows say "Boost paused · rate controls are off".
- **The engine could spin a CPU core** when the driver kept failing right after opening; it now backs off.
- **Limits leaked through the small-packet lane.** Small packets and DNS skipped the pacer entirely, so an app made of small packets (games, calls) ignored a low limit. They still skip the queue but now count toward the limit.
- Quitting from a menu destroyed the window while its own handler was still using it; quitting is now posted.
- Two threads saving settings at once shared one temp file.
- Adapter tweaks restored after a crash took effect only at the next reboot; the adapter is now restarted right away.
- If traffic measurement failed to start or stopped, the Apps list sat empty and said "no network activity yet". Now a banner explains why.

### Faster
- The engine deep-copied the whole socket table on every pass of its packet loop (every batch and every 50 ms). It now swaps a shared pointer only when the table changes.
- Per packet, the engine copied the app's path string and scanned the rule lists; it now uses shared keys and one hash lookup.
- Blocks alone no longer load the packet driver and route every packet on the machine through it: the firewall already enforces them.
- The window repaints only when there is new data, not on every timer tick.
- The snapshot is published as one shared pointer instead of being deep-copied by the UI on every paint and every click.
- The router lookup (all adapters plus the route table) is cached for 30 s instead of being repeated every few seconds.
- The trace session flushes every 250 ms instead of every second, so speeds follow reality without one-second bursts.
- The flow tracker's process cache no longer grows forever.

### More accurate
- Kernel traffic (pid 4: file sharing, some updates) is listed as "System", so the rows add up to the header totals.
- Totals use the same decimal units as speeds (1 KB = 1000 B); values never show four digits ("1000 KB/s" becomes "1.00 MB/s").
- The log uses readable UTC timestamps instead of raw seconds.

### Interface
- Tooltips on every control, explaining what it does and its state (for example "Limited to 100 KB/s each way. Click to remove.").
- A ⋯ menu in the header: keep running in the tray, reset zoom, open Airo's folder, remove all rules (confirmed) and quit. Quit used to be reachable only from the tray.
- The Apps count shows how many apps have rules.
- System has no actions (it is not a file the firewall can match).

### Code
- The policy builder moved into the pure core with tests; budget, units and timestamp logic gained tests (51 in total).
- Host builds are warning-free; Windows builds pass `clippy --all-targets -D warnings`.

### Interface
- **Simpler layout** — the view tabs moved into the header beside the live totals, freeing a whole row; a slim status bar replaces the footer and says in words what Airo is doing ("Focus on Steam · others share 250 KB/s").
- **Quieter rows** — one row per app with its icon, name, speeds, session total and a 24-second activity graph. A second line appears only when the app has a state (Boosted, Limited to 100 KB/s each way, Blocked, Focus share, Closed); ".exe" is dropped from names.
- **Three actions and a menu** — Boost, Limit and Block stay on each row; everything else lives behind "⋯" (or right-click): Show connections, Open file location, Copy path, End process.
- **Safer kill** — End process now always asks first, naming the app; the old one-click ✕ beside Block is gone.
- **Rows hold still under the pointer** — the list no longer reorders while you aim, so a click can't land on an app that just slid into place.
- **Limit in one field** — the five preset buttons became a single "Limit [100 KB/s ▾]" field: click to type, ▾ for presets (50 KB/s to 10 MB/s, each shown in readable units).
- **Search** — type anywhere on Apps or Connections to start searching; each view keeps its own search; a clear (✕) button; Esc clears.
- **Connections** — host names first with the address beside them, TCP state when it is not plain Established, click an app to show only that app, right-click to copy an address or name.
- **Latency** — ping in large type with its grade and a plain verdict ("Great for gaming, calls and streaming"), a row of Idle / Added by load / Jitter / Loss / Router, and a graph of the last two minutes that scrolls with time and fills the window.
- **Game Boost** — calmer cards, "Applying…" while Windows works, and the reason when a tweak fails.
- **Keyboard** — Ctrl+1…4 jump to a view, Shift+Tab goes back, Page Up/Down, Home and End scroll.
- Antialiased rounded controls and dots; glows removed; one accent.
- Empty states that explain what to expect.

### Accuracy
- Header totals count wire traffic only, so VPN traffic is no longer counted twice.
- An app's session total no longer drops when one of its processes exits, and traffic that arrives just after a process exits still counts for its app.
- Speeds of an app that went quiet or closed now fall to zero instead of freezing at their last value for a minute.
- Jitter is measured between samples of the same test server; it used to measure the distance between different servers.
- The latency graph puts every server's samples on one scale (no more saw-tooth), and lost probes break the line instead of being bridged.
- A newly swapped-in test server could read as 0 ms ping and an A+ grade until it answered; it now waits for real replies.
- Packet loss covers the last minute, not the whole session.
- "Under load" marks on the graph now work with Focus off too.
- Ping uses the system's millisecond reading to correct the timer instead of capping it half a millisecond low.
- The router ping targets the default route of the adapter in use.
- Host names now appear for IPv4 connections (the DNS client reports them as mapped IPv6 addresses, which never matched) and for IPv6 connections (address formats didn't match); a name seen by any app is used when the app's own lookup was not seen.
- Rate engine attribution: flow addresses from the packet driver are byte-reversed host order and never matched packets; sockets bound to 0.0.0.0 or "::" (most UDP apps, dual-stack apps) now attribute too.
- Turning the Latency Guard off now really gives Focus its full budget back.
- Apps with equal values (every idle app) keep a stable order.

### Fixed
- The rate engine re-issued an overlapped read on every timeout, stacking reads into one buffer with an OVERLAPPED that had gone out of scope; one read is now kept in flight and cancelled cleanly on shutdown.
- The engine policy was rebuilt from hash-map order and looked "changed" on every tick; it is now canonical.
- Turning a Game Boost tweak on or off froze the window for seconds (the UI and sampler waited on the tweak lock during the adapter restart).
- Re-applying a tweak after a failed restore could overwrite the saved original values.
- Adapter tweaks never saw the driver's own option labels (they are registry values, not subkeys), and an option without a "Disabled" choice could be written to "0"; such options are now left alone.
- Adapter restart treated a failed device-key open as success.
- App icons could be destroyed while the window still drew them.
- Icons were fetched without COM initialized on the worker thread.
- Launching without elevation could start nothing: the elevated copy found the exiting copy's single-instance lock and quit.
- The tray icon vanished when the portable exe was moved, never came back after Explorer restarted, and right-click opened its menu twice.
- Double-click on a row toggled Boost even when the clicks were meant for another button.
- Touchpad scrolling with small steps did nothing.
- Hover stayed lit after the pointer left the window.
- At high zoom the minimum window size could exceed the screen.
- The rate field accepted some non-digit characters as digits.
- Clipboard memory leaked when copying failed.
- Engine shapers of apps that were no longer limited were kept forever.

### Added
- **Speed sparklines** — every app row now carries a 24-second mini graph of its total rate, violet while boosted, otherwise the dominant direction's color. Trends at a glance, no extra clicks.
- **Full column sorting** — DOWN, UP, LINKS and NAME all sort the Apps list now (click the header again to reverse); the comparator is one pure, tested function.
- **Search everywhere** — the search box now lives on the Connections view too, filtering by app, remote name, address or protocol; the Apps search also matches full paths. Ctrl+F focuses it wherever you are.
- **Keyboard navigation** — Tab cycles the four views; Up/Down arrows scroll the active list; editors keep their keys.
- **Live counts** — the toolbar shows how many apps (or connections) are being watched.
- **Calibrated latency graph** — quarter gridlines and a top-right scale label so the line has units; the idle baseline is dashed; samples under load draw 2px.
- **Latency readout** — jitter, loss and router hop in one line beside the verdicts.
- **Clickable boost cards** — the whole Game Boost card toggles now, not just the switch; cards light up on hover.
- **Row hover** — Apps rows highlight under the cursor; right click works across the whole row, not just the name column.
- **Smarter empty states** — "No apps match “x”" when a filter is active instead of the plain empty-list message.
- **Rounded window corners** on Windows 11 (ignored gracefully on 10), on top of the existing dark title bar.

### Changed
- Deeper charcoal + violet theme with a single elevation scale (background < row < panel < hover) and hairline borders; segmented pill tabs replace the underline strip; buttons, toggles, presets and the banner (now with a severity bar) were restyled to match.

### Fixed
- Row icons no longer go blank after the process cache passes 256 apps: the cache empties safely — a handle is only ever used inside the paint that fetched it, and rows re-fetch every paint.
- Unconnected UDP sockets (remote 0.0.0.0:0) no longer show as fake "connections"; they still count as links and still attribute engine traffic.
- The shutdown path no longer calls DestroyWindow on a window that the quit path already destroyed.

### Added
- **Live per-app view** — apps using the network right now, with smooth per-app download and upload speeds, session totals and open-link counts. Speeds come from a private ETW session on the kernel network provider; loopback is excluded and VPN legs are counted once.
- **Boost** — an app's traffic goes first and is marked for expedited forwarding (DSCP EF).
- **Limit** — cap an app to a set rate in KB/s, uploads and downloads, with a global rate and quick presets.
- **Block** — cut an app from the network entirely via persistent Windows Filtering Platform filters keyed by app path; survives restarts.
- **Kill** — end an app and its child processes, with a two-step confirm and a protected-system list.
- **Focus mode** — while one app is boosted (or the foreground app is protected), every other background app shares one capped budget, split by measured demand.
- **Latency view** — live round-trip, idle baseline, extra delay and a grade, with a sample graph and Gaming / Calls / Streaming verdicts.
- **Latency Guard** — while Focus is on, automatically trims the background budget when load inflates ping, and restores it when the line is clean.
- **Connections view** — where each app is talking, with resolved names (per-app DNS), protocol, ports and age; filter to a single app.
- **Game Boost** — five reversible system tweaks: adapter power saving, interrupt moderation, Game DVR, power plan and app priority. Each is snapshotted first, applied, read back from Windows, and restored to the exact original on failure, on toggle-off, and on quit; a crash is healed on the next launch.
- **Tray** — minimize and close to tray, left-click toggle, right-click menu (open, minimize-to-tray, remove all rules, quit); single-instance with show-on-second-launch.
- Flat slate + violet interface, fixed-width number slots, computed layout, virtual scrolling, double-buffered painting, per-monitor DPI awareness.
- **Zoom** — Ctrl+mouse wheel, Ctrl+plus and Ctrl+minus scale the whole interface from 80% to 200% (Ctrl+0 resets); the level is remembered between runs and combines with the screen's own DPI scaling.
- Footer brand icons render exactly as drawn: the Telegram plane is a cut-out inside its circle, and samples taken under load are marked in violet on the latency graph, matching its caption.
- Fixed a crash when opening Game Boost at high zoom: the rows' switches carry an empty label, and an empty text buffer's pointer is the dangling address 2, which the Windows text draw reads even at length zero. Empty text is now skipped, as it draws nothing anyway.
- Fixed names overlapping in the Apps and Connections lists: when the list is scrolled, the first row is shifted up by the scroll remainder and painted straight over the column headers. Rows are now clipped to the list area. The Connections columns also keep every slot on narrow windows — the remote column used to vanish entirely.
- App logos are crisp now: rows used the shell's 16x16 small icon, stretched over 50 pixels at high zoom. They now come from the shell's 48x48 extra-large list, with the 32x32 icon as fallback.
- Footer credit © 2026 iK4w4 with Telegram and GitHub buttons.

### Notes
- Rate controls (Boost, Limit, Focus, Guard) use an embedded signed packet driver, isolated in one module. If the driver cannot load, the app runs fully without it and those controls are hidden; Block, Kill, monitoring, Latency, Connections and Game Boost still work.
- If the app ever crashes, it writes what happened to airo-crash.log beside the exe before it goes down.
- Requires administrator rights (requested at launch).
