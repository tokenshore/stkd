# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Install through npm (`npm install -g stkd-cli`), pip (`pip install stkd-cli`) and Homebrew (`brew install neul-labs/tap/stkd`).
- Expanded documentation site, `CONTRIBUTING.md`, `SECURITY.md` and `AGENTS.md`.

### Changed

- The project moved to the `tokenshore` organization.
- Crate metadata now declares the MIT license, matching `LICENSE`.

### Fixed

- Untracking a branch no longer drops the links between its parent and children.

### Security

- Webhook signatures are now validated by the server.

## [0.1.0] - 2026-05-07

### Added

- First release of the `gt` CLI for stacked diffs on GitHub and GitLab, compatible with Graphite's command names.
- Stack commands: `create`, `log`, `up`/`down`, `restack`, `submit --stack`, `sync`, `land --stack`, `modify`, plus `continue`/`abort` for rebase conflicts and `undo`.
- Interactive terminal UI (`gt tui`).
- Prebuilt binaries for Linux x86_64, macOS arm64 and Windows x86_64.

[Unreleased]: https://github.com/tokenshore/stkd/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/tokenshore/stkd/releases/tag/v0.1.0
