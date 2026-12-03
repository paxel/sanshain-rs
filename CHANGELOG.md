# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).


## [4.2.0]

### Added
- The catalog push sends the build's Sanshain tag (`--tag`, `SANSHAIN_TAG`): Sanshain Service 2.20.0 keeps the push in that sanshain-branch instead of the present day; an older service gets the push again without it, with a warning ([sanrs-1011](https://github.com/paxel/sanshain-rs/issues/24)).
- A require that Sanshain Service answers with `X-Sanshain-Upgrade` prints the proposal under an alert cat; a strict build does not fail on it. The library offers `Client::take_upgrades` ([sanrs-1012](https://github.com/paxel/sanshain-rs/issues/25)).
- `cargo sanshain upgrade` moves the pinned versions in `sanshain.yaml` to the newest ones none of the required endpoints breaks in, and a deprecated endpoint to its named replacement; it keeps comments and formatting and commits nothing. Needs Sanshain Service 2.20.0; the library offers `Client::upgrade_plan` and `apply_yaml_moves` ([sanrs-1012](https://github.com/paxel/sanshain-rs/issues/25)).

---

Historical changes have been moved to [OLDER_CHANGES.md](OLDER_CHANGES.md).
