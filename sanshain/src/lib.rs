//! Client library for the Sanshain Service: **provide** full API specifications
//! (OpenAPI, AsyncAPI, gRPC/Proto) under a producer-declared version, and
//! **require** pinned endpoint snippets.
//!
//! Compatibility: **sanshain 4.x speaks Sanshain Service 2.x.** Only
//! [`Client::catalog`] needs Sanshain Service 2.4.0 or later, annotations
//! ([`Client::with_annotations`]) need 2.13.0 or later, and the git branches
//! ([`Client::with_git_branches`]) and the require-set hash
//! ([`Client::with_requires_hash`]) 2.18.0 or later; an older service gets
//! the call again without what it refuses.
//!
//! Configuration lives in `sanshain.yaml`, the same file every other Sanshain
//! client reads.
//!
//! The spec version is never configured here — it lives in the spec file itself
//! (`info.version` for OpenAPI/AsyncAPI, a `// sanshain-version:` comment for
//! proto). Every provide declares a stability: `snapshot` by default, `ga` only
//! via the explicit switch (`SANSHAIN_GA=true` or the CLI's `--ga`), or with
//! `autoGa: true` on a build that declares trunk or a tag (see
//! [`Stability::resolve`]).

use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use thiserror::Error;

/// Environment variable that switches provides to GA stability (`true` or `1`).
pub const GA_ENV_VAR: &str = "SANSHAIN_GA";
/// Environment variable overriding the configured Sanshain server URL.
pub const URL_ENV_VAR: &str = "SANSHAIN_URL";
/// Environment variable carrying the API token (sent as `Authorization: Bearer`).
pub const TOKEN_ENV_VAR: &str = "SANSHAIN_TOKEN";
/// Environment variable declaring this build as the trunk stream's (`true` or `1`).
pub const TRUNK_ENV_VAR: &str = "SANSHAIN_TRUNK";
/// Environment variable naming the sanshain-branch this build belongs to.
pub const TAG_ENV_VAR: &str = "SANSHAIN_TAG";
/// Environment variable turning "warn and skip" on missing configuration into
/// a failure (`true` or `1`); overrides `strict` in `sanshain.yaml` when set.
pub const STRICT_ENV_VAR: &str = "SANSHAIN_STRICT";
/// Environment variable turning failed calls into warnings (`true` or `1`);
/// overrides `bestEffort` in `sanshain.yaml` when set.
pub const BEST_EFFORT_ENV_VAR: &str = "SANSHAIN_BEST_EFFORT";

/// Environment variable naming where this build ran (part of its [`Origin`]).
pub const BUILD_URL_ENV_VAR: &str = "SANSHAIN_BUILD_URL";
/// Environment variable naming the pull or merge request behind this build.
pub const CHANGE_URL_ENV_VAR: &str = "SANSHAIN_CHANGE_URL";
/// Environment variable listing the ticket ids this build closes, comma-separated.
pub const TICKETS_ENV_VAR: &str = "SANSHAIN_TICKETS";
/// Environment variable carrying one line of intent for this provide.
pub const NOTE_ENV_VAR: &str = "SANSHAIN_NOTE";
/// Environment variable naming the git branch this build was built from
/// (see [`GitBranches`]).
pub const BRANCH_ENV_VAR: &str = "SANSHAIN_BRANCH";

/// Prefix of the environment variables filling annotation placeholders:
/// `SANSHAIN_SET_ID` fills `{{ID}}` when no `--set ID=…` does.
pub const SET_ENV_PREFIX: &str = "SANSHAIN_SET_";

/// The default configuration file name, in the project root.
pub const CONFIG_FILE: &str = "sanshain.yaml";

/// The response header through which Sanshain reports something worth a build
/// warning — an unknown sanshain-branch, an unreadable catalog. It may appear
/// several times, one warning per header line. See [`Client::take_warnings`].
pub const WARNING_HEADER: &str = "Sanshain-Warning";

/// What [`Stream::resolve`] reports for a build declaring both trunk and a tag.
pub const TRUNK_AND_TAG_WARNING: &str =
    "trunk and tag are mutually exclusive - this build is recorded in neither";

#[derive(Error, Debug)]
pub enum Error {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    /// A provide/require the server refused; the message is fully formatted.
    #[error("{0}")]
    Api(String),
    /// The server answered, but it is a pre-2.0 Sanshain instance.
    #[error("{0}")]
    WrongServer(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Which of exactly two states a stored version is in. Declared by the caller
/// on every provide; never part of the version string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stability {
    Snapshot,
    Ga,
}

impl Stability {
    pub fn as_str(self) -> &'static str {
        match self {
            Stability::Snapshot => "snapshot",
            Stability::Ga => "ga",
        }
    }
}

impl std::fmt::Display for Stability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether a `SANSHAIN_*` boolean switch is on: `true` or `1`, trimmed and
/// case-insensitive. Anything else — including unset — is off.
pub fn is_switch_on(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        let v = v.trim();
        v.eq_ignore_ascii_case("true") || v == "1"
    })
}

/// Resolves a switch that `sanshain.yaml` can also set (`strict`,
/// `bestEffort`): an explicit flag turns it on; otherwise a set, non-empty
/// environment variable decides, either way; otherwise the configured value.
pub fn resolve_switch_with(flag: bool, env: Option<&str>, configured: bool) -> bool {
    if flag {
        return true;
    }
    match env {
        Some(value) if !value.is_empty() => is_switch_on(Some(value)),
        _ => configured,
    }
}

/// Resolves the stability of a provide: the explicit `--ga` flag or
/// `SANSHAIN_GA=true` switch to GA; everything else is a snapshot. Knows
/// nothing of `autoGa`; see [`Stability::resolve`] for the full rule.
pub fn resolve_stability(ga_flag: bool) -> Stability {
    resolve_stability_with(ga_flag, std::env::var(GA_ENV_VAR).ok().as_deref())
}

/// [`resolve_stability`] with the environment value passed in (testable).
pub fn resolve_stability_with(ga_flag: bool, ga_env: Option<&str>) -> Stability {
    Stability::resolve_with(ga_flag.then_some(true), ga_env, false, false)
}

impl Stability {
    /// The stability of a provide; the first of these that is set decides:
    ///
    /// 1. the explicit GA flag, `true` or `false` (`None` when not given);
    /// 2. [`GA_ENV_VAR`] when it is not blank, read like every switch
    ///    ([`is_switch_on`]), so an explicit `false` counts;
    /// 3. `autoGa: true` ([`Config::auto_ga`]) on a build that declares a
    ///    stream — trunk, a tag, or both;
    /// 4. otherwise [`Stability::Snapshot`].
    ///
    /// There is no branch detection: the pipeline declares the stream (see
    /// [`Stream`]), so only its protected trunk and release builds become GA.
    /// Resolve the stream first; a build declaring both trunk and a tag
    /// resolves to [`Stream::None`] with a warning but still declared one.
    pub fn resolve(ga_flag: Option<bool>, auto_ga: bool, stream_declared: bool) -> Stability {
        Stability::resolve_with(
            ga_flag,
            std::env::var(GA_ENV_VAR).ok().as_deref(),
            auto_ga,
            stream_declared,
        )
    }

    /// [`Stability::resolve`] with the environment value passed in (testable).
    pub fn resolve_with(
        ga_flag: Option<bool>,
        ga_env: Option<&str>,
        auto_ga: bool,
        stream_declared: bool,
    ) -> Stability {
        let env = ga_env.filter(|value| !value.trim().is_empty());
        let ga = match (ga_flag, env) {
            (Some(flag), _) => flag,
            (None, Some(value)) => is_switch_on(Some(value)),
            (None, None) => auto_ga && stream_declared,
        };
        if ga {
            Stability::Ga
        } else {
            Stability::Snapshot
        }
    }
}

/// What the pipeline knows about why a provide runs: where the build ran, the
/// pull or merge request behind it, the tickets it closes and one line of
/// intent. Sanshain stores it with the version (the latest provide that carries
/// any of it wins; a byte-identical re-provide only fills an empty one).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Origin {
    pub build_url: Option<String>,
    pub change_url: Option<String>,
    pub tickets: Vec<String>,
    pub note: Option<String>,
}

/// The explicit values a pipeline passed for an [`Origin`] (CLI flags).
#[derive(Debug, Clone, Default)]
pub struct OriginFlags<'a> {
    pub build_url: Option<&'a str>,
    pub change_url: Option<&'a str>,
    pub tickets: Option<&'a str>,
    pub note: Option<&'a str>,
}

impl Origin {
    /// The origin of this build from the flags and the process environment;
    /// see [`Origin::resolve_with`].
    pub fn resolve(flags: &OriginFlags<'_>) -> Origin {
        Origin::resolve_with(flags, |name| std::env::var(name).ok())
    }

    /// An explicit flag first, then [`BUILD_URL_ENV_VAR`] / [`CHANGE_URL_ENV_VAR`] /
    /// [`TICKETS_ENV_VAR`] / [`NOTE_ENV_VAR`], and for the build and change URL
    /// the runner's own variables on GitHub Actions, GitLab CI and Jenkins.
    /// Tickets and the note are human intent and never come from the runner.
    /// Nothing is read from git; the branches are [`GitBranches`].
    pub fn resolve_with(flags: &OriginFlags<'_>, env: impl Fn(&str) -> Option<String>) -> Origin {
        let build_url = first(&[
            flags.build_url.map(str::to_string),
            env(BUILD_URL_ENV_VAR),
            runner_build_url(&env),
        ]);
        let change_url = first(&[
            flags.change_url.map(str::to_string),
            env(CHANGE_URL_ENV_VAR),
            runner_change_url(&env),
        ]);
        let note = first(&[flags.note.map(str::to_string), env(NOTE_ENV_VAR)]);
        let mut tickets: Vec<String> = Vec::new();
        if let Some(list) = first(&[flags.tickets.map(str::to_string), env(TICKETS_ENV_VAR)]) {
            for id in list.split(',').map(str::trim).filter(|id| !id.is_empty()) {
                if !tickets.iter().any(|t| t == id) {
                    tickets.push(id.to_string());
                }
            }
        }
        Origin {
            build_url,
            change_url,
            tickets,
            note,
        }
    }

    /// Whether the origin says nothing.
    pub fn is_empty(&self) -> bool {
        self.build_url.is_none()
            && self.change_url.is_none()
            && self.tickets.is_empty()
            && self.note.is_none()
    }

    /// Adds the known fields to a provide payload; unknown ones stay absent,
    /// since the server refuses explicit nulls.
    fn apply_to_payload(&self, map: &mut serde_json::Map<String, Value>) {
        if let Some(url) = &self.build_url {
            map.insert("build_url".to_string(), Value::String(url.clone()));
        }
        if let Some(url) = &self.change_url {
            map.insert("change_url".to_string(), Value::String(url.clone()));
        }
        if !self.tickets.is_empty() {
            map.insert(
                "tickets".to_string(),
                Value::Array(self.tickets.iter().cloned().map(Value::String).collect()),
            );
        }
        if let Some(note) = &self.note {
            map.insert("note".to_string(), Value::String(note.clone()));
        }
    }
}

/// What a provide prints when an older service refused the origin and the
/// provide was repeated without it.
pub const ORIGIN_DROPPED_WARNING: &str =
    "Sanshain Service before 2.9.0 does not take the build's origin; providing without it";

/// Whether a `422` body names one of the origin fields as unknown.
pub(crate) fn origin_field_refused(body: &str) -> bool {
    ["build_url", "change_url", "tickets", "note"]
        .iter()
        .any(|field| body.contains(&format!("unknown field `{field}`")))
}

/// The git branch a build was built from and the branch its pull or merge
/// request targets, sent with a provide beside the [`Origin`] (Sanshain
/// Service 2.18.0 or later; see [`Client::with_git_branches`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitBranches {
    pub branch: Option<String>,
    pub target_branch: Option<String>,
}

impl GitBranches {
    /// The branches of this build from the flag, the process environment and,
    /// as the last resort, the git `HEAD` of the current directory; see
    /// [`GitBranches::resolve_with`] and [`git_head`].
    pub fn resolve(flag: Option<&str>) -> GitBranches {
        GitBranches::resolve_with(
            flag,
            |name| std::env::var(name).ok(),
            || std::env::current_dir().ok().and_then(|dir| git_head(&dir)),
        )
    }

    /// The source branch: the explicit flag first, then [`BRANCH_ENV_VAR`],
    /// then the runner's own variables (GitHub Actions `GITHUB_HEAD_REF` on a
    /// pull request, else `GITHUB_REF_NAME`; GitLab CI
    /// `CI_MERGE_REQUEST_SOURCE_BRANCH_NAME`, else `CI_COMMIT_REF_NAME`;
    /// Jenkins `CHANGE_BRANCH`, else `BRANCH_NAME`), and only when none names
    /// one, `git_head`. The target branch comes from the runner alone
    /// (`GITHUB_BASE_REF`, `CI_MERGE_REQUEST_TARGET_BRANCH_NAME`,
    /// `CHANGE_TARGET`).
    pub fn resolve_with(
        flag: Option<&str>,
        env: impl Fn(&str) -> Option<String>,
        git_head: impl FnOnce() -> Option<String>,
    ) -> GitBranches {
        let branch = first(&[
            flag.map(str::to_string),
            env(BRANCH_ENV_VAR),
            env("GITHUB_HEAD_REF"),
            env("GITHUB_REF_NAME"),
            env("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME"),
            env("CI_COMMIT_REF_NAME"),
            env("CHANGE_BRANCH"),
            env("BRANCH_NAME"),
        ])
        .or_else(|| first(&[git_head()]));
        let target_branch = first(&[
            env("GITHUB_BASE_REF"),
            env("CI_MERGE_REQUEST_TARGET_BRANCH_NAME"),
            env("CHANGE_TARGET"),
        ]);
        GitBranches {
            branch,
            target_branch,
        }
    }

    /// Whether neither branch is known.
    pub fn is_empty(&self) -> bool {
        self.branch.is_none() && self.target_branch.is_none()
    }

    /// Adds the known branches to a provide payload; unknown ones stay absent.
    fn apply_to_payload(&self, map: &mut serde_json::Map<String, Value>) {
        if let Some(branch) = &self.branch {
            map.insert("git_branch".to_string(), Value::String(branch.clone()));
        }
        if let Some(target) = &self.target_branch {
            map.insert(
                "git_target_branch".to_string(),
                Value::String(target.clone()),
            );
        }
    }
}

/// The branch git has checked out in `dir`, read from `HEAD` in the
/// repository's git directory: `dir` or the closest parent holding `.git` is
/// the work tree, and a `.git` file (a linked work tree, a submodule) names
/// the git directory in its `gitdir:` line. No git process runs. A detached
/// `HEAD`, a directory outside a repository or an unreadable file give
/// `None`, without a warning.
pub fn git_head(dir: &Path) -> Option<String> {
    let start = std::path::absolute(dir).ok()?;
    for work_tree in start.ancestors() {
        let dot_git = work_tree.join(".git");
        if dot_git.is_dir() {
            return branch_in(&dot_git);
        }
        if dot_git.is_file() {
            let line = first_line(&dot_git)?;
            let git_dir = line.strip_prefix("gitdir:")?.trim();
            return branch_in(&work_tree.join(git_dir));
        }
    }
    None
}

/// The branch `HEAD` of a git directory names; `None` for a detached `HEAD`.
fn branch_in(git_dir: &Path) -> Option<String> {
    let head = first_line(&git_dir.join("HEAD"))?;
    first(&[head.strip_prefix("ref: refs/heads/").map(str::to_string)])
}

/// The first line of a file, trimmed; `None` for an unreadable file.
fn first_line(file: &Path) -> Option<String> {
    let content = fs::read_to_string(file).ok()?;
    Some(content.lines().next().unwrap_or("").trim().to_string())
}

/// What a provide prints when an older service refused the git branches and
/// the provide was repeated without them.
pub const GIT_BRANCH_DROPPED_WARNING: &str =
    "Sanshain Service before 2.18.0 does not take the git branch; providing without it";

/// Whether a `422` body names `git_branch` or `git_target_branch` as unknown.
pub(crate) fn git_branch_field_refused(body: &str) -> bool {
    body.contains("unknown field `git_branch`")
        || body.contains("unknown field `git_target_branch`")
}

/// What a require prints, once per [`Client`], when an older service refused
/// the require-set hash and the call was repeated without it.
pub const REQUIRES_HASH_DROPPED_WARNING: &str =
    "Sanshain Service before 2.18.0 does not take the require-set hash; requiring without it";

/// Whether a refusal names `requires_hash` as the unknown field.
pub(crate) fn requires_hash_field_refused(body: &str) -> bool {
    body.contains("unknown field `requires_hash`")
}

/// The first value that is not blank, trimmed.
fn first(values: &[Option<String>]) -> Option<String> {
    values
        .iter()
        .flatten()
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .map(str::to_string)
}

fn present(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// Where this build ran, from the runner's own variables.
fn runner_build_url(env: &impl Fn(&str) -> Option<String>) -> Option<String> {
    if let (Some(server), Some(repo), Some(run)) = (
        present(&env("GITHUB_SERVER_URL")),
        present(&env("GITHUB_REPOSITORY")),
        present(&env("GITHUB_RUN_ID")),
    ) {
        return Some(format!("{server}/{repo}/actions/runs/{run}"));
    }
    first(&[env("CI_JOB_URL"), env("BUILD_URL")])
}

/// The pull or merge request this build belongs to, from the runner's own variables.
fn runner_change_url(env: &impl Fn(&str) -> Option<String>) -> Option<String> {
    if let (Some(server), Some(repo), Some(git_ref)) = (
        present(&env("GITHUB_SERVER_URL")),
        present(&env("GITHUB_REPOSITORY")),
        present(&env("GITHUB_REF")),
    ) && let Some(number) = git_ref
        .strip_prefix("refs/pull/")
        .and_then(|rest| rest.split('/').next())
        .filter(|n| !n.is_empty())
    {
        return Some(format!("{server}/{repo}/pull/{number}"));
    }
    if let (Some(project), Some(iid)) = (
        present(&env("CI_MERGE_REQUEST_PROJECT_URL")),
        present(&env("CI_MERGE_REQUEST_IID")),
    ) {
        return Some(format!("{project}/-/merge_requests/{iid}"));
    }
    first(&[env("CHANGE_URL")])
}

/// Where Sanshain stores an [`Annotation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationScope {
    /// Stored with the provided version; sent on a provide only.
    Version,
    /// Stored with the system; sent on every call naming it except a retire.
    System,
}

impl AnnotationScope {
    pub fn as_str(self) -> &'static str {
        match self {
            AnnotationScope::Version => "version",
            AnnotationScope::System => "system",
        }
    }
}

/// One `annotations` entry of `sanshain.yaml`: a named value Sanshain shows
/// with the provided version or with the system. As configured, its value may
/// hold `{{NAME}}` placeholders; [`fill_annotations`] fills them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Annotation {
    pub scope: AnnotationScope,
    pub name: String,
    pub value: String,
}

impl Annotation {
    fn to_json(&self) -> Value {
        json!({ "scope": self.scope.as_str(), "name": self.name, "value": self.value })
    }
}

/// What [`fill_annotations`] made of the configured entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilledAnnotations {
    /// The entries whose placeholders were all filled, in file order.
    pub annotations: Vec<Annotation>,
    /// One warning per entry left out, naming it and its first unfilled
    /// placeholder. The command prints them, and fails under strict mode,
    /// before any request.
    pub warnings: Vec<String>,
}

/// Fills the placeholders of the configured annotations from `--set NAME=value`
/// pairs and the process environment; see [`fill_annotations_with`].
pub fn fill_annotations(declared: &[Annotation], sets: &[(String, String)]) -> FilledAnnotations {
    fill_annotations_with(declared, sets, |name| std::env::var(name).ok())
}

/// [`fill_annotations`] with the environment passed in (testable).
///
/// A placeholder is `{{NAME}}` with NAME of ASCII letters, digits and `_`;
/// anything else between double braces (`{{ A }}`, `{{a-b}}`, `{{}}`) is
/// literal text. Its value is the last `--set NAME=…` pair for NAME, else the
/// environment variable `SANSHAIN_SET_NAME` (exact case); it counts as filled
/// only when that value is not empty — an empty `--set` does not fall through
/// to the environment. An entry with any unfilled placeholder is left out with
/// a warning; the others are kept.
pub fn fill_annotations_with(
    declared: &[Annotation],
    sets: &[(String, String)],
    env: impl Fn(&str) -> Option<String>,
) -> FilledAnnotations {
    let flag = |name: &str| {
        sets.iter()
            .rev()
            .find(|(set, _)| set == name)
            .map(|(_, value)| value.clone())
    };
    let mut filled = FilledAnnotations::default();
    for entry in declared {
        match fill_placeholders(&entry.value, flag, &env) {
            Ok(value) => filled.annotations.push(Annotation {
                value,
                ..entry.clone()
            }),
            Err(missing) => filled.warnings.push(format!(
                "annotation '{}' left out: {{{{{missing}}}}} is not set (--set {missing}=… or {SET_ENV_PREFIX}{missing})",
                entry.name
            )),
        }
    }
    filled
}

/// Fills every `{{NAME}}` of `template`: the flag first, else the
/// environment variable `SANSHAIN_SET_NAME`. The error is the first
/// placeholder without a non-empty value.
fn fill_placeholders(
    template: &str,
    flag: impl Fn(&str) -> Option<String>,
    env: impl Fn(&str) -> Option<String>,
) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let Some((before, from_braces)) = rest.split_at_checked(start) else {
            break;
        };
        out.push_str(before);
        // `from_braces` starts with "{{"; `next` starts at the second brace.
        let next = from_braces.strip_prefix('{').unwrap_or(from_braces);
        let inner = next.strip_prefix('{').unwrap_or(next);
        let placeholder = inner.split_once("}}").filter(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        match placeholder {
            Some((name, after)) => {
                let value = match flag(name) {
                    Some(value) => Some(value),
                    None => env(&format!("{SET_ENV_PREFIX}{name}")),
                };
                match value.filter(|value| !value.is_empty()) {
                    Some(value) => out.push_str(&value),
                    None => return Err(name.to_string()),
                }
                rest = after;
            }
            // Not a placeholder: the first brace is text, and the scan
            // goes on from the second, as a regex search would.
            None => {
                out.push('{');
                rest = next;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// What a call prints, once per [`Client`], when an older service refused the
/// annotations and the call was repeated without them.
pub const ANNOTATIONS_DROPPED_WARNING: &str =
    "Sanshain Service before 2.13.0 does not take annotations; sending without them";

/// Whether a refusal names `annotations` as the unknown field. Matched
/// exactly: the refusals of 2.9–2.12 list every field they know after
/// "expected one of", so the bare word is not enough.
pub(crate) fn annotations_field_refused(body: &str) -> bool {
    body.contains("unknown field `annotations`")
}

/// Which dependency graph a build's calls belong to: trunk, a named
/// sanshain-branch, or neither.
///
/// The stream is a property of the invocation, not of the repository, so it is
/// declared by the pipeline (`--trunk` / [`TRUNK_ENV_VAR`], `--tag` /
/// [`TAG_ENV_VAR`]) rather than committed to `sanshain.yaml`. A developer's
/// laptop and the trunk CI job build the same checkout, and the trunk pin store
/// is last-writer-wins — inferring the stream would let a local build overwrite
/// what CI recorded.
///
/// Trunk and a tag are mutually exclusive, so this type cannot hold both; a
/// build declaring both resolves to [`Stream::None`] with a warning.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Stream {
    /// The build speaks for no graph — the default.
    #[default]
    None,
    /// The build maintains the main graph.
    Trunk,
    /// The build updates one sanshain-branch's graph.
    Tag(String),
}

impl Stream {
    /// The stream declared by a pipeline, preferring an explicit flag over the
    /// environment.
    ///
    /// Reads [`TRUNK_ENV_VAR`] and [`TAG_ENV_VAR`]; see [`Stream::resolve_with`]
    /// for the testable form.
    pub fn resolve(trunk_flag: bool, tag: Option<&str>) -> (Stream, Option<&'static str>) {
        Stream::resolve_with(
            trunk_flag,
            tag,
            std::env::var(TRUNK_ENV_VAR).ok().as_deref(),
            std::env::var(TAG_ENV_VAR).ok().as_deref(),
        )
    }

    /// [`Stream::resolve`] with the environment values passed in.
    ///
    /// A build declaring both trunk and a tag is recorded in neither graph:
    /// the graph is informational and never fails a build, so this resolves
    /// to [`Stream::None`] together with [`TRUNK_AND_TAG_WARNING`] — for the
    /// caller to print, and to fail on under strict mode.
    pub fn resolve_with(
        trunk_flag: bool,
        tag: Option<&str>,
        trunk_env: Option<&str>,
        tag_env: Option<&str>,
    ) -> (Stream, Option<&'static str>) {
        let trunk = trunk_flag || is_switch_on(trunk_env);
        let tag = tag
            .or(tag_env)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);

        match (trunk, tag) {
            (true, Some(_)) => (Stream::None, Some(TRUNK_AND_TAG_WARNING)),
            (true, None) => (Stream::Trunk, None),
            (false, Some(tag)) => (Stream::Tag(tag), None),
            (false, None) => (Stream::None, None),
        }
    }

    /// The sanshain-branch this build belongs to, if any.
    pub fn tag(&self) -> Option<&str> {
        match self {
            Stream::Tag(tag) => Some(tag),
            _ => None,
        }
    }

    /// Whether this build speaks for the trunk stream.
    pub fn is_trunk(&self) -> bool {
        matches!(self, Stream::Trunk)
    }

    /// The stream as require query parameters — empty when nothing is declared,
    /// since the server defaults `trunk` to false and treats an absent `tag` as
    /// "no branch".
    fn query_params(&self) -> Vec<(&'static str, &str)> {
        match self {
            Stream::None => Vec::new(),
            Stream::Trunk => vec![("trunk", "true")],
            Stream::Tag(tag) => vec![("tag", tag.as_str())],
        }
    }

    /// Adds the stream to a provide payload. Absent fields rather than explicit
    /// nulls: the payload denies unknown shapes and defaults these itself.
    fn apply_to_payload(&self, map: &mut serde_json::Map<String, Value>) {
        match self {
            Stream::None => {}
            Stream::Trunk => {
                map.insert("trunk".to_string(), Value::Bool(true));
            }
            Stream::Tag(tag) => {
                map.insert("tag".to_string(), Value::String(tag.clone()));
            }
        }
    }
}

impl std::fmt::Display for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stream::None => f.write_str("none"),
            Stream::Trunk => f.write_str("trunk"),
            Stream::Tag(tag) => write!(f, "branch '{tag}'"),
        }
    }
}

/// The API type of a provide/require entry. `grpc` is read as `proto`, the
/// spelling of the service's routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiType {
    #[default]
    OpenApi,
    AsyncApi,
    #[serde(alias = "grpc")]
    Proto,
}

impl ApiType {
    pub fn as_str(self) -> &'static str {
        match self {
            ApiType::OpenApi => "openapi",
            ApiType::AsyncApi => "asyncapi",
            ApiType::Proto => "proto",
        }
    }

    fn provide_path(self) -> &'static str {
        match self {
            ApiType::OpenApi => "/provide",
            ApiType::AsyncApi => "/provide/asyncapi",
            ApiType::Proto => "/provide/grpc",
        }
    }

    fn require_path(self) -> &'static str {
        match self {
            ApiType::OpenApi => "/require",
            ApiType::AsyncApi => "/require/asyncapi",
            ApiType::Proto => "/require/grpc",
        }
    }

    fn payload_key(self) -> &'static str {
        match self {
            ApiType::OpenApi => "openapi_yaml",
            ApiType::AsyncApi => "asyncapi_yaml",
            ApiType::Proto => "proto_content",
        }
    }

    fn file_extension(self) -> &'static str {
        match self {
            ApiType::OpenApi | ApiType::AsyncApi => "yaml",
            ApiType::Proto => "proto",
        }
    }

    /// Where the version lives in a spec file of this type.
    fn version_slot(self) -> &'static str {
        match self {
            ApiType::OpenApi | ApiType::AsyncApi => "info.version",
            ApiType::Proto => "the // sanshain-version: marker",
        }
    }
}

impl std::fmt::Display for ApiType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One specification this project publishes. The version is read from the spec
/// file by the server (`info.version` / `// sanshain-version:`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvideEntry {
    pub file: PathBuf,
    #[serde(default)]
    pub api_type: ApiType,
    /// This project no longer provides the family — retire the capability
    /// instead of publishing.
    ///
    /// Deleting the entry would say nothing: Sanshain cannot tell a dropped
    /// protocol from a pipeline that merely stopped running, so absence leaves
    /// the capability, graph edges and contracts in place. Keeping the entry and
    /// marking it retired is the explicit act. See [`Client::retire`].
    #[serde(default)]
    pub retired: bool,
}

/// One endpoint/channel/RPC of a requires entry.
#[derive(Debug, Clone, Deserialize)]
pub struct Endpoint {
    pub method: String,
    pub path: String,
}

/// One dependency on another service, pinned to an exact version.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequireEntry {
    pub service_name: String,
    #[serde(default)]
    pub api_type: ApiType,
    pub version: String,
    pub output_directory: PathBuf,
    pub endpoints: Vec<Endpoint>,
    /// The format to receive the snippet in, when it differs from the API
    /// type's own. Only [`RequireFormat::OpenApi`] for an AsyncAPI entry.
    #[serde(default)]
    pub format: Option<RequireFormat>,
    /// `outputFile`: the name of the file the require writes inside
    /// `outputDirectory`, used as written. Without it the file is
    /// `<serviceName>.yaml` (`.proto` for proto).
    #[serde(default)]
    pub output_file: Option<String>,
}

impl RequireEntry {
    /// The file a require of this entry writes.
    fn output_path(&self) -> PathBuf {
        match &self.output_file {
            Some(name) => self.output_directory.join(name),
            None => self.output_directory.join(format!(
                "{}.{}",
                self.service_name,
                self.api_type.file_extension()
            )),
        }
    }
}

/// A format a requires entry can ask the server to convert its snippet to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequireFormat {
    /// An AsyncAPI snippet as an OpenAPI document (its message schemas), for
    /// OpenAPI code generators. Needs Sanshain Service 2.4.0 or later.
    OpenApi,
}

impl RequireFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            RequireFormat::OpenApi => "openapi",
        }
    }
}

/// Configuration from `sanshain.yaml` in the project root (see [`CONFIG_FILE`]).
#[derive(Debug, Clone)]
pub struct Config {
    pub sanshain_url: Option<String>,
    /// The name this project provides and requires as. Absent is not a parse
    /// error: a command warns and skips without it, or fails under `strict`.
    pub service_name: Option<String>,
    pub provides: Vec<ProvideEntry>,
    pub requires: Vec<RequireEntry>,
    /// `strict` from `sanshain.yaml`: missing configuration fails instead of
    /// warning and skipping. See [`STRICT_ENV_VAR`].
    pub strict: bool,
    /// `bestEffort` from `sanshain.yaml`: failed calls become warnings. See
    /// [`BEST_EFFORT_ENV_VAR`].
    pub best_effort: bool,
    /// `catalogInfo`: the project's Backstage `catalog-info.yaml`, pushed by
    /// [`Client::catalog`].
    pub catalog_info: Option<PathBuf>,
    /// `autoGa` from `sanshain.yaml`: a provide is GA whenever the build
    /// declares trunk or a tag, unless the GA switch says otherwise. See
    /// [`Stability::resolve`].
    pub auto_ga: bool,
    /// `annotations`: the entries as written, placeholders unfilled. See
    /// [`fill_annotations`] and [`Client::with_annotations`].
    pub annotations: Vec<Annotation>,
    /// Fields no Sanshain client knows, as paths in file order
    /// (`provides[1].verison`). Parsing ignores them; see [`puzzled_cat`].
    pub unknown_fields: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawConfig {
    sanshain_url: Option<String>,
    service_name: Option<String>,
    provide: Option<ProvideEntry>,
    #[serde(default)]
    provides: Vec<ProvideEntry>,
    #[serde(default)]
    requires: Vec<RequireEntry>,
    #[serde(default)]
    strict: bool,
    #[serde(default)]
    best_effort: bool,
    catalog_info: Option<PathBuf>,
    #[serde(default)]
    auto_ga: bool,
    annotations: Option<Vec<Annotation>>,
}

/// Config fields removed in the 2.0 model, rejected by name with a migration hint.
const REMOVED_FIELDS: &[(&str, &str)] = &[
    (
        "branch",
        "'branch' is no longer supported — the branch model was removed in Sanshain 2.0; replace it with an exact 'version' pin",
    ),
    (
        "timeout",
        "'timeout' is no longer supported — Sanshain 2.0 resolves pins immediately instead of long-polling; remove it",
    ),
    (
        "baseVersion",
        "'baseVersion' is no longer supported — Sanshain 2.0 dropped optimistic concurrency; the version is read from the spec file itself; remove it",
    ),
    (
        "base_version",
        "'base_version' is no longer supported — Sanshain 2.0 dropped optimistic concurrency; the version is read from the spec file itself; remove it",
    ),
    (
        "releaseBranches",
        "'releaseBranches' is no longer supported — stability no longer derives from git branches; snapshot is the default and GA is an explicit switch (SANSHAIN_GA=true or --ga)",
    ),
    (
        "release_branches",
        "'release_branches' is no longer supported — stability no longer derives from git branches; snapshot is the default and GA is an explicit switch (SANSHAIN_GA=true or --ga)",
    ),
    (
        "stability",
        "'stability' is not configured in sanshain.yaml — snapshot is the default; publish GA explicitly via SANSHAIN_GA=true or --ga",
    ),
    (
        "spec_id",
        "'spec_id' is no longer supported — Sanshain 2.0 addresses specs by 'serviceName' and the exact 'version' pinned in each requires entry",
    ),
    (
        "api_key",
        "'api_key' is no longer supported — pass the token via the SANSHAIN_TOKEN environment variable; secrets do not belong in sanshain.yaml",
    ),
    (
        "service_url",
        "'service_url' is no longer supported — use 'sanshainUrl' (or the SANSHAIN_URL environment variable)",
    ),
];

/// Every field any Sanshain client knows, per level. A field known here but not
/// supported by this client (`compression`, `insecure`, …) is accepted silently.
const KNOWN_TOP_FIELDS: &[&str] = &[
    "sanshainUrl",
    "serviceName",
    "clientName",
    "compression",
    "bestEffort",
    "strict",
    "force",
    "insecure",
    "combine",
    "catalogInfo",
    "autoGa",
    "annotations",
    "provide",
    "provides",
    "requires",
];
const KNOWN_PROVIDE_FIELDS: &[&str] = &[
    "file",
    "apiType",
    "retired",
    "openApiFile",
    "asyncApiFile",
    "protoFile",
    "combine",
];
const KNOWN_REQUIRE_FIELDS: &[&str] = &[
    "serviceName",
    "apiType",
    "version",
    "outputDirectory",
    "endpoints",
    "format",
    "outputFile",
];
const KNOWN_ENDPOINT_FIELDS: &[&str] = &["method", "path"];
const KNOWN_ANNOTATION_FIELDS: &[&str] = &["scope", "name", "value"];

/// Parser options, as in the Sanshain service: only `true` and `false` are
/// booleans (YAML 1.2), so `no` or `on` stays the string it was written as,
/// and duplicate keys are an error. The node and event budgets are raised so
/// a document at the service's 4 MiB body limit still parses.
fn yaml_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        strict_booleans: true,
        budget: serde_saphyr::budget! {
            max_nodes: 4_000_000,
            max_events: 8_000_000,
        },
    }
}

fn from_yaml<T: serde::de::DeserializeOwned>(yaml: &str) -> std::result::Result<T, String> {
    serde_saphyr::from_str_with_options(yaml, yaml_options()).map_err(|e| e.to_string())
}

/// The shape of a YAML document, mappings in the order of the file: all the
/// unknown-field report needs. A key that is not a string reads as its
/// spelling (`200`, `true`).
#[derive(Debug)]
enum YamlNode {
    Mapping(Vec<(String, YamlNode)>),
    Sequence(Vec<YamlNode>),
    Scalar,
}

impl YamlNode {
    fn entries(&self) -> &[(String, YamlNode)] {
        match self {
            YamlNode::Mapping(entries) => entries,
            _ => &[],
        }
    }

    fn items(&self) -> &[YamlNode] {
        match self {
            YamlNode::Sequence(items) => items,
            _ => &[],
        }
    }

    fn from_json(value: &Value) -> Self {
        match value {
            Value::Object(map) => YamlNode::Mapping(
                map.iter()
                    .map(|(k, v)| (k.clone(), YamlNode::from_json(v)))
                    .collect(),
            ),
            Value::Array(items) => {
                YamlNode::Sequence(items.iter().map(YamlNode::from_json).collect())
            }
            _ => YamlNode::Scalar,
        }
    }
}

impl<'de> Deserialize<'de> for YamlNode {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(NodeVisitor)
    }
}

struct NodeVisitor;

impl<'de> serde::de::Visitor<'de> for NodeVisitor {
    type Value = YamlNode;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a YAML node")
    }
    fn visit_bool<E>(self, _: bool) -> std::result::Result<YamlNode, E> {
        Ok(YamlNode::Scalar)
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<YamlNode, E> {
        Ok(YamlNode::Scalar)
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<YamlNode, E> {
        Ok(YamlNode::Scalar)
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<YamlNode, E> {
        Ok(YamlNode::Scalar)
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<YamlNode, E> {
        Ok(YamlNode::Scalar)
    }
    fn visit_unit<E>(self) -> std::result::Result<YamlNode, E> {
        Ok(YamlNode::Scalar)
    }
    fn visit_none<E>(self) -> std::result::Result<YamlNode, E> {
        Ok(YamlNode::Scalar)
    }
    fn visit_some<D: serde::Deserializer<'de>>(
        self,
        d: D,
    ) -> std::result::Result<YamlNode, D::Error> {
        YamlNode::deserialize(d)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<YamlNode, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(YamlNode::Sequence(items))
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<YamlNode, A::Error> {
        let mut entries = Vec::new();
        while let Some(KeyText(key)) = map.next_key()? {
            entries.push((key, map.next_value()?));
        }
        Ok(YamlNode::Mapping(entries))
    }
}

/// A mapping key as text.
struct KeyText(String);

impl<'de> Deserialize<'de> for KeyText {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(KeyVisitor)
    }
}

struct KeyVisitor;

impl serde::de::Visitor<'_> for KeyVisitor {
    type Value = KeyText;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a scalar mapping key")
    }
    fn visit_bool<E>(self, v: bool) -> std::result::Result<KeyText, E> {
        Ok(KeyText(v.to_string()))
    }
    fn visit_i64<E>(self, v: i64) -> std::result::Result<KeyText, E> {
        Ok(KeyText(v.to_string()))
    }
    fn visit_u64<E>(self, v: u64) -> std::result::Result<KeyText, E> {
        Ok(KeyText(v.to_string()))
    }
    fn visit_f64<E>(self, v: f64) -> std::result::Result<KeyText, E> {
        Ok(KeyText(v.to_string()))
    }
    fn visit_str<E>(self, v: &str) -> std::result::Result<KeyText, E> {
        Ok(KeyText(v.to_string()))
    }
    fn visit_unit<E>(self) -> std::result::Result<KeyText, E> {
        Ok(KeyText("null".to_string()))
    }
}

/// Appends `prefix` + each key of `value` not in `known` to `out`, in order.
fn collect_unknown(value: &YamlNode, known: &[&str], prefix: &str, out: &mut Vec<String>) {
    for (key, _) in value.entries() {
        if !known.contains(&key.as_str()) {
            out.push(format!("{prefix}{key}"));
        }
    }
}

/// Every unknown field of a configuration, as a path, in document order —
/// read from the YAML value, whose mappings keep the order of the file.
fn unknown_fields(value: &YamlNode) -> Vec<String> {
    let mut out = Vec::new();
    for (key, value) in value.entries() {
        match key.as_str() {
            "provide" => collect_unknown(value, KNOWN_PROVIDE_FIELDS, "provide.", &mut out),
            "provides" => {
                for (i, entry) in value.items().iter().enumerate() {
                    let prefix = format!("provides[{i}].");
                    collect_unknown(entry, KNOWN_PROVIDE_FIELDS, &prefix, &mut out);
                }
            }
            "annotations" => {
                for (i, entry) in value.items().iter().enumerate() {
                    let prefix = format!("annotations[{i}].");
                    collect_unknown(entry, KNOWN_ANNOTATION_FIELDS, &prefix, &mut out);
                }
            }
            "requires" => {
                for (i, entry) in value.items().iter().enumerate() {
                    for (field, field_value) in entry.entries() {
                        if field == "endpoints" {
                            for (j, endpoint) in field_value.items().iter().enumerate() {
                                let prefix = format!("requires[{i}].endpoints[{j}].");
                                collect_unknown(endpoint, KNOWN_ENDPOINT_FIELDS, &prefix, &mut out);
                            }
                        } else if !KNOWN_REQUIRE_FIELDS.contains(&field.as_str()) {
                            out.push(format!("requires[{i}].{field}"));
                        }
                    }
                }
            }
            other if !KNOWN_TOP_FIELDS.contains(&other) => out.push(other.to_string()),
            _ => {}
        }
    }
    out
}

/// The puzzled cat: what a command prints, once, when `sanshain.yaml` carries
/// fields no Sanshain client knows. `None` when there are none. Under strict
/// the fields are rejected and the command must fail after printing it.
pub fn puzzled_cat(unknown_fields: &[String], strict: bool) -> Option<String> {
    if unknown_fields.is_empty() {
        return None;
    }
    let noun = if unknown_fields.len() == 1 {
        "field"
    } else {
        "fields"
    };
    let names = unknown_fields
        .iter()
        .map(|f| format!("'{f}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let verdict = if strict {
        "rejected (strict)"
    } else {
        "ignored"
    };
    Some(format!(
        "   /\\_/\\  ?\n  ( O_o )   {CONFIG_FILE}: unknown {noun} {names} - {verdict}\n ---U-U---"
    ))
}

fn check_removed_fields(obj: &serde_json::Map<String, Value>, context: &str) -> Result<()> {
    for (field, message) in REMOVED_FIELDS {
        if obj.contains_key(*field) {
            return Err(Error::Config(if context.is_empty() {
                (*message).to_string()
            } else {
                format!("{context}: {message}")
            }));
        }
    }
    Ok(())
}

/// Whether a pin is a version the server will accept: `MAJOR[.MINOR[.PATCH]]`,
/// optionally `v`-prefixed.
///
/// Deliberately does not normalize. The server canonicalizes to three parts and
/// answers with the canonical form; a second normalizer here could only ever
/// disagree with it about what `v2.1` means.
fn is_pinnable_version(version: &str) -> bool {
    let version = version.strip_prefix('v').unwrap_or(version);
    let parts: Vec<&str> = version.split('.').collect();
    (1..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// A `sanshain.yaml` that parsed as YAML and passed the legacy-field
/// rejections. Its unknown fields are known at this point, whether or not the
/// remaining validation succeeds — so a command can show them either way.
#[derive(Debug)]
pub struct LoadedConfig {
    /// Fields no Sanshain client knows, as paths in file order.
    pub unknown_fields: Vec<String>,
    /// `strict: true` as written in the file, readable even when the rest of
    /// the validation fails.
    pub strict: bool,
    /// The validated configuration, or the first validation error.
    pub config: Result<Config>,
}

fn invalid(e: impl std::fmt::Display) -> Error {
    Error::Config(format!("invalid {CONFIG_FILE}: {e}"))
}

fn as_mapping(value: &Value) -> Result<&serde_json::Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| Error::Config("sanshain.yaml must be a mapping".to_string()))
}

/// Rejects every leftover pre-2.0 field, at every level, by name with a
/// migration hint. Runs before anything else looks at the document.
fn check_legacy_fields(obj: &serde_json::Map<String, Value>) -> Result<()> {
    check_removed_fields(obj, "")?;
    if let Some(single) = obj.get("provide").and_then(Value::as_object) {
        check_removed_fields(single, "provide")?;
    }
    if let Some(Value::Array(list)) = obj.get("provides") {
        for (i, entry) in list.iter().enumerate() {
            if let Some(entry_obj) = entry.as_object() {
                check_removed_fields(entry_obj, &format!("provides[{i}]"))?;
            }
        }
    }
    if let Some(Value::Array(list)) = obj.get("requires") {
        for (i, entry) in list.iter().enumerate() {
            if let Some(entry_obj) = entry.as_object() {
                check_removed_fields(entry_obj, &require_context(i, entry_obj))?;
            }
        }
    }
    Ok(())
}

fn require_context(i: usize, entry_obj: &serde_json::Map<String, Value>) -> String {
    let name = entry_obj
        .get("serviceName")
        .and_then(Value::as_str)
        .unwrap_or("?");
    format!("requires[{i}] ({name})")
}

/// `format` exists for one combination only: `format: openapi` on an
/// `apiType: asyncapi` entry.
fn check_format(context: &str, format: &Value, api_type: Option<&Value>) -> Result<()> {
    const ALLOWED: &str = "the only combination is 'format: openapi' with 'apiType: asyncapi'";
    if format.as_str() != Some("openapi") {
        let shown = format
            .as_str()
            .map_or_else(|| format.to_string(), str::to_string);
        return Err(Error::Config(format!(
            "{context}: format '{shown}' is not supported — {ALLOWED}"
        )));
    }
    if api_type.and_then(Value::as_str) != Some("asyncapi") {
        let shown = api_type
            .and_then(Value::as_str)
            .unwrap_or(ApiType::default().as_str());
        return Err(Error::Config(format!(
            "{context}: 'format: openapi' is not valid with apiType '{shown}' — {ALLOWED}"
        )));
    }
    Ok(())
}

/// `outputFile` is a plain file name inside `outputDirectory`: no directory,
/// not `.` or `..`, not blank. `outputFile:` with no value counts as absent.
fn check_output_file(context: &str, output_file: &Value) -> Result<()> {
    let name = match output_file {
        Value::Null => return Ok(()),
        Value::String(name) => name.as_str(),
        _ => {
            return Err(Error::Config(format!(
                "{context}: 'outputFile' must be a file name, as in outputFile: user-service.yaml"
            )));
        }
    };
    if name.trim().is_empty() {
        return Err(Error::Config(format!(
            "{context}: 'outputFile' is blank — name the file, as in outputFile: user-service.yaml, or leave the field out"
        )));
    }
    if name.contains(['/', '\\']) || name == "." || name == ".." {
        return Err(Error::Config(format!(
            "{context}: outputFile '{name}' is not a plain file name — it names a file inside outputDirectory; a directory belongs in outputDirectory"
        )));
    }
    Ok(())
}

/// Two entries writing the same file would overwrite each other: refused,
/// naming both.
fn check_output_files(requires: &[RequireEntry]) -> Result<()> {
    for (i, entry) in requires.iter().enumerate() {
        let path = entry.output_path();
        if let Some((j, earlier)) = requires
            .iter()
            .enumerate()
            .take(i)
            .find(|(_, earlier)| earlier.output_path() == path)
        {
            return Err(Error::Config(format!(
                "requires[{i}] ({}): writes the same file {} as requires[{j}] ({}) — give one of them its own 'outputFile' or 'outputDirectory'",
                entry.service_name,
                path.display(),
                earlier.service_name
            )));
        }
    }
    Ok(())
}

/// The `annotations` list: every entry has the strings `scope` (`version` or
/// `system`), `name` and `value`. A violation names its entry; the size limits
/// are the service's to check. An extra key is an unknown field, not an error.
fn check_annotations(annotations: Option<&Value>) -> Result<()> {
    let entries = match annotations {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Array(entries)) => entries,
        Some(_) => {
            return Err(Error::Config(
                "annotations: must be a list of entries with scope, name and value".to_string(),
            ));
        }
    };
    for (i, entry) in entries.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(Error::Config(format!(
                "annotations[{i}]: must be an entry with scope, name and value"
            )));
        };
        let context = match obj.get("name").and_then(Value::as_str) {
            Some(name) => format!("annotations[{i}] ({name})"),
            None => format!("annotations[{i}]"),
        };
        for field in KNOWN_ANNOTATION_FIELDS {
            match obj.get(*field) {
                None | Some(Value::Null) => {
                    return Err(Error::Config(format!("{context}: missing '{field}'")));
                }
                Some(Value::String(_)) => {}
                Some(_) => {
                    return Err(Error::Config(format!(
                        "{context}: '{field}' must be a string"
                    )));
                }
            }
        }
        let scope = obj.get("scope").and_then(Value::as_str).unwrap_or_default();
        if scope != "version" && scope != "system" {
            return Err(Error::Config(format!(
                "{context}: scope '{scope}' is not supported — use version or system"
            )));
        }
    }
    Ok(())
}

/// Everything after the legacy rejections and the unknown-field detection:
/// pins, endpoints, and the shape of each field.
fn validate(value: &Value, unknown_fields: Vec<String>) -> Result<Config> {
    let obj = as_mapping(value)?;
    check_annotations(obj.get("annotations"))?;
    if let Some(Value::Array(list)) = obj.get("requires") {
        for (i, entry) in list.iter().enumerate() {
            let Some(entry_obj) = entry.as_object() else {
                continue;
            };
            let name = entry_obj
                .get("serviceName")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let context = require_context(i, entry_obj);
            match entry_obj.get("version") {
                None => {
                    return Err(Error::Config(format!(
                        "{context}: missing 'version' — Sanshain 2.0 pins exact versions; add version = \"1.2.0\" (list available: GET /producers/{name}/versions)"
                    )));
                }
                Some(version) => {
                    let version = version.as_str().unwrap_or("");
                    if !is_pinnable_version(version) {
                        return Err(Error::Config(format!(
                            "{context}: version '{version}' is not a version — pin MAJOR[.MINOR[.PATCH]], optionally v-prefixed (no ranges, no 'latest')"
                        )));
                    }
                }
            }
            match entry_obj.get("endpoints") {
                Some(Value::Array(endpoints)) if !endpoints.is_empty() => {}
                _ => {
                    return Err(Error::Config(format!(
                        "{context}: 'endpoints' must list at least one endpoint (method + path)"
                    )));
                }
            }
            if let Some(format) = entry_obj.get("format") {
                check_format(&context, format, entry_obj.get("apiType"))?;
            }
            if let Some(output_file) = entry_obj.get("outputFile") {
                check_output_file(&context, output_file)?;
            }
        }
    }

    let raw: RawConfig = serde_json::from_value(value.clone()).map_err(invalid)?;
    check_output_files(&raw.requires)?;
    let mut provides = Vec::new();
    if let Some(single) = raw.provide {
        provides.push(single);
    }
    provides.extend(raw.provides);
    Ok(Config {
        sanshain_url: raw.sanshain_url,
        service_name: raw.service_name,
        provides,
        requires: raw.requires,
        strict: raw.strict,
        best_effort: raw.best_effort,
        catalog_info: raw.catalog_info,
        auto_ga: raw.auto_ga,
        annotations: raw.annotations.unwrap_or_default(),
        unknown_fields,
    })
}

impl Config {
    /// Loads configuration from a `sanshain.yaml` file.
    ///
    /// Every relative path in it (`file`, `outputDirectory`, `catalogInfo`) is
    /// resolved against the (absolute) directory containing the file, never the
    /// working directory, so a build pointed at a config elsewhere finds the
    /// same files as one started next to it. Absolute paths stay as they are.
    pub fn from_yaml_file(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_yaml_file(path)?.config
    }

    /// [`Config::from_yaml_file`] in two phases: the error is an unreadable
    /// file, invalid YAML or a legacy field; anything validated later is
    /// in [`LoadedConfig::config`], next to the already known unknown fields.
    pub fn load_yaml_file(path: impl AsRef<Path>) -> Result<LoadedConfig> {
        let path = path.as_ref();
        let text = fs::read_to_string(path).map_err(|e| {
            Error::Config(format!(
                "cannot read {}: {e} — every Sanshain client reads its configuration from {CONFIG_FILE} in the project root",
                path.display()
            ))
        })?;
        let mut loaded = Self::load_yaml_str(&text)?;
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        if let (Ok(config), Some(dir)) = (&mut loaded.config, absolute.parent()) {
            config.resolve_paths_against(dir);
        }
        // Again on the resolved paths: `out` and an absolute path to the
        // same folder only meet here.
        let collision = match &loaded.config {
            Ok(config) => check_output_files(&config.requires).err(),
            Err(_) => None,
        };
        if let Some(err) = collision {
            loaded.config = Err(err);
        }
        Ok(loaded)
    }

    /// Rebases every relative path on `dir`; `Path::join` keeps an absolute
    /// path absolute.
    fn resolve_paths_against(&mut self, dir: &Path) {
        for entry in &mut self.provides {
            entry.file = dir.join(&entry.file);
        }
        for entry in &mut self.requires {
            entry.output_directory = dir.join(&entry.output_directory);
        }
        if let Some(catalog_info) = &mut self.catalog_info {
            *catalog_info = dir.join(&*catalog_info);
        }
    }

    /// Parses and validates a `sanshain.yaml` document.
    pub fn from_yaml_str(yaml: &str) -> Result<Self> {
        Self::load_yaml_str(yaml)?.config
    }

    /// [`Config::from_yaml_str`] in two phases, see [`Config::load_yaml_file`].
    /// Order: YAML parse, legacy-field rejections, unknown-field detection,
    /// then every other validation.
    pub fn load_yaml_str(yaml: &str) -> Result<LoadedConfig> {
        let value: Value = from_yaml(yaml).map_err(invalid)?;
        let obj = as_mapping(&value)?;
        check_legacy_fields(obj)?;
        // Read a second time for the key order: serde_json's maps sort keys.
        let unknown_fields = unknown_fields(&from_yaml::<YamlNode>(yaml).map_err(invalid)?);
        Ok(LoadedConfig {
            strict: obj.get("strict").and_then(Value::as_bool).unwrap_or(false),
            config: validate(&value, unknown_fields.clone()),
            unknown_fields,
        })
    }

    /// Parses and validates a configuration value. All validation happens here,
    /// before any network call: a requires entry without `version` and every
    /// leftover pre-2.0 field are hard errors carrying a migration hint. Any
    /// other field no client knows is collected in [`Config::unknown_fields`]
    /// (in the map's order — file order only when loaded from YAML).
    pub fn from_value(value: &Value) -> Result<Self> {
        check_legacy_fields(as_mapping(value)?)?;
        let unknown_fields = unknown_fields(&YamlNode::from_json(value));
        validate(value, unknown_fields)
    }

    /// The hash of the `requires` section that every require sends as
    /// `requires_hash`, so Sanshain Service 2.18.0 numbers the Consumer's
    /// require-set versions; the same in every Sanshain client. One line per
    /// endpoint: `serviceName`, the API type as the service spells it
    /// (`openapi` when not set, `grpc` as `proto`), `version` as written,
    /// `method` (upper case for OpenAPI, as written otherwise) and `path`,
    /// joined by a tab and ended by a newline. The lines are sorted by their
    /// UTF-8 bytes, a repeated line counts once, and the hash is the SHA-256 of
    /// the lines, as 64 lower-case hex digits. `outputDirectory`, `outputFile`
    /// and `format` change files, not the set, and are left out. `None` without endpoints.
    pub fn requires_hash(&self) -> Option<String> {
        // `String` orders by its UTF-8 bytes.
        let lines: std::collections::BTreeSet<String> = self
            .requires
            .iter()
            .flat_map(|entry| {
                entry.endpoints.iter().map(move |endpoint| {
                    let method = if entry.api_type == ApiType::OpenApi {
                        endpoint.method.to_uppercase()
                    } else {
                        endpoint.method.clone()
                    };
                    format!(
                        "{}\t{}\t{}\t{method}\t{}\n",
                        entry.service_name,
                        entry.api_type.as_str(),
                        entry.version,
                        endpoint.path
                    )
                })
            })
            .collect();
        if lines.is_empty() {
            return None;
        }
        let mut sha256 = ring::digest::Context::new(&ring::digest::SHA256);
        for line in &lines {
            sha256.update(line.as_bytes());
        }
        Some(
            sha256
                .finish()
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        )
    }
}

/// Resolves the server base URL: the `SANSHAIN_URL` environment variable wins
/// over the configured `sanshainUrl`, unless it is empty (an empty variable
/// counts as unset); missing both is a configuration error.
pub fn resolve_url(config_url: Option<&str>, env_url: Option<&str>) -> Result<String> {
    env_url
        .filter(|u| !u.trim().is_empty())
        .or(config_url)
        .map(|u| u.trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            Error::Config(
                "missing 'sanshainUrl' — set it in sanshain.yaml or via the SANSHAIN_URL environment variable"
                    .to_string(),
            )
        })
}

/// The error body every failure response carries; `proposed_version` appears
/// only on a 409 refusing a provide by the version rules, and beside it, since
/// Sanshain Service 2.22.0, the `rule` that refused it.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ErrorBody {
    pub error: String,
    pub proposed_version: Option<String>,
    #[serde(default)]
    pub rule: Option<String>,
}

/// The 409 rules after which a provide asks for the compatibility report.
const REPORTED_RULES: [&str; 2] = ["breaking_without_major", "immutable_ga"];

/// The GA a compatibility report compares the document with.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReportBaseline {
    pub version: String,
    pub stability: String,
}

/// The OpenAPI operation a break is in.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BreakOperation {
    pub method: String,
    pub path: String,
}

/// One change that breaks a Consumer of the baseline.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CompatibilityBreak {
    pub kind: String,
    pub location: String,
    pub message: String,
    #[serde(default)]
    pub operation: Option<BreakOperation>,
    #[serde(default)]
    pub component: Option<String>,
}

/// For OpenAPI: how to keep one broken operation and put the change on a new
/// endpoint version. `yaml` is what to copy into the document.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CompatibilityProposal {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub new_path: Option<String>,
    pub text: String,
    pub yaml: String,
}

/// Sanshain Service 2.22.0's compatibility report on a document: the
/// provide's version rules as a dry run, and every change that breaks a
/// Consumer of the GA it is compared with. Its [`Display`](std::fmt::Display)
/// is the explanation, then each break as `<kind> <location>: <message>`,
/// then each proposal's text and YAML as the service sent them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CompatibilityReport {
    pub producername: String,
    pub api_type: String,
    pub version: String,
    pub stability: String,
    /// Whether the provide would be accepted.
    pub accepted: bool,
    #[serde(default)]
    pub rule: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub proposed_version: Option<String>,
    /// `None` when the line has no GA to compare with.
    #[serde(default)]
    pub baseline: Option<ReportBaseline>,
    #[serde(default)]
    pub impact: Option<String>,
    pub explanation: String,
    #[serde(default)]
    pub breaks: Vec<CompatibilityBreak>,
    #[serde(default)]
    pub proposals: Vec<CompatibilityProposal>,
}

impl CompatibilityReport {
    /// The lines that start a printed report: what was checked and whether
    /// its provide would be accepted, then the GA it was compared with, when
    /// there is one.
    pub fn header(&self, file: &Path) -> String {
        let verdict = match (self.accepted, &self.rule) {
            (true, _) => "accepted".to_string(),
            (false, Some(rule)) => format!("refused ({rule})"),
            (false, None) => "refused".to_string(),
        };
        let mut header = format!(
            "Compatibility of {} {} ({}, {}) from {}: {verdict}",
            self.producername,
            self.version,
            self.api_type,
            self.stability,
            file.display()
        );
        if let Some(baseline) = &self.baseline {
            header.push_str(&format!(
                "\nCompared with {} ({})",
                baseline.version, baseline.stability
            ));
            if let Some(impact) = &self.impact {
                header.push_str(&format!(", impact {impact}"));
            }
        }
        header
    }
}

impl std::fmt::Display for CompatibilityReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.explanation)?;
        for broken in &self.breaks {
            write!(
                f,
                "\n{} {}: {}",
                broken.kind, broken.location, broken.message
            )?;
        }
        for proposal in &self.proposals {
            write!(
                f,
                "\n{}\n{}",
                proposal.text,
                proposal.yaml.trim_end_matches('\n')
            )?;
        }
        Ok(())
    }
}

/// What an older service without the report (before 2.22.0) is warned with.
pub(crate) fn no_report_warning(base_url: &str) -> String {
    format!("Sanshain {base_url} has no compatibility report (needs 2.22.0)")
}

/// The request body of `POST /compatibility-report`.
pub(crate) fn compatibility_report_payload(
    producername: &str,
    api_type: ApiType,
    content: &str,
    stability: Stability,
) -> Value {
    json!({
        "producername": producername,
        "api_type": api_type.as_str(),
        "content": normalize_line_endings(content),
        "stability": stability.as_str(),
    })
}

/// Whether a refused provide's body names a rule the report explains.
fn reported_rule(body: &str) -> bool {
    serde_json::from_str::<ErrorBody>(body)
        .ok()
        .and_then(|b| b.rule)
        .is_some_and(|rule| REPORTED_RULES.contains(&rule.as_str()))
}

/// What the server stored for a successful provide.
#[derive(Debug, Clone, Deserialize)]
pub struct ProvideResponse {
    pub version: String,
    pub stability: String,
    pub content_hash: String,
    pub changes: Changes,
    /// AsyncAPI `subscribe` operations harvested from this document as
    /// version-less consumer edges. Present only for AsyncAPI provides that
    /// declared any.
    #[serde(default)]
    pub harvested_subscriptions: Vec<HarvestedSubscription>,
}

/// Endpoint diff relative to what this exact version stored before.
#[derive(Debug, Clone, Deserialize)]
pub struct Changes {
    pub inserts: i64,
    pub updates: i64,
    pub deletes: i64,
}

/// One AsyncAPI `subscribe` operation harvested from a provide.
///
/// Each is checked against the publishing Producer's GA channel contract.
/// Reading fewer fields than the contract offers is fine; expecting a field the
/// contract does not guarantee is drift — reported here on a snapshot, refused
/// with `409` on a GA provide.
#[derive(Debug, Clone, Deserialize)]
pub struct HarvestedSubscription {
    pub channel: String,
    pub message_name: String,
    /// The Producer owning the channel's PUB contract, absent while none does.
    #[serde(default)]
    pub owner: Option<String>,
    /// Why the expectation is not satisfiable by the current contract.
    #[serde(default)]
    pub drift: Option<String>,
}

impl HarvestedSubscription {
    /// Whether this line deserves a warning rather than an informational note —
    /// drift against the contract, or no publisher at all.
    pub fn is_advisory(&self) -> bool {
        self.drift.is_some() || self.owner.is_none()
    }
}

impl std::fmt::Display for HarvestedSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} / {}", self.channel, self.message_name)?;
        match &self.owner {
            Some(owner) => write!(f, " <- {owner}")?,
            None => f.write_str(" <- (no publisher yet)")?,
        }
        if let Some(drift) = &self.drift {
            write!(f, " — {drift}")?;
        }
        Ok(())
    }
}

/// What retiring an API family shed. A retire publishes no version, so it
/// reports none; all counts are zero for a dry run.
#[derive(Debug, Clone, Deserialize)]
pub struct RetiredProtocol {
    /// The capability tag removed (`messaging`/`grpc`), absent for OpenAPI.
    #[serde(default)]
    pub tag_cleared: Option<String>,
    /// Open trunk pins closed — they leave the current main graph, their closed
    /// rows stay as timeline history.
    pub trunk_pins_closed: i64,
    /// AsyncAPI channel-message contracts released for another Producer to claim.
    pub contracts_released: i64,
}

/// Sanshain compares provided content byte for byte, so a CRLF checkout of an
/// otherwise identical file hashes differently from an LF one and provokes a
/// spurious version conflict. Normalising before upload means a Windows and a
/// Linux runner publishing the same commit agree.
fn normalize_line_endings(content: &str) -> String {
    if content.contains('\r') {
        content.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        content.to_string()
    }
}

/// Builds the JSON payload for a provide call. Carries `stability` and the
/// declared stream; the 1.x fields (`branch`, `base_version`, `force`) no longer
/// exist.
pub(crate) fn provide_payload(
    producername: &str,
    api_type: ApiType,
    spec_content: &str,
    stability: Stability,
    stream: &Stream,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(
        "producername".to_string(),
        Value::String(producername.to_string()),
    );
    map.insert(
        api_type.payload_key().to_string(),
        Value::String(normalize_line_endings(spec_content)),
    );
    map.insert(
        "stability".to_string(),
        Value::String(stability.as_str().to_string()),
    );
    stream.apply_to_payload(&mut map);
    Value::Object(map)
}

/// Builds the JSON payload for a retire.
///
/// A retire carries no document and no stability, and belongs to no stream — the
/// server answers `400` for a request combining `retired` with any of them, so
/// this payload has no field that could express one.
pub(crate) fn retire_payload(producername: &str) -> Value {
    json!({ "producername": producername, "retired": true })
}

/// Builds the query parameters for a single-endpoint require call. Carries the
/// exact pinned `version`; the 1.x fields (`branch`, `timeout`, …) no longer exist.
pub(crate) fn require_query<'a>(
    consumername: &'a str,
    entry: &'a RequireEntry,
    endpoint: &'a Endpoint,
    stream: &'a Stream,
) -> Vec<(&'static str, &'a str)> {
    let mut params = vec![
        ("consumername", consumername),
        ("producername", entry.service_name.as_str()),
        ("version", entry.version.as_str()),
        ("path", endpoint.path.as_str()),
        ("method", endpoint.method.as_str()),
    ];
    params.extend(stream.query_params());
    params.extend(format_query(entry));
    params
}

/// The `format` query parameter, sent on both require calls — empty when the
/// entry asks for none, so nothing changes for it.
fn format_query(entry: &RequireEntry) -> Vec<(&'static str, &'static str)> {
    entry
        .format
        .map(|format| ("format", format.as_str()))
        .into_iter()
        .collect()
}

/// Whether a require answer is an OpenAPI document (a top-level `openapi`
/// key). A service predating `format` ignores the parameter and answers in
/// the entry's own format instead.
fn is_openapi_document(body: &str) -> bool {
    from_yaml::<YamlNode>(body)
        .map(|doc| doc.entries().iter().any(|(key, _)| key == "openapi"))
        .unwrap_or(false)
}

/// Whether a failed `format: openapi` require is a pre-2.4.0 service refusing
/// the parameter: its single route answers `400` naming `format` (unknown
/// query field). A 2.4.0+ service's own `400` passes through unchanged.
fn rejected_format_on_old_server(
    entry: &RequireEntry,
    status: u16,
    body: &str,
    server_version: Option<&str>,
) -> bool {
    entry.format == Some(RequireFormat::OpenApi)
        && status == 400
        && body.to_ascii_lowercase().contains("format")
        && server_version
            .and_then(major_minor)
            .is_none_or(|v| v < (2, 4))
}

/// `MAJOR.MINOR` of a reported version, `None` when it does not parse.
fn major_minor(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.trim().trim_start_matches('v').split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Some(0), |m| m.parse().ok())?;
    Some((major, minor))
}

/// The failure for a `format: openapi` answer that is not OpenAPI.
pub(crate) fn format_unsupported_message(server_version: Option<&str>) -> String {
    match server_version {
        Some(version) => {
            format!("format: openapi needs Sanshain Service 2.4.0 or later (server is {version})")
        }
        None => "format: openapi needs Sanshain Service 2.4.0 or later (server version unknown)"
            .to_string(),
    }
}

/// Builds the JSON payload for a `POST /require-bundle` call. Unlike the
/// single-endpoint GET, this endpoint reads the stream from the body — the
/// server's bundle handler has no query extractor, so query parameters would be
/// silently ignored and a trunk build would record no trunk pins.
pub(crate) fn require_bundle_payload(
    consumername: &str,
    entry: &RequireEntry,
    stream: &Stream,
) -> Value {
    let mut payload = json!({
        "consumername": consumername,
        "producername": entry.service_name,
        "version": entry.version,
        "api_type": entry.api_type.as_str(),
        "endpoints": entry
            .endpoints
            .iter()
            .map(|e| json!({ "path": e.path, "method": e.method }))
            .collect::<Vec<_>>(),
    });
    if let Some(map) = payload.as_object_mut() {
        stream.apply_to_payload(map);
    }
    payload
}

fn fallback_message(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "(no details from server)".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Formats a failed provide. A 409 surfaces the server's message and the
/// `proposed_version` — the fix is always a version bump in your own spec file;
/// the client never modifies it.
pub(crate) fn provide_error_message(
    status: u16,
    body: &str,
    api_type: ApiType,
    spec_file: &Path,
) -> String {
    let parsed: Option<ErrorBody> = serde_json::from_str(body).ok();
    let server_message = parsed
        .as_ref()
        .map_or_else(|| fallback_message(body), |b| b.error.clone());
    match status {
        409 => {
            let mut message = format!("provide rejected (409): {server_message}");
            if let Some(proposed) = parsed.and_then(|b| b.proposed_version) {
                message.push_str(&format!(
                    "\nPublish as {proposed} — update {} in {} and provide again.",
                    api_type.version_slot(),
                    spec_file.display()
                ));
            }
            message
        }
        400 => format!("provide rejected (400, invalid document): {server_message}"),
        422 => format!("provide rejected (422, wrong request shape): {server_message}"),
        // Releasing is a permission, not merely an authenticated act, and the
        // remedy is a role grant — nothing the Producer can change in its own
        // repository. Naming it is the whole value of catching this status.
        403 if names_releaser_role(&server_message) => format!(
            "provide refused (403): {server_message}\nPublishing a GA version requires the 'releaser' role. Grant it to the user or token this build authenticates as (administrators and root always hold it), or publish as a snapshot by leaving --ga / {GA_ENV_VAR} unset and autoGa off (or setting {GA_ENV_VAR}=false)."
        ),
        403 => format!("provide refused (403): {server_message}"),
        _ => format!("provide failed ({status}): {server_message}"),
    }
}

/// Whether a 403 is the service's refusal for a caller without the releaser
/// role. Its body carries no code, only the sentence ("… requires the
/// 'releaser' role …"); every other 403, a read-only token's among them, is
/// shown as the service wrote it.
fn names_releaser_role(server_message: &str) -> bool {
    server_message.contains("requires the 'releaser' role")
}

/// Formats a failed retire. Retiring is gated like releasing, but reachable two
/// ways, so the refusal names both.
pub(crate) fn retire_error_message(status: u16, body: &str, producername: &str) -> String {
    let parsed: Option<ErrorBody> = serde_json::from_str(body).ok();
    let server_message = parsed.map_or_else(|| fallback_message(body), |b| b.error);
    match status {
        403 if names_releaser_role(&server_message) => format!(
            "retire refused (403): {server_message}\nRetiring an API family requires the 'releaser' role — which a release pipeline already holds — or a maintainer grant on '{producername}'. Administrators and root hold both."
        ),
        403 => format!("retire refused (403): {server_message}"),
        404 => format!(
            "retire failed (404): {server_message}\nNothing was ever provided as '{producername}', so there is no family to retire."
        ),
        _ => format!("retire failed ({status}): {server_message}"),
    }
}

/// Formats a failed require, keeping the two failure modes distinct:
/// 404 = the producer or pinned version is unknown (a config error, fix the pin);
/// 410 = the version exists but deliberately lacks the endpoint(s).
pub(crate) fn require_error_message(
    status: u16,
    body: &str,
    entry: &RequireEntry,
    base_url: &str,
) -> String {
    let parsed: Option<ErrorBody> = serde_json::from_str(body).ok();
    let server_message = parsed.map_or_else(|| fallback_message(body), |b| b.error);
    let producer = &entry.service_name;
    let version = &entry.version;
    match status {
        404 => format!(
            "require failed (404, unknown): {server_message}\n'{producer}' has no version {version} on the server — the pin is a configuration error; fix 'version' in the requires entry (list available versions: GET {base_url}/producers/{producer}/versions)."
        ),
        410 => format!(
            "require failed (410, absent): {server_message}\nVersion {version} of '{producer}' exists but deliberately does not include the requested endpoint(s) — pin a version that provides them."
        ),
        _ => format!("require failed ({status}): {server_message}"),
    }
}

/// What the server recorded for a catalog push.
#[derive(Debug, Clone, Deserialize)]
pub struct CatalogResponse {
    pub system: String,
    /// Whether the main graph was updated as well as the dev graph.
    pub trunk: bool,
    /// The recorded refs, `resource:<namespace>/<name>`, lower-cased and sorted.
    pub resources: Vec<String>,
    /// Whether anything was recorded. `false` when Sanshain could not read
    /// the file as this project's Component — the previous periphery stays,
    /// and a [`WARNING_HEADER`] names the reason.
    #[serde(default = "recorded_by_default")]
    pub recorded: bool,
}

/// A service predating the `recorded` field only answered `200` on success.
fn recorded_by_default() -> bool {
    true
}

/// The header a require answer names a newer compatible version in.
pub const UPGRADE_HEADER: &str = "x-sanshain-upgrade";

/// The alert cat (sanrs-1012), printed once before the upgrade notices of a
/// run and before what `cargo sanshain upgrade` moves.
pub const ALERT_CAT: &str = " /\\_/\\   !\n( o.o )  !  upgrade available\n > ^ <   !";

/// A newer version a require could move to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeProposal {
    pub producer: String,
    pub version: String,
    pub upgrade: String,
}

impl std::fmt::Display for UpgradeProposal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Sanshain: {} {} -> {} breaks none of your endpoints. Run 'cargo sanshain upgrade' to move sanshain.yaml.",
            self.producer, self.version, self.upgrade
        )
    }
}

/// One endpoint as the upgrade plan names it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PlannedEndpoint {
    pub method: String,
    pub path: String,
}

/// A required endpoint that moves to its replacement.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PlannedReplacement {
    pub method: String,
    pub path: String,
    pub replaced_by: PlannedEndpoint,
}

/// What one require can move to (Sanshain Service 2.20.0).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PlannedUpgrade {
    pub producername: String,
    pub version: String,
    #[serde(default)]
    pub found: bool,
    #[serde(default)]
    pub upgrade: Option<String>,
    #[serde(default)]
    pub replaced: Vec<PlannedReplacement>,
}

#[derive(Deserialize)]
struct UpgradePlanAnswer {
    plan: Vec<PlannedUpgrade>,
}

/// The upgrade plan request: every require, in order.
pub(crate) fn upgrade_plan_payload(requires: &[RequireEntry]) -> Value {
    let requires: Vec<Value> = requires
        .iter()
        .map(|entry| {
            json!({
                "producername": entry.service_name,
                "api_type": entry.api_type.as_str(),
                "version": entry.version,
                "endpoints": entry
                    .endpoints
                    .iter()
                    .map(|e| json!({ "method": e.method, "path": e.path }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({ "requires": requires })
}

/// A require of `sanshain.yaml` that moves: its index in `requires`, the new
/// version and the endpoints that move to their replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlMove {
    pub index: usize,
    pub version: String,
    pub endpoints: Vec<PlannedReplacement>,
}

/// The moves of an upgrade plan, by the index of each require.
pub fn yaml_moves(plan: &[PlannedUpgrade]) -> Vec<YamlMove> {
    plan.iter()
        .enumerate()
        .filter_map(|(index, planned)| {
            Some(YamlMove {
                index,
                version: planned.upgrade.clone()?,
                endpoints: planned.replaced.clone(),
            })
        })
        .collect()
}

/// `sanshain.yaml`'s text with the moves applied (sanrs-1012): only the
/// values change, the comments, the order and the formatting stay.
pub fn apply_yaml_moves(text: &str, moves: &[YamlMove]) -> Result<String> {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();
    let items = require_items(&lines);
    for planned in moves {
        let Some(&(first, last)) = items.get(planned.index) else {
            return Err(Error::Config(format!(
                "require {} is not in sanshain.yaml",
                planned.index.saturating_add(1)
            )));
        };
        replace_value(&mut lines, first, last, "version", None, &planned.version)?;
        for endpoint in &planned.endpoints {
            replace_endpoint(&mut lines, first, last, endpoint)?;
        }
    }
    Ok(lines.join(newline))
}

/// Whether a line opens a top-level key (`name:` at column 0).
fn is_top_level_key(line: &str) -> bool {
    line.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && line.split_once(':').is_some_and(|(key, _)| {
            key.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

/// The `(first, last)` line ranges of the items of the top-level `requires`.
fn require_items(lines: &[String]) -> Vec<(usize, usize)> {
    let Some(start) = lines
        .iter()
        .position(|l| is_top_level_key(l) && l.starts_with("requires"))
        .map(|i| i.saturating_add(1))
    else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut item_indent: Option<usize> = None;
    let mut current: Option<usize> = None;
    let mut end = lines.len();
    for (i, line) in lines.iter().enumerate().skip(start) {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if is_top_level_key(line) {
            end = i;
            break;
        }
        if trimmed.starts_with('-') {
            let indent = line.len().saturating_sub(trimmed.len());
            let expected = *item_indent.get_or_insert(indent);
            if indent == expected
                && let Some(open) = current.replace(i)
            {
                items.push((open, i));
            }
        }
    }
    if let Some(open) = current {
        items.push((open, end));
    }
    items
}

/// Where the value of `key:` starts on a line, and where it ends (a quote,
/// a space, a comma, a closing brace or a comment). With `old`, only that
/// literal value counts.
fn value_span(line: &str, key: &str, old: Option<&str>) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(found) = line.get(from..)?.find(key) {
        let at = from.saturating_add(found);
        from = at.saturating_add(key.len());
        let boundary = at == 0
            || line
                .get(..at)
                .and_then(|before| before.chars().last())
                .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_');
        let rest = line.get(from..)?;
        let Some(after_colon) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        if !boundary {
            continue;
        }
        let value = after_colon.trim_start();
        let value = value.strip_prefix(['"', '\'']).unwrap_or(value);
        let start = line.len().saturating_sub(value.len());
        let length = match old {
            Some(old) => {
                if !value.starts_with(old) {
                    continue;
                }
                let next = value.get(old.len()..).and_then(|v| v.chars().next());
                if next.is_some_and(|c| !matches!(c, '"' | '\'' | ' ' | ',' | '}' | '#' | '\t')) {
                    continue;
                }
                old.len()
            }
            None => value
                .find(['"', '\'', ' ', ',', '}', '#', '\t'])
                .unwrap_or(value.len()),
        };
        if length == 0 {
            continue;
        }
        return Some((start, start.saturating_add(length)));
    }
    None
}

fn replace_value(
    lines: &mut [String],
    first: usize,
    last: usize,
    key: &str,
    old: Option<&str>,
    new: &str,
) -> Result<usize> {
    for i in first..last {
        let Some(line) = lines.get_mut(i) else { break };
        if is_comment(line) {
            continue;
        }
        if let Some((start, end)) = value_span(line, key, old) {
            line.replace_range(start..end, new);
            return Ok(i);
        }
    }
    Err(Error::Config(format!(
        "{key}{} is not in require {}",
        old.map(|o| format!(" {o}")).unwrap_or_default(),
        lines.get(first).map(|l| l.trim()).unwrap_or_default()
    )))
}

/// Whether a line is a YAML comment.
fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with('#')
}

/// The method of the endpoint whose path starts at `path_start` on line `at`:
/// within the same `{ … }` on a flow-style line, else within the same list
/// entry (from its `-` to the next one). As `(line, start, end)`.
fn endpoint_method_span(
    lines: &[String],
    first: usize,
    last: usize,
    at: usize,
    path_start: usize,
) -> Option<(usize, usize, usize)> {
    let line = lines.get(at)?;
    if let Some(open) = line.get(..path_start)?.rfind('{') {
        let close = line
            .get(path_start..)?
            .find('}')
            .map_or(line.len(), |c| path_start.saturating_add(c));
        let (start, end) = value_span(line.get(open..close)?, "method", None)?;
        return Some((at, open.saturating_add(start), open.saturating_add(end)));
    }
    let is_entry = |j: &usize| {
        lines
            .get(*j)
            .is_some_and(|l| l.trim_start().starts_with('-'))
    };
    let entry_start = (first..=at).rev().find(is_entry).unwrap_or(first);
    let entry_end = (at.saturating_add(1)..last).find(is_entry).unwrap_or(last);
    (entry_start..entry_end).find_map(|j| {
        let candidate = lines.get(j)?;
        if is_comment(candidate) {
            return None;
        }
        let (start, end) = value_span(candidate, "method", None)?;
        Some((j, start, end))
    })
}

/// Moves one required endpoint to its replacement: the entry whose path and
/// method both match, never another endpoint of the same path.
fn replace_endpoint(
    lines: &mut [String],
    first: usize,
    last: usize,
    endpoint: &PlannedReplacement,
) -> Result<()> {
    for at in first..last {
        let Some(line) = lines.get(at) else { break };
        if is_comment(line) {
            continue;
        }
        let Some((path_start, path_end)) = value_span(line, "path", Some(&endpoint.path)) else {
            continue;
        };
        let Some((method_line, method_start, method_end)) =
            endpoint_method_span(lines, first, last, at, path_start)
        else {
            continue;
        };
        let matches = lines
            .get(method_line)
            .and_then(|l| l.get(method_start..method_end))
            .is_some_and(|m| m.eq_ignore_ascii_case(&endpoint.method));
        if !matches {
            continue;
        }
        let new_method = &endpoint.replaced_by.method;
        let change_method = !endpoint.method.eq_ignore_ascii_case(new_method);
        // The later span first, so the earlier one's offsets still hold.
        let method_later = method_line > at || (method_line == at && method_start > path_start);
        if change_method
            && method_later
            && let Some(l) = lines.get_mut(method_line)
        {
            l.replace_range(method_start..method_end, new_method);
        }
        if let Some(l) = lines.get_mut(at) {
            l.replace_range(path_start..path_end, &endpoint.replaced_by.path);
        }
        if change_method
            && !method_later
            && let Some(l) = lines.get_mut(method_line)
        {
            l.replace_range(method_start..method_end, new_method);
        }
        return Ok(());
    }
    Err(Error::Config(format!(
        "{} {} is not in require {}",
        endpoint.method,
        endpoint.path,
        lines.get(first).map(|l| l.trim()).unwrap_or_default()
    )))
}

/// Builds the JSON payload for a catalog push. `trunk` appears only for a
/// trunk build, the Sanshain tag (Sanshain Service 2.20.0 keeps the push in
/// that sanshain-branch) only for a tagged build and while the service has
/// not refused it.
pub(crate) fn catalog_payload(content: &str, stream: &Stream, with_tag: bool) -> Value {
    let mut payload = json!({ "catalog_info_yaml": content });
    if let Some(map) = payload.as_object_mut() {
        match stream {
            Stream::Trunk => {
                map.insert("trunk".to_string(), Value::Bool(true));
            }
            Stream::Tag(tag) if with_tag => {
                map.insert("tag".to_string(), Value::String(tag.clone()));
            }
            _ => {}
        }
    }
    payload
}

/// The warning for a service that refuses the catalog push's Sanshain tag.
pub const CATALOG_TAG_DROPPED_WARNING: &str =
    "Sanshain Service before 2.20.0 does not take the catalog tag; pushed without it";

/// Whether a refusal names `tag` as the unknown field.
fn tag_field_refused(body: &str) -> bool {
    body.contains("unknown field `tag`")
}

/// Formats a failed catalog push. A `404` means the service predates the
/// catalog endpoint; a file Sanshain cannot read is no failure but a `200`
/// with `recorded: false` and a warning.
pub(crate) fn catalog_error_message(
    status: u16,
    body: &str,
    server_version: Option<&str>,
) -> String {
    let parsed: Option<ErrorBody> = serde_json::from_str(body).ok();
    let server_message = parsed.map_or_else(|| fallback_message(body), |b| b.error);
    match status {
        404 => match server_version {
            Some(version) => format!(
                "sanshain catalog needs Sanshain Service 2.4.0 or later (server is {version})"
            ),
            None => {
                "sanshain catalog needs Sanshain Service 2.4.0 or later (server version unknown)"
                    .to_string()
            }
        },
        _ => format!("catalog failed ({status}): {server_message}"),
    }
}

/// Percent-encodes one URL path segment, keeping only RFC 3986 unreserved
/// characters as they are.
fn encode_path_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// If the reported instance version is pre-2.0, the message that replaces the
/// original (confusing) error.
pub(crate) fn wrong_server_message(base_url: &str, reported: &str) -> Option<String> {
    let major: u64 = reported.split('.').next()?.trim().parse().ok()?;
    (major < 2).then(|| {
        format!(
            "Sanshain server at {base_url} is {reported}; this client requires Sanshain 2.x — upgrade the server."
        )
    })
}

/// HTTP client for one Sanshain Service instance.
pub struct Client {
    base_url: String,
    token: Option<String>,
    stream: Stream,
    origin: Origin,
    git_branches: GitBranches,
    /// The filled annotations; see [`Client::with_annotations`].
    annotations: Vec<Annotation>,
    /// Set once the service refused annotations: later calls send none.
    annotations_refused: AtomicBool,
    /// See [`Client::with_requires_hash`].
    requires_hash: Option<String>,
    /// Set once the service refused the require-set hash: later requires send none.
    requires_hash_refused: AtomicBool,
    /// Every [`WARNING_HEADER`] value received and not yet taken.
    warnings: Mutex<Vec<String>>,
    /// `X-Sanshain-Upgrade` proposals of this client's requires (sanrs-1012).
    upgrades: Mutex<Vec<UpgradeProposal>>,
    agent: ureq::Agent,
}

type Response = ureq::http::Response<ureq::Body>;

/// Why a call did not succeed: the server answered with an error status, or
/// the request never got an answer.
enum Failure {
    Status(u16, Box<Response>),
    /// An error status whose body was already read (and its warnings kept).
    Answered(u16, String),
    Transport(ureq::Error),
}

/// Sorts an answer into success or [`Failure`]: like ureq 2, an error status
/// keeps its response, so its body and warnings can still be read.
fn checked(
    sent: std::result::Result<Response, ureq::Error>,
) -> std::result::Result<Response, Failure> {
    match sent {
        Ok(response) if response.status().as_u16() >= 400 => Err(Failure::Status(
            response.status().as_u16(),
            Box::new(response),
        )),
        Ok(response) => Ok(response),
        Err(err) => Err(Failure::Transport(err)),
    }
}

/// The body as text; an unreadable body is an [`Error::Http`].
fn body_string(response: &mut Response) -> Result<String> {
    response
        .body_mut()
        .read_to_string()
        .map_err(|e| Error::Http(e.to_string()))
}

fn body_json<T: serde::de::DeserializeOwned>(response: &mut Response) -> Result<T> {
    Ok(serde_json::from_str(&body_string(response)?)?)
}

/// Sends `payload` as compact JSON with a Content-Length, as ureq 2 did;
/// ureq 3's own `send_json` pretty-prints.
fn send_json(
    request: ureq::RequestBuilder<ureq::typestate::WithBody>,
    payload: &impl serde::Serialize,
) -> std::result::Result<Response, ureq::Error> {
    let body = serde_json::to_vec(payload)?;
    request.content_type("application/json").send(&body[..])
}

/// The agent every call goes through, configured like ureq 2's defaults so
/// that the upgrade changes nothing for a build: no proxy from the
/// environment, a 30 second connect timeout and at most 5 redirects. Error
/// statuses are answers, not errors, so their body can be reported.
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .timeout_connect(Some(Duration::from_secs(30)))
        .max_redirects(5)
        .build()
        .into()
}

/// Every [`WARNING_HEADER`] value among `headers` that is text, in order. A
/// value that is not text is left out.
fn warning_lines(headers: &ureq::http::HeaderMap) -> Vec<String> {
    headers
        .get_all(WARNING_HEADER)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_string)
        .collect()
}

/// What the `response` fuzz target in `fuzz/` calls. Compiled only with
/// `--cfg fuzzing`, which cargo-fuzz sets: a normal build has no such module,
/// so it is no part of the public API.
#[cfg(fuzzing)]
pub mod fuzzing {
    use super::{
        ApiType, RequireEntry, WARNING_HEADER, annotations_field_refused, catalog_error_message,
        origin_field_refused, provide_error_message, require_error_message, retire_error_message,
    };
    use std::path::{Path, PathBuf};
    use ureq::http::{HeaderMap, HeaderName, HeaderValue};

    /// What every call makes of a failure with this status and body: the four
    /// error messages, and whether the body refuses a field by name.
    pub fn error_messages(status: u16, body: &str) -> Vec<String> {
        let entry = RequireEntry {
            service_name: "producer".to_string(),
            api_type: ApiType::OpenApi,
            version: "1.0.0".to_string(),
            output_directory: PathBuf::from("generated"),
            endpoints: Vec::new(),
            format: None,
            output_file: None,
        };
        let _ = annotations_field_refused(body);
        let _ = origin_field_refused(body);
        vec![
            provide_error_message(status, body, ApiType::OpenApi, Path::new("openapi.yaml")),
            retire_error_message(status, body, "producer"),
            require_error_message(status, body, &entry, "http://sanshain"),
            catalog_error_message(status, body, None),
        ]
    }

    /// The warnings kept from a response whose [`WARNING_HEADER`] headers
    /// carry these raw values. A value no header can carry is left out, as
    /// the HTTP parser would refuse the response.
    pub fn warning_lines(values: &[&[u8]]) -> Vec<String> {
        let mut headers = HeaderMap::new();
        if let Ok(name) = HeaderName::from_bytes(WARNING_HEADER.as_bytes()) {
            for value in values {
                if let Ok(value) = HeaderValue::from_bytes(value) {
                    headers.append(name.clone(), value);
                }
            }
        }
        super::warning_lines(&headers)
    }
}

impl Client {
    /// Creates a client for the given base URL; `token` is sent as
    /// `Authorization: Bearer` when present. The stream defaults to
    /// [`Stream::None`] — see [`Client::with_stream`].
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        Self {
            base_url,
            token,
            stream: Stream::None,
            origin: Origin::default(),
            git_branches: GitBranches::default(),
            annotations: Vec::new(),
            annotations_refused: AtomicBool::new(false),
            requires_hash: None,
            requires_hash_refused: AtomicBool::new(false),
            warnings: Mutex::new(Vec::new()),
            upgrades: Mutex::new(Vec::new()),
            agent: agent(),
        }
    }

    /// Declares which graph this build's calls belong to.
    ///
    /// Set once for the whole run rather than per call: the stream is a property
    /// of the invocation, unlike `stability`, which genuinely varies between one
    /// provide and the next.
    pub fn with_stream(mut self, stream: Stream) -> Self {
        self.stream = stream;
        self
    }

    /// Declares what this build says about why it provides (see [`Origin`]).
    pub fn with_origin(mut self, origin: Origin) -> Self {
        self.origin = origin;
        self
    }

    /// Declares the git branch this build was built from and the branch its
    /// change targets (see [`GitBranches`]); a provide sends them.
    ///
    /// Needs Sanshain Service 2.18.0 or later. An older service refuses them
    /// by name; the provide is then repeated without the two branches, the
    /// rest of the origin kept, and [`GIT_BRANCH_DROPPED_WARNING`] is printed.
    pub fn with_git_branches(mut self, git_branches: GitBranches) -> Self {
        self.git_branches = git_branches;
        self
    }

    /// Declares the hash of the `requires` section (see
    /// [`Config::requires_hash`]); every require and bundle sends it.
    /// [`Client::from_config`] sets it from the configuration.
    ///
    /// Needs Sanshain Service 2.18.0 or later. An older service refuses it by
    /// name; the call is then repeated without it, this client sends no hash
    /// from then on, and [`REQUIRES_HASH_DROPPED_WARNING`] is printed once.
    pub fn with_requires_hash(mut self, requires_hash: Option<String>) -> Self {
        self.requires_hash = requires_hash;
        self
    }

    /// Declares the build's annotations, placeholders already filled (see
    /// [`fill_annotations`]). A provide sends all of them; a require, a
    /// bundle and a catalog push send the [`AnnotationScope::System`] ones; a
    /// retire sends none. A field without entries is not sent at all.
    ///
    /// Needs Sanshain Service 2.13.0 or later. An older service refuses the
    /// field by name; the call is then repeated once without it, this client
    /// sends no annotations from then on, and [`ANNOTATIONS_DROPPED_WARNING`]
    /// is printed once.
    pub fn with_annotations(mut self, annotations: Vec<Annotation>) -> Self {
        self.annotations = annotations;
        self
    }

    /// The stream this client declares on every call.
    pub fn stream(&self) -> &Stream {
        &self.stream
    }

    /// The annotations a call sends as JSON: all of them on a provide, else
    /// the system ones — `None` when that leaves none, or once the service
    /// refused them.
    fn annotations_json(&self, provide: bool) -> Option<Value> {
        if self.annotations_refused.load(Ordering::Relaxed) {
            return None;
        }
        let entries: Vec<Value> = self
            .annotations
            .iter()
            .filter(|entry| provide || entry.scope == AnnotationScope::System)
            .map(Annotation::to_json)
            .collect();
        (!entries.is_empty()).then_some(Value::Array(entries))
    }

    /// Stops sending annotations, warning the first time.
    fn refuse_annotations(&self) {
        if !self.annotations_refused.swap(true, Ordering::Relaxed) {
            eprintln!("warning: {ANNOTATIONS_DROPPED_WARNING}");
        }
    }

    /// The require-set hash a require sends: `None` once the service refused it.
    fn requires_hash_to_send(&self) -> Option<&str> {
        if self.requires_hash_refused.load(Ordering::Relaxed) {
            return None;
        }
        self.requires_hash.as_deref()
    }

    /// Stops sending the require-set hash, warning the first time.
    fn refuse_requires_hash(&self) {
        if !self.requires_hash_refused.swap(true, Ordering::Relaxed) {
            eprintln!("warning: {REQUIRES_HASH_DROPPED_WARNING}");
        }
    }

    /// Sends with the system annotations and, when `with_hash`, the require-set
    /// hash, and again without whichever the answer `refused_status` names as
    /// an unknown field — what a service before 2.13.0 says of annotations and
    /// one before 2.18.0 of the hash. Each refusal drops its field for the rest
    /// of the run. Any other refusal is handed back with its body read.
    fn send_refusable(
        &self,
        refused_status: u16,
        with_hash: bool,
        send: impl Fn(Option<&Value>, Option<&str>) -> std::result::Result<Response, Failure>,
    ) -> std::result::Result<Response, Failure> {
        loop {
            let annotations = self.annotations_json(false);
            let hash = self.requires_hash_to_send().filter(|_| with_hash);
            if annotations.is_none() && hash.is_none() {
                return send(None, None);
            }
            match send(annotations.as_ref(), hash) {
                Err(Failure::Status(status, mut response)) if status == refused_status => {
                    self.record_warnings(&response);
                    let body = body_string(&mut response).unwrap_or_default();
                    if annotations.is_some() && annotations_field_refused(&body) {
                        self.refuse_annotations();
                    } else if hash.is_some() && requires_hash_field_refused(&body) {
                        self.refuse_requires_hash();
                    } else {
                        return Err(Failure::Answered(status, body));
                    }
                }
                other => return other,
            }
        }
    }

    /// Creates a client from the configuration plus the `SANSHAIN_URL` /
    /// `SANSHAIN_TOKEN` environment variables.
    pub fn from_config(config: &Config) -> Result<Self> {
        let url = resolve_url(
            config.sanshain_url.as_deref(),
            std::env::var(URL_ENV_VAR).ok().as_deref(),
        )?;
        Ok(Self::new(url, std::env::var(TOKEN_ENV_VAR).ok())
            .with_requires_hash(config.requires_hash()))
    }

    /// Every [`WARNING_HEADER`] line the server sent since the last call of
    /// this, in order, success or failure alike. A warning never fails a
    /// call by itself; printing it, and failing under strict mode, is the
    /// caller's job.
    pub fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *self.lock_warnings())
    }

    fn lock_warnings(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        // A panic elsewhere cannot leave a Vec<String> half-written.
        self.warnings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps a require answer's `X-Sanshain-Upgrade`: a newer version none
    /// of the required endpoints breaks in. Information, never a warning.
    fn record_upgrade(&self, response: &Response, entry: &RequireEntry) {
        let Some(upgrade) = response
            .headers()
            .get(UPGRADE_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            return;
        };
        self.upgrades
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(UpgradeProposal {
                producer: entry.service_name.clone(),
                version: entry.version.clone(),
                upgrade: upgrade.to_string(),
            });
    }

    /// Every upgrade proposal since the last call of this, in order.
    pub fn take_upgrades(&self) -> Vec<UpgradeProposal> {
        std::mem::take(&mut *self.upgrades.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Asks Sanshain Service 2.20.0's upgrade plan: per require the newest
    /// version none of its endpoints breaks in, and the replacements to
    /// follow. Records nothing. `None` when the service has no upgrade plan
    /// (before 2.20.0).
    pub fn upgrade_plan(&self, requires: &[RequireEntry]) -> Result<Option<Vec<PlannedUpgrade>>> {
        let url = format!("{}/upgrade-plan", self.base_url);
        let payload = upgrade_plan_payload(requires);
        match checked(send_json(self.with_auth(self.agent.post(&url)), &payload)) {
            Ok(mut response) => {
                self.record_warnings(&response);
                let answer: UpgradePlanAnswer = body_json(&mut response)?;
                Ok(Some(answer.plan))
            }
            Err(Failure::Status(404, _)) => Ok(None),
            Err(err) => Err(self.map_failure(err, |status, body, _| {
                format!("upgrade plan failed ({status}): {body}")
            })),
        }
    }

    /// Asks Sanshain Service 2.22.0's compatibility report on one spec file
    /// under the given stability: the provide's version rules as a dry run and
    /// every change that breaks a Consumer. Records nothing, so any token may
    /// ask. `None` when the service has no report (before 2.22.0), after a
    /// warning on stderr.
    pub fn compatibility_report(
        &self,
        producername: &str,
        entry: &ProvideEntry,
        stability: Stability,
    ) -> Result<Option<CompatibilityReport>> {
        let content = fs::read_to_string(&entry.file)?;
        self.report_on(producername, entry.api_type, &content, stability)
    }

    fn report_on(
        &self,
        producername: &str,
        api_type: ApiType,
        content: &str,
        stability: Stability,
    ) -> Result<Option<CompatibilityReport>> {
        let url = format!("{}/compatibility-report", self.base_url);
        let payload = compatibility_report_payload(producername, api_type, content, stability);
        match checked(send_json(self.with_auth(self.agent.post(&url)), &payload)) {
            Ok(mut response) => {
                self.record_warnings(&response);
                Ok(Some(body_json(&mut response)?))
            }
            Err(Failure::Status(404, response)) => {
                self.record_warnings(&response);
                eprintln!("warning: {}", no_report_warning(&self.base_url));
                Ok(None)
            }
            Err(err) => Err(self.map_failure(err, |status, body, _| {
                let parsed: Option<ErrorBody> = serde_json::from_str(body).ok();
                let server_message = parsed.map_or_else(|| fallback_message(body), |b| b.error);
                format!("No compatibility report: {status}: {server_message}")
            })),
        }
    }

    /// The 409 message of a refused provide, with the compatibility report
    /// after it when the rule is one the report explains. A report that cannot
    /// be had is a warning; the provide's failure stays what it was.
    fn with_report(
        &self,
        error: Error,
        producername: &str,
        entry: &ProvideEntry,
        content: &str,
        stability: Stability,
    ) -> Error {
        let Error::Api(message) = error else {
            return error;
        };
        match self.report_on(producername, entry.api_type, content, stability) {
            Ok(Some(report)) => Error::Api(format!(
                "{message}\n{}\n{report}",
                report.header(&entry.file)
            )),
            Ok(None) => Error::Api(message),
            Err(Error::Api(failed)) => {
                eprintln!("warning: {failed}");
                Error::Api(message)
            }
            Err(failed) => {
                eprintln!("warning: No compatibility report: {failed}");
                Error::Api(message)
            }
        }
    }

    /// Keeps the response's warnings — read before the body consumes it.
    fn record_warnings(&self, response: &Response) {
        let found = warning_lines(response.headers());
        if !found.is_empty() {
            self.lock_warnings().extend(found);
        }
    }

    fn with_auth<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        }
    }

    /// Provides one spec file under the declared stability. The version is read
    /// from the spec file by the server.
    pub fn provide(
        &self,
        producername: &str,
        entry: &ProvideEntry,
        stability: Stability,
    ) -> Result<ProvideResponse> {
        let content = fs::read_to_string(&entry.file)?;
        let plain = provide_payload(
            producername,
            entry.api_type,
            &content,
            stability,
            &self.stream,
        );
        let annotations = self.annotations_json(true);
        let mut send_annotations = annotations.is_some();
        let mut send_origin = !self.origin.is_empty();
        let mut send_branches = !self.git_branches.is_empty();
        let url = format!("{}{}", self.base_url, entry.api_type.provide_path());
        let sent = loop {
            let mut payload = plain.clone();
            if let Some(map) = payload.as_object_mut() {
                if send_origin {
                    self.origin.apply_to_payload(map);
                }
                if send_branches {
                    self.git_branches.apply_to_payload(map);
                }
                if let (true, Some(annotations)) = (send_annotations, &annotations) {
                    map.insert("annotations".to_string(), annotations.clone());
                }
            }
            match checked(send_json(self.with_auth(self.agent.post(&url)), &payload)) {
                // An older service refuses a field it does not know by name,
                // one field per answer: the git branches before 2.18.0,
                // annotations before 2.13.0, the origin before 2.9.0. The
                // provide must not fail for a fact the service cannot store,
                // so each refusal drops that field and repeats it; a 2.8
                // service refuses all three, in any order.
                Err(Failure::Status(422, mut response))
                    if send_annotations || send_origin || send_branches =>
                {
                    self.record_warnings(&response);
                    let body = body_string(&mut response).unwrap_or_default();
                    if send_annotations && annotations_field_refused(&body) {
                        self.refuse_annotations();
                        send_annotations = false;
                    } else if send_branches && git_branch_field_refused(&body) {
                        eprintln!("warning: {GIT_BRANCH_DROPPED_WARNING}");
                        send_branches = false;
                    } else if send_origin && origin_field_refused(&body) {
                        eprintln!("warning: {ORIGIN_DROPPED_WARNING}");
                        send_origin = false;
                    } else {
                        break Err(Failure::Answered(422, body));
                    }
                }
                other => break other,
            }
        };
        match sent {
            Ok(mut response) => {
                self.record_warnings(&response);
                body_json(&mut response)
            }
            // A 409 by a rule the compatibility report explains (Sanshain
            // Service 2.22.0) is followed by the report on the same document.
            Err(Failure::Status(409, mut response)) => {
                self.record_warnings(&response);
                let body = body_string(&mut response).unwrap_or_default();
                let report = reported_rule(&body);
                let error = self.map_failure(Failure::Answered(409, body), |status, body, _| {
                    provide_error_message(status, body, entry.api_type, &entry.file)
                });
                if report {
                    Err(self.with_report(error, producername, entry, &content, stability))
                } else {
                    Err(error)
                }
            }
            Err(err) => Err(self.map_failure(err, |status, body, _| {
                provide_error_message(status, body, entry.api_type, &entry.file)
            })),
        }
    }

    /// Declares that this Producer no longer provides an API family.
    ///
    /// The call is an ordinary provide for that family carrying `retired: true`
    /// and no document — the endpoint already names the family. The capability
    /// tag is cleared, the family leaves the current dependency graph and its
    /// AsyncAPI channel contracts are released; version history and existing
    /// Consumer pins are untouched.
    ///
    /// Gated like releasing: the caller needs the `releaser` role — which a
    /// release pipeline already holds — or a maintainer grant on this Producer,
    /// or the server answers `403`.
    pub fn retire(&self, producername: &str, api_type: ApiType) -> Result<RetiredProtocol> {
        let url = format!("{}{}", self.base_url, api_type.provide_path());
        match checked(send_json(
            self.with_auth(self.agent.post(&url)),
            &retire_payload(producername),
        )) {
            Ok(mut response) => {
                self.record_warnings(&response);
                body_json(&mut response)
            }
            Err(err) => Err(self.map_failure(err, |status, body, _| {
                retire_error_message(status, body, producername)
            })),
        }
    }

    /// Requires the pinned endpoints of one entry and writes the snippet to
    /// `outputDirectory`. Returns the path of the written file. A single
    /// endpoint uses `GET /require*`; several use `POST /require-bundle`.
    pub fn require(&self, consumername: &str, entry: &RequireEntry) -> Result<PathBuf> {
        let result = if let [endpoint] = entry.endpoints.as_slice() {
            let url = format!("{}{}", self.base_url, entry.api_type.require_path());
            // A service before 2.13.0 (annotations) or 2.18.0 (the hash)
            // refuses the unknown query parameter with a 400 — checked before the `format` refusal, since it
            // lists `format` among the fields it expects.
            self.send_refusable(400, true, |annotations, hash| {
                let mut request = self.with_auth(self.agent.get(&url));
                for (key, value) in require_query(consumername, entry, endpoint, &self.stream) {
                    request = request.query(key, value);
                }
                if let Some(annotations) = annotations {
                    request = request.query("annotations", annotations.to_string());
                }
                if let Some(hash) = hash {
                    request = request.query("requires_hash", hash);
                }
                checked(request.call())
            })
        } else {
            let url = format!("{}/require-bundle", self.base_url);
            self.send_refusable(422, true, |annotations, hash| {
                let mut request = self.with_auth(self.agent.post(&url));
                for (key, value) in format_query(entry) {
                    request = request.query(key, value);
                }
                let mut payload = require_bundle_payload(consumername, entry, &self.stream);
                if let Some(map) = payload.as_object_mut() {
                    if let Some(annotations) = annotations {
                        map.insert("annotations".to_string(), annotations.clone());
                    }
                    if let Some(hash) = hash {
                        map.insert("requires_hash".to_string(), Value::String(hash.to_string()));
                    }
                }
                checked(send_json(request, &payload))
            })
        };
        match result {
            Ok(mut response) => {
                self.record_warnings(&response);
                self.record_upgrade(&response, entry);
                let body = body_string(&mut response)?;
                // Checked before anything is written: an older service that
                // ignored `format` must not leave AsyncAPI where the build
                // expects OpenAPI.
                if entry.format == Some(RequireFormat::OpenApi) && !is_openapi_document(&body) {
                    return Err(Error::Api(format_unsupported_message(
                        self.server_version().as_deref(),
                    )));
                }
                fs::create_dir_all(&entry.output_directory)?;
                let out = entry.output_path();
                fs::write(&out, body)?;
                Ok(out)
            }
            Err(err) => Err(self.map_failure(err, |status, body, server_version| {
                if rejected_format_on_old_server(entry, status, body, server_version) {
                    format_unsupported_message(server_version)
                } else {
                    require_error_message(status, body, entry, &self.base_url)
                }
            })),
        }
    }

    /// Pushes the project's Backstage `catalog-info.yaml` with
    /// `PUT /catalog/<serviceName>`, so the network graph shows the peripheral
    /// resources the system depends on. Returns what the server recorded.
    ///
    /// A trunk stream is sent as `trunk: true` (the main graph as well as the
    /// dev graph), a tag as `tag` (Sanshain Service 2.20.0 keeps the push in
    /// that sanshain-branch; an older service refuses the field, and the push
    /// goes again without it, with a warning). Needs Sanshain Service 2.4.0 or later: an older 2.x
    /// service answers `404`, reported as such. A file Sanshain cannot read
    /// as this project's Component is no error: the answer has
    /// [`CatalogResponse::recorded`] `false` and a warning (see
    /// [`Client::take_warnings`]).
    pub fn catalog(&self, service_name: &str, catalog_info: &Path) -> Result<CatalogResponse> {
        let content = fs::read_to_string(catalog_info).map_err(|e| {
            Error::Config(format!(
                "cannot read catalogInfo {}: {e}",
                catalog_info.display()
            ))
        })?;
        let url = format!(
            "{}/catalog/{}",
            self.base_url,
            encode_path_segment(service_name)
        );
        let mut with_tag = self.stream.tag().is_some();
        let sent = loop {
            let sent = self.send_refusable(422, false, |annotations, _| {
                let mut payload = catalog_payload(&content, &self.stream, with_tag);
                if let (Some(map), Some(annotations)) = (payload.as_object_mut(), annotations) {
                    map.insert("annotations".to_string(), annotations.clone());
                }
                checked(send_json(self.with_auth(self.agent.put(&url)), &payload))
            });
            // The refusal arrives read (after a dropped annotation) or not.
            let refusal = match sent {
                Err(Failure::Status(422, mut response)) if with_tag => {
                    self.record_warnings(&response);
                    body_string(&mut response).unwrap_or_default()
                }
                Err(Failure::Answered(422, body)) if with_tag => body,
                other => break other,
            };
            if !tag_field_refused(&refusal) {
                break Err(Failure::Answered(422, refusal));
            }
            eprintln!("warning: {CATALOG_TAG_DROPPED_WARNING}");
            with_tag = false;
        };
        match sent {
            Ok(mut response) => {
                self.record_warnings(&response);
                body_json(&mut response)
            }
            Err(err) => Err(self.map_failure(err, |status, body, server_version| {
                catalog_error_message(status, body, server_version)
            })),
        }
    }

    /// On any failure, does one lazy `GET /version`: a pre-2.0 instance replaces
    /// the confusing error with a clear upgrade message. There is no preflight —
    /// successful calls never trigger this. `describe` also gets the reported
    /// version, when the server named one.
    fn map_failure<F>(&self, err: Failure, describe: F) -> Error
    where
        F: FnOnce(u16, &str, Option<&str>) -> String,
    {
        if let Failure::Status(_, response) = &err {
            self.record_warnings(response);
        }
        let server_version = self.server_version();
        if let Some(message) = server_version
            .as_deref()
            .and_then(|reported| wrong_server_message(&self.base_url, reported))
        {
            return Error::WrongServer(message);
        }
        match err {
            Failure::Status(status, mut response) => {
                let body = body_string(&mut response).unwrap_or_default();
                Error::Api(describe(status, &body, server_version.as_deref()))
            }
            Failure::Answered(status, body) => {
                Error::Api(describe(status, &body, server_version.as_deref()))
            }
            Failure::Transport(transport) => Error::Http(transport.to_string()),
        }
    }

    fn server_version(&self) -> Option<String> {
        let url = format!("{}/version", self.base_url);
        let mut response = checked(self.with_auth(self.agent.get(&url)).call()).ok()?;
        let body: Value = body_json(&mut response).ok()?;
        Some(body.get("version")?.as_str()?.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_lines_keep_the_text_values_of_the_warning_header_in_order() {
        use ureq::http::{HeaderMap, HeaderName, HeaderValue};
        let name = HeaderName::from_bytes(WARNING_HEADER.as_bytes()).unwrap();
        let mut headers = HeaderMap::new();
        headers.append(name.clone(), HeaderValue::from_static("first"));
        // Bytes above ASCII are a legal header value, but no text.
        headers.append(name.clone(), HeaderValue::from_bytes(b"caf\xe9").unwrap());
        headers.append(name, HeaderValue::from_static("second, with a comma"));
        headers.append("content-type", HeaderValue::from_static("text/plain"));

        assert_eq!(
            warning_lines(&headers),
            vec!["first", "second, with a comma"]
        );
        assert!(warning_lines(&HeaderMap::new()).is_empty());
    }

    fn valid_config_value() -> Value {
        json!({
            "sanshainUrl": "http://localhost:3000",
            "serviceName": "gateway-service",
            "provides": [
                { "file": "specs/openapi.yaml" },
                { "file": "specs/gateway.proto", "apiType": "proto" }
            ],
            "requires": [
                {
                    "serviceName": "user-service",
                    "version": "2.3.0",
                    "outputDirectory": "generated/user-service",
                    "endpoints": [
                        { "method": "GET", "path": "/api/v1/users/{id}" }
                    ]
                }
            ]
        })
    }

    fn require_entry() -> RequireEntry {
        RequireEntry {
            service_name: "user-service".to_string(),
            api_type: ApiType::OpenApi,
            version: "2.3.0".to_string(),
            output_directory: PathBuf::from("generated/user-service"),
            endpoints: vec![Endpoint {
                method: "GET".to_string(),
                path: "/api/v1/users/{id}".to_string(),
            }],
            format: None,
            output_file: None,
        }
    }

    fn config_error(value: &Value) -> String {
        match Config::from_value(value) {
            Err(Error::Config(message)) => message,
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    #[test]
    fn parses_valid_config() {
        let config = match Config::from_value(&valid_config_value()) {
            Ok(config) => config,
            Err(err) => panic!("expected valid config, got {err}"),
        };
        assert_eq!(config.service_name.as_deref(), Some("gateway-service"));
        assert_eq!(
            config.sanshain_url.as_deref(),
            Some("http://localhost:3000")
        );
        assert_eq!(config.provides.len(), 2);
        assert_eq!(config.provides[0].api_type, ApiType::OpenApi);
        assert_eq!(config.provides[1].api_type, ApiType::Proto);
        assert_eq!(config.requires.len(), 1);
        assert_eq!(config.requires[0].version, "2.3.0");
        assert_eq!(config.requires[0].endpoints[0].method, "GET");
    }

    #[test]
    fn grpc_is_proto_for_provides_and_requires() {
        let mut value = valid_config_value();
        value["provides"][1]["apiType"] = json!("grpc");
        value["requires"][0]["apiType"] = json!("grpc");
        let config = match Config::from_value(&value) {
            Ok(config) => config,
            Err(err) => panic!("expected valid config, got {err}"),
        };
        assert_eq!(config.provides[1].api_type, ApiType::Proto);
        assert_eq!(config.requires[0].api_type, ApiType::Proto);
        assert_eq!(config.requires[0].api_type.require_path(), "/require/grpc");
        assert_eq!(config.requires[0].api_type.file_extension(), "proto");
    }

    #[test]
    fn supports_single_provide_object() {
        let value = json!({
            "serviceName": "user-service",
            "provide": { "file": "specs/openapi.yaml" }
        });
        let config = match Config::from_value(&value) {
            Ok(config) => config,
            Err(err) => panic!("expected valid config, got {err}"),
        };
        assert_eq!(config.provides.len(), 1);
        assert_eq!(config.provides[0].file, PathBuf::from("specs/openapi.yaml"));
    }

    #[test]
    fn missing_version_in_requires_names_entry_and_hints_migration() {
        let value = json!({
            "serviceName": "gateway-service",
            "requires": [
                {
                    "serviceName": "user-service",
                    "outputDirectory": "generated/user-service",
                    "endpoints": [{ "method": "GET", "path": "/api/v1/users/{id}" }]
                }
            ]
        });
        let message = config_error(&value);
        assert_eq!(
            message,
            "requires[0] (user-service): missing 'version' — Sanshain 2.0 pins exact versions; add version = \"1.2.0\" (list available: GET /producers/user-service/versions)"
        );
    }

    #[test]
    fn branch_era_fields_are_rejected_by_name_with_hint() {
        let mut requires_entry = json!({
            "serviceName": "user-service",
            "version": "1.2.0",
            "outputDirectory": "generated/user-service",
            "endpoints": [{ "method": "GET", "path": "/x" }]
        });
        let cases = [
            ("branch", "replace it with an exact 'version' pin"),
            ("timeout", "instead of long-polling"),
            ("baseVersion", "dropped optimistic concurrency"),
        ];
        for (field, hint) in cases {
            if let Some(obj) = requires_entry.as_object_mut() {
                obj.insert(field.to_string(), json!("something"));
            }
            let value = json!({
                "serviceName": "gateway-service",
                "requires": [requires_entry.clone()]
            });
            let message = config_error(&value);
            assert!(
                message.contains(&format!("'{field}' is no longer supported")),
                "message for {field} should name the field: {message}"
            );
            assert!(
                message.contains(hint),
                "message for {field} should hint the migration: {message}"
            );
            assert!(
                message.starts_with("requires[0] (user-service): "),
                "message for {field} should name the entry: {message}"
            );
            if let Some(obj) = requires_entry.as_object_mut() {
                obj.remove(field);
            }
        }
    }

    #[test]
    fn release_branches_rejected_at_top_level() {
        let mut value = valid_config_value();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("releaseBranches".to_string(), json!(["main", "master"]));
        }
        let message = config_error(&value);
        assert_eq!(
            message,
            "'releaseBranches' is no longer supported — stability no longer derives from git branches; snapshot is the default and GA is an explicit switch (SANSHAIN_GA=true or --ga)"
        );
    }

    #[test]
    fn stability_in_provides_entry_rejected() {
        let value = json!({
            "serviceName": "gateway-service",
            "provides": [{ "file": "specs/openapi.yaml", "stability": "ga" }]
        });
        let message = config_error(&value);
        assert_eq!(
            message,
            "provides[0]: 'stability' is not configured in sanshain.yaml — snapshot is the default; publish GA explicitly via SANSHAIN_GA=true or --ga"
        );
    }

    #[test]
    fn legacy_client_fields_rejected_with_hints() {
        let cases = [
            ("spec_id", "'serviceName' and the exact 'version'"),
            ("api_key", "SANSHAIN_TOKEN environment variable"),
            ("service_url", "'sanshainUrl'"),
        ];
        for (field, hint) in cases {
            let mut value = valid_config_value();
            if let Some(obj) = value.as_object_mut() {
                obj.insert(field.to_string(), json!("legacy"));
            }
            let message = config_error(&value);
            assert!(
                message.contains(&format!("'{field}' is no longer supported")),
                "message for {field} should name the field: {message}"
            );
            assert!(
                message.contains(hint),
                "message for {field} should hint the migration: {message}"
            );
        }
    }

    #[test]
    fn non_semver_pin_rejected() {
        let value = json!({
            "serviceName": "gateway-service",
            "requires": [
                {
                    "serviceName": "user-service",
                    "version": "latest",
                    "outputDirectory": "generated/user-service",
                    "endpoints": [{ "method": "GET", "path": "/x" }]
                }
            ]
        });
        let message = config_error(&value);
        assert_eq!(
            message,
            "requires[0] (user-service): version 'latest' is not a version — pin MAJOR[.MINOR[.PATCH]], optionally v-prefixed (no ranges, no 'latest')"
        );
    }

    #[test]
    fn empty_endpoints_rejected() {
        let value = json!({
            "serviceName": "gateway-service",
            "requires": [
                {
                    "serviceName": "user-service",
                    "version": "1.0.0",
                    "outputDirectory": "generated/user-service",
                    "endpoints": []
                }
            ]
        });
        let message = config_error(&value);
        assert_eq!(
            message,
            "requires[0] (user-service): 'endpoints' must list at least one endpoint (method + path)"
        );
    }

    /// The command decides what a missing name means (warn and skip, or fail
    /// under strict), so parsing accepts it.
    #[test]
    fn missing_service_name_parses_as_absent() {
        let value = json!({ "provides": [{ "file": "specs/openapi.yaml" }] });
        match Config::from_value(&value) {
            Ok(config) => assert_eq!(config.service_name, None),
            Err(err) => panic!("expected the config to parse, got {err}"),
        }
    }

    #[test]
    fn strict_and_best_effort_default_off_and_load_from_yaml() {
        let plain = Config::from_yaml_str("serviceName: s\n").ok();
        assert_eq!(
            plain.as_ref().map(|c| (c.strict, c.best_effort)),
            Some((false, false))
        );
        let both = Config::from_yaml_str("serviceName: s\nstrict: true\nbestEffort: true\n").ok();
        assert_eq!(both.map(|c| (c.strict, c.best_effort)), Some((true, true)));
    }

    fn unknown(yaml: &str) -> Vec<String> {
        match Config::from_yaml_str(yaml) {
            Ok(config) => config.unknown_fields,
            Err(err) => panic!("expected the config to parse, got {err}"),
        }
    }

    #[test]
    fn a_single_unknown_field_gets_the_cat() {
        let fields = unknown("serviceName: s\ncatalogInf: catalog-info.yaml\n");
        assert_eq!(fields, vec!["catalogInf".to_string()]);
        assert_eq!(
            puzzled_cat(&fields, false).as_deref(),
            Some(
                "   /\\_/\\  ?\n  ( O_o )   sanshain.yaml: unknown field 'catalogInf' - ignored\n ---U-U---"
            )
        );
    }

    #[test]
    fn a_key_that_is_not_a_string_is_reported_by_its_spelling() {
        assert_eq!(
            unknown("serviceName: s\n200: x\ntrue: y\n"),
            ["200", "true"]
        );
    }

    #[test]
    fn only_true_and_false_are_booleans() {
        let loaded = Config::load_yaml_str("serviceName: s\nstrict: yes\n");
        assert_eq!(loaded.map(|l| l.strict).ok(), Some(false));
    }

    #[test]
    fn a_duplicate_key_is_a_configuration_error() {
        assert!(Config::from_yaml_str("serviceName: s\nserviceName: t\n").is_err());
    }

    #[test]
    fn requires_entries_can_share_settings_through_a_merge_key() {
        let config = match Config::from_yaml_str(
            "serviceName: s\nrequires:\n  - &u\n    serviceName: u\n    version: 1.0.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /a\n  - <<: *u\n    outputDirectory: out2\n",
        ) {
            Ok(config) => config,
            Err(err) => panic!("expected the config to parse, got {err}"),
        };
        assert!(
            config.unknown_fields.is_empty(),
            "{:?}",
            config.unknown_fields
        );
        assert_eq!(config.requires[1].service_name, "u");
        assert_eq!(config.requires[1].output_directory, PathBuf::from("out2"));
    }

    #[test]
    fn several_unknown_fields_are_listed_in_file_order_with_their_paths() {
        let fields = unknown(
            r#"
zebra: 1
serviceName: s
provide:
  file: a.yaml
  fiel: b.yaml
provides:
  - file: c.yaml
  - file: d.yaml
    verison: 1.0.0
requires:
  - serviceName: u
    version: 1.0.0
    outputDirectroy: out
    outputDirectory: out
    endpoints:
      - method: GET
        path: /a
      - method: GET
        path: /b
      - methd: GET
        method: GET
        path: /c
catalogInf: x
"#,
        );
        assert_eq!(
            fields,
            vec![
                "zebra",
                "provide.fiel",
                "provides[1].verison",
                "requires[0].outputDirectroy",
                "requires[0].endpoints[2].methd",
                "catalogInf",
            ]
        );
        assert_eq!(
            puzzled_cat(&fields[..2], false).as_deref(),
            Some(
                "   /\\_/\\  ?\n  ( O_o )   sanshain.yaml: unknown fields 'zebra', 'provide.fiel' - ignored\n ---U-U---"
            )
        );
    }

    #[test]
    fn under_strict_the_cat_rejects() {
        let cat = puzzled_cat(&["catalogInf".to_string()], true);
        assert_eq!(
            cat.as_deref(),
            Some(
                "   /\\_/\\  ?\n  ( O_o )   sanshain.yaml: unknown field 'catalogInf' - rejected (strict)\n ---U-U---"
            )
        );
    }

    #[test]
    fn fields_another_client_knows_get_no_cat() {
        let fields = unknown(
            r#"
sanshainUrl: http://x
serviceName: s
clientName: c
annotations:
  - scope: system
    name: jenkins
    value: https://jenkins.corp/job/payments
compression: true
bestEffort: false
strict: false
force: true
insecure: true
combine: true
catalogInfo: catalog-info.yaml
autoGa: true
provide:
  file: a.yaml
  apiType: openapi
  retired: false
  openApiFile: a.yaml
  asyncApiFile: b.yaml
  protoFile: c.proto
  combine: true
requires:
  - serviceName: u
    apiType: openapi
    version: 1.0.0
    outputDirectory: out
    endpoints:
      - method: GET
        path: /a
"#,
        );
        assert!(fields.is_empty(), "got: {fields:?}");
        assert_eq!(puzzled_cat(&fields, true), None);
    }

    #[test]
    fn a_legacy_field_still_errors_before_any_cat() {
        let err = Config::from_yaml_str(
            "serviceName: s\ncatalogInf: x\nrequires:\n  - serviceName: u\n    branch: main\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /a\n",
        );
        match err {
            Err(Error::Config(message)) => {
                assert!(
                    message.contains("'branch' is no longer supported"),
                    "{message}"
                );
            }
            other => panic!("expected the legacy error, got {other:?}"),
        }
    }

    const PINS: &str = "# the pins\nserviceName: shop\nrequires:\n  - serviceName: orders   # the order API\n    version: \"1.0.0\"\n    outputDirectory: gen\n    endpoints:\n      - method: GET\n        path: /v1/orders\n      - { method: GET, path: \"/v1/orders/{id}\" }\n  - serviceName: billing\n    version: 2.0.0\n    outputDirectory: gen\n    endpoints: [{ method: POST, path: /invoices }]\n";

    fn replacement(method: &str, path: &str, to_method: &str, to_path: &str) -> PlannedReplacement {
        PlannedReplacement {
            method: method.to_string(),
            path: path.to_string(),
            replaced_by: PlannedEndpoint {
                method: to_method.to_string(),
                path: to_path.to_string(),
            },
        }
    }

    #[test]
    fn yaml_moves_change_only_the_values_and_keep_comments_and_quotes() {
        let moves = vec![YamlMove {
            index: 0,
            version: "1.4.0".to_string(),
            endpoints: vec![replacement(
                "GET",
                "/v1/orders/{id}",
                "POST",
                "/v2/orders/lookup",
            )],
        }];
        let moved = apply_yaml_moves(PINS, &moves).unwrap();
        assert_eq!(
            moved,
            PINS.replace("version: \"1.0.0\"", "version: \"1.4.0\"")
                .replace(
                    "{ method: GET, path: \"/v1/orders/{id}\" }",
                    "{ method: POST, path: \"/v2/orders/lookup\" }"
                )
        );
        let block = vec![YamlMove {
            index: 0,
            version: "1.4.0".to_string(),
            endpoints: vec![replacement("GET", "/v1/orders", "POST", "/v2/orders")],
        }];
        let moved = apply_yaml_moves(PINS, &block).unwrap();
        assert!(
            moved.contains("      - method: POST\n        path: /v2/orders\n"),
            "{moved}"
        );
        let second = vec![YamlMove {
            index: 1,
            version: "2.1.0".to_string(),
            endpoints: Vec::new(),
        }];
        assert!(
            apply_yaml_moves(PINS, &second)
                .unwrap()
                .contains("    version: 2.1.0\n")
        );
    }

    #[test]
    fn yaml_moves_keep_crlf_and_refuse_what_the_file_lacks() {
        let crlf = "requires:\r\n  - serviceName: a\r\n    version: 1.0.0\r\n";
        let one = |index| {
            vec![YamlMove {
                index,
                version: "1.1.0".to_string(),
                endpoints: Vec::new(),
            }]
        };
        assert_eq!(
            apply_yaml_moves(crlf, &one(0)).unwrap(),
            "requires:\r\n  - serviceName: a\r\n    version: 1.1.0\r\n"
        );
        assert!(apply_yaml_moves(crlf, &one(2)).is_err());
        let missing = vec![YamlMove {
            index: 0,
            version: "1.1.0".to_string(),
            endpoints: vec![replacement("GET", "/nope", "GET", "/new")],
        }];
        assert!(apply_yaml_moves(crlf, &missing).is_err());
    }

    #[test]
    fn yaml_moves_pick_the_endpoint_by_method_and_path_and_skip_comments() {
        let text = "requires:\n  - serviceName: a\n    # version: 0.0.1\n    version: 1.0.0\n    endpoints:\n      - method: GET\n        path: /orders\n      - method: POST\n        # path: /orders\n        path: /orders\n      - { method: GET, path: /x }\n      - { path: /x, method: PUT }\n";
        let moves = vec![YamlMove {
            index: 0,
            version: "1.1.0".to_string(),
            endpoints: vec![
                replacement("POST", "/orders", "PUT", "/v2/orders"),
                replacement("PUT", "/x", "PATCH", "/y"),
            ],
        }];
        let moved = apply_yaml_moves(text, &moves).unwrap();
        assert_eq!(
            moved,
            text.replace("    version: 1.0.0", "    version: 1.1.0")
                .replace(
                    "      - method: POST\n        # path: /orders\n        path: /orders\n",
                    "      - method: PUT\n        # path: /orders\n        path: /v2/orders\n"
                )
                .replace("{ path: /x, method: PUT }", "{ path: /y, method: PATCH }")
        );
        let wrong = vec![YamlMove {
            index: 0,
            version: "1.1.0".to_string(),
            endpoints: vec![replacement("DELETE", "/orders", "GET", "/z")],
        }];
        assert!(apply_yaml_moves(text, &wrong).is_err());
    }

    #[test]
    fn yaml_moves_leave_lookalike_keys_and_refuse_files_without_the_require() {
        let text = "requires:\n  - serviceName: a\n    myversion: 9\n    version 1\n    version:\n    version: 1.0.0\n    endpoints: [{ path: /x }, { method: GET, path: /y\nstrict: true\n";
        let one = |endpoints: Vec<PlannedReplacement>| {
            vec![YamlMove {
                index: 0,
                version: "1.1.0".to_string(),
                endpoints,
            }]
        };
        let moved = apply_yaml_moves(text, &one(Vec::new())).unwrap();
        assert!(
            moved.contains("    myversion: 9\n    version 1\n    version:\n    version: 1.1.0\n"),
            "{moved}"
        );
        assert!(apply_yaml_moves(text, &one(vec![replacement("GET", "/x", "GET", "/z")])).is_err());
        let moved =
            apply_yaml_moves(text, &one(vec![replacement("GET", "/y", "POST", "/z")])).unwrap();
        assert!(moved.contains("{ method: POST, path: /z\n"), "{moved}");
        assert!(apply_yaml_moves("serviceName: a\n", &one(Vec::new())).is_err());
        let block = "requires:\n  - serviceName: a\n    version: 1.0.0\n    endpoints:\n      - path: /x\n        # method: POST\n        method: GET\n";
        let moved =
            apply_yaml_moves(block, &one(vec![replacement("GET", "/x", "PUT", "/y")])).unwrap();
        assert!(
            moved.ends_with("      - path: /y\n        # method: POST\n        method: PUT\n"),
            "{moved}"
        );
    }

    #[test]
    fn an_upgrade_proposal_reads_as_the_notice() {
        let proposal = UpgradeProposal {
            producer: "p".to_string(),
            version: "1.0.0".to_string(),
            upgrade: "1.1.0".to_string(),
        };
        assert!(
            proposal
                .to_string()
                .starts_with("Sanshain: p 1.0.0 -> 1.1.0 breaks none")
        );
        assert_eq!(upgrade_plan_payload(&[]), json!({ "requires": [] }));
    }

    #[test]
    fn yaml_moves_skip_pins_that_stay() {
        let plan = vec![
            PlannedUpgrade {
                producername: "a".to_string(),
                version: "1.0.0".to_string(),
                found: true,
                upgrade: None,
                replaced: Vec::new(),
            },
            PlannedUpgrade {
                producername: "b".to_string(),
                version: "1.0.0".to_string(),
                found: true,
                upgrade: Some("1.2.0".to_string()),
                replaced: Vec::new(),
            },
        ];
        assert_eq!(
            yaml_moves(&plan),
            vec![YamlMove {
                index: 1,
                version: "1.2.0".to_string(),
                endpoints: Vec::new()
            }]
        );
    }

    #[test]
    fn catalog_payload_sends_trunk_for_trunk_and_the_tag_for_a_tag() {
        let trunk = catalog_payload("kind: Component", &Stream::Trunk, true);
        assert_eq!(
            trunk,
            json!({ "catalog_info_yaml": "kind: Component", "trunk": true })
        );
        let plain = catalog_payload("kind: Component", &Stream::None, true);
        assert_eq!(plain, json!({ "catalog_info_yaml": "kind: Component" }));
        let tag = Stream::Tag("R".to_string());
        let tagged = catalog_payload("kind: Component", &tag, true);
        assert_eq!(
            tagged,
            json!({ "catalog_info_yaml": "kind: Component", "tag": "R" })
        );
        let refused = catalog_payload("kind: Component", &tag, false);
        assert_eq!(refused, json!({ "catalog_info_yaml": "kind: Component" }));
        assert!(tag_field_refused(
            "unknown field `tag`, expected one of `catalog_info_yaml`, `trunk`"
        ));
        assert!(!tag_field_refused("unknown field `tags`"));
    }

    #[test]
    fn catalog_errors_name_the_fix() {
        // A 400 is only an old pre-release service's answer: no special case.
        assert_eq!(
            catalog_error_message(
                400,
                r#"{"error":"no Component named 'svc'"}"#,
                Some("2.4.0")
            ),
            "catalog failed (400): no Component named 'svc'"
        );
        assert_eq!(
            catalog_error_message(404, "", Some("2.3.1")),
            "sanshain catalog needs Sanshain Service 2.4.0 or later (server is 2.3.1)"
        );
        assert_eq!(
            catalog_error_message(404, "", None),
            "sanshain catalog needs Sanshain Service 2.4.0 or later (server version unknown)"
        );
        assert_eq!(
            catalog_error_message(413, r#"{"error":"too large"}"#, None),
            "catalog failed (413): too large"
        );
    }

    #[test]
    fn path_segments_are_percent_encoded() {
        assert_eq!(
            encode_path_segment("orders-service_1.x~"),
            "orders-service_1.x~"
        );
        assert_eq!(encode_path_segment("a b/c?ä"), "a%20b%2Fc%3F%C3%A4");
    }

    #[test]
    fn catalog_info_loads_from_yaml() {
        let config = Config::from_yaml_str("serviceName: s\ncatalogInfo: catalog-info.yaml\n").ok();
        assert_eq!(
            config.and_then(|c| c.catalog_info),
            Some(PathBuf::from("catalog-info.yaml"))
        );
    }

    #[test]
    fn unknown_fields_are_known_even_when_a_later_validation_fails() {
        let loaded = match Config::load_yaml_str(
            "serviceName: s\nrequires:\n  - serviceName: u\n    verison: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /a\n",
        ) {
            Ok(loaded) => loaded,
            Err(err) => panic!("only the later validation should fail, got {err}"),
        };
        assert_eq!(loaded.unknown_fields, vec!["requires[0].verison"]);
        match loaded.config {
            Err(Error::Config(message)) => {
                assert!(message.contains("missing 'version'"), "{message}");
            }
            other => panic!("expected the missing-version error, got {other:?}"),
        }
    }

    #[test]
    fn strict_in_the_file_is_readable_when_validation_fails() {
        let loaded = Config::load_yaml_str("strict: true\nrequires:\n  - serviceName: u\n");
        assert!(loaded.as_ref().is_ok_and(|l| l.strict && l.config.is_err()));
    }

    fn asyncapi_entry_yaml(extra: &str) -> String {
        format!(
            "serviceName: s\nrequires:\n  - serviceName: events\n    version: 1.0.0\n    outputDirectory: out\n{extra}    endpoints:\n      - method: SUB\n        path: user/signup\n"
        )
    }

    #[test]
    fn format_openapi_on_an_asyncapi_entry_is_known_and_parsed() {
        let loaded = Config::load_yaml_str(&asyncapi_entry_yaml(
            "    apiType: asyncapi\n    format: openapi\n",
        ));
        let Ok(loaded) = loaded else {
            panic!("the config should load");
        };
        assert!(
            loaded.unknown_fields.is_empty(),
            "no cat: {:?}",
            loaded.unknown_fields
        );
        let format = loaded.config.ok().and_then(|c| c.requires[0].format);
        assert_eq!(format, Some(RequireFormat::OpenApi));
        let plain = Config::from_yaml_str(&asyncapi_entry_yaml("    apiType: asyncapi\n")).ok();
        assert_eq!(plain.and_then(|c| c.requires[0].format), None);
    }

    #[test]
    fn format_with_another_api_type_is_a_configuration_error() {
        for extra in [
            "    format: openapi\n",
            "    apiType: proto\n    format: openapi\n",
        ] {
            match Config::from_yaml_str(&asyncapi_entry_yaml(extra)) {
                Err(Error::Config(message)) => {
                    assert!(message.starts_with("requires[0] (events): "), "{message}");
                    assert!(
                        message.contains("'format: openapi' with 'apiType: asyncapi'"),
                        "{message}"
                    );
                }
                other => panic!("expected a configuration error, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_unknown_format_value_is_a_configuration_error() {
        match Config::from_yaml_str(&asyncapi_entry_yaml(
            "    apiType: asyncapi\n    format: json-schema\n",
        )) {
            Err(Error::Config(message)) => {
                assert!(
                    message
                        .starts_with("requires[0] (events): format 'json-schema' is not supported"),
                    "{message}"
                );
            }
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    fn output_entry(name: &str, dir: &str, extra: &str) -> String {
        format!(
            "  - serviceName: {name}\n    version: 1.0.0\n    outputDirectory: {dir}\n{extra}    endpoints: [{{ method: GET, path: /a }}]\n"
        )
    }

    fn output_config(requires: &str) -> Result<Config> {
        Config::from_yaml_str(&format!("serviceName: s\nrequires:\n{requires}"))
    }

    #[test]
    fn output_file_is_known_and_names_the_file() {
        let loaded = Config::load_yaml_str(&format!(
            "serviceName: s\nrequires:\n{}",
            output_entry("users", "out", "    outputFile: users-api.yaml\n")
        ));
        let Ok(loaded) = loaded else {
            panic!("the config should load");
        };
        assert!(
            loaded.unknown_fields.is_empty(),
            "no cat: {:?}",
            loaded.unknown_fields
        );
        let Ok(config) = loaded.config else {
            panic!("the config should validate");
        };
        assert_eq!(
            config.requires[0].output_file.as_deref(),
            Some("users-api.yaml")
        );
        assert_eq!(
            config.requires[0].output_path(),
            PathBuf::from("out/users-api.yaml")
        );
    }

    #[test]
    fn without_output_file_the_name_is_the_service_name() {
        let Ok(config) = output_config(&output_entry("users", "out", "")) else {
            panic!("the config should load");
        };
        assert_eq!(config.requires[0].output_file, None);
        assert_eq!(
            config.requires[0].output_path(),
            PathBuf::from("out/users.yaml")
        );
        let mut proto = require_entry();
        proto.api_type = ApiType::Proto;
        assert_eq!(
            proto.output_path(),
            PathBuf::from("generated/user-service/user-service.proto")
        );
    }

    #[test]
    fn an_output_file_without_a_value_counts_as_absent() {
        for extra in [
            "    outputFile:\n",
            "    outputFile: ~\n",
            "    outputFile: null\n",
        ] {
            let Ok(config) = output_config(&output_entry("users", "out", extra)) else {
                panic!("{extra}: the config should load");
            };
            assert_eq!(config.requires[0].output_file, None, "{extra}");
            assert_eq!(
                config.requires[0].output_path(),
                PathBuf::from("out/users.yaml"),
                "{extra}"
            );
        }
    }

    #[test]
    fn an_output_file_that_is_no_plain_file_name_is_refused() {
        for (value, expected) in [
            (
                "sub/users.yaml",
                "outputFile 'sub/users.yaml' is not a plain file name",
            ),
            (
                "'sub\\users.yaml'",
                "outputFile 'sub\\users.yaml' is not a plain file name",
            ),
            ("'.'", "outputFile '.' is not a plain file name"),
            ("'..'", "outputFile '..' is not a plain file name"),
            ("''", "'outputFile' is blank"),
            ("'   '", "'outputFile' is blank"),
            ("[a]", "'outputFile' must be a file name"),
            ("42", "'outputFile' must be a file name"),
            ("{ a: b }", "'outputFile' must be a file name"),
        ] {
            let extra = format!("    outputFile: {value}\n");
            match output_config(&output_entry("users", "out", &extra)) {
                Err(Error::Config(message)) => {
                    assert!(
                        message.starts_with(&format!("requires[0] (users): {expected}")),
                        "{value}: {message}"
                    );
                }
                other => panic!("{value}: expected a configuration error, got {other:?}"),
            }
        }
    }

    #[test]
    fn two_entries_writing_the_same_file_are_refused_naming_both() {
        for (first, second) in [
            (
                output_entry("users", "out", "    outputFile: api.yaml\n"),
                output_entry("orders", "out/", "    outputFile: api.yaml\n"),
            ),
            (
                output_entry("users", "out", ""),
                output_entry("orders", "out", "    outputFile: users.yaml\n"),
            ),
            (
                output_entry("users", "out", ""),
                output_entry("users", "out", ""),
            ),
        ] {
            match output_config(&format!("{first}{second}")) {
                Err(Error::Config(message)) => {
                    assert!(message.starts_with("requires[1] ("), "{message}");
                    assert!(message.contains("as requires[0] (users)"), "{message}");
                    assert!(message.contains("'outputFile'"), "{message}");
                }
                other => panic!("expected a configuration error, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_same_file_name_in_other_folders_or_other_names_load() {
        let requires = format!(
            "{}{}{}",
            output_entry("users", "out", "    outputFile: api.yaml\n"),
            output_entry("orders", "elsewhere", "    outputFile: api.yaml\n"),
            output_entry("billing", "out", ""),
        );
        assert!(output_config(&requires).is_ok());
    }

    #[test]
    fn output_file_leaves_the_requires_hash_alone() {
        let plain = output_config(&output_entry("users", "out", "")).ok();
        let named = output_config(&output_entry("users", "out", "    outputFile: api.yaml\n")).ok();
        assert_eq!(
            plain.and_then(|c| c.requires_hash()),
            named.and_then(|c| c.requires_hash())
        );
    }

    #[test]
    fn the_format_rides_the_query_only_when_set() {
        let mut entry = require_entry();
        let plain = require_query("c", &entry, &entry.endpoints[0], &Stream::None);
        assert!(plain.iter().all(|(k, _)| *k != "format"), "got: {plain:?}");
        entry.api_type = ApiType::AsyncApi;
        entry.format = Some(RequireFormat::OpenApi);
        let query = require_query("c", &entry, &entry.endpoints[0], &Stream::None);
        assert!(query.contains(&("format", "openapi")), "got: {query:?}");
    }

    #[test]
    fn only_a_pre_2_4_service_rejecting_format_counts_as_too_old() {
        let mut entry = require_entry();
        entry.api_type = ApiType::AsyncApi;
        entry.format = Some(RequireFormat::OpenApi);
        let body = r#"{"error":"unknown field `format`"}"#;
        assert!(rejected_format_on_old_server(
            &entry,
            400,
            body,
            Some("2.3.9")
        ));
        assert!(rejected_format_on_old_server(&entry, 400, body, None));
        assert!(rejected_format_on_old_server(
            &entry,
            400,
            "Unknown FORMAT",
            Some("v2")
        ));
        assert!(!rejected_format_on_old_server(
            &entry,
            400,
            body,
            Some("2.4.0")
        ));
        assert!(!rejected_format_on_old_server(
            &entry,
            400,
            body,
            Some("3.0.0")
        ));
        assert!(!rejected_format_on_old_server(
            &entry,
            400,
            "bad payload",
            Some("2.3.0")
        ));
        assert!(!rejected_format_on_old_server(
            &entry,
            404,
            body,
            Some("2.3.0")
        ));
        entry.format = None;
        assert!(!rejected_format_on_old_server(
            &entry,
            400,
            body,
            Some("2.3.0")
        ));
    }

    #[test]
    fn only_a_document_with_a_top_level_openapi_key_is_openapi() {
        assert!(is_openapi_document("openapi: 3.0.3\ninfo: {}\n"));
        assert!(is_openapi_document(r#"{"openapi":"3.1.0"}"#));
        assert!(!is_openapi_document("asyncapi: 2.6.0\nchannels: {}\n"));
        assert!(!is_openapi_document("info:\n  openapi: 3.0.3\n"));
        assert!(!is_openapi_document("not: [yaml"));
    }

    #[test]
    fn a_set_environment_overrides_the_yaml_switch_and_the_flag_overrides_both() {
        assert!(!resolve_switch_with(false, None, false));
        assert!(resolve_switch_with(false, None, true));
        assert!(resolve_switch_with(false, Some("1"), false));
        assert!(resolve_switch_with(false, Some(" TRUE "), false));
        // A set environment variable decides either way, as in sanshain-js.
        assert!(!resolve_switch_with(false, Some("false"), true));
        assert!(!resolve_switch_with(false, Some("yes"), true));
        // An empty variable counts as unset.
        assert!(resolve_switch_with(false, Some(""), true));
        assert!(resolve_switch_with(true, Some("false"), false));
    }

    #[test]
    fn stability_defaults_to_snapshot() {
        assert_eq!(resolve_stability_with(false, None), Stability::Snapshot);
        assert_eq!(
            resolve_stability_with(false, Some("false")),
            Stability::Snapshot
        );
        assert_eq!(
            resolve_stability_with(false, Some("yes")),
            Stability::Snapshot
        );
    }

    #[test]
    fn ga_switch_via_env_or_flag() {
        assert_eq!(resolve_stability_with(false, Some("true")), Stability::Ga);
        assert_eq!(resolve_stability_with(false, Some("TRUE")), Stability::Ga);
        assert_eq!(resolve_stability_with(false, Some("1")), Stability::Ga);
        assert_eq!(resolve_stability_with(true, None), Stability::Ga);
        // The explicit flag wins even when the environment says otherwise.
        assert_eq!(resolve_stability_with(true, Some("false")), Stability::Ga);
    }

    /// The autoGa table every Sanshain client tests: (autoGa, stream declared,
    /// GA flag, SANSHAIN_GA) and the stability it resolves to.
    #[test]
    fn auto_ga_makes_a_declared_stream_ga_unless_the_switch_is_set() {
        let (trunk, tag, none) = (
            Stream::resolve_with(true, None, None, None),
            Stream::resolve_with(false, Some("release-1"), None, None),
            Stream::resolve_with(false, None, None, None),
        );
        let declared = |(stream, warning): &(Stream, Option<&str>)| {
            *stream != Stream::None || warning.is_some()
        };
        let both = Stream::resolve_with(true, Some("release-1"), None, None);
        assert_eq!(both.0, Stream::None);
        let cases = [
            // autoGa, stream, ga flag, SANSHAIN_GA, expected
            (true, &trunk, None, None, Stability::Ga),
            (true, &tag, None, None, Stability::Ga),
            (true, &none, None, None, Stability::Snapshot),
            (true, &trunk, None, Some("false"), Stability::Snapshot),
            (true, &trunk, Some(false), None, Stability::Snapshot),
            (false, &trunk, None, None, Stability::Snapshot),
            (false, &none, None, Some("true"), Stability::Ga),
            (true, &none, Some(true), Some("false"), Stability::Ga),
            // Both trunk and a tag send neither, but still declared a stream.
            (true, &both, None, None, Stability::Ga),
        ];
        for (auto_ga, stream, flag, env, expected) in cases {
            assert_eq!(
                Stability::resolve_with(flag, env, auto_ga, declared(stream)),
                expected,
                "autoGa {auto_ga}, stream {:?}, flag {flag:?}, SANSHAIN_GA {env:?}",
                stream.0
            );
        }
    }

    #[test]
    fn a_blank_ga_variable_is_unset_and_any_other_value_decides() {
        for blank in ["", " ", "\n"] {
            assert_eq!(
                Stability::resolve_with(None, Some(blank), true, true),
                Stability::Ga,
                "{blank:?}"
            );
        }
        for off in ["no", "0", "FALSE"] {
            assert_eq!(
                Stability::resolve_with(None, Some(off), true, true),
                Stability::Snapshot,
                "{off:?}"
            );
        }
        assert_eq!(
            Stability::resolve_with(None, Some(" 1 "), false, false),
            Stability::Ga
        );
    }

    #[test]
    fn auto_ga_defaults_off_and_loads_from_yaml() {
        let plain = Config::from_yaml_str("serviceName: s\n").ok();
        assert_eq!(plain.map(|c| c.auto_ga), Some(false));
        let on = Config::from_yaml_str("serviceName: s\nautoGa: true\n").ok();
        assert_eq!(on.as_ref().map(|c| c.auto_ga), Some(true));
        assert_eq!(on.map(|c| c.unknown_fields), Some(Vec::new()));
        match Config::from_yaml_str("serviceName: s\nautoGa: yes\n") {
            Err(Error::Config(message)) => assert!(message.contains("invalid"), "{message}"),
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    #[test]
    fn switches_are_true_or_1_trimmed_and_case_insensitive() {
        for on in ["1", "true", "TRUE", " true ", "True\n"] {
            assert!(is_switch_on(Some(on)), "{on:?} should switch on");
        }
        for off in ["yes", "on", "0", "false", "", " ", "truely"] {
            assert!(!is_switch_on(Some(off)), "{off:?} should stay off");
        }
        assert!(!is_switch_on(None));
    }

    #[test]
    fn ga_and_trunk_read_their_switch_the_same_way() {
        for (value, on) in [
            ("1", true),
            ("TRUE", true),
            (" true ", true),
            ("yes", false),
        ] {
            let expected = if on {
                Stability::Ga
            } else {
                Stability::Snapshot
            };
            assert_eq!(resolve_stability_with(false, Some(value)), expected);
            let stream = Some(Stream::resolve_with(false, None, Some(value), None).0);
            let expected = if on { Stream::Trunk } else { Stream::None };
            assert_eq!(stream, Some(expected), "SANSHAIN_TRUNK={value:?}");
        }
    }

    #[test]
    fn provide_payload_carries_stability_and_no_branch_era_fields() {
        let payload = provide_payload(
            "gateway-service",
            ApiType::OpenApi,
            "openapi: 3.0.3",
            Stability::Snapshot,
            &Stream::None,
        );
        assert_eq!(payload["producername"], "gateway-service");
        assert_eq!(payload["openapi_yaml"], "openapi: 3.0.3");
        assert_eq!(payload["stability"], "snapshot");
        let keys: Vec<&str> = payload
            .as_object()
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        for gone in ["branch", "base_version", "baseVersion", "force", "timeout"] {
            assert!(!keys.contains(&gone), "payload must not carry '{gone}'");
        }
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn origin_flags_beat_the_environment_which_beats_the_runner() {
        let env = env_of(&[
            ("SANSHAIN_BUILD_URL", "https://ci/env"),
            ("SANSHAIN_CHANGE_URL", "https://git/env"),
            ("SANSHAIN_TICKETS", "ENV-1"),
            ("SANSHAIN_NOTE", "env"),
            ("BUILD_URL", "https://jenkins/7"),
        ]);
        let flags = OriginFlags {
            build_url: Some(" https://ci/flag "),
            change_url: Some("https://git/flag"),
            tickets: Some("A-1, A-2 ,A-1,"),
            note: Some(" flag "),
        };
        assert_eq!(
            Origin::resolve_with(&flags, &env),
            Origin {
                build_url: Some("https://ci/flag".into()),
                change_url: Some("https://git/flag".into()),
                tickets: vec!["A-1".into(), "A-2".into()],
                note: Some("flag".into()),
            }
        );
        let from_env = Origin::resolve_with(&OriginFlags::default(), &env);
        assert_eq!(from_env.build_url.as_deref(), Some("https://ci/env"));
        assert_eq!(from_env.tickets, vec!["ENV-1".to_string()]);
        assert!(Origin::resolve_with(&OriginFlags::default(), env_of(&[])).is_empty());
    }

    #[test]
    fn origin_reads_github_gitlab_and_jenkins() {
        let gh = Origin::resolve_with(
            &OriginFlags::default(),
            env_of(&[
                ("GITHUB_SERVER_URL", "https://github.com"),
                ("GITHUB_REPOSITORY", "acme/orders"),
                ("GITHUB_RUN_ID", "123"),
                ("GITHUB_REF", "refs/pull/42/merge"),
            ]),
        );
        assert_eq!(
            gh.build_url.as_deref(),
            Some("https://github.com/acme/orders/actions/runs/123")
        );
        assert_eq!(
            gh.change_url.as_deref(),
            Some("https://github.com/acme/orders/pull/42")
        );
        let gl = Origin::resolve_with(
            &OriginFlags::default(),
            env_of(&[
                ("CI_JOB_URL", "https://gitlab/acme/orders/-/jobs/7"),
                ("CI_MERGE_REQUEST_PROJECT_URL", "https://gitlab/acme/orders"),
                ("CI_MERGE_REQUEST_IID", "12"),
            ]),
        );
        assert_eq!(
            gl.change_url.as_deref(),
            Some("https://gitlab/acme/orders/-/merge_requests/12")
        );
        let jk = Origin::resolve_with(
            &OriginFlags::default(),
            env_of(&[
                ("BUILD_URL", "https://jenkins/job/7/"),
                ("CHANGE_URL", "https://bitbucket/pr/5"),
            ]),
        );
        assert_eq!(jk.build_url.as_deref(), Some("https://jenkins/job/7/"));
        assert_eq!(jk.change_url.as_deref(), Some("https://bitbucket/pr/5"));
        let push = Origin::resolve_with(
            &OriginFlags::default(),
            env_of(&[
                ("GITHUB_SERVER_URL", "https://github.com"),
                ("GITHUB_REPOSITORY", "a/b"),
                ("GITHUB_REF", "refs/heads/main"),
            ]),
        );
        assert_eq!(push.change_url, None);
    }

    fn no_git() -> Option<String> {
        None
    }

    fn branch(env: &[(&str, &str)]) -> Option<String> {
        GitBranches::resolve_with(None, env_of(env), no_git).branch
    }

    #[test]
    fn the_branch_flag_beats_the_environment_which_beats_the_runner_and_git() {
        let env = env_of(&[
            ("SANSHAIN_BRANCH", "env-branch"),
            ("GITHUB_REF_NAME", "main"),
        ]);
        let from_flag =
            GitBranches::resolve_with(Some(" flag-branch "), &env, || Some("local".into()));
        assert_eq!(from_flag.branch.as_deref(), Some("flag-branch"));
        assert_eq!(
            GitBranches::resolve_with(None, &env, || Some("local".into())).branch,
            Some("env-branch".into())
        );
        assert_eq!(
            GitBranches::resolve_with(Some("  "), env_of(&[]), || Some("local".into())),
            GitBranches {
                branch: Some("local".into()),
                target_branch: None,
            }
        );
        assert!(GitBranches::resolve_with(None, env_of(&[]), no_git).is_empty());
    }

    #[test]
    fn git_is_asked_only_when_nothing_else_names_a_branch() {
        let asked = std::cell::Cell::new(false);
        let branches = GitBranches::resolve_with(None, env_of(&[("BRANCH_NAME", "main")]), || {
            asked.set(true);
            Some("local".into())
        });
        assert_eq!(branches.branch.as_deref(), Some("main"));
        assert!(!asked.get());
    }

    #[test]
    fn the_branches_come_from_github_gitlab_and_jenkins() {
        let pull = GitBranches::resolve_with(
            None,
            env_of(&[
                ("GITHUB_HEAD_REF", "feature/users"),
                ("GITHUB_REF_NAME", "42/merge"),
                ("GITHUB_BASE_REF", "main"),
            ]),
            no_git,
        );
        assert_eq!(
            pull,
            GitBranches {
                branch: Some("feature/users".into()),
                target_branch: Some("main".into()),
            }
        );
        // A push build sets GITHUB_HEAD_REF and GITHUB_BASE_REF empty.
        let push = GitBranches::resolve_with(
            None,
            env_of(&[
                ("GITHUB_HEAD_REF", ""),
                ("GITHUB_REF_NAME", "main"),
                ("GITHUB_BASE_REF", ""),
            ]),
            no_git,
        );
        assert_eq!(push.branch.as_deref(), Some("main"));
        assert_eq!(push.target_branch, None);
        let merge_request = GitBranches::resolve_with(
            None,
            env_of(&[
                ("CI_MERGE_REQUEST_SOURCE_BRANCH_NAME", "feature/users"),
                ("CI_COMMIT_REF_NAME", "develop"),
                ("CI_MERGE_REQUEST_TARGET_BRANCH_NAME", "develop"),
            ]),
            no_git,
        );
        assert_eq!(merge_request.branch.as_deref(), Some("feature/users"));
        assert_eq!(merge_request.target_branch.as_deref(), Some("develop"));
        assert_eq!(
            branch(&[("CI_COMMIT_REF_NAME", "develop")]).as_deref(),
            Some("develop")
        );
        let change = GitBranches::resolve_with(
            None,
            env_of(&[
                ("CHANGE_BRANCH", "feature/users"),
                ("BRANCH_NAME", "PR-7"),
                ("CHANGE_TARGET", "main"),
            ]),
            no_git,
        );
        assert_eq!(change.branch.as_deref(), Some("feature/users"));
        assert_eq!(change.target_branch.as_deref(), Some("main"));
        assert_eq!(branch(&[("BRANCH_NAME", "main")]).as_deref(), Some("main"));
    }

    #[test]
    fn the_branches_travel_in_the_payload_only_when_known() {
        let mut map = serde_json::Map::new();
        GitBranches {
            branch: Some("feature/users".into()),
            target_branch: Some("main".into()),
        }
        .apply_to_payload(&mut map);
        assert_eq!(
            Value::Object(map),
            json!({"git_branch": "feature/users", "git_target_branch": "main"})
        );
        let mut map = serde_json::Map::new();
        GitBranches {
            branch: Some("main".into()),
            target_branch: None,
        }
        .apply_to_payload(&mut map);
        assert_eq!(Value::Object(map), json!({"git_branch": "main"}));
    }

    #[test]
    fn only_a_refusal_naming_a_branch_field_drops_the_branches() {
        assert!(git_branch_field_refused(
            "unknown field `git_branch`, expected one of `build_url`"
        ));
        assert!(git_branch_field_refused(
            "unknown field `git_target_branch`"
        ));
        assert!(!git_branch_field_refused(
            "unknown field `colour`, expected one of `git_branch`, `git_target_branch`"
        ));
        assert!(requires_hash_field_refused(
            "unknown field `requires_hash`, expected one of `version`"
        ));
        assert!(!requires_hash_field_refused(
            "unknown field `colour`, expected one of `requires_hash`"
        ));
    }

    const VECTOR_HASH: &str = "9ec074b7c58fcb5bf4dae1e12d285a617adf3310785b31d33ac4e0820afa35ca";

    fn requires_hash(requires: &str) -> Option<String> {
        match Config::from_yaml_str(&format!("serviceName: shop\nrequires:\n{requires}")) {
            Ok(config) => config.requires_hash(),
            Err(err) => panic!("config does not load: {err}"),
        }
    }

    const ORDERS: &str = "  - serviceName: orders\n    version: 2.5.0\n    outputDirectory: gen\n    endpoints: [{ method: GET, path: /orders }]\n";
    const BILLING: &str = "  - serviceName: billing\n    version: 1.0.0\n    outputDirectory: gen\n    endpoints: [{ method: POST, path: /invoices }]\n";

    #[test]
    fn the_requires_hash_matches_the_shared_test_vector() {
        assert_eq!(
            requires_hash(&format!("{ORDERS}{BILLING}")).as_deref(),
            Some(VECTOR_HASH)
        );
    }

    #[test]
    fn the_requires_hash_ignores_order_output_format_repeats_and_the_method_case_of_openapi() {
        let shuffled = "  - serviceName: billing\n    apiType: openapi\n    version: 1.0.0\n    outputDirectory: elsewhere\n    endpoints: [{ method: post, path: /invoices }, { method: POST, path: /invoices }]\n  - serviceName: orders\n    version: 2.5.0\n    outputDirectory: gen\n    endpoints: [{ method: Get, path: /orders }]\n";
        assert_eq!(requires_hash(shuffled).as_deref(), Some(VECTOR_HASH));
        let formatted = "  - serviceName: events\n    apiType: asyncapi\n    version: 1.0.0\n    outputDirectory: gen\n    endpoints: [{ method: SUBSCRIBE, path: orders.created }]\n";
        let with_format = "  - serviceName: events\n    apiType: asyncapi\n    version: 1.0.0\n    outputDirectory: gen\n    format: openapi\n    endpoints: [{ method: SUBSCRIBE, path: orders.created }]\n";
        assert_eq!(requires_hash(formatted), requires_hash(with_format));
    }

    #[test]
    fn the_requires_hash_changes_with_a_pin_or_an_endpoint() {
        let base = requires_hash(ORDERS);
        let pin = requires_hash(&ORDERS.replace("2.5.0", "2.6.0"));
        let written = requires_hash(&ORDERS.replace("2.5.0", "v2.5.0"));
        let endpoint = requires_hash(&ORDERS.replace("/orders", "/order"));
        assert_ne!(base, pin);
        assert_ne!(base, written);
        assert_ne!(base, endpoint);
        assert_eq!(base.as_ref().map(String::len), Some(64));
    }

    #[test]
    fn the_requires_hash_spells_grpc_as_proto_and_keeps_the_method_of_other_types() {
        let entry = |api_type: &str, method: &str| {
            format!(
                "  - serviceName: pay\n    apiType: {api_type}\n    version: 1.0.0\n    outputDirectory: gen\n    endpoints: [{{ method: {method}, path: pay.v1.Payments }}]\n"
            )
        };
        assert_eq!(
            requires_hash(&entry("grpc", "Charge")),
            requires_hash(&entry("proto", "Charge"))
        );
        assert_ne!(
            requires_hash(&entry("proto", "Charge")),
            requires_hash(&entry("proto", "CHARGE"))
        );
    }

    #[test]
    fn the_requires_hash_sorts_the_lines_by_their_utf8_bytes() {
        // U+FF5E sorts after U+1F600 by UTF-16 units but before it by UTF-8
        // bytes: the order the entries are written in changes nothing.
        let a = "  - serviceName: \"\u{FF5E}\"\n    version: 1.0.0\n    outputDirectory: gen\n    endpoints: [{ method: GET, path: /a }]\n";
        let b = "  - serviceName: \"\u{1F600}\"\n    version: 1.0.0\n    outputDirectory: gen\n    endpoints: [{ method: GET, path: /a }]\n";
        let mut expected = ring::digest::Context::new(&ring::digest::SHA256);
        expected.update("\u{FF5E}\topenapi\t1.0.0\tGET\t/a\n".as_bytes());
        expected.update("\u{1F600}\topenapi\t1.0.0\tGET\t/a\n".as_bytes());
        let expected: String = expected
            .finish()
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(requires_hash(&format!("{a}{b}")), Some(expected.clone()));
        assert_eq!(requires_hash(&format!("{b}{a}")), Some(expected));
    }

    #[test]
    fn an_unquoted_version_is_never_hashed_as_a_number() {
        // YAML reads an unquoted `1.10` as the number 1.1: the entry is
        // refused before any hash, so `1.10` can never travel as `1.1`.
        let entry = |version: &str| {
            format!(
                "serviceName: shop\nrequires:\n  - serviceName: orders\n    version: {version}\n    outputDirectory: gen\n    endpoints: [{{ method: GET, path: /orders }}]\n"
            )
        };
        match Config::from_yaml_str(&entry("1.10")) {
            Err(Error::Config(message)) => {
                assert!(message.contains("is not a version"), "{message}");
            }
            other => panic!("expected a configuration error, got {other:?}"),
        }
        let quoted = match Config::from_yaml_str(&entry("\"1.10\"")) {
            Ok(config) => config.requires_hash(),
            Err(err) => panic!("config does not load: {err}"),
        };
        let shorter = match Config::from_yaml_str(&entry("\"1.1\"")) {
            Ok(config) => config.requires_hash(),
            Err(err) => panic!("config does not load: {err}"),
        };
        assert!(quoted.is_some());
        assert_ne!(quoted, shorter);
    }

    #[test]
    fn without_requires_there_is_no_hash() {
        match Config::from_yaml_str("serviceName: shop\n") {
            Ok(config) => assert_eq!(config.requires_hash(), None),
            Err(err) => panic!("config does not load: {err}"),
        }
    }

    #[test]
    fn origin_adds_only_known_fields_to_the_payload() {
        let mut map = serde_json::Map::new();
        Origin {
            tickets: vec!["ORD-7".into()],
            note: Some("why".into()),
            ..Origin::default()
        }
        .apply_to_payload(&mut map);
        assert_eq!(
            Value::Object(map),
            json!({"tickets": ["ORD-7"], "note": "why"})
        );
    }

    #[test]
    fn provide_payload_key_follows_api_type() {
        let asyncapi = provide_payload(
            "s",
            ApiType::AsyncApi,
            "asyncapi: 2.6.0",
            Stability::Ga,
            &Stream::None,
        );
        assert_eq!(asyncapi["asyncapi_yaml"], "asyncapi: 2.6.0");
        assert_eq!(asyncapi["stability"], "ga");
        let proto = provide_payload(
            "s",
            ApiType::Proto,
            "syntax = \"proto3\";",
            Stability::Snapshot,
            &Stream::None,
        );
        assert_eq!(proto["proto_content"], "syntax = \"proto3\";");
    }

    #[test]
    fn require_query_carries_version_and_no_branch_era_params() {
        let entry = require_entry();
        let query = require_query(
            "gateway-service",
            &entry,
            &entry.endpoints[0],
            &Stream::None,
        );
        assert_eq!(
            query,
            vec![
                ("consumername", "gateway-service"),
                ("producername", "user-service"),
                ("version", "2.3.0"),
                ("path", "/api/v1/users/{id}"),
                ("method", "GET"),
            ]
        );
        for (key, _) in &query {
            assert!(
                ![
                    "branch",
                    "timeout",
                    "pull_from_branch",
                    "source_protected_branch"
                ]
                .contains(key),
                "query must not carry '{key}'"
            );
        }
    }

    #[test]
    fn require_bundle_payload_shape() {
        let mut entry = require_entry();
        entry.endpoints.push(Endpoint {
            method: "POST".to_string(),
            path: "/api/v1/users".to_string(),
        });
        let payload = require_bundle_payload("gateway-service", &entry, &Stream::None);
        assert_eq!(payload["consumername"], "gateway-service");
        assert_eq!(payload["producername"], "user-service");
        assert_eq!(payload["version"], "2.3.0");
        assert_eq!(payload["api_type"], "openapi");
        assert_eq!(payload["endpoints"][1]["method"], "POST");
        assert_eq!(payload["endpoints"][1]["path"], "/api/v1/users");
        assert!(payload.get("trunk").is_none());
        assert!(payload.get("tag").is_none());
    }

    /// The bundle endpoint reads the stream from the body, not the query — the
    /// server's handler has no query extractor, so a stream on the query string
    /// would be silently dropped and a trunk build would record no trunk pins.
    #[test]
    fn require_bundle_payload_carries_the_stream_in_the_body() {
        let entry = require_entry();
        let trunk = require_bundle_payload("c", &entry, &Stream::Trunk);
        assert_eq!(trunk["trunk"], true);
        let tagged = require_bundle_payload("c", &entry, &Stream::Tag("R".to_string()));
        assert_eq!(tagged["tag"], "R");
    }

    #[test]
    fn conflict_message_surfaces_proposed_version() {
        let body = r#"{"error":"GA 1.4.0 already exists with different content","proposed_version":"1.5.0"}"#;
        let message =
            provide_error_message(409, body, ApiType::OpenApi, Path::new("specs/openapi.yaml"));
        assert_eq!(
            message,
            "provide rejected (409): GA 1.4.0 already exists with different content\nPublish as 1.5.0 — update info.version in specs/openapi.yaml and provide again."
        );
    }

    #[test]
    fn conflict_message_points_at_proto_marker_for_proto() {
        let body = r#"{"error":"already released","proposed_version":"2.0.0"}"#;
        let message = provide_error_message(409, body, ApiType::Proto, Path::new("api.proto"));
        assert!(
            message
                .contains("Publish as 2.0.0 — update the // sanshain-version: marker in api.proto"),
            "unexpected message: {message}"
        );
    }

    #[test]
    fn require_unknown_and_absent_messages_are_distinct() {
        let entry = require_entry();
        let unknown = require_error_message(
            404,
            r#"{"error":"unknown version"}"#,
            &entry,
            "http://localhost:3000",
        );
        assert!(
            unknown.contains("404, unknown") && unknown.contains("configuration error"),
            "unexpected 404 message: {unknown}"
        );
        assert!(
            unknown.contains("GET http://localhost:3000/producers/user-service/versions"),
            "404 message should point at the version listing: {unknown}"
        );
        let absent = require_error_message(
            410,
            r#"{"error":"endpoint absent"}"#,
            &entry,
            "http://localhost:3000",
        );
        assert!(
            absent.contains("410, absent") && absent.contains("deliberately"),
            "unexpected 410 message: {absent}"
        );
        assert_ne!(unknown, absent);
    }

    #[test]
    fn wrong_server_message_only_for_pre_2_versions() {
        let message = wrong_server_message("http://old.example", "1.7.3");
        assert_eq!(
            message.as_deref(),
            Some(
                "Sanshain server at http://old.example is 1.7.3; this client requires Sanshain 2.x — upgrade the server."
            )
        );
        assert_eq!(wrong_server_message("http://x", "2.0.0"), None);
        assert_eq!(wrong_server_message("http://x", "3.1.4"), None);
        assert_eq!(wrong_server_message("http://x", "garbage"), None);
    }

    #[test]
    fn url_resolution_prefers_environment() {
        let url = match resolve_url(Some("http://config.example/"), Some("http://env.example")) {
            Ok(url) => url,
            Err(err) => panic!("expected a URL, got {err}"),
        };
        assert_eq!(url, "http://env.example");
        let from_config = match resolve_url(Some("http://config.example/"), None) {
            Ok(url) => url,
            Err(err) => panic!("expected a URL, got {err}"),
        };
        assert_eq!(from_config, "http://config.example");
        match resolve_url(None, None) {
            Err(Error::Config(message)) => {
                assert!(message.contains("'sanshainUrl'"), "unexpected: {message}");
                assert!(message.contains("SANSHAIN_URL"), "unexpected: {message}");
            }
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_url_variable_counts_as_unset() {
        for empty in ["", "  "] {
            match resolve_url(Some("http://config.example/"), Some(empty)) {
                Ok(url) => assert_eq!(url, "http://config.example"),
                Err(err) => panic!("expected the configured URL, got {err}"),
            }
            match resolve_url(None, Some(empty)) {
                Err(Error::Config(message)) => {
                    assert!(message.contains("'sanshainUrl'"), "unexpected: {message}");
                }
                other => panic!("expected a configuration error, got {other:?}"),
            }
        }
    }

    // --- 2.2: streams, retire, harvested subscriptions, version leniency ---

    #[test]
    fn stream_defaults_to_none_and_prefers_the_flag_over_the_environment() {
        assert_eq!(
            Stream::resolve_with(false, None, None, None),
            (Stream::None, None)
        );
        assert_eq!(
            Stream::resolve_with(false, None, Some("true"), None),
            (Stream::Trunk, None)
        );
        assert_eq!(
            Stream::resolve_with(false, Some("from-flag"), None, Some("from-env")),
            (Stream::Tag("from-flag".to_string()), None)
        );
        assert_eq!(
            Stream::resolve_with(false, None, None, Some("R")),
            (Stream::Tag("R".to_string()), None)
        );
        // A blank tag declares nothing rather than a branch named "".
        assert_eq!(
            Stream::resolve_with(false, Some("   "), None, None),
            (Stream::None, None)
        );
    }

    #[test]
    fn declaring_both_trunk_and_tag_records_neither_with_a_warning() {
        let neither = (
            Stream::None,
            Some("trunk and tag are mutually exclusive - this build is recorded in neither"),
        );
        assert_eq!(Stream::resolve_with(true, Some("R"), None, None), neither);
        // The collision is caught across sources too, not only within one.
        assert_eq!(Stream::resolve_with(true, None, None, Some("R")), neither);
        assert_eq!(
            Stream::resolve_with(false, Some("R"), Some("1"), None),
            neither
        );
    }

    #[test]
    fn undeclared_stream_sends_no_fields_at_all() {
        let payload = provide_payload(
            "svc",
            ApiType::OpenApi,
            "openapi: 3.0.3",
            Stability::Snapshot,
            &Stream::None,
        );
        let keys: Vec<&str> = payload
            .as_object()
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        assert!(!keys.contains(&"trunk"), "got: {keys:?}");
        assert!(!keys.contains(&"tag"), "got: {keys:?}");
        assert!(
            require_query(
                "c",
                &require_entry(),
                &require_entry().endpoints[0],
                &Stream::None
            )
            .iter()
            .all(|(k, _)| *k != "trunk" && *k != "tag")
        );
    }

    #[test]
    fn a_declared_stream_rides_the_payload_and_the_query() {
        let trunk = provide_payload(
            "svc",
            ApiType::OpenApi,
            "openapi: 3.0.3",
            Stability::Snapshot,
            &Stream::Trunk,
        );
        assert_eq!(trunk["trunk"], true);
        let tagged = provide_payload(
            "svc",
            ApiType::OpenApi,
            "openapi: 3.0.3",
            Stability::Snapshot,
            &Stream::Tag("Maribou".to_string()),
        );
        assert_eq!(tagged["tag"], "Maribou");

        let entry = require_entry();
        let query = require_query("c", &entry, &entry.endpoints[0], &Stream::Trunk);
        assert!(query.contains(&("trunk", "true")), "got: {query:?}");
        let branch = Stream::Tag("R".to_string());
        let tagged = require_query("c", &entry, &entry.endpoints[0], &branch);
        assert!(tagged.contains(&("tag", "R")), "got: {tagged:?}");
    }

    /// Content is compared byte for byte, so a CRLF checkout must hash the same
    /// as an LF one — otherwise the same commit conflicts with itself depending
    /// on which runner published it.
    #[test]
    fn provided_content_is_normalized_to_lf() {
        let payload = provide_payload(
            "svc",
            ApiType::OpenApi,
            "openapi: 3.0.3\r\ninfo:\r\n  title: T\r",
            Stability::Snapshot,
            &Stream::None,
        );
        assert_eq!(
            payload["openapi_yaml"],
            "openapi: 3.0.3\ninfo:\n  title: T\n"
        );
        assert_eq!(normalize_line_endings("a\nb\n"), "a\nb\n");
    }

    #[test]
    fn a_retire_payload_cannot_carry_a_document_a_stability_or_a_stream() {
        let payload = retire_payload("svc");
        assert_eq!(payload["producername"], "svc");
        assert_eq!(payload["retired"], true);
        let keys: Vec<&str> = payload
            .as_object()
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        assert_eq!(keys.len(), 2, "got: {keys:?}");
    }

    #[test]
    fn version_pins_accept_short_and_v_prefixed_forms() {
        for accepted in ["1.2.3", "v1.2.3", "2.1", "v2", "0.0.0"] {
            assert!(is_pinnable_version(accepted), "should accept {accepted}");
        }
        for refused in ["latest", "", "1.2.3.4", "1..3", "v", "1.x", "^1.2.0"] {
            assert!(!is_pinnable_version(refused), "should refuse {refused}");
        }
    }

    #[test]
    fn a_ga_refusal_names_the_releaser_role_and_the_snapshot_way_out() {
        let message = provide_error_message(
            403,
            r#"{"error":"publishing GA for 'svc' requires the 'releaser' role"}"#,
            ApiType::OpenApi,
            Path::new("openapi.yaml"),
        );
        assert!(message.contains("releaser"), "unexpected: {message}");
        assert!(message.contains("snapshot"), "unexpected: {message}");
        assert!(message.contains("autoGa off"), "unexpected: {message}");
        assert!(
            message.contains("SANSHAIN_GA=false"),
            "unexpected: {message}"
        );
    }

    const READ_ONLY_REFUSAL: &str = r#"{"error":"this API token has scope 'read_only' and may not change the catalog; create a token with scope 'full' for provide, require and catalog pushes"}"#;

    #[test]
    fn a_403_without_the_releaser_reason_shows_the_service_message_only() {
        let message = provide_error_message(
            403,
            READ_ONLY_REFUSAL,
            ApiType::OpenApi,
            Path::new("openapi.yaml"),
        );
        assert_eq!(
            message,
            "provide refused (403): this API token has scope 'read_only' and may not change the catalog; create a token with scope 'full' for provide, require and catalog pushes"
        );
        let retire = retire_error_message(403, READ_ONLY_REFUSAL, "svc");
        assert_eq!(
            retire,
            "retire refused (403): this API token has scope 'read_only' and may not change the catalog; create a token with scope 'full' for provide, require and catalog pushes"
        );
        let plain = provide_error_message(
            403,
            "Forbidden",
            ApiType::OpenApi,
            Path::new("openapi.yaml"),
        );
        assert_eq!(plain, "provide refused (403): Forbidden");
    }

    #[test]
    fn a_retire_refusal_names_both_ways_in() {
        let message = retire_error_message(
            403,
            r#"{"error":"retiring requires the 'releaser' role"}"#,
            "svc",
        );
        assert!(message.contains("releaser"), "unexpected: {message}");
        assert!(message.contains("maintainer"), "unexpected: {message}");
        let unknown =
            retire_error_message(404, r#"{"error":"Producer 'ghost' not found"}"#, "ghost");
        assert!(
            unknown.contains("no family to retire"),
            "unexpected: {unknown}"
        );
    }

    #[test]
    fn harvested_subscriptions_separate_advisories_from_resolved_edges() {
        let response: ProvideResponse = serde_json::from_str(
            r#"{"version":"1.0.0","stability":"snapshot","content_hash":"sha256:abc",
                "changes":{"inserts":0,"updates":0,"deletes":0},
                "harvested_subscriptions":[
                  {"channel":"user/signup","message_name":"UserSignedUp","owner":"accounts"},
                  {"channel":"order/placed","message_name":"OrderPlaced","drift":"expects 'total'"}]}"#,
        )
        .expect("response should parse");
        assert_eq!(response.harvested_subscriptions.len(), 2);

        let resolved = &response.harvested_subscriptions[0];
        assert!(!resolved.is_advisory());
        assert!(resolved.to_string().contains("accounts"));

        let drifting = &response.harvested_subscriptions[1];
        assert!(drifting.is_advisory(), "drift is an advisory");
        assert!(drifting.to_string().contains("no publisher yet"));
        assert!(drifting.to_string().contains("total"));
    }

    /// Absent for OpenAPI and for documents declaring none — never a parse error.
    #[test]
    fn a_response_without_harvested_subscriptions_still_parses() {
        let response: ProvideResponse = serde_json::from_str(
            r#"{"version":"1.0.0","stability":"ga","content_hash":"sha256:abc",
                "changes":{"inserts":1,"updates":0,"deletes":0}}"#,
        )
        .expect("response should parse");
        assert!(response.harvested_subscriptions.is_empty());
    }

    // --- sanshain.yaml ---

    #[test]
    fn config_loads_from_yaml_like_every_other_client() {
        let config = Config::from_yaml_str(
            r#"
serviceName: order-service
sanshainUrl: https://sanshain.example.com
provides:
  - file: api/openapi.yaml
  - file: api/events.yaml
    apiType: asyncapi
requires:
  - serviceName: user-service
    version: v2.3
    outputDirectory: target/generated/user-service
    endpoints:
      - method: GET
        path: /api/v1/users
"#,
        )
        .expect("config should parse");
        assert_eq!(config.service_name.as_deref(), Some("order-service"));
        assert_eq!(
            config.sanshain_url.as_deref(),
            Some("https://sanshain.example.com")
        );
        assert_eq!(config.provides.len(), 2);
        assert_eq!(config.provides[1].api_type, ApiType::AsyncApi);
        // The short pin reaches the server verbatim; only it canonicalizes.
        assert_eq!(config.requires[0].version, "v2.3");
    }

    #[test]
    fn a_retired_entry_is_config_not_a_publish() {
        let config = Config::from_yaml_str(
            r#"
serviceName: order-service
sanshainUrl: http://localhost:8080
provides:
  - file: api/events.yaml
    apiType: asyncapi
    retired: true
"#,
        )
        .expect("config should parse");
        assert!(config.provides[0].retired);
        assert_eq!(config.provides[0].api_type, ApiType::AsyncApi);
    }

    #[test]
    fn branch_era_yaml_is_still_refused_by_name() {
        let err = Config::from_yaml_str(
            r#"
serviceName: order-service
sanshainUrl: http://localhost:8080
requires:
  - serviceName: user-service
    branch: main
    outputDirectory: out
    endpoints:
      - method: GET
        path: /users
"#,
        );
        match err {
            Err(Error::Config(message)) => {
                assert!(message.contains("'branch'"), "unexpected: {message}");
            }
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    #[test]
    fn malformed_yaml_names_the_file_it_could_not_read() {
        match Config::from_yaml_str("serviceName: [unclosed") {
            Err(Error::Config(message)) => {
                assert!(message.contains(CONFIG_FILE), "unexpected: {message}");
            }
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    // --- annotations ---

    fn flags<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn a_flag_and_the_environment_fill_different_placeholders() {
        let env = env_of(&[("SANSHAIN_SET_B", "2")]);
        assert_eq!(
            fill_placeholders("x-{{A}}-{{B}}", flags(&[("A", "1")]), env),
            Ok("x-1-2".to_string())
        );
    }

    #[test]
    fn the_flag_beats_the_environment() {
        let env = env_of(&[("SANSHAIN_SET_A", "e")]);
        assert_eq!(
            fill_placeholders("{{A}}", flags(&[("A", "f")]), env),
            Ok("f".to_string())
        );
    }

    #[test]
    fn a_repeated_placeholder_is_filled_every_time() {
        assert_eq!(
            fill_placeholders("{{A}}/{{A}}", flags(&[("A", "7")]), no_env),
            Ok("7/7".to_string())
        );
    }

    #[test]
    fn an_unset_placeholder_is_missing() {
        assert_eq!(
            fill_placeholders("{{MISSING}}", flags(&[]), no_env),
            Err("MISSING".to_string())
        );
        // The first unfilled one is named.
        assert_eq!(
            fill_placeholders("{{A}}{{B}}{{C}}", flags(&[("A", "1")]), no_env),
            Err("B".to_string())
        );
    }

    #[test]
    fn an_empty_value_is_unfilled_and_an_empty_flag_does_not_fall_through() {
        assert_eq!(
            fill_placeholders("{{A}}", flags(&[("A", "")]), no_env),
            Err("A".to_string())
        );
        let env = env_of(&[("SANSHAIN_SET_A", "e")]);
        assert_eq!(
            fill_placeholders("{{A}}", flags(&[("A", "")]), env),
            Err("A".to_string())
        );
        let empty_env = env_of(&[("SANSHAIN_SET_A", "")]);
        assert_eq!(
            fill_placeholders("{{A}}", flags(&[]), empty_env),
            Err("A".to_string())
        );
    }

    #[test]
    fn the_environment_name_is_case_exact() {
        let env = env_of(&[("SANSHAIN_SET_A", "x")]);
        assert_eq!(
            fill_placeholders("{{a}}", flags(&[]), env),
            Err("a".to_string())
        );
    }

    #[test]
    fn a_plain_value_is_unchanged() {
        assert_eq!(
            fill_placeholders("plain value", flags(&[]), no_env),
            Ok("plain value".to_string())
        );
    }

    #[test]
    fn braces_around_anything_but_a_name_are_literal() {
        let set = [("A", "1"), ("a-b", "2"), (" A ", "3")];
        for literal in ["{{ A }}", "{{a-b}}", "{{}}", "{{A", "{A}}", "}}{{", "{{ü}}"] {
            assert_eq!(
                fill_placeholders(literal, flags(&set), no_env),
                Ok(literal.to_string()),
                "{literal:?}"
            );
        }
        // Like a regex search: the scan goes on from the second brace.
        assert_eq!(
            fill_placeholders("{{{A}}}", flags(&set), no_env),
            Ok("{1}".to_string())
        );
    }

    #[test]
    fn a_value_with_an_equals_sign_stays_whole() {
        // `--set A=x=y` splits at the first `=`, so A is "x=y".
        let sets = [("A".to_string(), "x=y".to_string())];
        let declared = [Annotation {
            scope: AnnotationScope::System,
            name: "a".to_string(),
            value: "{{A}}".to_string(),
        }];
        let filled = fill_annotations_with(&declared, &sets, no_env);
        assert_eq!(filled.annotations[0].value, "x=y");
    }

    fn example_annotations() -> Vec<Annotation> {
        vec![
            Annotation {
                scope: AnnotationScope::Version,
                name: "requirements".to_string(),
                value: "http://solar.system/id-{{AREA}}/requirements/{{ID}}".to_string(),
            },
            Annotation {
                scope: AnnotationScope::System,
                name: "jenkins".to_string(),
                value: "https://jenkins.corp/job/payments".to_string(),
            },
        ]
    }

    #[test]
    fn an_unfilled_entry_is_left_out_with_a_warning_and_the_others_are_kept() {
        let sets = [("AREA".to_string(), "7".to_string())];
        let filled = fill_annotations_with(&example_annotations(), &sets, no_env);
        assert_eq!(
            filled.warnings,
            vec![
                "annotation 'requirements' left out: {{ID}} is not set (--set ID=… or SANSHAIN_SET_ID)"
                    .to_string()
            ]
        );
        assert_eq!(filled.annotations, vec![example_annotations()[1].clone()]);
    }

    #[test]
    fn filled_entries_keep_scope_name_and_order_and_the_last_set_wins() {
        let sets = [
            ("AREA".to_string(), "1".to_string()),
            ("AREA".to_string(), "7".to_string()),
        ];
        let env = env_of(&[("SANSHAIN_SET_ID", "42")]);
        let filled = fill_annotations_with(&example_annotations(), &sets, env);
        assert!(filled.warnings.is_empty(), "{:?}", filled.warnings);
        assert_eq!(filled.annotations.len(), 2);
        assert_eq!(filled.annotations[0].scope, AnnotationScope::Version);
        assert_eq!(filled.annotations[0].name, "requirements");
        assert_eq!(
            filled.annotations[0].value,
            "http://solar.system/id-7/requirements/42"
        );
        assert_eq!(filled.annotations[1], example_annotations()[1]);
    }

    #[test]
    fn annotations_load_from_yaml_in_file_order() {
        let config = Config::from_yaml_str(
            r#"
serviceName: s
annotations:
  - scope: version
    name: requirements
    value: "http://solar.system/id-{{AREA}}/requirements/{{ID}}"
  - scope: system
    name: jenkins
    value: "https://jenkins.corp/job/payments"
"#,
        );
        match config {
            Ok(config) => {
                assert_eq!(config.annotations, example_annotations());
                assert!(
                    config.unknown_fields.is_empty(),
                    "{:?}",
                    config.unknown_fields
                );
            }
            Err(err) => panic!("expected valid config, got {err}"),
        }
        let none = Config::from_yaml_str("serviceName: s\n").ok();
        assert_eq!(none.map(|c| c.annotations), Some(Vec::new()));
        let empty = Config::from_yaml_str("serviceName: s\nannotations:\n").ok();
        assert_eq!(empty.map(|c| c.annotations), Some(Vec::new()));
    }

    fn annotations_error(entries: &str) -> String {
        match Config::from_yaml_str(&format!("serviceName: s\nannotations:{entries}")) {
            Err(Error::Config(message)) => message,
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    #[test]
    fn a_malformed_annotation_is_a_configuration_error_naming_the_entry() {
        let cases = [
            (
                "\n  - scope: system\n    name: jenkins\n",
                "annotations[0] (jenkins): missing 'value'",
            ),
            (
                "\n  - scope: system\n    value: x\n",
                "annotations[0]: missing 'name'",
            ),
            (
                "\n  - scope: system\n    name: a\n    value: x\n  - name: b\n    value: y\n",
                "annotations[1] (b): missing 'scope'",
            ),
            (
                "\n  - scope: system\n    name: build\n    value: 42\n",
                "annotations[0] (build): 'value' must be a string",
            ),
            (
                "\n  - scope: system\n    name: flag\n    value: true\n",
                "annotations[0] (flag): 'value' must be a string",
            ),
            (
                "\n  - scope: product\n    name: a\n    value: x\n",
                "annotations[0] (a): scope 'product' is not supported — use version or system",
            ),
            (
                " jenkins\n",
                "annotations: must be a list of entries with scope, name and value",
            ),
            (
                "\n  - jenkins\n",
                "annotations[0]: must be an entry with scope, name and value",
            ),
        ];
        for (entries, expected) in cases {
            assert_eq!(annotations_error(entries), expected, "{entries:?}");
        }
    }

    #[test]
    fn an_extra_key_in_an_annotation_is_an_unknown_field() {
        let fields = unknown(
            "serviceName: s\nannotations:\n  - scope: system\n    name: a\n    value: x\n    label: y\n",
        );
        assert_eq!(fields, vec!["annotations[0].label".to_string()]);
    }

    #[test]
    fn only_the_exact_unknown_field_text_means_annotations_are_refused() {
        assert!(annotations_field_refused(
            "Failed to deserialize the JSON body into the target type: unknown field `annotations`, expected one of `producername`, `openapi_yaml`, `stability`"
        ));
        assert!(annotations_field_refused(
            "Failed to deserialize query string: unknown field `annotations`, expected one of `consumername`, `producername`"
        ));
        // A 2.13 service refusing something else lists `annotations` as expected.
        assert!(!annotations_field_refused(
            "Failed to deserialize the JSON body into the target type: unknown field `colour`, expected one of `producername`, `annotations`, `build_url`"
        ));
        assert!(!origin_field_refused(
            "Failed to deserialize the JSON body into the target type: unknown field `annotations`, expected one of `producername`, `build_url`, `change_url`, `tickets`, `note`"
        ));
    }
}
