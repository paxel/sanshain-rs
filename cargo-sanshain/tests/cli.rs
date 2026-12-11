//! End-to-end tests of the `cargo sanshain` binary: a project folder with a
//! `sanshain.yaml`, the binary run inside it, and a minimal in-process HTTP
//! server standing in for Sanshain. They check what users see — exit status,
//! stdout and stderr — for strict, best-effort and the other run modes.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::JoinHandle;

/// Serves the canned responses to sequential connections (one request per
/// connection) and returns the base URL plus a handle yielding the raw requests.
fn mock_server(responses: Vec<String>) -> (String, JoinHandle<Vec<String>>) {
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(err) => panic!("failed to bind mock server: {err}"),
    };
    let addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(err) => panic!("failed to read mock server address: {err}"),
    };
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for response in responses {
            let (mut stream, _) = match listener.accept() {
                Ok(accepted) => accepted,
                Err(err) => panic!("mock server accept failed: {err}"),
            };
            requests.push(read_request(&mut stream));
            if let Err(err) = stream.write_all(response.as_bytes()) {
                panic!("mock server write failed: {err}");
            }
        }
        requests
    });
    (format!("http://{addr}"), handle)
}

/// Reads one HTTP request (headers plus a Content-Length body) as a string.
fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(err) => panic!("mock server read failed: {err}"),
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let total = header_end + 4 + content_length;
            while buf.len() < total {
                let n = match stream.read(&mut chunk) {
                    Ok(n) => n,
                    Err(err) => panic!("mock server read failed: {err}"),
                };
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            return String::from_utf8_lossy(&buf[..buf.len().min(total)]).to_string();
        }
        if n == 0 {
            return String::from_utf8_lossy(&buf).to_string();
        }
    }
}

fn http_response(status_line: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn version_response(version: &str) -> String {
    http_response(
        "200 OK",
        &format!(r#"{{"version":"{version}","instance_id":"test"}}"#),
    )
}

fn conflict_response() -> String {
    http_response(
        "409 Conflict",
        r#"{"error":"GA 1.4.0 already exists with different content","proposed_version":"1.5.0"}"#,
    )
}

fn joined_requests(handle: JoinHandle<Vec<String>>) -> Vec<String> {
    match handle.join() {
        Ok(requests) => requests,
        Err(_) => panic!("mock server thread panicked"),
    }
}

/// A fresh, empty project folder for one test.
fn project(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("cli")
        .join(name);
    if dir.exists()
        && let Err(err) = std::fs::remove_dir_all(&dir)
    {
        panic!("failed to clear {}: {err}", dir.display());
    }
    if let Err(err) = std::fs::create_dir_all(&dir) {
        panic!("failed to create {}: {err}", dir.display());
    }
    // A repository of its own with a detached HEAD: the last resort for the
    // branch must not find this checkout's.
    write(
        &dir.join(".git/HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    );
    dir
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        panic!("failed to create {}: {err}", parent.display());
    }
    if let Err(err) = std::fs::write(path, content) {
        panic!("failed to write {}: {err}", path.display());
    }
}

fn write_spec(dir: &Path) {
    write(
        &dir.join("specs/openapi.yaml"),
        "openapi: 3.0.3\ninfo:\n  title: Demo\n  version: 1.4.0\npaths: {}\n",
    );
}

/// Runs `cargo sanshain <args>` in `dir` with only the given `SANSHAIN_*`
/// variables set — the developer's own environment must not leak in.
fn run(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-sanshain"));
    command.arg("sanshain").args(args).current_dir(dir);
    // The runner's own variables feed the origin of a provide: a test run
    // inside GitHub Actions must not send its build URL either.
    const RUNNER: [&str; 18] = [
        "GITHUB_SERVER_URL",
        "GITHUB_REPOSITORY",
        "GITHUB_RUN_ID",
        "GITHUB_REF",
        "CI_JOB_URL",
        "CI_MERGE_REQUEST_PROJECT_URL",
        "CI_MERGE_REQUEST_IID",
        "BUILD_URL",
        "CHANGE_URL",
        "GITHUB_HEAD_REF",
        "GITHUB_REF_NAME",
        "GITHUB_BASE_REF",
        "CI_MERGE_REQUEST_SOURCE_BRANCH_NAME",
        "CI_COMMIT_REF_NAME",
        "CI_MERGE_REQUEST_TARGET_BRANCH_NAME",
        "CHANGE_BRANCH",
        "BRANCH_NAME",
        "CHANGE_TARGET",
    ];
    for (key, _) in std::env::vars() {
        if key.starts_with("SANSHAIN_") || RUNNER.contains(&key.as_str()) {
            command.env_remove(key);
        }
    }
    command.envs(envs.iter().copied());
    match command.output() {
        Ok(output) => output,
        Err(err) => panic!("failed to run cargo-sanshain: {err}"),
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "expected success, got {:?}\nstdout: {}\nstderr: {}",
        output.status,
        stdout(output),
        stderr(output)
    );
}

fn assert_failure(output: &Output) {
    assert!(
        !output.status.success(),
        "expected failure\nstdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

// --- strict ---

#[test]
fn missing_service_name_warns_and_skips() {
    let dir = project("no_service_name");
    write(
        &dir.join("sanshain.yaml"),
        "provides:\n  - file: specs/openapi.yaml\n",
    );
    for command in ["provide", "require"] {
        let output = run(&dir, &[command], &[]);
        assert_success(&output);
        assert!(
            stderr(&output).contains(&format!(
                "No serviceName in sanshain.yaml - skipping {command}."
            )),
            "unexpected stderr: {}",
            stderr(&output)
        );
    }
}

#[test]
fn missing_service_name_fails_under_strict_from_yaml_or_environment() {
    let dir = project("no_service_name_strict");
    write(
        &dir.join("sanshain.yaml"),
        "strict: true\nprovides:\n  - file: specs/openapi.yaml\n",
    );
    let output = run(&dir, &["provide"], &[]);
    assert_failure(&output);
    assert!(
        stderr(&output).contains("strict: sanshain.yaml has no serviceName"),
        "unexpected stderr: {}",
        stderr(&output)
    );

    write(
        &dir.join("sanshain.yaml"),
        "provides:\n  - file: specs/openapi.yaml\n",
    );
    assert_failure(&run(&dir, &["require"], &[("SANSHAIN_STRICT", "1")]));
    // A set environment variable decides either way.
    write(
        &dir.join("sanshain.yaml"),
        "strict: true\nprovides:\n  - file: specs/openapi.yaml\n",
    );
    assert_success(&run(&dir, &["provide"], &[("SANSHAIN_STRICT", "false")]));
}

#[test]
fn nothing_to_provide_or_require_warns_and_skips_unless_strict() {
    let dir = project("nothing_configured");
    write(&dir.join("sanshain.yaml"), "serviceName: demo-service\n");

    let provide = run(&dir, &["provide"], &[]);
    assert_success(&provide);
    assert!(
        stderr(&provide)
            .contains("No provide/provides entries in sanshain.yaml - skipping provide."),
        "unexpected stderr: {}",
        stderr(&provide)
    );
    let require = run(&dir, &["require"], &[]);
    assert_success(&require);
    assert!(
        stderr(&require).contains("No requires entries in sanshain.yaml - skipping require."),
        "unexpected stderr: {}",
        stderr(&require)
    );

    let strict = [("SANSHAIN_STRICT", " TRUE ")];
    let provide = run(&dir, &["provide"], &strict);
    assert_failure(&provide);
    assert!(stderr(&provide).contains("strict: sanshain.yaml has no provide/provides entries"));
    let require = run(&dir, &["require"], &strict);
    assert_failure(&require);
    assert!(stderr(&require).contains("strict: sanshain.yaml has no requires entries"));
}

// --- best effort ---

/// Test name, arguments, environment, extra `sanshain.yaml` lines.
type BestEffortCase = (
    &'static str,
    &'static [&'static str],
    &'static [(&'static str, &'static str)],
    &'static str,
);

#[test]
fn a_failed_provide_fails_the_build_by_default() {
    let dir = project("provide_fails");
    write_spec(&dir);
    let (url, handle) = mock_server(vec![conflict_response(), version_response("2.3.0")]);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nprovides:\n  - file: specs/openapi.yaml\n"
        ),
    );
    let output = run(&dir, &["provide"], &[]);
    assert_failure(&output);
    assert!(stderr(&output).contains("Publish as 1.5.0"));
    drop(joined_requests(handle));
}

#[test]
fn best_effort_turns_a_failed_provide_into_a_warning_from_flag_env_or_yaml() {
    let cases: [BestEffortCase; 4] = [
        ("be_flag_before", &["--best-effort", "provide"], &[], ""),
        ("be_flag_after", &["provide", "--best-effort"], &[], ""),
        ("be_env", &["provide"], &[("SANSHAIN_BEST_EFFORT", "1")], ""),
        ("be_yaml", &["provide"], &[], "bestEffort: true\n"),
    ];
    for (name, args, envs, extra_yaml) in cases {
        let dir = project(name);
        write_spec(&dir);
        let (url, handle) = mock_server(vec![conflict_response(), version_response("2.3.0")]);
        write(
            &dir.join("sanshain.yaml"),
            &format!(
                "serviceName: demo-service\nsanshainUrl: {url}\n{extra_yaml}provides:\n  - file: specs/openapi.yaml\n"
            ),
        );
        let output = run(&dir, args, envs);
        assert_success(&output);
        let err = stderr(&output);
        assert!(err.contains("Publish as 1.5.0"), "{name}: {err}");
        assert!(err.contains("Continuing (best effort)"), "{name}: {err}");
        drop(joined_requests(handle));
    }
}

#[test]
fn best_effort_skips_a_missing_spec_file_and_provides_the_rest() {
    let dir = project("be_missing_spec");
    write_spec(&dir);
    let (url, handle) = mock_server(vec![http_response(
        "202 Accepted",
        r#"{"version":"1.4.0","stability":"snapshot","content_hash":"sha256:abc","changes":{"inserts":1,"updates":0,"deletes":0}}"#,
    )]);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nprovides:\n  - file: specs/missing.yaml\n  - file: specs/openapi.yaml\n"
        ),
    );
    let output = run(&dir, &["provide", "--best-effort"], &[]);
    assert_success(&output);
    assert!(stderr(&output).contains("Spec file not found"));
    assert!(stdout(&output).contains("Stored version 1.4.0"));
    assert_eq!(joined_requests(handle).len(), 1);

    let output = run(&dir, &["provide"], &[]);
    assert_failure(&output);
    assert!(stderr(&output).contains("Spec file not found"));
}

#[test]
fn best_effort_require_carries_on_with_the_next_entry() {
    let dir = project("be_require");
    let (url, handle) = mock_server(vec![
        http_response("404 Not Found", r#"{"error":"no version 9.9.9"}"#),
        version_response("2.3.0"),
        http_response("200 OK", "openapi: 3.0.3\n"),
    ]);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nrequires:\n  - serviceName: ghost\n    version: 9.9.9\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /x\n  - serviceName: user-service\n    version: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /y\n"
        ),
    );
    let output = run(&dir, &["require"], &[("SANSHAIN_BEST_EFFORT", "true")]);
    assert_success(&output);
    assert!(stderr(&output).contains("Error requiring ghost 9.9.9"));
    assert!(dir.join("out/user-service.yaml").exists());
    drop(joined_requests(handle));
}

#[test]
fn a_grpc_require_goes_to_the_grpc_route_and_is_saved_as_proto() {
    let dir = project("require_grpc");
    let (url, handle) = mock_server(vec![http_response("200 OK", "syntax = \"proto3\";\n")]);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nrequires:\n  - serviceName: greeter\n    apiType: grpc\n    version: 1.0.0\n    outputDirectory: out\n    endpoints:\n      - method: SayHello\n        path: helloworld.Greeter\n"
        ),
    );
    let output = run(&dir, &["require"], &[]);
    assert_success(&output);
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].starts_with("GET /require/grpc?"),
        "unexpected request: {}",
        requests[0]
    );
    match std::fs::read_to_string(dir.join("out/greeter.proto")) {
        Ok(content) => assert_eq!(content, "syntax = \"proto3\";\n"),
        Err(err) => panic!("expected out/greeter.proto: {err}"),
    }
}

#[test]
fn best_effort_does_not_soften_strict() {
    let dir = project("be_and_strict");
    write(
        &dir.join("sanshain.yaml"),
        "serviceName: demo-service\nstrict: true\n",
    );
    assert_failure(&run(&dir, &["provide", "--best-effort"], &[]));
}

// --- missing or broken sanshain.yaml ---

/// Asserts the run failed with `cause` in stderr and best effort nowhere.
fn assert_config_failure(output: &Output, cause: &str) {
    assert_failure(output);
    let err = stderr(output);
    assert!(err.contains(cause), "unexpected stderr: {err}");
    assert!(!err.contains("best effort"), "unexpected stderr: {err}");
}

/// Asserts the run printed `cause`, then `Continuing (best effort)`, made
/// no call and exited 0.
fn assert_config_softened(output: &Output, cause: &str) {
    assert_success(output);
    let err = stderr(output);
    let Some(at) = err.find(cause) else {
        panic!("unexpected stderr: {err}");
    };
    assert!(
        err[at..].contains("Continuing (best effort)"),
        "unexpected stderr: {err}"
    );
    assert_eq!(stdout(output), "", "unexpected stdout");
}

const NO_CONFIG: &str = "cannot read sanshain.yaml";

#[test]
fn a_missing_config_fails_naming_the_file() {
    let dir = project("no_config");
    for command in ["provide", "require", "catalog"] {
        assert_config_failure(&run(&dir, &[command], &[]), NO_CONFIG);
    }
    // `SANSHAIN_BEST_EFFORT=false` is off.
    assert_config_failure(
        &run(&dir, &["provide"], &[("SANSHAIN_BEST_EFFORT", "false")]),
        NO_CONFIG,
    );
}

#[test]
fn best_effort_from_flag_or_env_turns_a_missing_config_into_a_warning() {
    let dir = project("no_config_best_effort");
    for (args, envs) in [
        (&["provide", "--best-effort"][..], &[][..]),
        (&["--best-effort", "require"][..], &[][..]),
        (&["catalog", "--best-effort"][..], &[][..]),
        (&["provide"][..], &[("SANSHAIN_BEST_EFFORT", "1")][..]),
        (&["require"][..], &[("SANSHAIN_BEST_EFFORT", "true")][..]),
        (&["catalog"][..], &[("SANSHAIN_BEST_EFFORT", "true")][..]),
    ] {
        assert_config_softened(&run(&dir, args, envs), NO_CONFIG);
    }
}

#[test]
fn strict_from_env_fails_a_missing_config_also_with_best_effort() {
    let dir = project("no_config_strict");
    for (args, envs) in [
        (
            &["provide", "--best-effort"][..],
            &[("SANSHAIN_STRICT", "true")][..],
        ),
        (
            &["require"][..],
            &[("SANSHAIN_STRICT", "1"), ("SANSHAIN_BEST_EFFORT", "true")][..],
        ),
        (
            &["catalog", "--best-effort"][..],
            &[("SANSHAIN_STRICT", "true")][..],
        ),
    ] {
        let output = run(&dir, args, envs);
        assert_config_failure(
            &output,
            &format!("strict: configuration error: {NO_CONFIG}"),
        );
    }
}

/// Invalid YAML and a 1.x field: both fail before anything else is read.
const BROKEN_CONFIGS: [(&str, &str, &str); 2] = [
    (
        "invalid_yaml",
        "serviceName: demo-service\nprovides: [\n",
        "configuration error",
    ),
    (
        "legacy_field",
        "serviceName: demo-service\nrequires:\n  - serviceName: user-service\n    branch: main\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /x\n",
        "'branch' is no longer supported",
    ),
];

#[test]
fn a_broken_config_fails_without_best_effort() {
    for (name, yaml, cause) in BROKEN_CONFIGS {
        let dir = project(&format!("broken_{name}"));
        write(&dir.join("sanshain.yaml"), yaml);
        for command in ["provide", "require", "catalog"] {
            assert_config_failure(&run(&dir, &[command], &[]), cause);
        }
    }
}

#[test]
fn best_effort_from_flag_or_env_turns_a_broken_config_into_a_warning() {
    for (name, yaml, cause) in BROKEN_CONFIGS {
        let dir = project(&format!("broken_best_effort_{name}"));
        write(&dir.join("sanshain.yaml"), yaml);
        for (args, envs) in [
            (&["provide", "--best-effort"][..], &[][..]),
            (&["require", "--best-effort"][..], &[][..]),
            (&["catalog"][..], &[("SANSHAIN_BEST_EFFORT", "1")][..]),
        ] {
            assert_config_softened(&run(&dir, args, envs), cause);
        }
    }
}

#[test]
fn a_broken_configs_own_best_effort_does_not_count() {
    for (name, yaml, cause) in BROKEN_CONFIGS {
        let dir = project(&format!("broken_own_best_effort_{name}"));
        write(
            &dir.join("sanshain.yaml"),
            &format!("bestEffort: true\n{yaml}"),
        );
        assert_config_failure(&run(&dir, &["require"], &[]), cause);
    }
}

#[test]
fn strict_from_env_fails_a_broken_config_also_with_best_effort() {
    for (name, yaml, cause) in BROKEN_CONFIGS {
        let dir = project(&format!("broken_strict_{name}"));
        write(&dir.join("sanshain.yaml"), yaml);
        let output = run(
            &dir,
            &["require", "--best-effort"],
            &[("SANSHAIN_STRICT", "true")],
        );
        assert_config_failure(&output, cause);
        let err = stderr(&output);
        assert!(err.contains("strict: "), "unexpected stderr: {err}");
    }
}

/// An unsupported provide apiType: the file reads, but does not validate.
const INVALID_PROVIDE: &str =
    "serviceName: demo-service\nprovides:\n  - file: specs/openapi.yaml\n    apiType: raml\n";

#[test]
fn an_invalid_config_fails_without_best_effort_also_when_it_says_best_effort() {
    let dir = project("invalid_config");
    write(&dir.join("sanshain.yaml"), INVALID_PROVIDE);
    assert_config_failure(&run(&dir, &["provide"], &[]), "invalid sanshain.yaml");
    write(
        &dir.join("sanshain.yaml"),
        &format!("bestEffort: true\n{INVALID_PROVIDE}"),
    );
    assert_config_failure(&run(&dir, &["provide"], &[]), "invalid sanshain.yaml");
}

#[test]
fn best_effort_turns_an_invalid_config_into_a_warning_whatever_its_own_strict() {
    let dir = project("invalid_config_best_effort");
    write(
        &dir.join("sanshain.yaml"),
        &format!("strict: true\n{INVALID_PROVIDE}"),
    );
    assert_config_softened(
        &run(&dir, &["provide", "--best-effort"], &[]),
        "invalid sanshain.yaml",
    );
    assert_config_softened(
        &run(&dir, &["provide"], &[("SANSHAIN_BEST_EFFORT", "true")]),
        "invalid sanshain.yaml",
    );
    assert_config_failure(
        &run(
            &dir,
            &["provide", "--best-effort"],
            &[("SANSHAIN_STRICT", "true")],
        ),
        "strict: configuration error: invalid sanshain.yaml",
    );
}

#[test]
fn best_effort_provide_goes_on_after_a_failed_call() {
    let dir = project("be_provide_next");
    write_spec(&dir);
    write(
        &dir.join("specs/second.yaml"),
        "openapi: 3.0.3\ninfo:\n  title: Second\n  version: 1.0.0\npaths: {}\n",
    );
    let (url, handle) = mock_server(vec![
        conflict_response(),
        version_response("2.3.0"),
        http_response(
            "202 Accepted",
            r#"{"version":"1.0.0","stability":"snapshot","content_hash":"sha256:abc","changes":{"inserts":1,"updates":0,"deletes":0}}"#,
        ),
    ]);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nprovides:\n  - file: specs/openapi.yaml\n  - file: specs/second.yaml\n"
        ),
    );
    let output = run(&dir, &["provide", "--best-effort"], &[]);
    assert_success(&output);
    let err = stderr(&output);
    assert!(err.contains("Publish as 1.5.0"), "unexpected stderr: {err}");
    assert!(
        err.contains("Continuing (best effort)"),
        "unexpected stderr: {err}"
    );
    assert!(
        !err.contains("No specification files found"),
        "unexpected stderr: {err}"
    );
    assert!(
        stdout(&output).contains("Stored version 1.0.0"),
        "unexpected stdout: {}",
        stdout(&output)
    );
    assert_eq!(joined_requests(handle).len(), 3);
}

#[test]
fn a_missing_url_fails_under_strict_also_with_best_effort() {
    let dir = project("strict_no_url");
    write_spec(&dir);
    write(&dir.join("catalog-info.yaml"), "kind: Component\n");
    write(
        &dir.join("sanshain.yaml"),
        "serviceName: demo-service\nstrict: true\ncatalogInfo: catalog-info.yaml\nprovides:\n  - file: specs/openapi.yaml\nrequires:\n  - serviceName: user-service\n    version: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /x\n",
    );
    for command in ["provide", "require", "catalog"] {
        let output = run(&dir, &[command, "--best-effort"], &[]);
        assert_failure(&output);
        let err = stderr(&output);
        assert!(
            err.contains("strict: configuration error: missing 'sanshainUrl'"),
            "{command}: unexpected stderr: {err}"
        );
    }
}

// --- the puzzled cat ---

const CAT_IGNORED: &str = "   /\\_/\\  ?\n  ( O_o )   sanshain.yaml: unknown fields 'catalogInf', 'requires[0].verison' - ignored\n ---U-U---\n";

const UNKNOWN_FIELDS_YAML: &str = "serviceName: demo-service\ncatalogInf: catalog-info.yaml\nrequires:\n  - serviceName: user-service\n    version: 1.2.0\n    verison: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /x\n";

#[test]
fn unknown_fields_print_the_cat_once_and_carry_on() {
    let dir = project("cat_ignored");
    let (url, handle) = mock_server(vec![http_response("200 OK", "openapi: 3.0.3\n")]);
    write(
        &dir.join("sanshain.yaml"),
        &format!("sanshainUrl: {url}\n{UNKNOWN_FIELDS_YAML}"),
    );
    let output = run(&dir, &["require"], &[]);
    assert_success(&output);
    let err = stderr(&output);
    assert!(err.starts_with(CAT_IGNORED), "unexpected stderr: {err}");
    assert_eq!(err.matches("O_o").count(), 1, "the cat appears once: {err}");
    assert!(dir.join("out/user-service.yaml").exists());
    drop(joined_requests(handle));
}

#[test]
fn unknown_fields_fail_under_strict_even_with_best_effort() {
    let dir = project("cat_strict");
    write(&dir.join("sanshain.yaml"), UNKNOWN_FIELDS_YAML);
    let output = run(
        &dir,
        &["require", "--best-effort"],
        &[("SANSHAIN_STRICT", "true")],
    );
    assert_failure(&output);
    let err = stderr(&output);
    assert!(
        err.contains("'catalogInf', 'requires[0].verison' - rejected (strict)\n ---U-U---"),
        "unexpected stderr: {err}"
    );
}

// --- catalog ---

fn catalog_project(name: &str, url: &str, extra_yaml: &str) -> PathBuf {
    let dir = project(name);
    write(
        &dir.join("catalog-info.yaml"),
        "apiVersion: backstage.io/v1alpha1\nkind: Component\nmetadata:\n  name: orders-service\n",
    );
    write(
        &dir.join("sanshain.yaml"),
        &format!("serviceName: orders-service\nsanshainUrl: {url}\n{extra_yaml}"),
    );
    dir
}

#[test]
fn catalog_prints_the_recorded_resources() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        r#"{"system":"orders-service","trunk":true,"resources":["resource:default/orders-db","resource:default/orders-bucket"]}"#,
    )]);
    let dir = catalog_project("catalog_ok", &url, "catalogInfo: catalog-info.yaml\n");
    let output = run(&dir, &["catalog", "--trunk"], &[]);
    assert_success(&output);
    assert_eq!(
        stdout(&output),
        "Catalog recorded for orders-service (main+dev): 2 resources\n  resource:default/orders-db\n  resource:default/orders-bucket\n"
    );
    let requests = joined_requests(handle);
    assert!(requests[0].starts_with("PUT /catalog/orders-service "));
    assert!(requests[0].contains(r#""trunk":true"#), "{}", requests[0]);
}

#[test]
fn proxy_variables_in_the_environment_are_ignored() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        r#"{"system":"orders-service","trunk":true,"resources":[]}"#,
    )]);
    let dir = catalog_project("catalog_no_proxy", &url, "catalogInfo: catalog-info.yaml\n");
    // Nothing listens on port 9: a client that took the proxy would fail.
    let proxy = "http://127.0.0.1:9";
    let output = run(
        &dir,
        &["catalog", "--trunk"],
        &[
            ("HTTP_PROXY", proxy),
            ("http_proxy", proxy),
            ("ALL_PROXY", proxy),
        ],
    );
    assert_success(&output);
    assert_eq!(joined_requests(handle).len(), 1);
}

#[test]
fn catalog_on_a_dev_build_reports_the_dev_graph() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        r#"{"system":"orders-service","trunk":false,"resources":[]}"#,
    )]);
    let dir = catalog_project("catalog_dev", &url, "catalogInfo: catalog-info.yaml\n");
    let output = run(&dir, &["catalog"], &[]);
    assert_success(&output);
    assert_eq!(
        stdout(&output),
        "Catalog recorded for orders-service (dev): 0 resources\n"
    );
    let requests = joined_requests(handle);
    assert!(!requests[0].contains("trunk"), "{}", requests[0]);
}

#[test]
fn catalog_without_catalog_info_warns_and_skips_unless_strict() {
    let dir = catalog_project("catalog_none", "http://127.0.0.1:9", "");
    let output = run(&dir, &["catalog"], &[]);
    assert_success(&output);
    assert_eq!(
        stderr(&output),
        "No catalogInfo in sanshain.yaml - skipping catalog.\n"
    );

    let output = run(
        &dir,
        &["catalog", "--best-effort"],
        &[("SANSHAIN_STRICT", "true")],
    );
    assert_failure(&output);
    assert!(
        stderr(&output).contains("strict: sanshain.yaml has no catalogInfo"),
        "unexpected stderr: {}",
        stderr(&output)
    );
}

#[test]
fn catalog_strict_does_not_ask_for_provides_or_requires() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        r#"{"system":"orders-service","trunk":false,"resources":[]}"#,
    )]);
    let dir = catalog_project(
        "catalog_strict_ok",
        &url,
        "strict: true\ncatalogInfo: catalog-info.yaml\n",
    );
    assert_success(&run(&dir, &["catalog"], &[]));
    drop(joined_requests(handle));
}

#[test]
fn a_catalog_400_fails_and_best_effort_turns_it_into_a_warning() {
    let rejected = || {
        mock_server(vec![
            http_response(
                "400 Bad Request",
                r#"{"error":"no Component named 'orders-service'"}"#,
            ),
            version_response("2.4.0"),
        ])
    };
    let (url, handle) = rejected();
    let dir = catalog_project("catalog_400", &url, "catalogInfo: catalog-info.yaml\n");
    let output = run(&dir, &["catalog"], &[]);
    assert_failure(&output);
    assert!(
        stderr(&output).contains("catalog failed (400): no Component named 'orders-service'"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    drop(joined_requests(handle));

    let (url, handle) = rejected();
    let dir = catalog_project(
        "catalog_400_best_effort",
        &url,
        "catalogInfo: catalog-info.yaml\n",
    );
    let output = run(&dir, &["catalog", "--best-effort"], &[]);
    assert_success(&output);
    let err = stderr(&output);
    assert!(
        err.contains("catalog failed (400)"),
        "unexpected stderr: {err}"
    );
    assert!(
        err.contains("Continuing (best effort)"),
        "unexpected stderr: {err}"
    );
    drop(joined_requests(handle));
}

#[test]
fn catalog_on_a_pre_2_4_service_says_so() {
    let (url, handle) = mock_server(vec![
        http_response("404 Not Found", ""),
        version_response("2.3.0"),
    ]);
    let dir = catalog_project("catalog_404", &url, "catalogInfo: catalog-info.yaml\n");
    let output = run(&dir, &["catalog"], &[]);
    assert_failure(&output);
    assert!(
        stderr(&output)
            .contains("sanshain catalog needs Sanshain Service 2.4.0 or later (server is 2.3.0)"),
        "unexpected stderr: {}",
        stderr(&output)
    );
    drop(joined_requests(handle));
}

#[test]
fn catalog_with_a_missing_file_names_the_resolved_path() {
    let dir = catalog_project(
        "catalog_missing",
        "http://127.0.0.1:9",
        "catalogInfo: docs/catalog.yaml\n",
    );
    let output = run(&dir, &["catalog"], &[]);
    assert_failure(&output);
    let resolved = dir.join("docs/catalog.yaml");
    assert!(
        stderr(&output).contains(&format!("cannot read catalogInfo {}", resolved.display())),
        "unexpected stderr: {}",
        stderr(&output)
    );
    let output = run(&dir, &["catalog"], &[("SANSHAIN_BEST_EFFORT", "true")]);
    assert_success(&output);
    assert!(stderr(&output).contains("docs/catalog.yaml"));
}

// --- the cat comes before every other validation ---

/// `verison` instead of `version`: the typo is the cause of the next error, so
/// the cat must show before it.
const TYPO_THEN_MISSING_VERSION: &str = "serviceName: demo-service\nrequires:\n  - serviceName: user-service\n    verison: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /x\n";

const CAT_VERISON: &str = "   /\\_/\\  ?\n  ( O_o )   sanshain.yaml: unknown field 'requires[0].verison' - ignored\n ---U-U---\n";

#[test]
fn the_cat_shows_before_a_later_validation_error() {
    let dir = project("cat_then_missing_version");
    write(&dir.join("sanshain.yaml"), TYPO_THEN_MISSING_VERSION);
    let output = run(&dir, &["require"], &[]);
    assert_failure(&output);
    let err = stderr(&output);
    assert!(err.starts_with(CAT_VERISON), "unexpected stderr: {err}");
    assert!(
        err.contains("missing 'version'"),
        "unexpected stderr: {err}"
    );
}

#[test]
fn the_cat_shows_before_a_validation_error_best_effort_softens() {
    let dir = project("cat_then_fallback");
    write(&dir.join("sanshain.yaml"), TYPO_THEN_MISSING_VERSION);
    let output = run(&dir, &["require", "--best-effort"], &[]);
    assert_config_softened(&output, "missing 'version'");
    let err = stderr(&output);
    assert!(err.starts_with(CAT_VERISON), "unexpected stderr: {err}");
}

#[test]
fn under_strict_unknown_fields_fail_before_other_validation() {
    let dir = project("cat_strict_first");
    write(
        &dir.join("sanshain.yaml"),
        &format!("strict: true\n{TYPO_THEN_MISSING_VERSION}"),
    );
    let output = run(&dir, &["require"], &[]);
    assert_failure(&output);
    let err = stderr(&output);
    assert!(
        err.contains("'requires[0].verison' - rejected (strict)"),
        "unexpected stderr: {err}"
    );
    assert!(
        !err.contains("missing 'version'"),
        "unexpected stderr: {err}"
    );
}

/// The file does not validate, so its own strict does not count once best
/// effort comes from outside: the cat says ignored, and the run goes on.
#[test]
fn best_effort_softens_unknown_fields_under_the_files_strict_when_it_does_not_validate() {
    let dir = project("cat_strict_best_effort");
    write(
        &dir.join("sanshain.yaml"),
        &format!("strict: true\n{TYPO_THEN_MISSING_VERSION}"),
    );
    let output = run(&dir, &["require", "--best-effort"], &[]);
    assert_config_softened(&output, "missing 'version'");
    let err = stderr(&output);
    assert!(err.starts_with(CAT_VERISON), "unexpected stderr: {err}");

    let output = run(
        &dir,
        &["require", "--best-effort"],
        &[("SANSHAIN_STRICT", "true")],
    );
    assert_config_failure(&output, "'requires[0].verison' - rejected (strict)");
}

#[test]
fn a_legacy_field_errors_before_any_cat() {
    let dir = project("legacy_before_cat");
    write(
        &dir.join("sanshain.yaml"),
        "serviceName: demo-service\ncatalogInf: x\nrequires:\n  - serviceName: user-service\n    branch: main\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /x\n",
    );
    let output = run(&dir, &["require"], &[]);
    assert_failure(&output);
    let err = stderr(&output);
    assert!(
        err.contains("'branch' is no longer supported"),
        "unexpected stderr: {err}"
    );
    assert!(!err.contains("O_o"), "unexpected stderr: {err}");
}

// --- format: openapi ---

fn format_yaml(url: &str, api_type: &str) -> String {
    format!(
        "serviceName: demo-service\nsanshainUrl: {url}\nrequires:\n  - serviceName: events\n    apiType: {api_type}\n    format: openapi\n    version: 1.0.0\n    outputDirectory: out\n    endpoints:\n      - method: SUB\n        path: user/signup\n"
    )
}

#[test]
fn format_with_the_wrong_api_type_fails_before_any_call() {
    let dir = project("format_wrong_api_type");
    // Nothing listens here: reaching the network would be a different error.
    write(
        &dir.join("sanshain.yaml"),
        &format_yaml("http://127.0.0.1:9", "openapi"),
    );
    let output = run(&dir, &["require"], &[]);
    assert_failure(&output);
    let err = stderr(&output);
    assert!(
        err.contains("requires[0] (events): 'format: openapi' is not valid with apiType 'openapi'"),
        "unexpected stderr: {err}"
    );
    assert!(!err.contains("O_o"), "format is a known field: {err}");
}

#[test]
fn best_effort_warns_on_a_non_openapi_answer_and_writes_nothing() {
    let dir = project("format_best_effort");
    let (url, handle) = mock_server(vec![
        http_response("200 OK", "asyncapi: 2.6.0\n"),
        version_response("2.3.0"),
    ]);
    write(&dir.join("sanshain.yaml"), &format_yaml(&url, "asyncapi"));
    let output = run(&dir, &["require", "--best-effort"], &[]);
    assert_success(&output);
    let err = stderr(&output);
    assert!(
        err.contains("format: openapi needs Sanshain Service 2.4.0 or later (server is 2.3.0)"),
        "unexpected stderr: {err}"
    );
    assert!(
        err.contains("Continuing (best effort)"),
        "unexpected stderr: {err}"
    );
    assert!(!dir.join("out/events.yaml").exists());
    let requests = joined_requests(handle);
    assert!(requests[0].contains("format=openapi"), "{}", requests[0]);
}

#[test]
fn best_effort_warns_when_an_old_service_rejects_format() {
    let dir = project("format_400_best_effort");
    let (url, handle) = mock_server(vec![
        http_response(
            "400 Bad Request",
            r#"{"error":"Failed to deserialize query string: unknown field `format`"}"#,
        ),
        version_response("2.3.0"),
    ]);
    write(&dir.join("sanshain.yaml"), &format_yaml(&url, "asyncapi"));
    let output = run(&dir, &["require"], &[("SANSHAIN_BEST_EFFORT", "true")]);
    assert_success(&output);
    let err = stderr(&output);
    assert!(
        err.contains("format: openapi needs Sanshain Service 2.4.0 or later (server is 2.3.0)"),
        "unexpected stderr: {err}"
    );
    assert!(!dir.join("out/events.yaml").exists());
    drop(joined_requests(handle));
}

// --- Sanshain-Warning: the graph never fails a build ---

const NO_BRANCH: &str =
    "no sanshain-branch 'Release-X' - this build was not recorded in a release graph";
const NEITHER: &str = "trunk and tag are mutually exclusive - this build is recorded in neither";

/// `response` with one `Sanshain-Warning` header line per warning.
fn with_warnings(response: String, warnings: &[&str]) -> String {
    let headers: String = warnings
        .iter()
        .map(|w| format!("Sanshain-Warning: {w}\r\n"))
        .collect();
    response.replacen("\r\n", &format!("\r\n{headers}"), 1)
}

fn stored_response() -> String {
    http_response(
        "202 Accepted",
        r#"{"version":"1.4.0","stability":"snapshot","content_hash":"sha256:abc","changes":{"inserts":1,"updates":0,"deletes":0}}"#,
    )
}

/// A project providing `specs/openapi.yaml` to `url`.
fn provide_project(name: &str, url: &str) -> PathBuf {
    let dir = project(name);
    write_spec(&dir);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nprovides:\n  - file: specs/openapi.yaml\n"
        ),
    );
    dir
}

#[test]
fn each_warning_is_printed_once_and_the_build_passes() {
    let (url, handle) = mock_server(vec![with_warnings(stored_response(), &[NO_BRANCH])]);
    let dir = provide_project("warn_single", &url);
    let output = run(&dir, &["provide", "--tag", "Release-X"], &[]);
    assert_success(&output);
    assert_eq!(stderr(&output), format!("warning: {NO_BRANCH}\n"));
    assert!(stdout(&output).contains("Stored version 1.4.0"));
    drop(joined_requests(handle));

    let second = "something else, with a comma";
    let (url, handle) = mock_server(vec![with_warnings(stored_response(), &[NO_BRANCH, second])]);
    let dir = provide_project("warn_multiple", &url);
    let output = run(&dir, &["provide"], &[]);
    assert_success(&output);
    assert_eq!(
        stderr(&output),
        format!("warning: {NO_BRANCH}\nwarning: {second}\n")
    );
    drop(joined_requests(handle));
}

#[test]
fn strict_fails_after_a_warned_call_even_with_best_effort() {
    for (name, args) in [
        ("warn_strict", &["provide"][..]),
        ("warn_strict_best_effort", &["provide", "--best-effort"][..]),
    ] {
        let (url, handle) = mock_server(vec![with_warnings(stored_response(), &[NO_BRANCH])]);
        let dir = provide_project(name, &url);
        let output = run(&dir, args, &[("SANSHAIN_STRICT", "true")]);
        assert_failure(&output);
        let err = stderr(&output);
        assert!(
            err.contains(&format!("warning: {NO_BRANCH}")),
            "{name}: {err}"
        );
        assert!(
            err.contains(&format!("strict: Sanshain warned: {NO_BRANCH}")),
            "{name}: {err}"
        );
        assert!(!err.contains("Continuing (best effort)"), "{name}: {err}");
        // The call was made: strict fails after it, not instead of it.
        assert_eq!(joined_requests(handle).len(), 1, "{name}");
    }
}

#[test]
fn strict_require_fails_on_a_warning_even_with_best_effort() {
    let dir = project("warn_require_strict");
    let (url, handle) = mock_server(vec![with_warnings(
        http_response("200 OK", "openapi: 3.0.3\n"),
        &[NO_BRANCH],
    )]);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nstrict: true\nbestEffort: true\nrequires:\n  - serviceName: user-service\n    version: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /y\n"
        ),
    );
    let output = run(&dir, &["require", "--tag", "Release-X"], &[]);
    assert_failure(&output);
    let err = stderr(&output);
    assert!(
        err.contains(&format!("strict: Sanshain warned: {NO_BRANCH}")),
        "{err}"
    );
    assert!(!err.contains("Continuing (best effort)"), "{err}");
    drop(joined_requests(handle));
}

#[test]
fn local_trunk_and_tag_warn_and_send_neither() {
    let (url, handle) = mock_server(vec![stored_response()]);
    let dir = provide_project("trunk_and_tag", &url);
    let output = run(
        &dir,
        &["provide", "--tag", "Release-X"],
        &[("SANSHAIN_TRUNK", "true")],
    );
    assert_success(&output);
    assert_eq!(stderr(&output), format!("warning: {NEITHER}\n"));
    let requests = joined_requests(handle);
    let body = requests[0].split("\r\n\r\n").nth(1).unwrap_or("");
    assert!(!body.contains("trunk"), "{body}");
    assert!(!body.contains("\"tag\""), "{body}");
}

#[test]
fn provide_sends_the_origin_of_the_build() {
    let (url, handle) = mock_server(vec![stored_response()]);
    let dir = provide_project("origin", &url);
    let output = run(
        &dir,
        &[
            "provide",
            "--tickets",
            "ORD-7,ORD-9",
            "--note",
            "Adds users",
        ],
        &[(
            "SANSHAIN_CHANGE_URL",
            "https://github.com/acme/orders/pull/7",
        )],
    );
    assert_success(&output);
    let requests = joined_requests(handle);
    let body = requests[0].split("\r\n\r\n").nth(1).unwrap_or("");
    assert!(body.contains(r#""tickets":["ORD-7","ORD-9"]"#), "{body}");
    assert!(body.contains(r#""note":"Adds users""#), "{body}");
    assert!(
        body.contains(r#""change_url":"https://github.com/acme/orders/pull/7""#),
        "{body}"
    );
}

#[test]
fn provide_sends_the_branch_from_flag_environment_runner_or_git_head() {
    /// The project's name, the arguments, the environment and the branch sent.
    type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, &'a str)], &'a str);
    let cases: [Case<'_>; 4] = [
        (
            "branch_flag",
            &["provide", "--branch", "flag-branch"],
            &[("SANSHAIN_BRANCH", "env-branch")],
            "flag-branch",
        ),
        (
            "branch_env",
            &["provide"],
            &[
                ("SANSHAIN_BRANCH", "env-branch"),
                ("GITHUB_REF_NAME", "main"),
            ],
            "env-branch",
        ),
        (
            "branch_runner",
            &["provide"],
            &[("GITHUB_REF_NAME", "main")],
            "main",
        ),
        ("branch_git_head", &["provide"], &[], "local-work"),
    ];
    for (name, args, envs, expected) in cases {
        let (url, handle) = mock_server(vec![stored_response()]);
        let dir = provide_project(name, &url);
        write(&dir.join(".git/HEAD"), "ref: refs/heads/local-work\n");
        let output = run(&dir, args, envs);
        assert_success(&output);
        let requests = joined_requests(handle);
        let body = requests[0].split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(
            body.contains(&format!(r#""git_branch":"{expected}""#)),
            "{name}: {body}"
        );
        assert!(!body.contains("git_target_branch"), "{name}: {body}");
    }
}

#[test]
fn provide_sends_the_target_branch_of_a_pull_request() {
    let (url, handle) = mock_server(vec![stored_response()]);
    let dir = provide_project("branch_pull_request", &url);
    let output = run(
        &dir,
        &["provide"],
        &[
            ("GITHUB_HEAD_REF", "feature/users"),
            ("GITHUB_BASE_REF", "main"),
        ],
    );
    assert_success(&output);
    let requests = joined_requests(handle);
    let body = requests[0].split("\r\n\r\n").nth(1).unwrap_or("");
    assert!(body.contains(r#""git_branch":"feature/users""#), "{body}");
    assert!(body.contains(r#""git_target_branch":"main""#), "{body}");
}

#[test]
fn a_detached_head_sends_no_branch() {
    let (url, handle) = mock_server(vec![stored_response()]);
    let dir = provide_project("branch_detached", &url);
    let output = run(&dir, &["provide"], &[]);
    assert_success(&output);
    let requests = joined_requests(handle);
    assert!(!requests[0].contains("git_"), "{}", requests[0]);
}

#[test]
fn an_older_service_refusing_the_branch_gets_the_provide_without_it() {
    let (url, handle) = mock_server(vec![
        http_response(
            "422 Unprocessable Entity",
            "Failed to deserialize the JSON body into the target type: unknown field `git_branch`",
        ),
        stored_response(),
    ]);
    let dir = provide_project("branch_old_server", &url);
    let output = run(
        &dir,
        &[
            "provide",
            "--branch",
            "feature/users",
            "--note",
            "Adds users",
        ],
        &[],
    );
    assert_success(&output);
    assert!(
        stderr(&output).contains("does not take the git branch"),
        "{}",
        stderr(&output)
    );
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(requests[0].contains(r#""git_branch":"feature/users""#));
    assert!(!requests[1].contains("git_branch"), "{}", requests[1]);
    assert!(
        requests[1].contains(r#""note":"Adds users""#),
        "{}",
        requests[1]
    );
}

#[test]
fn require_sends_the_hash_and_an_older_service_gets_it_once_refused_no_more() {
    let dir = project("require_hash");
    let (url, handle) = mock_server(vec![
        http_response(
            "400 Bad Request",
            "Failed to deserialize query string: unknown field `requires_hash`",
        ),
        http_response("200 OK", "openapi: 3.0.3\n"),
        http_response("200 OK", "openapi: 3.0.3\n"),
    ]);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: gateway-service\nsanshainUrl: {url}\nrequires:\n  - serviceName: orders\n    version: 2.5.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /orders\n  - serviceName: billing\n    version: 1.0.0\n    outputDirectory: out\n    endpoints:\n      - method: POST\n        path: /invoices\n"
        ),
    );
    let output = run(&dir, &["require"], &[]);
    assert_success(&output);
    let err = stderr(&output);
    assert_eq!(
        err.matches("does not take the require-set hash").count(),
        1,
        "{err}"
    );
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(
        requests[0].contains(
            "requires_hash=9ec074b7c58fcb5bf4dae1e12d285a617adf3310785b31d33ac4e0820afa35ca"
        ),
        "{}",
        requests[0]
    );
    assert!(!requests[1].contains("requires_hash"), "{}", requests[1]);
    assert!(!requests[2].contains("requires_hash"), "{}", requests[2]);
}

#[test]
fn an_older_service_refusing_the_origin_gets_the_provide_without_it() {
    let (url, handle) = mock_server(vec![
        http_response(
            "422 Unprocessable Entity",
            "Failed to deserialize the JSON body into the target type: unknown field `note`",
        ),
        stored_response(),
    ]);
    let dir = provide_project("origin_old_server", &url);
    let output = run(&dir, &["provide", "--note", "Adds users"], &[]);
    assert_success(&output);
    assert!(
        stderr(&output).contains("does not take the build's origin"),
        "{}",
        stderr(&output)
    );
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(requests[0].contains(r#""note":"Adds users""#));
    assert!(!requests[1].contains("note"), "{}", requests[1]);
}

#[test]
fn local_trunk_and_tag_fail_under_strict_before_any_request() {
    // Nothing listens on port 9: a request would fail differently.
    let dir = provide_project("trunk_and_tag_strict", "http://127.0.0.1:9");
    let output = run(
        &dir,
        &["provide", "--trunk", "--tag", "Release-X", "--best-effort"],
        &[("SANSHAIN_STRICT", "1")],
    );
    assert_failure(&output);
    let err = stderr(&output);
    assert!(err.contains(&format!("warning: {NEITHER}")), "{err}");
    assert!(err.contains(&format!("strict: {NEITHER}")), "{err}");
    assert!(!err.contains("Continuing (best effort)"), "{err}");
}

fn unrecorded_catalog_response(reason: &str) -> String {
    with_warnings(
        http_response(
            "200 OK",
            r#"{"system":"orders-service","trunk":false,"resources":[],"recorded":false}"#,
        ),
        &[reason],
    )
}

#[test]
fn an_unrecorded_catalog_warns_and_passes_unless_strict() {
    let reason = "no Component named 'orders-service' in catalog-info.yaml";
    let (url, handle) = mock_server(vec![unrecorded_catalog_response(reason)]);
    let dir = catalog_project(
        "catalog_unrecorded",
        &url,
        "catalogInfo: catalog-info.yaml\n",
    );
    let output = run(&dir, &["catalog"], &[]);
    assert_success(&output);
    assert_eq!(stderr(&output), format!("warning: {reason}\n"));
    assert_eq!(stdout(&output), "");
    drop(joined_requests(handle));

    let (url, handle) = mock_server(vec![unrecorded_catalog_response(reason)]);
    let dir = catalog_project(
        "catalog_unrecorded_strict",
        &url,
        "strict: true\ncatalogInfo: catalog-info.yaml\n",
    );
    let output = run(&dir, &["catalog", "--best-effort"], &[]);
    assert_failure(&output);
    assert!(
        stderr(&output).contains(&format!("strict: Sanshain warned: {reason}")),
        "{}",
        stderr(&output)
    );
    drop(joined_requests(handle));
}

// --- autoGa: GA on every trunk or tag build ---

/// A project providing `specs/openapi.yaml` to `url`, with `extra_yaml` on top.
fn auto_ga_project(name: &str, url: &str, extra_yaml: &str) -> PathBuf {
    let dir = project(name);
    write_spec(&dir);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\n{extra_yaml}provides:\n  - file: specs/openapi.yaml\n"
        ),
    );
    dir
}

/// The `stability` the one provide of a run sent.
fn sent_stability(handle: JoinHandle<Vec<String>>) -> String {
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 1, "{requests:?}");
    let body = requests[0].split("\r\n\r\n").nth(1).unwrap_or("");
    let Some((_, rest)) = body.split_once(r#""stability":""#) else {
        panic!("provide sent no stability: {body}");
    };
    rest.split('"').next().unwrap_or("").to_string()
}

/// Test name, extra `sanshain.yaml`, extra arguments, environment, stability.
type AutoGaCase = (
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [(&'static str, &'static str)],
    &'static str,
);

/// The autoGa table every Sanshain client tests. `--ga` is presence-only, so
/// the row with an explicit `false` flag is covered by the library's tests.
#[test]
fn auto_ga_decides_only_when_no_switch_is_set() {
    let cases: [AutoGaCase; 7] = [
        ("auto_ga_trunk", "autoGa: true\n", &["--trunk"], &[], "ga"),
        (
            "auto_ga_tag",
            "autoGa: true\n",
            &[],
            &[("SANSHAIN_TAG", "release-1")],
            "ga",
        ),
        ("auto_ga_no_stream", "autoGa: true\n", &[], &[], "snapshot"),
        (
            "auto_ga_env_false",
            "autoGa: true\n",
            &["--trunk"],
            &[("SANSHAIN_GA", "false")],
            "snapshot",
        ),
        (
            "auto_ga_off",
            "autoGa: false\n",
            &["--trunk"],
            &[],
            "snapshot",
        ),
        (
            "auto_ga_absent_env_true",
            "",
            &[],
            &[("SANSHAIN_GA", "true")],
            "ga",
        ),
        (
            "auto_ga_flag_beats_env",
            "autoGa: true\n",
            &["--ga"],
            &[("SANSHAIN_GA", "false")],
            "ga",
        ),
    ];
    for (name, extra, args, envs, expected) in cases {
        let (url, handle) = mock_server(vec![stored_response()]);
        let dir = auto_ga_project(name, &url, extra);
        let mut all_args = vec!["provide"];
        all_args.extend_from_slice(args);
        let output = run(&dir, &all_args, envs);
        assert_success(&output);
        assert!(
            stdout(&output).contains(&format!("({expected})...")),
            "{name}: {}",
            stdout(&output)
        );
        assert_eq!(sent_stability(handle), expected, "{name}");
    }
}

#[test]
fn a_retire_under_auto_ga_on_trunk_sends_no_stability() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        r#"{"tag_cleared":"messaging","trunk_pins_closed":1,"contracts_released":0}"#,
    )]);
    let dir = project("auto_ga_retire");
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nautoGa: true\nprovides:\n  - file: specs/events.yaml\n    apiType: asyncapi\n    retired: true\n"
        ),
    );
    let output = run(&dir, &["provide", "--trunk"], &[]);
    assert_success(&output);
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("POST /provide/asyncapi "));
    let body = requests[0].split("\r\n\r\n").nth(1).unwrap_or("");
    assert_eq!(body, r#"{"producername":"demo-service","retired":true}"#);
}

// --- annotations ---

const ANNOTATIONS_YAML: &str = "annotations:\n  - scope: version\n    name: requirements\n    value: \"http://solar.system/id-{{AREA}}/requirements/{{ID}}\"\n  - scope: system\n    name: jenkins\n    value: \"https://jenkins.corp/job/payments\"\n";

const ID_LEFT_OUT: &str =
    "annotation 'requirements' left out: {{ID}} is not set (--set ID=… or SANSHAIN_SET_ID)";

fn body(request: &str) -> &str {
    request.split("\r\n\r\n").nth(1).unwrap_or("")
}

#[test]
fn provide_fills_the_annotations_from_set_and_the_environment() {
    let (url, handle) = mock_server(vec![stored_response()]);
    let dir = auto_ga_project("annotations_filled", &url, ANNOTATIONS_YAML);
    let output = run(
        &dir,
        &["provide", "--set", "AREA=7"],
        &[("SANSHAIN_SET_ID", "42")],
    );
    assert_success(&output);
    assert_eq!(stderr(&output), "");
    let requests = joined_requests(handle);
    assert!(
        body(&requests[0]).contains(
            r#""annotations":[{"name":"requirements","scope":"version","value":"http://solar.system/id-7/requirements/42"},{"name":"jenkins","scope":"system","value":"https://jenkins.corp/job/payments"}]"#
        ),
        "{}",
        requests[0]
    );
}

#[test]
fn an_unfilled_annotation_is_left_out_with_a_warning() {
    let (url, handle) = mock_server(vec![stored_response()]);
    let dir = auto_ga_project("annotations_unfilled", &url, ANNOTATIONS_YAML);
    // An empty --set is no value and does not fall back to the environment.
    let output = run(
        &dir,
        &["provide", "--set", "AREA=7", "--set", "ID="],
        &[("SANSHAIN_SET_ID", "42")],
    );
    assert_success(&output);
    assert_eq!(stderr(&output), format!("warning: {ID_LEFT_OUT}\n"));
    let requests = joined_requests(handle);
    let sent = body(&requests[0]);
    assert!(
        sent.contains(
            r#""annotations":[{"name":"jenkins","scope":"system","value":"https://jenkins.corp/job/payments"}]"#
        ),
        "{sent}"
    );
    assert!(!sent.contains("requirements"), "{sent}");
}

#[test]
fn an_unfilled_annotation_fails_under_strict_before_any_request() {
    // Nothing listens on port 9: a request would fail differently.
    for (name, args) in [
        (
            "annotations_strict_provide",
            &["provide", "--best-effort"][..],
        ),
        (
            "annotations_strict_require",
            &["require", "--best-effort"][..],
        ),
        (
            "annotations_strict_catalog",
            &["catalog", "--best-effort"][..],
        ),
    ] {
        let dir = project(name);
        write_spec(&dir);
        write(&dir.join("catalog-info.yaml"), "kind: Component\n");
        write(
            &dir.join("sanshain.yaml"),
            &format!(
                "serviceName: demo-service\nsanshainUrl: http://127.0.0.1:9\nstrict: true\ncatalogInfo: catalog-info.yaml\n{ANNOTATIONS_YAML}provides:\n  - file: specs/openapi.yaml\nrequires:\n  - serviceName: user-service\n    version: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /x\n"
            ),
        );
        let output = run(&dir, args, &[("SANSHAIN_SET_AREA", "7")]);
        assert_failure(&output);
        let err = stderr(&output);
        assert!(
            err.contains(&format!("warning: {ID_LEFT_OUT}")),
            "{name}: {err}"
        );
        assert!(
            err.contains(&format!("strict: {ID_LEFT_OUT}")),
            "{name}: {err}"
        );
        assert!(!err.contains("Continuing (best effort)"), "{name}: {err}");
        assert!(!err.contains("127.0.0.1:9"), "{name}: {err}");
    }
}

#[test]
fn a_set_value_may_hold_an_equals_sign() {
    let (url, handle) = mock_server(vec![stored_response()]);
    let dir = auto_ga_project(
        "annotations_equals",
        &url,
        "annotations:\n  - scope: version\n    name: query\n    value: \"{{Q}}\"\n",
    );
    let output = run(&dir, &["provide", "--set", "Q=x=y"], &[]);
    assert_success(&output);
    let requests = joined_requests(handle);
    assert!(
        body(&requests[0])
            .contains(r#""annotations":[{"name":"query","scope":"version","value":"x=y"}]"#),
        "{}",
        requests[0]
    );
}

#[test]
fn an_older_service_refusing_annotations_is_warned_about_once() {
    let refused = http_response(
        "400 Bad Request",
        "Failed to deserialize query string: unknown field `annotations`, expected one of `consumername`, `producername`, `version`, `path`, `method`, `trunk`, `tag`, `format`",
    );
    let (url, handle) = mock_server(vec![
        refused,
        http_response("200 OK", "openapi: 3.0.3\n"),
        http_response("200 OK", "openapi: 3.0.3\n"),
    ]);
    let dir = project("annotations_old_service");
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nstrict: true\n{ANNOTATIONS_YAML}requires:\n  - serviceName: user-service\n    version: 1.2.0\n    outputDirectory: out/a\n    endpoints:\n      - method: GET\n        path: /x\n  - serviceName: order-service\n    version: 2.0.0\n    outputDirectory: out/b\n    endpoints:\n      - method: GET\n        path: /y\n"
        ),
    );
    // Strict, but the version annotation is filled: only the old service warns,
    // and that warning is no reason to fail.
    let output = run(&dir, &["require", "--set", "AREA=7", "--set", "ID=42"], &[]);
    assert_success(&output);
    let warning =
        "warning: Sanshain Service before 2.13.0 does not take annotations; sending without them\n";
    assert_eq!(stderr(&output), warning);
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(
        requests[0]
            .lines()
            .next()
            .unwrap_or("")
            .contains("annotations=")
    );
    assert!(!requests[1].contains("annotations"), "{}", requests[1]);
    assert!(!requests[2].contains("annotations"), "{}", requests[2]);
}

// --- upgrades (sanrs-1012) ---

#[test]
fn a_require_prints_the_upgrade_proposal_under_the_alert_cat_even_under_strict() {
    let dir = project("upgrade_notice");
    let answer = "HTTP/1.1 200 OK\r\nContent-Type: application/yaml\r\nX-Sanshain-Upgrade: 1.5.0\r\nContent-Length: 15\r\nConnection: close\r\n\r\nopenapi: 3.0.3\n".to_string();
    let (url, handle) = mock_server(vec![answer]);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nstrict: true\nrequires:\n  - serviceName: user-service\n    version: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /y\n"
        ),
    );
    let output = run(&dir, &["require"], &[]);
    assert_success(&output);
    let out = stdout(&output);
    assert!(out.contains("( o.o )  !  upgrade available"), "{out}");
    assert!(
        out.contains("Sanshain: user-service 1.2.0 -> 1.5.0 breaks none of your endpoints. Run 'cargo sanshain upgrade' to move sanshain.yaml."),
        "{out}"
    );
    drop(joined_requests(handle));
}

#[test]
fn upgrade_moves_sanshain_yaml_as_text() {
    let dir = project("upgrade_moves");
    let plan = r#"{"plan":[{"producername":"user-service","version":"1.2.0","found":true,"upgrade":"1.4.0","replaced":[{"method":"GET","path":"/y","replaced_by":{"method":"GET","path":"/v2/y"}}]}]}"#;
    let (url, handle) = mock_server(vec![http_response("200 OK", plan)]);
    let yaml = format!(
        "# pins\nserviceName: demo-service\nsanshainUrl: {url}\nrequires:\n  - serviceName: user-service # the users\n    version: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /y\n"
    );
    write(&dir.join("sanshain.yaml"), &yaml);
    let output = run(&dir, &["upgrade"], &[]);
    assert_success(&output);
    let moved = std::fs::read_to_string(dir.join("sanshain.yaml")).unwrap_or_default();
    assert_eq!(
        moved,
        yaml.replace("version: 1.2.0", "version: 1.4.0")
            .replace("path: /y", "path: /v2/y")
    );
    let out = stdout(&output);
    assert!(out.contains("user-service 1.2.0 -> 1.4.0"), "{out}");
    assert!(out.contains("  GET /y -> GET /v2/y"), "{out}");
    let requests = joined_requests(handle);
    assert!(requests[0].starts_with("POST /upgrade-plan "));
}

#[test]
fn upgrade_says_when_nothing_moves_and_an_older_service_leaves_the_file() {
    let dir = project("upgrade_nothing");
    let (url, handle) = mock_server(vec![
        http_response(
            "200 OK",
            r#"{"plan":[{"producername":"u","version":"1.2.0","upgrade":null,"replaced":[]}]}"#,
        ),
        http_response("404 Not Found", ""),
    ]);
    let yaml = format!(
        "serviceName: demo-service\nsanshainUrl: {url}\nrequires:\n  - serviceName: u\n    version: 1.2.0\n    outputDirectory: out\n    endpoints:\n      - method: GET\n        path: /y\n"
    );
    write(&dir.join("sanshain.yaml"), &yaml);
    let output = run(&dir, &["upgrade"], &[]);
    assert_success(&output);
    assert!(stdout(&output).contains("every require is on its newest compatible version"));
    let output = run(&dir, &["upgrade"], &[]);
    assert_success(&output);
    assert!(stderr(&output).contains("has no upgrade plan (needs 2.20.0)"));
    assert_eq!(
        std::fs::read_to_string(dir.join("sanshain.yaml")).unwrap_or_default(),
        yaml
    );
    drop(joined_requests(handle));

    let empty = project("upgrade_empty");
    write(
        &empty.join("sanshain.yaml"),
        "serviceName: demo-service\nsanshainUrl: http://127.0.0.1:9\n",
    );
    let output = run(&empty, &["upgrade"], &[]);
    assert_success(&output);
    assert!(stdout(&output).contains("has no requires to move"));
}

// --- compatibility report (sanrs-1014) ---

fn report_response(accepted: bool) -> String {
    http_response(
        "200 OK",
        &format!(
            r#"{{"producername":"demo-service","api_type":"openapi","version":"1.4.0","stability":"ga","accepted":{accepted},"baseline":{{"version":"1.3.0","stability":"ga"}},"explanation":"Compared with GA 1.3.0.","breaks":[{{"kind":"path_removed","location":"/orders","message":"Path '/orders' was removed"}}],"proposals":[{{"method":"GET","path":"/orders","text":"Keep GET /orders.","yaml":"paths:\n  /orders: {{}}\n"}}]}}"#
        ),
    )
}

fn compatibility_project(name: &str, url: &str, extra: &str) -> PathBuf {
    let dir = project(name);
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\n{extra}provides:\n  - file: specs/openapi.yaml\n"
        ),
    );
    write_spec(&dir);
    dir
}

#[test]
fn compatibility_prints_the_report_and_passes_when_the_provide_would_be_accepted() {
    let (url, handle) = mock_server(vec![report_response(true)]);
    let dir = compatibility_project("compat_accepted", &url, "autoGa: true\n");
    let output = run(&dir, &["compatibility", "--trunk"], &[]);
    assert_success(&output);
    let out = stdout(&output);
    assert!(
        out.contains("Compatibility of demo-service 1.4.0 (openapi, ga) from ")
            && out.contains("specs/openapi.yaml: accepted\nCompared with 1.3.0 (ga)\nCompared with GA 1.3.0.\npath_removed /orders: Path '/orders' was removed\nKeep GET /orders.\npaths:\n  /orders: {}\n"),
        "{out}"
    );
    let requests = joined_requests(handle);
    assert!(requests[0].starts_with("POST /compatibility-report "));
    assert!(
        requests[0].contains(r#""stability":"ga""#),
        "{}",
        requests[0]
    );
}

#[test]
fn compatibility_fails_when_the_provide_would_be_refused_unless_best_effort() {
    let (url, handle) = mock_server(vec![report_response(false), report_response(false)]);
    let dir = compatibility_project("compat_refused", &url, "");
    let output = run(&dir, &["compatibility"], &[]);
    assert_failure(&output);
    assert!(
        stdout(&output).contains("specs/openapi.yaml: refused\nCompared with 1.3.0 (ga)\n"),
        "{}",
        stdout(&output)
    );
    assert!(
        stderr(&output).contains("compatibility: the provide would be refused for "),
        "{}",
        stderr(&output)
    );
    let output = run(&dir, &["compatibility", "--best-effort"], &[]);
    assert_success(&output);
    assert!(stderr(&output).contains("Continuing (best effort)"));
    drop(joined_requests(handle));
}

#[test]
fn compatibility_warns_once_and_passes_on_a_service_without_the_report() {
    let (url, handle) = mock_server(vec![http_response("404 Not Found", "")]);
    let dir = project("compat_old");
    write(
        &dir.join("sanshain.yaml"),
        &format!(
            "serviceName: demo-service\nsanshainUrl: {url}\nprovides:\n  - file: specs/openapi.yaml\n  - file: specs/openapi.yaml\n    apiType: asyncapi\n"
        ),
    );
    write_spec(&dir);
    let output = run(&dir, &["compatibility", "--ga"], &[]);
    assert_success(&output);
    assert_eq!(
        stderr(&output),
        format!("warning: Sanshain {url} has no compatibility report (needs 2.22.0)\n")
    );
    assert_eq!(joined_requests(handle).len(), 1);
}

#[test]
fn compatibility_without_provides_skips() {
    let dir = project("compat_empty");
    write(
        &dir.join("sanshain.yaml"),
        "serviceName: demo-service\nsanshainUrl: http://127.0.0.1:9\n",
    );
    let output = run(&dir, &["compatibility"], &[]);
    assert_success(&output);
    assert!(
        stderr(&output)
            .contains("No provide/provides entries in sanshain.yaml - skipping compatibility."),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_refused_provide_prints_the_report_on_stderr() {
    let (url, handle) = mock_server(vec![
        http_response(
            "409 Conflict",
            r#"{"error":"version 1.4.0 is breaking","proposed_version":"2.0.0","rule":"breaking_without_major"}"#,
        ),
        version_response("2.22.0"),
        report_response(false),
    ]);
    let dir = compatibility_project("compat_provide", &url, "");
    let output = run(&dir, &["provide"], &[]);
    assert_failure(&output);
    let err = stderr(&output);
    assert!(
        err.contains("provide rejected (409): version 1.4.0 is breaking"),
        "{err}"
    );
    assert!(
        err.contains("path_removed /orders: Path '/orders' was removed"),
        "{err}"
    );
    assert!(
        !stdout(&output).contains("path_removed"),
        "{}",
        stdout(&output)
    );
    drop(joined_requests(handle));
}

#[test]
fn a_refused_provide_whose_report_fails_warns_before_its_error() {
    let (url, handle) = mock_server(vec![
        http_response(
            "409 Conflict",
            r#"{"error":"version 1.4.0 is breaking","proposed_version":"2.0.0","rule":"immutable_ga"}"#,
        ),
        version_response("2.22.0"),
        http_response("500 Internal Server Error", r#"{"error":"boom"}"#),
        version_response("2.22.0"),
    ]);
    let dir = compatibility_project("compat_provide_failed", &url, "");
    let output = run(&dir, &["provide"], &[]);
    assert_failure(&output);
    let err = stderr(&output);
    let warning = err.find("warning: No compatibility report: 500: boom\n");
    let error = err.find("provide rejected (409): version 1.4.0 is breaking");
    assert!(
        matches!((warning, error), (Some(w), Some(e)) if w < e),
        "{err}"
    );
    drop(joined_requests(handle));
}
