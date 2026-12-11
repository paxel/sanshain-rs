# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).


## [4.4.0]

### Added
- A provide that Sanshain Service 2.22.0 refuses as `breaking_without_major` or `immutable_ga` prints the service's compatibility report after the error: every change that breaks, and for OpenAPI how to keep the old endpoint; the provide still fails ([sanrs-1014](https://github.com/paxel/sanshain-rs/issues/29)).
- `cargo sanshain compatibility` prints the compatibility report of every provided spec without providing it, and fails when a provide would be refused; an older service gets one warning. The library offers `Client::compatibility_report` ([sanrs-1014](https://github.com/paxel/sanshain-rs/issues/29)).

### Internal
- Rust 1.100.0 → 1.100.1.
- Workflow actions: paxel/gates v1.4.1 → v1.6.1; tests and scans run on pull requests, a release can be tagged on a green pull request ([sanrs-1015](https://github.com/paxel/sanshain-rs/issues/30)).

---

Historical changes have been moved to [OLDER_CHANGES.md](OLDER_CHANGES.md).
