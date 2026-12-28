# Security

## Reporting a vulnerability

Message [@AskKawaBot](https://t.me/AskKawaBot) on Telegram with what
you found and how to reproduce it. You will get an answer, and a
fixed build if the report checks out.

Please don't open a public issue for a vulnerability that could be
used against other people's machines before a fix is out.

## Notes

- Airo runs as administrator by design (firewall, traffic
  measurement and system tweaks need it), so treat the exe like any
  other admin tool: only run builds from this repository's Releases
  page, and check the SHA-256 printed there. Keep it in a folder
  only you can write to: anyone who can write to that folder can
  replace the exe or its update files, and the next launch runs
  them as administrator.
- Airo stores its data as plain files next to the exe: settings,
  rules, profiles and schedules (`airo.cfg`), Game Boost restore
  points (`airo-tweaks.bak`), usage history (`airo-usage.txt`),
  logs (`airo.log`, `airo-crash.log`, with one older copy of
  each), the packet driver extracted on first use (`engine/`,
  a DLL and a SYS), and, when you save them, a CSV export
  (`airo-usage.csv`) and a diagnostics report
  (`airo-diagnostics.txt`). A config or usage file that could not
  be read is kept beside the new one as `airo.cfg.bak` or
  `airo-usage.txt.bak`. These files contain app names and file
  paths from your PC. Anyone who can read that folder can read
  them, and anyone who can write to it can change them. Two
  things can also live under `%LOCALAPPDATA%\Airo\` instead:
  the Game Boost restore points (`airo-tweaks.bak`, when the
  exe folder is read-only) and the extracted packet driver
  (`engine\`, when beside the exe will not take it) — the
  known-folder path Windows reports is used, never an
  environment variable, and a junction planted at that folder
  is never followed. If Airo cannot learn its own folder, it
  reads, writes and deletes nothing in the working folder it
  inherited: a settings file planted there is never obeyed,
  and settings saving stays blocked instead.
- Auto-update (on by default, switchable in the ⋯ menu) makes
  exactly two kinds of request, both plain HTTPS on port 443 to
  an exact host allowlist — `api.github.com`, `github.com`,
  `objects.githubusercontent.com` and
  `release-assets.githubusercontent.com` — and every redirect is
  checked against the same list before it is followed. Like
  other Windows apps, the request goes through your Windows
  proxy settings when you have a proxy configured. The check
  asks GitHub for this repository's public release list, naming
  only Airo and its version. Nothing downloads until you click
  **Install**; then the plain `Airo.exe` release asset is
  downloaded and must match the SHA-256 checksum published with
  the release — no checksum, or a mismatch, and the download is
  thrown away, never installed.
- Installing swaps only the exe: settings, usage, tweaks, logs
  and `engine/` are untouched. The verified download is staged
  beside the exe (`Airo-new.exe`, in `Airo-update/` while it
  downloads), the swap is journalled in `airo-update.txt`, and
  the previous exe is kept as `Airo.exe.old` (with an
  `Airo.exe.old.marker` proving it is Airo's own) until the new
  copy has started cleanly; if it cannot, Airo rolls back to the
  previous exe and keeps the failed one aside as
  `Airo.exe.failed`. An unreadable journal is kept aside as
  `airo-update.txt.corrupt`, and `airo-update.lock` exists while an update step runs; one
  left behind by a killed step is broken once its holder is
  proven gone — an empty lock, from a kill in the moment it
  was created, after a short wait instead of the full stale
  window. A waiting offer is remembered in
  `airo-update.offer`, failed starts fall back to
  `airo-update.attempts` if the journal cannot be written, and
  `airo-update.new.marker` proves a staged exe is Airo's own. The journal records the exe's own
  path and the staged file's path (hex-encoded, but plain to
  anyone who can read the folder), and `Airo.exe.old` is a full
  copy of the previous program.
- The packet driver used by the rate controls is embedded in the
  exe and covered by its own license in `licenses/`.
