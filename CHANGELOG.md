# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).


## [4.3.0]

### Added
- A `requires` entry's `outputFile` names the file the require writes inside `outputDirectory` instead of `<serviceName>.yaml` ([sanrs-1013](https://github.com/paxel/sanshain-rs/issues/27)).

### Changed
- Two `requires` entries that write the same file are refused when `sanshain.yaml` is read, naming both; before, the later one overwrote the earlier ([sanrs-1013](https://github.com/paxel/sanshain-rs/issues/27)).

### Security
- Updated `serde_json` to 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659).

---

Historical changes have been moved to [OLDER_CHANGES.md](OLDER_CHANGES.md).
