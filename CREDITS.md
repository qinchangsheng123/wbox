# Credits / third-party provenance

As of 2026-12-14 (P20 audit), no third-party source code has been copied into
WBOX-RS. This file records the reference projects that were read for design
review so the license boundary is auditable.

- **Lucent-Obsidian** (MIT) — https://github.com/Ayoub-Yone/Lucent-Obsidian
  Referenced for the `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` sentinel design
  (`crates/lucent-core/src/win32/sentinel.rs`). P20 only compared architecture
  and did not copy code; no attribution requirement is triggered for copied
  snippets because none were copied.
- **Argus** (AGPL-3.0-or-later) — https://github.com/Ray-lea/Argus
  Read-only idea reference. No code was copied; AGPL code must not be ported.
- **WinRust** (closed source) — https://winrust.com/
  Behavior reference only; no source exists and nothing was downloaded or
  installed.

This public snapshot includes only the credits; internal research and audit notes are kept private.
