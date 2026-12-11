# Older Changes

This file contains historical changelog entries for sanshain-rs.
For recent changes, see [CHANGELOG.md](CHANGELOG.md).

## [4.3.0] - 2026-12-08

### Added
- A `requires` entry's `outputFile` names the file the require writes inside `outputDirectory` instead of `<serviceName>.yaml` ([sanrs-1013](https://github.com/paxel/sanshain-rs/issues/27)).

### Changed
- Two `requires` entries that write the same file are refused when `sanshain.yaml` is read, naming both; before, the later one overwrote the earlier ([sanrs-1013](https://github.com/paxel/sanshain-rs/issues/27)).

### Security
- Updated `serde_json` to 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659).

## [4.2.0] - 2026-12-03

### Added
- The catalog push sends the build's Sanshain tag (`--tag`, `SANSHAIN_TAG`): Sanshain Service 2.20.0 keeps the push in that sanshain-branch instead of the present day; an older service gets the push again without it, with a warning ([sanrs-1011](https://github.com/paxel/sanshain-rs/issues/24)).
- A require that Sanshain Service answers with `X-Sanshain-Upgrade` prints the proposal under an alert cat; a strict build does not fail on it. The library offers `Client::take_upgrades` ([sanrs-1012](https://github.com/paxel/sanshain-rs/issues/25)).
- `cargo sanshain upgrade` moves the pinned versions in `sanshain.yaml` to the newest ones none of the required endpoints breaks in, and a deprecated endpoint to its named replacement; it keeps comments and formatting and commits nothing. Needs Sanshain Service 2.20.0; the library offers `Client::upgrade_plan` and `apply_yaml_moves` ([sanrs-1012](https://github.com/paxel/sanshain-rs/issues/25)).

## [4.1.0] - 2026-12-02

### Added
- A provide sends the git branch it was built from (`--branch`, `SANSHAIN_BRANCH`, else the CI runner or the repository's git `HEAD`) and the target branch of its pull or merge request; the library offers `GitBranches` and `Client::with_git_branches` ([sanrs-1010](https://github.com/paxel/sanshain-rs/issues/22)).
- Every require sends the hash of the `requires` section, so Sanshain Service 2.18.0 numbers the Consumer's require-set versions; the library offers `Config::requires_hash` and `Client::with_requires_hash` ([sanrs-1010](https://github.com/paxel/sanshain-rs/issues/22)).
- A service before 2.18.0 that refuses the branch or the hash gets the call again without it, with a warning ([sanrs-1010](https://github.com/paxel/sanshain-rs/issues/22)).

### Internal
- ureq 3.5.0 → 3.5.2, serde-saphyr 2.0.0 → 2.2.0, clap 4.6.7 → 4.6.10, anyhow 1.0.104 → 1.0.105 and 38 indirect crates, all within the declared ranges; the fuzz crate's lockfile likewise ([sanrs-1009](https://github.com/paxel/sanshain-rs/issues/20)).
- Workflow actions: paxel/gates v1.2.0 → v1.4.1, ossf/scorecard-action v2.5.0 → v2.6.0, github/codeql-action v4.39.3 → v4.39.5 ([sanrs-1009](https://github.com/paxel/sanshain-rs/issues/20)).

## [4.0.1] - 2026-11-20

### Added
- The release on GitHub carries both crates as `.crate` files, the files crates.io holds, with a CycloneDX SBOM of the source, a build provenance attestation and its Sigstore bundle; `gh attestation verify <file> -R paxel/sanshain-rs` checks a download ([sanrs-1005](https://github.com/paxel/sanshain-rs/issues/14)). The library and the subcommand behave as in 4.0.0.

## [4.0.0] - 2026-11-10

### Added
- `autoGa: true` in `sanshain.yaml` makes a provide GA whenever the build declares trunk or a tag; `SANSHAIN_GA=false` keeps a build a snapshot. The library resolves it with `Stability::resolve` and exposes it as `Config::auto_ga`.
- `annotations` in `sanshain.yaml` travel with provide, require, bundle and catalog push, their `{{NAME}}` placeholders filled from `--set NAME=value` or `SANSHAIN_SET_NAME` (needs Sanshain Service 2.13.0 or later); the library offers `fill_annotations` and `Client::with_annotations`.

### Breaking Changes
- Library: `Config` has new public fields (`auto_ga`, `annotations`), so code that builds a `Config` must be adapted.

### Changed
- A missing or broken `sanshain.yaml` (unreadable, invalid YAML, 1.x fields, failed validation) under `--best-effort` or `SANSHAIN_BEST_EFFORT` prints the error, then `Continuing (best effort)`, and exits 0, now without the `Warning loading config:` prefix. `SANSHAIN_STRICT=true` makes it fail also with best effort, and under best effort a file that does not validate no longer fails over unknown fields because of its own `strict: true`; its own `bestEffort` still does not count. Without best effort a missing file fails, naming it, as before.

### Fixed
- `apiType: grpc` is read as `proto` on provides and requires, as the other clients read it: a require goes to `/require/grpc` and is saved as `.proto`; the spelling was refused as an invalid `sanshain.yaml`.
- Best effort works the same in provide, require and catalog: a missing URL fails under strict also with best effort, and a failed provide no longer stops the next `provides` entry.
- A `403` on provide or retire names the releaser role only when the service refused for want of it; any other `403`, such as a read-only token's, shows the service's message alone.
- An empty `SANSHAIN_URL` counts as unset, so `sanshainUrl` from `sanshain.yaml` is used; it hid the configured URL and failed with "missing 'sanshainUrl'".
- The library's crate docs say 4.x and name `sanshain.yaml` as the configuration source; they said 2.x and `[package.metadata.sanshain]`.
- The release, CI and security workflows pin every action to a full commit SHA; they referenced tags and branches.

## [3.2.0] - 2026-10-25

### Changed
- Requires Rust 1.89 (was 1.85).
- `sanshain.yaml` is read with serde-saphyr, the YAML reader of Sanshain Service 2.12; merge keys (`<<: *anchor`) now work, so `requires` entries can share settings through an anchor.
- Dependencies updated, among them ureq 3; requests behave as before (no proxy from the environment, 30 second connect timeout, at most 5 redirects).

### Security
- rustls-webpki 0.103.16 and webpki-roots 1.0.11: the distrusted emSign intermediates are no longer accepted (RUSTSEC-2026-0381, RUSTSEC-2026-0382).
- The unmaintained `unsafe-libyaml` is gone (RUSTSEC-2024-0449).

## [3.1.0] - 2026-10-21

### Added
- `cargo sanshain provide` sends the origin of the build: `--build-url` and `--change-url` default to the runner's own variables on GitHub Actions, GitLab CI and Jenkins (overridden by `SANSHAIN_BUILD_URL` / `SANSHAIN_CHANGE_URL`), plus `--tickets` / `SANSHAIN_TICKETS` and `--note` / `SANSHAIN_NOTE`; the library exposes it as `Origin` and `Client::with_origin`. Sanshain Service 2.9.0 and later stores it with the version and shows it as "why".

## [3.0.0] - 2026-10-16

### Added
- `cargo sanshain catalog` pushes the Backstage `catalog-info.yaml` named by the new `catalogInfo` field in `sanshain.yaml` and prints the resources Sanshain recorded; a `--trunk` build updates the main graph as well as the dev graph. A file Sanshain cannot read records nothing and is printed as a warning, exiting 0 (failing under strict mode). The library offers the same as `Client::catalog`.
- `catalog` requires Sanshain Service 2.4.0; all other commands work with any 2.x service.
- Strict mode (`strict: true` in `sanshain.yaml` or `SANSHAIN_STRICT=true`): missing configuration fails the command instead of warning and skipping.
- Best effort (`bestEffort: true`, `SANSHAIN_BEST_EFFORT=true` or `--best-effort`): a failed call is printed as a warning and the command exits 0.
- `format: openapi` on an `apiType: asyncapi` requires entry downloads the pinned channels as an OpenAPI document under the same file name; needs Sanshain Service 2.4.0.
- A field in `sanshain.yaml` that no Sanshain client knows (a typo such as `catalogInf`) is reported once per run with the puzzled cat and ignored; under strict mode it fails the command.

### Changed
- Relative paths in `sanshain.yaml` (`file`, `outputDirectory`, `catalogInfo`) resolve against the directory containing `sanshain.yaml`, not the working directory.
- A missing `serviceName`, or no `provide`/`provides` or `requires` entries for the command at hand, now warns and exits 0 instead of failing; strict mode restores the failure.
- Declaring both trunk and a tag (`--trunk`/`SANSHAIN_TRUNK` and `--tag`/`SANSHAIN_TAG`) no longer fails: it prints `trunk and tag are mutually exclusive - this build is recorded in neither` and sends neither; strict mode fails instead. In the library, `Stream::resolve` and `Stream::resolve_with` return the stream together with that warning instead of an error.
- Every warning Sanshain sends with a response (the `Sanshain-Warning` header, e.g. for an unknown sanshain-branch) is printed as `warning: <text>`, one line per warning; under strict mode it fails the command with `strict: Sanshain warned: <text>`, even with best effort. The library collects them for `Client::take_warnings`.
- `SANSHAIN_GA` and `SANSHAIN_TRUNK` ignore surrounding whitespace, so ` true ` switches them on like `true`, `TRUE` or `1`.

### Security
- Updated `rustls` to 0.23.46 (RUSTSEC-2026-0285, RUSTSEC-2026-0346, RUSTSEC-2026-0348) and `anyhow` to 1.0.104 (RUSTSEC-2026-0190).

### Breaking Changes
- Library: `Config::service_name` is now an `Option<String>`, and `Config` has new public fields (`strict`, `best_effort`, `catalog_info`, `unknown_fields`), so code that reads or builds a `Config` must be adapted.
- Library: `Stream::resolve` and `Stream::resolve_with` return `(Stream, Option<&str>)` instead of a `Result`.

## [2.0.0] - 2026-08-14

### Added
- The `sanshain` library and the `cargo sanshain` subcommand, speaking Sanshain Service 2.x, configured by the shared `sanshain.yaml` (`serviceName`, `sanshainUrl`, a `provide` mapping or `provides` list, and `requires`).
- `cargo sanshain provide` publishes each configured OpenAPI, AsyncAPI or proto spec under the version declared in the file itself (`info.version` or the `// sanshain-version:` marker), with line endings normalized to LF.
- Every provide is a snapshot; `--ga` or `SANSHAIN_GA=true` publishes an immutable GA version instead.
- `cargo sanshain require` downloads the endpoints of each `requires` entry, pinned to an exact `version`, into its `outputDirectory`; several endpoints arrive as one bundled specification.
- `--trunk` / `SANSHAIN_TRUNK` and `--tag` / `SANSHAIN_TAG` declare which dependency graph a build's provides and requires belong to; declaring both fails before any request.
- A `provides` entry marked `retired: true` retires that API family on the next `provide` instead of publishing it.
- AsyncAPI provides print the harvested subscriptions, with drift or a missing publisher shown as warnings.
- The server URL comes from `SANSHAIN_URL` or `sanshainUrl`, and `SANSHAIN_TOKEN` is sent as a bearer token.
- Configuration is validated before any request: removed 1.x fields (`branch`, `timeout`, `baseVersion`, `releaseBranches`, `stability`, `spec_id`, `api_key`, `service_url`), a missing pin, a pin that is not a version, and an entry without endpoints fail with a hint.
- Failures name their fix: a `409` prints the server's proposed version, a `403` names the `releaser` role, unknown (`404`) and absent (`410`) pins are told apart, and a pre-2.0 server is reported as such.
