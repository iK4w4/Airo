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
  page, and check the SHA-256 printed there.
- Airo stores its data as plain files next to the exe: settings,
  rules, profiles and schedules (`airo.cfg`), Game Boost restore
  points (`airo-tweaks.bak`), usage history (`airo-usage.txt`),
  logs (`airo.log`, `airo-crash.log`, with one older copy of
  each) and, when you save them, a CSV export
  (`airo-usage.csv`) and a diagnostics report
  (`airo-diagnostics.txt`). These files contain app names and
  file paths from your PC. Anyone who can read that folder can
  read them, and anyone who can write to it can change them.
- The packet driver used by the rate controls is embedded in the
  exe and covered by its own license in `licenses/`.
