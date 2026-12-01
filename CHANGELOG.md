# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).


## [4.1.0]

### Added
- A provide sends the git branch it was built from (`--branch`, `SANSHAIN_BRANCH`, else the CI runner or the repository's git `HEAD`) and the target branch of its pull or merge request; the library offers `GitBranches` and `Client::with_git_branches` ([sanrs-1010](https://github.com/paxel/sanshain-rs/issues/22)).
- Every require sends the hash of the `requires` section, so Sanshain Service 2.18.0 numbers the Consumer's require-set versions; the library offers `Config::requires_hash` and `Client::with_requires_hash` ([sanrs-1010](https://github.com/paxel/sanshain-rs/issues/22)).
- A service before 2.18.0 that refuses the branch or the hash gets the call again without it, with a warning ([sanrs-1010](https://github.com/paxel/sanshain-rs/issues/22)).

### Internal
- ureq 3.5.0 → 3.5.2, serde-saphyr 2.0.0 → 2.2.0, clap 4.6.7 → 4.6.10, anyhow 1.0.104 → 1.0.105 and 38 indirect crates, all within the declared ranges; the fuzz crate's lockfile likewise ([sanrs-1009](https://github.com/paxel/sanshain-rs/issues/20)).
- Workflow actions: paxel/gates v1.2.0 → v1.4.1, ossf/scorecard-action v2.5.0 → v2.6.0, github/codeql-action v4.39.3 → v4.39.5 ([sanrs-1009](https://github.com/paxel/sanshain-rs/issues/20)).

---

Historical changes have been moved to [OLDER_CHANGES.md](OLDER_CHANGES.md).
