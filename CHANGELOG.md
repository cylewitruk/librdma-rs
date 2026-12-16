# Changelog

Changes to `librdma-rs` and `librdma-sys`, which are released together.

## [Unreleased]

## [0.2.0](https://github.com/cylewitruk/librdma-rs/compare/v0.1.0...v0.2.0) - 2026-12-16

### Changed

- reuse registration lookups when posting tracked requests ([#7](https://github.com/cylewitruk/librdma-rs/pull/7))
- reduce completion queue polling overhead and prefetch received data ([#6](https://github.com/cylewitruk/librdma-rs/pull/6))

## [0.1.0](https://github.com/cylewitruk/librdma-rs/releases/tag/v0.1.0) - 2026-12-01

### Added

- add librdma-sys bindings and librdma-rs safe wrappers

### Changed

- Initial commit
