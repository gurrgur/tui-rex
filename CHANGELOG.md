# Changelog

## 0.2.0

First release with prebuilt binaries for Linux and macOS (x86_64 and arm64).

### Added

- `--list-commands` lists the command IDs that `[keys]` can bind, with their shortcuts.
- `-S` and `REX_SERVER` also accept a plain socket path, a percent-encoded `unix://` path and `tcp://host:port`.

### Fixed

- A failed first connection shows the error instead of "Restoring" forever.
- An unreachable server is no longer mistaken for one that needs pairing.
- After a reconnect, you return to the tab you were viewing rather than the one from startup.
- Malformed server addresses are rejected at startup.
- `--session` says so when the session does not exist.

### Changed

- Unknown config settings give a warning at startup and in `--check`.
- Removed the `push_theme_to_server` setting, which had no effect.

## 0.1.0

Tagged without a release.
