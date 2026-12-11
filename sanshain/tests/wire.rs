//! Wire-level tests against a minimal in-process HTTP server: what the client
//! actually sends (stability, version, no branch-era fields) and how failures
//! (409, 404, 410, pre-2.0 server) are surfaced.

use sanshain::{
    Annotation, AnnotationScope, ApiType, Client, Config, Endpoint, Error, GitBranches, Origin,
    ProvideEntry, RequireEntry, RequireFormat, Stability, Stream, UpgradeProposal, git_head,
};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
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
        if let Some(header_end) = find(&buf, b"\r\n\r\n") {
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

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn http_response(status_line: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn body_of(request: &str) -> &str {
    request.split("\r\n\r\n").nth(1).unwrap_or("")
}

fn request_line(request: &str) -> &str {
    request.lines().next().unwrap_or("")
}

fn accepted_response() -> String {
    http_response(
        "202 Accepted",
        "application/json",
        r#"{"version":"1.4.0","stability":"snapshot","content_hash":"sha256:abc","changes":{"inserts":3,"updates":0,"deletes":0}}"#,
    )
}

fn version_response(version: &str) -> String {
    http_response(
        "200 OK",
        "application/json",
        &format!(r#"{{"version":"{version}","instance_id":"test"}}"#),
    )
}

fn test_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        panic!("failed to create test dir: {err}");
    }
    dir
}

fn spec_entry(name: &str, api_type: ApiType) -> ProvideEntry {
    let file = test_dir(name).join("openapi.yaml");
    let content = "openapi: 3.0.3\ninfo:\n  title: Demo\n  version: 1.4.0\npaths: {}\n";
    if let Err(err) = std::fs::write(&file, content) {
        panic!("failed to write spec file: {err}");
    }
    ProvideEntry {
        file,
        api_type,
        retired: false,
    }
}

fn require_entry(name: &str, endpoints: Vec<Endpoint>) -> RequireEntry {
    RequireEntry {
        service_name: "user-service".to_string(),
        api_type: ApiType::OpenApi,
        version: "1.2.0".to_string(),
        output_directory: test_dir(name).join("out"),
        endpoints,
        format: None,
        output_file: None,
    }
}

fn joined_requests(handle: JoinHandle<Vec<String>>) -> Vec<String> {
    match handle.join() {
        Ok(requests) => requests,
        Err(_) => panic!("mock server thread panicked"),
    }
}

#[test]
fn provide_sends_stability_and_no_branch_era_fields() {
    let (url, handle) = mock_server(vec![accepted_response()]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("provide_snapshot", ApiType::OpenApi);
    let outcome = match client.provide("demo-service", &entry, Stability::Snapshot) {
        Ok(outcome) => outcome,
        Err(err) => panic!("provide failed: {err}"),
    };
    assert_eq!(outcome.version, "1.4.0");
    assert_eq!(outcome.stability, "snapshot");
    assert_eq!(outcome.changes.inserts, 3);

    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 1, "no preflight requests expected");
    assert!(request_line(&requests[0]).starts_with("POST /provide "));
    let payload: serde_json::Value = match serde_json::from_str(body_of(&requests[0])) {
        Ok(payload) => payload,
        Err(err) => panic!("provide body is not JSON: {err}"),
    };
    assert_eq!(payload["producername"], "demo-service");
    assert_eq!(payload["stability"], "snapshot");
    assert!(
        payload["openapi_yaml"]
            .as_str()
            .is_some_and(|yaml| yaml.contains("version: 1.4.0"))
    );
    for gone in ["branch", "base_version", "force", "author"] {
        assert!(
            payload.get(gone).is_none(),
            "payload must not carry '{gone}'"
        );
    }
}

#[test]
fn provide_sends_ga_when_switched() {
    let (url, handle) = mock_server(vec![accepted_response()]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("provide_ga", ApiType::OpenApi);
    if let Err(err) = client.provide("demo-service", &entry, Stability::Ga) {
        panic!("provide failed: {err}");
    }
    let requests = joined_requests(handle);
    let payload: serde_json::Value = match serde_json::from_str(body_of(&requests[0])) {
        Ok(payload) => payload,
        Err(err) => panic!("provide body is not JSON: {err}"),
    };
    assert_eq!(payload["stability"], "ga");
}

#[test]
fn require_sends_version_and_no_branch_era_params() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        "application/yaml",
        "openapi: 3.0.3\n",
    )]);
    let client = Client::new(url.as_str(), None);
    let entry = require_entry(
        "require_single",
        vec![Endpoint {
            method: "GET".to_string(),
            path: "/api/v1/users/{id}".to_string(),
        }],
    );
    let out = match client.require("gateway-service", &entry) {
        Ok(out) => out,
        Err(err) => panic!("require failed: {err}"),
    };
    let written = match std::fs::read_to_string(&out) {
        Ok(written) => written,
        Err(err) => panic!("output file missing: {err}"),
    };
    assert_eq!(written, "openapi: 3.0.3\n");

    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 1);
    let line = request_line(&requests[0]).to_string();
    assert!(line.starts_with("GET /require?"), "unexpected: {line}");
    assert!(line.contains("version=1.2.0"), "version missing: {line}");
    assert!(
        line.contains("consumername=gateway-service"),
        "consumername missing: {line}"
    );
    assert!(
        line.contains("producername=user-service"),
        "producername missing: {line}"
    );
    for gone in [
        "branch",
        "timeout",
        "pull_from_branch",
        "source_protected_branch",
    ] {
        assert!(
            !line.contains(gone),
            "request must not carry '{gone}': {line}"
        );
    }
}

#[test]
fn require_bundle_sends_version_and_endpoints() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        "application/yaml",
        "openapi: 3.0.3\n",
    )]);
    let client = Client::new(url.as_str(), None);
    let entry = require_entry(
        "require_bundle",
        vec![
            Endpoint {
                method: "GET".to_string(),
                path: "/api/v1/users/{id}".to_string(),
            },
            Endpoint {
                method: "POST".to_string(),
                path: "/api/v1/users".to_string(),
            },
        ],
    );
    if let Err(err) = client.require("gateway-service", &entry) {
        panic!("require failed: {err}");
    }
    let requests = joined_requests(handle);
    assert!(request_line(&requests[0]).starts_with("POST /require-bundle "));
    let payload: serde_json::Value = match serde_json::from_str(body_of(&requests[0])) {
        Ok(payload) => payload,
        Err(err) => panic!("bundle body is not JSON: {err}"),
    };
    assert_eq!(payload["version"], "1.2.0");
    assert_eq!(payload["api_type"], "openapi");
    assert_eq!(payload["endpoints"].as_array().map(Vec::len), Some(2));
}

#[test]
fn conflict_surfaces_server_message_and_proposed_version() {
    let (url, handle) = mock_server(vec![
        http_response(
            "409 Conflict",
            "application/json",
            r#"{"error":"GA 1.4.0 already exists with different content","proposed_version":"1.5.0"}"#,
        ),
        version_response("2.0.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("provide_conflict", ApiType::OpenApi);
    let err = match client.provide("demo-service", &entry, Stability::Ga) {
        Err(err) => err,
        Ok(_) => panic!("expected the provide to be rejected"),
    };
    let message = err.to_string();
    assert!(
        message.contains("GA 1.4.0 already exists with different content"),
        "server message missing: {message}"
    );
    assert!(
        message.contains("Publish as 1.5.0 — update info.version in"),
        "proposed_version missing: {message}"
    );

    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 2);
    assert!(
        request_line(&requests[1]).starts_with("GET /version "),
        "expected the lazy version check: {}",
        request_line(&requests[1])
    );
}

#[test]
fn pre_2_server_is_diagnosed_lazily() {
    let (url, handle) = mock_server(vec![
        http_response("422 Unprocessable Entity", "text/plain", "unknown field"),
        version_response("1.7.3"),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("provide_old_server", ApiType::OpenApi);
    let err = match client.provide("demo-service", &entry, Stability::Snapshot) {
        Err(err) => err,
        Ok(_) => panic!("expected the provide to fail"),
    };
    match &err {
        Error::WrongServer(message) => assert_eq!(
            message,
            &format!(
                "Sanshain server at {url} is 1.7.3; this client requires Sanshain 2.x — upgrade the server."
            )
        ),
        other => panic!("expected a wrong-server diagnosis, got {other:?}"),
    }
    let requests = joined_requests(handle);
    assert_eq!(
        requests.len(),
        2,
        "exactly one lazy /version check expected"
    );
}

#[test]
fn require_unknown_pin_fails_with_fix_the_pin_message() {
    let (url, handle) = mock_server(vec![
        http_response(
            "404 Not Found",
            "application/json",
            r#"{"error":"producer 'user-service' has no version 1.2.0"}"#,
        ),
        version_response("2.0.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = require_entry(
        "require_unknown",
        vec![Endpoint {
            method: "GET".to_string(),
            path: "/x".to_string(),
        }],
    );
    let err = match client.require("gateway-service", &entry) {
        Err(err) => err,
        Ok(_) => panic!("expected the require to fail"),
    };
    let message = err.to_string();
    assert!(message.contains("404, unknown"), "unexpected: {message}");
    assert!(
        message.contains("configuration error")
            && message.contains("/producers/user-service/versions"),
        "fix-the-pin hint missing: {message}"
    );
    drop(joined_requests(handle));
}

#[test]
fn require_absent_endpoint_fails_with_deliberate_absence_message() {
    let (url, handle) = mock_server(vec![
        http_response(
            "410 Gone",
            "application/json",
            r#"{"error":"version 1.2.0 does not provide GET /x"}"#,
        ),
        version_response("2.0.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = require_entry(
        "require_absent",
        vec![Endpoint {
            method: "GET".to_string(),
            path: "/x".to_string(),
        }],
    );
    let err = match client.require("gateway-service", &entry) {
        Err(err) => err,
        Ok(_) => panic!("expected the require to fail"),
    };
    let message = err.to_string();
    assert!(message.contains("410, absent"), "unexpected: {message}");
    assert!(message.contains("deliberately"), "unexpected: {message}");
    drop(joined_requests(handle));
}

/// A config in another folder than the working directory: its relative paths
/// resolve next to it, absolute ones stay absolute.
#[test]
fn relative_paths_resolve_against_the_config_directory() {
    let dir = test_dir("config_elsewhere/project");
    let absolute_out = test_dir("config_elsewhere/absolute-out");
    if let Err(err) = std::fs::create_dir_all(dir.join("specs")) {
        panic!("failed to create spec dir: {err}");
    }
    let spec = "openapi: 3.0.3\ninfo:\n  title: Elsewhere\n  version: 1.4.0\npaths: {}\n";
    if let Err(err) = std::fs::write(dir.join("specs/openapi.yaml"), spec) {
        panic!("failed to write spec file: {err}");
    }
    let yaml = format!(
        "serviceName: demo-service\nprovides:\n  - file: specs/openapi.yaml\nrequires:\n  - serviceName: user-service\n    version: 1.2.0\n    outputDirectory: generated/user-service\n    endpoints:\n      - method: GET\n        path: /x\n  - serviceName: order-service\n    version: 1.0.0\n    outputDirectory: {}\n    endpoints:\n      - method: GET\n        path: /y\n",
        absolute_out.display()
    );
    let config_path = dir.join("sanshain.yaml");
    if let Err(err) = std::fs::write(&config_path, yaml) {
        panic!("failed to write config: {err}");
    }
    let config = match Config::from_yaml_file(&config_path) {
        Ok(config) => config,
        Err(err) => panic!("config should load: {err}"),
    };
    assert_eq!(config.provides[0].file, dir.join("specs/openapi.yaml"));
    assert_eq!(
        config.requires[0].output_directory,
        dir.join("generated/user-service")
    );
    assert_eq!(config.requires[1].output_directory, absolute_out);

    // The provide reads the spec next to the config, and the require writes
    // next to it — neither depends on where the test runs.
    let (url, handle) = mock_server(vec![
        accepted_response(),
        http_response("200 OK", "application/yaml", "openapi: 3.0.3\n"),
    ]);
    let client = Client::new(url.as_str(), None);
    if let Err(err) = client.provide("demo-service", &config.provides[0], Stability::Snapshot) {
        panic!("provide failed: {err}");
    }
    let written = match client.require("demo-service", &config.requires[0]) {
        Ok(written) => written,
        Err(err) => panic!("require failed: {err}"),
    };
    assert_eq!(
        written,
        dir.join("generated/user-service").join("user-service.yaml")
    );
    let requests = joined_requests(handle);
    let payload: serde_json::Value = match serde_json::from_str(body_of(&requests[0])) {
        Ok(payload) => payload,
        Err(err) => panic!("provide body is not JSON: {err}"),
    };
    assert!(
        payload["openapi_yaml"]
            .as_str()
            .is_some_and(|yaml| yaml.contains("title: Elsewhere"))
    );
}

// --- outputFile (sanrs-1013) ---

#[test]
fn output_file_names_the_file_of_a_single_require_and_of_a_bundle() {
    for (name, endpoints) in [("output_file_single", 1), ("output_file_bundle", 2)] {
        let (url, handle) = mock_server(vec![http_response(
            "200 OK",
            "application/yaml",
            "openapi: 3.0.3\n",
        )]);
        let client = Client::new(url.as_str(), None);
        let mut entry = require_entry(
            name,
            (0..endpoints)
                .map(|i| Endpoint {
                    method: "GET".to_string(),
                    path: format!("/a{i}"),
                })
                .collect(),
        );
        entry.output_file = Some("users-api.yml".to_string());
        let written = match client.require("gateway-service", &entry) {
            Ok(written) => written,
            Err(err) => panic!("{name}: require failed: {err}"),
        };
        assert_eq!(written, entry.output_directory.join("users-api.yml"));
        assert!(written.exists(), "{name}: {}", written.display());
        joined_requests(handle);
    }
}

#[test]
fn without_output_file_a_bundle_keeps_the_service_name() {
    let (url, handle) = mock_server(vec![snippet()]);
    let client = Client::new(url.as_str(), None);
    let entry = bundle_require_entry("output_file_absent_bundle");
    let written = match client.require("gateway-service", &entry) {
        Ok(written) => written,
        Err(err) => panic!("require failed: {err}"),
    };
    assert_eq!(written, entry.output_directory.join("user-service.yaml"));
    joined_requests(handle);
}

/// A relative and an absolute `outputDirectory` naming the same folder meet
/// only once resolved against the config's directory.
#[test]
fn two_entries_writing_the_same_resolved_file_are_refused() {
    let dir = test_dir("output_file_collision");
    let yaml = format!(
        "serviceName: demo-service\nrequires:\n  - serviceName: user-service\n    version: 1.2.0\n    outputDirectory: out\n    outputFile: api.yaml\n    endpoints:\n      - method: GET\n        path: /x\n  - serviceName: order-service\n    version: 1.0.0\n    outputDirectory: {}\n    outputFile: api.yaml\n    endpoints:\n      - method: GET\n        path: /y\n",
        dir.join("out").display()
    );
    let config_path = dir.join("sanshain.yaml");
    if let Err(err) = std::fs::write(&config_path, yaml) {
        panic!("failed to write config: {err}");
    }
    match Config::from_yaml_file(&config_path) {
        Err(Error::Config(message)) => {
            assert!(
                message.starts_with("requires[1] (order-service): writes the same file "),
                "{message}"
            );
            assert!(
                message.contains("as requires[0] (user-service)"),
                "{message}"
            );
        }
        other => panic!("expected a configuration error, got {other:?}"),
    }
}

// --- catalog ---

fn catalog_ok_response(trunk: bool) -> String {
    http_response(
        "200 OK",
        "application/json",
        &format!(
            r#"{{"system":"orders-service","trunk":{trunk},"resources":["resource:default/orders-db","resource:default/orders-bucket"]}}"#
        ),
    )
}

fn catalog_file(name: &str) -> PathBuf {
    let file = test_dir(name).join("catalog-info.yaml");
    let content =
        "apiVersion: backstage.io/v1alpha1\nkind: Component\nmetadata:\n  name: orders-service\n";
    if let Err(err) = std::fs::write(&file, content) {
        panic!("failed to write catalog file: {err}");
    }
    file
}

fn json_body(request: &str) -> serde_json::Value {
    match serde_json::from_str(body_of(request)) {
        Ok(payload) => payload,
        Err(err) => panic!("body is not JSON: {err}"),
    }
}

#[test]
fn catalog_sends_trunk_on_a_trunk_build_and_the_tag_on_a_tagged_one() {
    let file = catalog_file("catalog_streams");
    let cases = [
        (Stream::Trunk, true),
        (Stream::None, false),
        (Stream::Tag("Release-Maribou".to_string()), false),
    ];
    for (stream, trunk) in cases {
        let (url, handle) = mock_server(vec![catalog_ok_response(trunk)]);
        let client = Client::new(url.as_str(), None).with_stream(stream.clone());
        let recorded = match client.catalog("orders-service", &file) {
            Ok(recorded) => recorded,
            Err(err) => panic!("catalog failed for {stream}: {err}"),
        };
        assert_eq!(recorded.trunk, trunk);
        let requests = joined_requests(handle);
        assert_eq!(requests.len(), 1, "no preflight requests expected");
        assert!(
            request_line(&requests[0]).starts_with("PUT /catalog/orders-service "),
            "unexpected: {}",
            request_line(&requests[0])
        );
        let payload = json_body(&requests[0]);
        assert!(
            payload["catalog_info_yaml"]
                .as_str()
                .is_some_and(|yaml| yaml.contains("name: orders-service"))
        );
        assert_eq!(payload.get("trunk").is_some(), trunk, "{stream}: {payload}");
        if trunk {
            assert_eq!(payload["trunk"], true);
        }
        assert_eq!(
            payload.get("tag").and_then(|t| t.as_str()),
            stream.tag(),
            "{stream}: {payload}"
        );
    }
}

#[test]
fn an_old_service_refusing_the_catalog_tag_gets_the_push_without_it() {
    let file = catalog_file("catalog_tag_refused");
    let refused = http_response(
        "422 Unprocessable Entity",
        "text/plain",
        "Failed to deserialize the JSON body into the target type: unknown field `tag`, expected one of `catalog_info_yaml`, `trunk`, `annotations`",
    );
    let (url, handle) = mock_server(vec![refused, catalog_ok_response(false)]);
    let client = Client::new(url.as_str(), None).with_stream(Stream::Tag("R".to_string()));
    let recorded = match client.catalog("orders-service", &file) {
        Ok(recorded) => recorded,
        Err(err) => panic!("catalog failed: {err}"),
    };
    assert!(!recorded.trunk);
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 2);
    assert_eq!(json_body(&requests[0])["tag"], "R");
    assert!(json_body(&requests[1]).get("tag").is_none());
    assert!(client.take_warnings().is_empty(), "no strict failure");
}

#[test]
fn catalog_returns_the_recorded_resources() {
    let file = catalog_file("catalog_ok");
    let (url, handle) = mock_server(vec![catalog_ok_response(true)]);
    let client = Client::new(url.as_str(), Some("tok".to_string())).with_stream(Stream::Trunk);
    let recorded = match client.catalog("orders-service", &file) {
        Ok(recorded) => recorded,
        Err(err) => panic!("catalog failed: {err}"),
    };
    assert_eq!(recorded.system, "orders-service");
    assert_eq!(
        recorded.resources,
        vec![
            "resource:default/orders-db",
            "resource:default/orders-bucket"
        ]
    );
    let requests = joined_requests(handle);
    // Header names are case-insensitive; ureq 3 writes them in lower case.
    assert!(
        requests[0]
            .lines()
            .any(|line| line.eq_ignore_ascii_case("authorization: Bearer tok")),
        "{}",
        requests[0]
    );
}

#[test]
fn catalog_url_encodes_the_service_name() {
    let file = catalog_file("catalog_encoded");
    let (url, handle) = mock_server(vec![catalog_ok_response(false)]);
    let client = Client::new(url.as_str(), None);
    if let Err(err) = client.catalog("my service/x", &file) {
        panic!("catalog failed: {err}");
    }
    let requests = joined_requests(handle);
    assert!(
        request_line(&requests[0]).starts_with("PUT /catalog/my%20service%2Fx "),
        "unexpected: {}",
        request_line(&requests[0])
    );
}

#[test]
fn a_catalog_400_from_an_old_pre_release_service_is_a_plain_failure() {
    let file = catalog_file("catalog_400");
    let (url, handle) = mock_server(vec![
        http_response(
            "400 Bad Request",
            "application/json",
            r#"{"error":"no Component named 'orders-service'"}"#,
        ),
        version_response("2.4.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let message = match client.catalog("orders-service", &file) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the catalog push to be rejected"),
    };
    assert_eq!(
        message,
        "catalog failed (400): no Component named 'orders-service'"
    );
    drop(joined_requests(handle));
}

#[test]
fn catalog_404_reports_the_service_is_older_than_2_4() {
    let file = catalog_file("catalog_404");
    let (url, handle) = mock_server(vec![
        http_response("404 Not Found", "text/plain", ""),
        version_response("2.3.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let message = match client.catalog("orders-service", &file) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the catalog push to fail"),
    };
    assert_eq!(
        message,
        "sanshain catalog needs Sanshain Service 2.4.0 or later (server is 2.3.0)"
    );
    let requests = joined_requests(handle);
    assert!(request_line(&requests[1]).starts_with("GET /version "));

    let (url, handle) = mock_server(vec![
        http_response("404 Not Found", "text/plain", ""),
        http_response("404 Not Found", "text/plain", ""),
    ]);
    let client = Client::new(url.as_str(), None);
    let message = match client.catalog("orders-service", &file) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the catalog push to fail"),
    };
    assert_eq!(
        message,
        "sanshain catalog needs Sanshain Service 2.4.0 or later (server version unknown)"
    );
    drop(joined_requests(handle));
}

#[test]
fn catalog_without_the_file_names_the_resolved_path() {
    let missing = test_dir("catalog_missing").join("nope.yaml");
    let client = Client::new("http://127.0.0.1:9", None);
    let message = match client.catalog("orders-service", &missing) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the catalog push to fail"),
    };
    assert!(
        message.contains(&missing.display().to_string()),
        "unexpected: {message}"
    );
}

#[test]
fn a_relative_catalog_info_resolves_next_to_the_config() {
    let dir = test_dir("catalog_elsewhere/project");
    let file = catalog_file("catalog_elsewhere/project");
    let config_path = dir.join("sanshain.yaml");
    if let Err(err) = std::fs::write(
        &config_path,
        "serviceName: orders-service\ncatalogInfo: catalog-info.yaml\n",
    ) {
        panic!("failed to write config: {err}");
    }
    let config = match Config::from_yaml_file(&config_path) {
        Ok(config) => config,
        Err(err) => panic!("config should load: {err}"),
    };
    assert_eq!(config.catalog_info.as_deref(), Some(file.as_path()));

    let (url, handle) = mock_server(vec![catalog_ok_response(false)]);
    let client = Client::new(url.as_str(), None);
    let Some(catalog_info) = config.catalog_info.as_deref() else {
        panic!("catalogInfo should be set");
    };
    if let Err(err) = client.catalog("orders-service", catalog_info) {
        panic!("catalog failed: {err}");
    }
    let requests = joined_requests(handle);
    assert!(
        json_body(&requests[0])["catalog_info_yaml"]
            .as_str()
            .is_some_and(|yaml| yaml.contains("kind: Component"))
    );
}

// --- format: openapi ---

fn asyncapi_as_openapi(name: &str, endpoints: usize) -> RequireEntry {
    let mut entry = require_entry(
        name,
        (0..endpoints)
            .map(|i| Endpoint {
                method: "SUB".to_string(),
                path: format!("user/event{i}"),
            })
            .collect(),
    );
    entry.api_type = ApiType::AsyncApi;
    entry.format = Some(RequireFormat::OpenApi);
    entry
}

#[test]
fn format_openapi_is_sent_on_the_single_and_the_bundle_call() {
    for (name, endpoints, expected) in [
        ("format_single", 1, "GET /require/asyncapi?"),
        ("format_bundle", 2, "POST /require-bundle?"),
    ] {
        let (url, handle) = mock_server(vec![http_response(
            "200 OK",
            "application/yaml",
            "openapi: 3.0.3\ninfo:\n  title: events\n",
        )]);
        let client = Client::new(url.as_str(), None);
        let entry = asyncapi_as_openapi(name, endpoints);
        let written = match client.require("gateway-service", &entry) {
            Ok(written) => written,
            Err(err) => panic!("{name}: require failed: {err}"),
        };
        // Same file name as without a format.
        assert_eq!(written, entry.output_directory.join("user-service.yaml"));
        let requests = joined_requests(handle);
        let line = request_line(&requests[0]);
        assert!(line.starts_with(expected), "{name}: {line}");
        assert!(line.contains("format=openapi"), "{name}: {line}");
    }
}

#[test]
fn without_a_format_no_format_parameter_is_sent() {
    for (name, endpoints) in [("no_format_single", 1), ("no_format_bundle", 2)] {
        let (url, handle) = mock_server(vec![http_response(
            "200 OK",
            "application/yaml",
            "asyncapi: 2.6.0\n",
        )]);
        let client = Client::new(url.as_str(), None);
        let mut entry = asyncapi_as_openapi(name, endpoints);
        entry.format = None;
        if let Err(err) = client.require("gateway-service", &entry) {
            panic!("{name}: require failed: {err}");
        }
        let requests = joined_requests(handle);
        assert!(!requests[0].contains("format"), "{name}: {}", requests[0]);
    }
}

#[test]
fn an_asyncapi_answer_to_format_openapi_needs_2_4_and_writes_nothing() {
    let entry = asyncapi_as_openapi("format_old_server", 1);
    let (url, handle) = mock_server(vec![
        http_response("200 OK", "application/yaml", "asyncapi: 2.6.0\n"),
        version_response("2.3.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let message = match client.require("gateway-service", &entry) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the require to fail"),
    };
    assert_eq!(
        message,
        "format: openapi needs Sanshain Service 2.4.0 or later (server is 2.3.0)"
    );
    assert!(!entry.output_directory.join("user-service.yaml").exists());
    let requests = joined_requests(handle);
    assert!(request_line(&requests[1]).starts_with("GET /version "));

    let (url, handle) = mock_server(vec![
        http_response("200 OK", "application/yaml", "asyncapi: 2.6.0\n"),
        http_response("404 Not Found", "text/plain", ""),
    ]);
    let client = Client::new(url.as_str(), None);
    let message = match client.require("gateway-service", &entry) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the require to fail"),
    };
    assert_eq!(
        message,
        "format: openapi needs Sanshain Service 2.4.0 or later (server version unknown)"
    );
    drop(joined_requests(handle));
}

fn unknown_format_400() -> String {
    http_response(
        "400 Bad Request",
        "application/json",
        r#"{"error":"Failed to deserialize query string: unknown field `format`"}"#,
    )
}

#[test]
fn a_pre_2_4_service_rejecting_format_on_the_single_route_needs_2_4() {
    let entry = asyncapi_as_openapi("format_400_old", 1);
    let (url, handle) = mock_server(vec![unknown_format_400(), version_response("2.3.0")]);
    let client = Client::new(url.as_str(), None);
    let message = match client.require("gateway-service", &entry) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the require to fail"),
    };
    assert_eq!(
        message,
        "format: openapi needs Sanshain Service 2.4.0 or later (server is 2.3.0)"
    );
    assert!(!entry.output_directory.join("user-service.yaml").exists());
    drop(joined_requests(handle));

    let (url, handle) = mock_server(vec![
        unknown_format_400(),
        http_response("404 Not Found", "text/plain", ""),
    ]);
    let client = Client::new(url.as_str(), None);
    let message = match client.require("gateway-service", &entry) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the require to fail"),
    };
    assert_eq!(
        message,
        "format: openapi needs Sanshain Service 2.4.0 or later (server version unknown)"
    );
    drop(joined_requests(handle));
}

#[test]
fn a_2_4_service_s_own_format_400_passes_through() {
    let entry = asyncapi_as_openapi("format_400_new", 1);
    let (url, handle) = mock_server(vec![
        http_response(
            "400 Bad Request",
            "application/json",
            r#"{"error":"cannot convert to format openapi: message 'UserSignedUp' uses an Avro payload"}"#,
        ),
        version_response("2.4.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let message = match client.require("gateway-service", &entry) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the require to fail"),
    };
    assert!(
        message.contains(
            "cannot convert to format openapi: message 'UserSignedUp' uses an Avro payload"
        ),
        "unexpected: {message}"
    );
    assert!(
        !message.contains("needs Sanshain Service 2.4.0"),
        "unexpected: {message}"
    );
    drop(joined_requests(handle));
}

// --- Sanshain-Warning ---

/// `response` with one `Sanshain-Warning` header line per warning.
fn with_warnings(response: String, warnings: &[&str]) -> String {
    let headers: String = warnings
        .iter()
        .map(|w| format!("Sanshain-Warning: {w}\r\n"))
        .collect();
    response.replacen("\r\n", &format!("\r\n{headers}"), 1)
}

const NO_BRANCH: &str =
    "no sanshain-branch 'Release-X' - this build was not recorded in a release graph";

#[test]
fn every_call_hands_over_its_warnings_once_in_order() {
    let snippet = http_response("200 OK", "application/yaml", "openapi: 3.0.3\n");
    let retired = http_response(
        "200 OK",
        "application/json",
        r#"{"trunk_pins_closed":0,"contracts_released":0}"#,
    );
    let (url, handle) = mock_server(vec![
        with_warnings(accepted_response(), &[NO_BRANCH]),
        with_warnings(retired, &["retired, a, b"]),
        with_warnings(snippet.clone(), &[NO_BRANCH, "second, with a comma"]),
        with_warnings(snippet, &["bundle"]),
        snippet_without_warning(),
    ]);
    let client = Client::new(url.as_str(), None).with_stream(Stream::Tag("Release-X".to_string()));
    assert!(client.take_warnings().is_empty());

    let entry = spec_entry("warn_provide", ApiType::OpenApi);
    if let Err(err) = client.provide("svc", &entry, Stability::Snapshot) {
        panic!("provide failed: {err}");
    }
    assert_eq!(client.take_warnings(), vec![NO_BRANCH]);
    assert!(client.take_warnings().is_empty(), "taken means gone");

    if let Err(err) = client.retire("svc", ApiType::OpenApi) {
        panic!("retire failed: {err}");
    }
    assert_eq!(client.take_warnings(), vec!["retired, a, b"]);

    let one = require_entry(
        "warn_require",
        vec![Endpoint {
            method: "GET".to_string(),
            path: "/x".to_string(),
        }],
    );
    if let Err(err) = client.require("svc", &one) {
        panic!("require failed: {err}");
    }
    assert_eq!(
        client.take_warnings(),
        vec![NO_BRANCH, "second, with a comma"]
    );

    let two = require_entry(
        "warn_bundle",
        vec![
            Endpoint {
                method: "GET".to_string(),
                path: "/x".to_string(),
            },
            Endpoint {
                method: "GET".to_string(),
                path: "/y".to_string(),
            },
        ],
    );
    if let Err(err) = client.require("svc", &two) {
        panic!("bundle failed: {err}");
    }
    assert_eq!(client.take_warnings(), vec!["bundle"]);

    if let Err(err) = client.require("svc", &one) {
        panic!("require failed: {err}");
    }
    assert!(client.take_warnings().is_empty());
    drop(joined_requests(handle));
}

fn snippet_without_warning() -> String {
    http_response("200 OK", "application/yaml", "openapi: 3.0.3\n")
}

#[test]
fn an_unread_catalog_is_recorded_false_with_the_reason_as_a_warning() {
    let file = catalog_file("catalog_unread");
    let reason = "no Component named 'orders-service' in catalog-info.yaml";
    let (url, handle) = mock_server(vec![
        with_warnings(
            http_response(
                "200 OK",
                "application/json",
                r#"{"system":"orders-service","trunk":false,"resources":[],"recorded":false}"#,
            ),
            &[reason],
        ),
        catalog_ok_response(false),
    ]);
    let client = Client::new(url.as_str(), None);
    let unread = match client.catalog("orders-service", &file) {
        Ok(response) => response,
        Err(err) => panic!("an unread catalog is no failure: {err}"),
    };
    assert!(!unread.recorded);
    assert!(unread.resources.is_empty());
    assert_eq!(client.take_warnings(), vec![reason]);

    // A service answering without the field recorded what it answered.
    match client.catalog("orders-service", &file) {
        Ok(response) => assert!(response.recorded),
        Err(err) => panic!("catalog failed: {err}"),
    }
    drop(joined_requests(handle));
}

#[test]
fn a_warning_on_a_failure_is_kept_too() {
    let entry = spec_entry("warn_failure", ApiType::OpenApi);
    let (url, handle) = mock_server(vec![
        with_warnings(
            http_response(
                "409 Conflict",
                "application/json",
                r#"{"error":"GA 1.4.0 already exists"}"#,
            ),
            &[NO_BRANCH],
        ),
        version_response("2.4.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    assert!(client.provide("svc", &entry, Stability::Ga).is_err());
    assert_eq!(client.take_warnings(), vec![NO_BRANCH]);
    drop(joined_requests(handle));
}

// --- annotations ---

fn annotations() -> Vec<Annotation> {
    vec![
        Annotation {
            scope: AnnotationScope::Version,
            name: "requirements".to_string(),
            value: "http://solar.system/id-7/requirements/42".to_string(),
        },
        Annotation {
            scope: AnnotationScope::System,
            name: "jenkins".to_string(),
            value: "https://jenkins.corp/job/payments?a=1&b=2".to_string(),
        },
    ]
}

fn both_scopes_json() -> serde_json::Value {
    serde_json::json!([
        { "scope": "version", "name": "requirements", "value": "http://solar.system/id-7/requirements/42" },
        { "scope": "system", "name": "jenkins", "value": "https://jenkins.corp/job/payments?a=1&b=2" }
    ])
}

fn system_scope_json() -> serde_json::Value {
    serde_json::json!([
        { "scope": "system", "name": "jenkins", "value": "https://jenkins.corp/job/payments?a=1&b=2" }
    ])
}

/// What a service before 2.13.0 answers a body carrying `annotations`.
fn annotations_refused_422(expected_one_of: &str) -> String {
    http_response(
        "422 Unprocessable Entity",
        "text/plain; charset=utf-8",
        &format!(
            "Failed to deserialize the JSON body into the target type: unknown field `annotations`, expected one of {expected_one_of} at line 1 column 120"
        ),
    )
}

const PROVIDE_FIELDS_2_12: &str = "`producername`, `openapi_yaml`, `stability`, `trunk`, `tag`, `retired`, `dry_run`, `build_url`, `change_url`, `tickets`, `note`";

/// The query parameter `name` of a request line, percent-decoded.
fn query_param(line: &str, name: &str) -> Option<String> {
    let target = line.split(' ').nth(1)?;
    let (_, query) = target.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| percent_decode(value))
    })
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => out.push(byte),
                    Err(err) => panic!("bad escape in {value}: {err}"),
                }
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn single_require_entry(name: &str) -> RequireEntry {
    require_entry(
        name,
        vec![Endpoint {
            method: "GET".to_string(),
            path: "/api/v1/users/{id}".to_string(),
        }],
    )
}

fn bundle_require_entry(name: &str) -> RequireEntry {
    require_entry(
        name,
        vec![
            Endpoint {
                method: "GET".to_string(),
                path: "/a".to_string(),
            },
            Endpoint {
                method: "POST".to_string(),
                path: "/b".to_string(),
            },
        ],
    )
}

fn snippet() -> String {
    http_response("200 OK", "application/yaml", "openapi: 3.0.3\n")
}

#[test]
fn a_provide_sends_the_annotations_of_both_scopes() {
    let (url, handle) = mock_server(vec![accepted_response()]);
    let client = Client::new(url.as_str(), None).with_annotations(annotations());
    let entry = spec_entry("annotations_provide", ApiType::OpenApi);
    if let Err(err) = client.provide("demo-service", &entry, Stability::Snapshot) {
        panic!("provide failed: {err}");
    }
    let requests = joined_requests(handle);
    assert_eq!(json_body(&requests[0])["annotations"], both_scopes_json());
}

#[test]
fn without_annotations_no_field_is_sent_on_any_call() {
    let (url, handle) = mock_server(vec![
        accepted_response(),
        snippet(),
        snippet(),
        catalog_ok_response(false),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("annotations_none", ApiType::OpenApi);
    if let Err(err) = client.provide("demo-service", &entry, Stability::Snapshot) {
        panic!("provide failed: {err}");
    }
    for entry in [
        single_require_entry("annotations_none_single"),
        bundle_require_entry("annotations_none_bundle"),
    ] {
        if let Err(err) = client.require("gateway-service", &entry) {
            panic!("require failed: {err}");
        }
    }
    if let Err(err) = client.catalog("orders-service", &catalog_file("annotations_none_cat")) {
        panic!("catalog failed: {err}");
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 4);
    for request in &requests {
        assert!(!request.contains("annotations"), "{request}");
    }
}

#[test]
fn a_version_annotation_alone_travels_on_the_provide_only() {
    let (url, handle) = mock_server(vec![snippet(), catalog_ok_response(false)]);
    let version_only = vec![annotations()[0].clone()];
    let client = Client::new(url.as_str(), None).with_annotations(version_only);
    if let Err(err) = client.require("gateway-service", &single_require_entry("version_only")) {
        panic!("require failed: {err}");
    }
    if let Err(err) = client.catalog("orders-service", &catalog_file("version_only_cat")) {
        panic!("catalog failed: {err}");
    }
    let requests = joined_requests(handle);
    for request in &requests {
        assert!(!request.contains("annotations"), "{request}");
    }
}

#[test]
fn a_retire_sends_no_annotations() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        "application/json",
        r#"{"tag_cleared":null,"trunk_pins_closed":0,"contracts_released":0}"#,
    )]);
    let client = Client::new(url.as_str(), None).with_annotations(annotations());
    if let Err(err) = client.retire("demo-service", ApiType::OpenApi) {
        panic!("retire failed: {err}");
    }
    let requests = joined_requests(handle);
    assert_eq!(
        body_of(&requests[0]),
        r#"{"producername":"demo-service","retired":true}"#
    );
}

#[test]
fn a_require_sends_the_system_annotations_as_a_json_query_parameter() {
    let (url, handle) = mock_server(vec![snippet()]);
    let client = Client::new(url.as_str(), None).with_annotations(annotations());
    if let Err(err) = client.require("gateway-service", &single_require_entry("ann_query")) {
        panic!("require failed: {err}");
    }
    let requests = joined_requests(handle);
    let line = request_line(&requests[0]);
    assert!(line.starts_with("GET /require?"), "{line}");
    // Encoded by the HTTP library: no raw JSON or `&` of the value in the URL.
    assert!(!line.contains('"') && !line.contains('{'), "{line}");
    let Some(sent) = query_param(line, "annotations") else {
        panic!("no annotations parameter: {line}");
    };
    let sent: serde_json::Value = match serde_json::from_str(&sent) {
        Ok(sent) => sent,
        Err(err) => panic!("annotations parameter is not JSON: {err}: {sent}"),
    };
    assert_eq!(sent, system_scope_json());
}

#[test]
fn a_bundle_sends_the_system_annotations_in_its_body() {
    let (url, handle) = mock_server(vec![snippet()]);
    let client = Client::new(url.as_str(), None).with_annotations(annotations());
    if let Err(err) = client.require("gateway-service", &bundle_require_entry("ann_bundle")) {
        panic!("require failed: {err}");
    }
    let requests = joined_requests(handle);
    assert!(request_line(&requests[0]).starts_with("POST /require-bundle "));
    assert!(!request_line(&requests[0]).contains("annotations"));
    assert_eq!(json_body(&requests[0])["annotations"], system_scope_json());
}

#[test]
fn a_catalog_push_sends_the_system_annotations_in_its_body() {
    let (url, handle) = mock_server(vec![catalog_ok_response(true)]);
    let client = Client::new(url.as_str(), None)
        .with_stream(Stream::Trunk)
        .with_annotations(annotations());
    if let Err(err) = client.catalog("orders-service", &catalog_file("ann_catalog")) {
        panic!("catalog failed: {err}");
    }
    let requests = joined_requests(handle);
    let body = json_body(&requests[0]);
    assert_eq!(body["annotations"], system_scope_json());
    assert_eq!(body["trunk"], true);
}

fn origin() -> Origin {
    Origin {
        note: Some("Adds users".to_string()),
        ..Origin::default()
    }
}

#[test]
fn a_provide_refused_for_its_annotations_is_repeated_without_them_keeping_the_origin() {
    let (url, handle) = mock_server(vec![
        annotations_refused_422(PROVIDE_FIELDS_2_12),
        accepted_response(),
        accepted_response(),
    ]);
    let client = Client::new(url.as_str(), None)
        .with_origin(origin())
        .with_annotations(annotations());
    let entry = spec_entry("ann_refused", ApiType::OpenApi);
    for _ in 0..2 {
        if let Err(err) = client.provide("demo-service", &entry, Stability::Snapshot) {
            panic!("provide failed: {err}");
        }
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(json_body(&requests[0])["annotations"], both_scopes_json());
    for retried in &requests[1..] {
        let body = json_body(retried);
        assert!(body.get("annotations").is_none(), "{body}");
        // `build_url` in "expected one of" must not drop the origin too.
        assert_eq!(body["note"], "Adds users");
    }
}

#[test]
fn a_2_8_service_gets_the_provide_without_both_in_either_order() {
    let origin_refused = http_response(
        "422 Unprocessable Entity",
        "text/plain; charset=utf-8",
        "Failed to deserialize the JSON body into the target type: unknown field `note`, expected one of `producername`, `openapi_yaml`, `stability`, `trunk`, `tag`, `retired`, `dry_run` at line 1 column 80",
    );
    let fields_2_8 =
        "`producername`, `openapi_yaml`, `stability`, `trunk`, `tag`, `retired`, `dry_run`";
    for (name, first, second) in [
        (
            "ann_then_origin",
            annotations_refused_422(fields_2_8),
            origin_refused.clone(),
        ),
        (
            "origin_then_ann",
            origin_refused.clone(),
            annotations_refused_422(fields_2_8),
        ),
    ] {
        let (url, handle) = mock_server(vec![first, second, accepted_response()]);
        let client = Client::new(url.as_str(), None)
            .with_origin(origin())
            .with_annotations(annotations());
        let entry = spec_entry(name, ApiType::OpenApi);
        if let Err(err) = client.provide("demo-service", &entry, Stability::Snapshot) {
            panic!("{name}: provide failed: {err}");
        }
        let requests = joined_requests(handle);
        assert_eq!(requests.len(), 3, "{name}: {requests:?}");
        let last = json_body(&requests[2]);
        assert!(last.get("annotations").is_none(), "{name}: {last}");
        assert!(last.get("note").is_none(), "{name}: {last}");
        assert_eq!(last["stability"], "snapshot", "{name}");
    }
}

#[test]
fn a_422_naming_an_origin_field_only_as_expected_is_no_origin_refusal() {
    let (url, handle) = mock_server(vec![
        http_response(
            "422 Unprocessable Entity",
            "text/plain; charset=utf-8",
            "Failed to deserialize the JSON body into the target type: unknown field `colour`, expected one of `producername`, `openapi_yaml`, `stability`, `build_url`, `change_url`, `tickets`, `note`, `annotations` at line 1 column 40",
        ),
        version_response("2.13.0"),
    ]);
    let client = Client::new(url.as_str(), None)
        .with_origin(origin())
        .with_annotations(annotations());
    let entry = spec_entry("no_false_refusal", ApiType::OpenApi);
    let message = match client.provide("demo-service", &entry, Stability::Snapshot) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the provide to fail"),
    };
    assert!(message.starts_with("provide rejected (422"), "{message}");
    assert!(message.contains("unknown field `colour`"), "{message}");
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(request_line(&requests[1]).starts_with("GET /version "));
}

#[test]
fn a_require_refused_for_its_annotations_is_repeated_without_them_before_the_format_check() {
    let refused = http_response(
        "400 Bad Request",
        "text/plain; charset=utf-8",
        "Failed to deserialize query string: unknown field `annotations`, expected one of `consumername`, `producername`, `version`, `path`, `method`, `trunk`, `tag`, `format`",
    );
    let (url, handle) = mock_server(vec![
        refused,
        http_response(
            "200 OK",
            "application/yaml",
            "openapi: 3.0.3\ninfo:\n  title: events\n",
        ),
        http_response(
            "200 OK",
            "application/yaml",
            "openapi: 3.0.3\ninfo:\n  title: events\n",
        ),
    ]);
    let client = Client::new(url.as_str(), None).with_annotations(annotations());
    let entry = asyncapi_as_openapi("ann_require_refused", 1);
    for _ in 0..2 {
        if let Err(err) = client.require("gateway-service", &entry) {
            panic!("require failed: {err}");
        }
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(query_param(request_line(&requests[0]), "annotations").is_some());
    for retried in &requests[1..] {
        let line = request_line(retried);
        assert!(line.starts_with("GET /require/asyncapi?"), "{line}");
        assert!(query_param(line, "annotations").is_none(), "{line}");
        assert!(line.contains("format=openapi"), "{line}");
    }
}

#[test]
fn a_bundle_refused_for_its_annotations_is_repeated_without_them() {
    let (url, handle) = mock_server(vec![
        annotations_refused_422(
            "`consumername`, `producername`, `version`, `api_type`, `endpoints`, `trunk`, `tag`",
        ),
        snippet(),
    ]);
    let client = Client::new(url.as_str(), None).with_annotations(annotations());
    if let Err(err) = client.require("gateway-service", &bundle_require_entry("ann_bundle_422")) {
        panic!("require failed: {err}");
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(json_body(&requests[0])["annotations"], system_scope_json());
    assert!(json_body(&requests[1]).get("annotations").is_none());
    assert_eq!(json_body(&requests[1])["version"], "1.2.0");
}

#[test]
fn a_catalog_push_refused_for_its_annotations_is_repeated_without_them() {
    let (url, handle) = mock_server(vec![
        annotations_refused_422("`catalog_info_yaml`, `trunk`"),
        catalog_ok_response(false),
    ]);
    let client = Client::new(url.as_str(), None).with_annotations(annotations());
    match client.catalog("orders-service", &catalog_file("ann_catalog_422")) {
        Ok(recorded) => assert_eq!(recorded.resources.len(), 2),
        Err(err) => panic!("catalog failed: {err}"),
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(json_body(&requests[0])["annotations"], system_scope_json());
    assert!(json_body(&requests[1]).get("annotations").is_none());
}

#[test]
fn another_400_on_an_annotated_require_is_reported_as_before() {
    let (url, handle) = mock_server(vec![
        http_response(
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "annotation 'jenkins': value must not be blank",
        ),
        version_response("2.13.0"),
    ]);
    let client = Client::new(url.as_str(), None).with_annotations(annotations());
    let message = match client.require("gateway-service", &single_require_entry("ann_400")) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the require to fail"),
    };
    assert_eq!(
        message,
        "require failed (400): annotation 'jenkins': value must not be blank"
    );
    assert_eq!(joined_requests(handle).len(), 2);
}

// --- git branches and the require-set hash (Sanshain Service 2.18.0) ---

fn branches() -> GitBranches {
    GitBranches {
        branch: Some("feature/users".to_string()),
        target_branch: Some("main".to_string()),
    }
}

/// What a service before 2.18.0 answers a field it does not know.
fn refused(status_line: &str, field: &str) -> String {
    http_response(
        status_line,
        "text/plain; charset=utf-8",
        &format!(
            "Failed to deserialize: unknown field `{field}`, expected one of `producername`, `version`"
        ),
    )
}

#[test]
fn a_provide_sends_the_git_branches_beside_the_origin() {
    let (url, handle) = mock_server(vec![accepted_response()]);
    let client = Client::new(url.as_str(), None)
        .with_origin(origin())
        .with_git_branches(branches());
    let entry = spec_entry("branches_provide", ApiType::OpenApi);
    if let Err(err) = client.provide("orders-service", &entry, Stability::Snapshot) {
        panic!("provide failed: {err}");
    }
    let body = json_body(&joined_requests(handle)[0]);
    assert_eq!(body["git_branch"], "feature/users");
    assert_eq!(body["git_target_branch"], "main");
    assert_eq!(body["note"], "Adds users");
}

#[test]
fn a_provide_refused_for_its_branches_is_repeated_without_them_keeping_the_origin() {
    for field in ["git_branch", "git_target_branch"] {
        let (url, handle) = mock_server(vec![
            refused("422 Unprocessable Entity", field),
            accepted_response(),
        ]);
        let client = Client::new(url.as_str(), None)
            .with_origin(origin())
            .with_git_branches(branches());
        let entry = spec_entry("branches_refused", ApiType::OpenApi);
        if let Err(err) = client.provide("orders-service", &entry, Stability::Snapshot) {
            panic!("provide failed: {err}");
        }
        let requests = joined_requests(handle);
        assert_eq!(requests.len(), 2, "{field}: {requests:?}");
        assert_eq!(json_body(&requests[0])["git_branch"], "feature/users");
        let retried = json_body(&requests[1]);
        assert!(retried.get("git_branch").is_none(), "{field}: {retried}");
        assert!(
            retried.get("git_target_branch").is_none(),
            "{field}: {retried}"
        );
        assert_eq!(retried["note"], "Adds users", "{field}");
    }
}

#[test]
fn a_2_8_service_refusing_branches_origin_and_annotations_gets_the_bare_provide() {
    let (url, handle) = mock_server(vec![
        refused("422 Unprocessable Entity", "git_branch"),
        refused("422 Unprocessable Entity", "note"),
        refused("422 Unprocessable Entity", "annotations"),
        accepted_response(),
    ]);
    let client = Client::new(url.as_str(), None)
        .with_origin(origin())
        .with_git_branches(branches())
        .with_annotations(annotations());
    let entry = spec_entry("branches_2_8", ApiType::OpenApi);
    if let Err(err) = client.provide("orders-service", &entry, Stability::Snapshot) {
        panic!("provide failed: {err}");
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 4, "{requests:?}");
    let last = json_body(&requests[3]);
    for gone in ["git_branch", "git_target_branch", "note", "annotations"] {
        assert!(last.get(gone).is_none(), "{gone}: {last}");
    }
}

#[test]
fn a_provide_without_branches_sends_no_branch_field() {
    let (url, handle) = mock_server(vec![accepted_response()]);
    let client = Client::new(url.as_str(), None).with_git_branches(GitBranches::default());
    let entry = spec_entry("branches_none", ApiType::OpenApi);
    if let Err(err) = client.provide("orders-service", &entry, Stability::Snapshot) {
        panic!("provide failed: {err}");
    }
    let body = body_of(&joined_requests(handle)[0]).to_string();
    assert!(!body.contains("git_"), "{body}");
}

const HASH: &str = "9ec074b7c58fcb5bf4dae1e12d285a617adf3310785b31d33ac4e0820afa35ca";

#[test]
fn every_require_sends_the_requires_hash() {
    let (url, handle) = mock_server(vec![snippet(), snippet()]);
    let client = Client::new(url.as_str(), None).with_requires_hash(Some(HASH.to_string()));
    for entry in [
        single_require_entry("hash_single"),
        bundle_require_entry("hash_bundle"),
    ] {
        if let Err(err) = client.require("gateway-service", &entry) {
            panic!("require failed: {err}");
        }
    }
    let requests = joined_requests(handle);
    assert_eq!(
        query_param(request_line(&requests[0]), "requires_hash").as_deref(),
        Some(HASH)
    );
    assert!(!request_line(&requests[1]).contains("requires_hash"));
    assert_eq!(json_body(&requests[1])["requires_hash"], HASH);
}

#[test]
fn without_a_hash_no_require_sends_one() {
    let (url, handle) = mock_server(vec![snippet(), snippet()]);
    let client = Client::new(url.as_str(), None).with_requires_hash(None);
    for entry in [
        single_require_entry("hash_none_single"),
        bundle_require_entry("hash_none_bundle"),
    ] {
        if let Err(err) = client.require("gateway-service", &entry) {
            panic!("require failed: {err}");
        }
    }
    for request in joined_requests(handle) {
        assert!(!request.contains("requires_hash"), "{request}");
    }
}

#[test]
fn a_refused_hash_is_dropped_for_the_rest_of_the_run() {
    // Once refused on the single route, neither route sends it again.
    let (url, handle) = mock_server(vec![
        refused("400 Bad Request", "requires_hash"),
        snippet(),
        snippet(),
        snippet(),
    ]);
    let client = Client::new(url.as_str(), None).with_requires_hash(Some(HASH.to_string()));
    for entry in [
        single_require_entry("hash_refused_single"),
        single_require_entry("hash_refused_single_again"),
        bundle_require_entry("hash_refused_bundle"),
    ] {
        if let Err(err) = client.require("gateway-service", &entry) {
            panic!("require failed: {err}");
        }
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 4, "{requests:?}");
    assert!(query_param(request_line(&requests[0]), "requires_hash").is_some());
    for request in &requests[1..] {
        assert!(!request.contains("requires_hash"), "{request}");
    }
}

#[test]
fn a_bundle_refused_for_its_hash_is_repeated_without_it_keeping_the_annotations() {
    let (url, handle) = mock_server(vec![
        refused("422 Unprocessable Entity", "requires_hash"),
        snippet(),
    ]);
    let client = Client::new(url.as_str(), None)
        .with_annotations(annotations())
        .with_requires_hash(Some(HASH.to_string()));
    if let Err(err) = client.require("gateway-service", &bundle_require_entry("hash_bundle_422")) {
        panic!("require failed: {err}");
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(json_body(&requests[0])["requires_hash"], HASH);
    let retried = json_body(&requests[1]);
    assert!(retried.get("requires_hash").is_none(), "{retried}");
    assert_eq!(retried["annotations"], system_scope_json());
}

#[test]
fn a_2_12_service_refusing_annotations_and_hash_gets_the_bare_require() {
    let (url, handle) = mock_server(vec![
        refused("400 Bad Request", "annotations"),
        refused("400 Bad Request", "requires_hash"),
        snippet(),
    ]);
    let client = Client::new(url.as_str(), None)
        .with_annotations(annotations())
        .with_requires_hash(Some(HASH.to_string()));
    if let Err(err) = client.require("gateway-service", &single_require_entry("hash_2_12")) {
        panic!("require failed: {err}");
    }
    let requests = joined_requests(handle);
    assert_eq!(requests.len(), 3, "{requests:?}");
    let first = request_line(&requests[0]);
    assert!(query_param(first, "annotations").is_some(), "{first}");
    assert!(query_param(first, "requires_hash").is_some(), "{first}");
    let second = request_line(&requests[1]);
    assert!(query_param(second, "annotations").is_none(), "{second}");
    assert!(query_param(second, "requires_hash").is_some(), "{second}");
    let last = request_line(&requests[2]);
    assert!(query_param(last, "annotations").is_none(), "{last}");
    assert!(query_param(last, "requires_hash").is_none(), "{last}");
}

#[test]
fn another_400_on_a_hashed_require_is_reported_as_before() {
    let (url, handle) = mock_server(vec![
        http_response(
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "unknown field `colour`, expected one of `requires_hash`",
        ),
        version_response("2.18.0"),
    ]);
    let client = Client::new(url.as_str(), None).with_requires_hash(Some(HASH.to_string()));
    let message = match client.require("gateway-service", &single_require_entry("hash_400")) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the require to fail"),
    };
    assert!(message.starts_with("require failed (400)"), "{message}");
    assert_eq!(joined_requests(handle).len(), 2);
}

/// A fresh, empty folder for a git `HEAD` test.
fn git_dir(name: &str) -> PathBuf {
    let dir = test_dir(&format!("git_head/{name}"));
    if let Err(err) = std::fs::remove_dir_all(&dir) {
        panic!("failed to clear {}: {err}", dir.display());
    }
    test_dir(&format!("git_head/{name}"))
}

fn write_file(path: &std::path::Path, content: &str) {
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        panic!("failed to create {}: {err}", parent.display());
    }
    if let Err(err) = std::fs::write(path, content) {
        panic!("failed to write {}: {err}", path.display());
    }
}

#[test]
fn git_head_reads_the_checked_out_branch_from_the_work_tree_or_a_parent() {
    let repo = git_dir("plain");
    write_file(&repo.join(".git/HEAD"), "ref: refs/heads/feature/users\n");
    let nested = repo.join("crates/api");
    if let Err(err) = std::fs::create_dir_all(&nested) {
        panic!("failed to create {}: {err}", nested.display());
    }
    assert_eq!(git_head(&repo).as_deref(), Some("feature/users"));
    assert_eq!(git_head(&nested).as_deref(), Some("feature/users"));
}

#[test]
fn git_head_names_no_branch_for_a_detached_or_unreadable_head() {
    let detached = git_dir("detached");
    write_file(
        &detached.join(".git/HEAD"),
        "0123456789abcdef0123456789abcdef01234567\n",
    );
    assert_eq!(git_head(&detached), None);
    let empty_ref = git_dir("empty_ref");
    write_file(&empty_ref.join(".git/HEAD"), "ref: refs/heads/   \n");
    assert_eq!(git_head(&empty_ref), None);
    let no_head = git_dir("no_head");
    if let Err(err) = std::fs::create_dir_all(no_head.join(".git")) {
        panic!("failed to create .git: {err}");
    }
    assert_eq!(git_head(&no_head), None);
}

#[test]
fn git_head_follows_the_gitdir_line_of_a_git_file() {
    let root = git_dir("linked");
    write_file(
        &root.join("main/.git/worktrees/wt/HEAD"),
        "ref: refs/heads/hotfix\n",
    );
    let relative = root.join("wt");
    write_file(
        &relative.join(".git"),
        "gitdir: ../main/.git/worktrees/wt\n",
    );
    assert_eq!(git_head(&relative).as_deref(), Some("hotfix"));
    let absolute = root.join("wt_absolute");
    write_file(
        &absolute.join(".git"),
        &format!(
            "gitdir: {}\n",
            root.join("main/.git/worktrees/wt").display()
        ),
    );
    assert_eq!(git_head(&absolute).as_deref(), Some("hotfix"));
    let broken = root.join("broken");
    write_file(&broken.join(".git"), "not a gitdir line\n");
    assert_eq!(git_head(&broken), None);
}

#[test]
fn git_head_outside_a_repository_names_no_branch() {
    let outside = std::env::temp_dir().join(format!("sanshain-no-git-{}", std::process::id()));
    if let Err(err) = std::fs::create_dir_all(&outside) {
        panic!("failed to create {}: {err}", outside.display());
    }
    let found = git_head(&outside);
    let _ = std::fs::remove_dir_all(&outside);
    // Only a temp directory that itself sits in a repository would name one.
    if std::env::temp_dir()
        .ancestors()
        .all(|dir| !dir.join(".git").exists())
    {
        assert_eq!(found, None);
    }
}

// --- upgrades (sanrs-1012) ---

#[test]
fn a_require_keeps_the_upgrade_proposal_and_no_warning() {
    let response = "HTTP/1.1 200 OK\r\nContent-Type: application/yaml\r\nX-Sanshain-Upgrade: 1.5.0\r\nContent-Length: 15\r\nConnection: close\r\n\r\nopenapi: 3.0.3\n".to_string();
    let (url, handle) = mock_server(vec![response]);
    let client = Client::new(url.as_str(), None);
    let entry = require_entry(
        "require_upgrade",
        vec![Endpoint {
            method: "GET".to_string(),
            path: "/users".to_string(),
        }],
    );
    if let Err(err) = client.require("gateway-service", &entry) {
        panic!("require failed: {err}");
    }
    joined_requests(handle);
    let upgrades = client.take_upgrades();
    assert_eq!(
        upgrades,
        vec![UpgradeProposal {
            producer: "user-service".to_string(),
            version: "1.2.0".to_string(),
            upgrade: "1.5.0".to_string(),
        }]
    );
    assert_eq!(
        upgrades[0].to_string(),
        "Sanshain: user-service 1.2.0 -> 1.5.0 breaks none of your endpoints. Run 'cargo sanshain upgrade' to move sanshain.yaml."
    );
    assert!(client.take_warnings().is_empty());
    assert!(client.take_upgrades().is_empty(), "taken once");
}

#[test]
fn the_upgrade_plan_sends_every_require_and_reads_the_moves() {
    let plan = r#"{"plan":[{"producername":"user-service","api_type":"openapi","version":"1.2.0","found":true,"upgrade":"1.4.0","stability":"ga","replaced":[{"method":"GET","path":"/users","replaced_by":{"method":"GET","path":"/v2/users"}}],"deprecated":[]}]}"#;
    let (url, handle) = mock_server(vec![http_response("200 OK", "application/json", plan)]);
    let client = Client::new(url.as_str(), None);
    let entry = require_entry(
        "upgrade_plan",
        vec![Endpoint {
            method: "GET".to_string(),
            path: "/users".to_string(),
        }],
    );
    let planned = match client.upgrade_plan(&[entry]) {
        Ok(Some(planned)) => planned,
        other => panic!("expected a plan, got {other:?}"),
    };
    assert_eq!(planned[0].upgrade.as_deref(), Some("1.4.0"));
    assert_eq!(planned[0].replaced[0].replaced_by.path, "/v2/users");
    let requests = joined_requests(handle);
    assert!(request_line(&requests[0]).starts_with("POST /upgrade-plan "));
    assert_eq!(
        json_body(&requests[0]),
        serde_json::json!({"requires": [{"producername": "user-service", "api_type": "openapi",
            "version": "1.2.0", "endpoints": [{"method": "GET", "path": "/users"}]}]})
    );
}

#[test]
fn an_older_service_has_no_upgrade_plan() {
    let (url, handle) = mock_server(vec![http_response("404 Not Found", "text/plain", "")]);
    let client = Client::new(url.as_str(), None);
    match client.upgrade_plan(&[]) {
        Ok(None) => {}
        other => panic!("expected no plan, got {other:?}"),
    }
    joined_requests(handle);
}

#[test]
fn a_failed_upgrade_plan_is_an_error() {
    let (url, handle) = mock_server(vec![
        http_response("500 Internal Server Error", "text/plain", "boom"),
        version_response("2.20.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    match client.upgrade_plan(&[]) {
        Err(err) => assert!(err.to_string().contains("500"), "{err}"),
        Ok(plan) => panic!("expected an error, got {plan:?}"),
    }
    joined_requests(handle);
}

// --- compatibility report (sanrs-1014) ---

const REFUSED_REPORT: &str = r#"{"producername":"demo-service","api_type":"openapi","version":"1.4.0","stability":"snapshot","accepted":false,"rule":"breaking_without_major","message":"breaking","proposed_version":"2.0.0","baseline":{"version":"1.3.0","stability":"ga"},"impact":"major","explanation":"1 change breaks Consumers of GA 1.3.0.","breaks":[{"kind":"path_removed","location":"/orders","message":"Path '/orders' was removed","operation":{"method":"GET","path":"/orders"}}],"proposals":[{"method":"GET","path":"/orders","new_path":"/v2/orders","text":"Keep GET /orders and add GET /v2/orders.","yaml":"paths:\n  /orders: {}\n"}]}"#;

fn refused_by(rule: &str) -> String {
    http_response(
        "409 Conflict",
        "application/json",
        &format!(
            r#"{{"error":"version 1.4.0 is breaking","proposed_version":"2.0.0","rule":"{rule}"}}"#
        ),
    )
}

#[test]
fn the_compatibility_report_sends_the_document_and_reads_every_field() {
    let (url, handle) = mock_server(vec![http_response(
        "200 OK",
        "application/json",
        REFUSED_REPORT,
    )]);
    let client = Client::new(url.as_str(), Some("token".to_string()));
    let entry = spec_entry("report_fields", ApiType::OpenApi);
    let report = match client.compatibility_report("demo-service", &entry, Stability::Ga) {
        Ok(Some(report)) => report,
        other => panic!("expected a report, got {other:?}"),
    };
    assert!(!report.accepted);
    assert_eq!(report.rule.as_deref(), Some("breaking_without_major"));
    assert_eq!(report.proposed_version.as_deref(), Some("2.0.0"));
    assert_eq!(report.impact.as_deref(), Some("major"));
    assert_eq!(
        report.baseline.as_ref().map(|b| b.version.as_str()),
        Some("1.3.0")
    );
    assert_eq!(
        report.breaks[0].operation.as_ref().map(|o| o.path.as_str()),
        Some("/orders")
    );
    assert_eq!(report.proposals[0].new_path.as_deref(), Some("/v2/orders"));
    assert_eq!(
        report.header(std::path::Path::new("specs/openapi.yaml")),
        "Compatibility of demo-service 1.4.0 (openapi, snapshot) from specs/openapi.yaml: refused (breaking_without_major)\nCompared with 1.3.0 (ga), impact major"
    );
    assert_eq!(
        report.to_string(),
        "1 change breaks Consumers of GA 1.3.0.\npath_removed /orders: Path '/orders' was removed\nKeep GET /orders and add GET /v2/orders.\npaths:\n  /orders: {}"
    );
    let requests = joined_requests(handle);
    assert!(request_line(&requests[0]).starts_with("POST /compatibility-report "));
    assert!(requests[0].contains("Bearer token"));
    assert_eq!(
        json_body(&requests[0]),
        serde_json::json!({"producername": "demo-service", "api_type": "openapi",
            "content": "openapi: 3.0.3\ninfo:\n  title: Demo\n  version: 1.4.0\npaths: {}\n",
            "stability": "ga"})
    );
}

#[test]
fn a_report_without_a_baseline_is_its_explanation() {
    let body = r#"{"producername":"p","api_type":"asyncapi","version":"1.0.0","stability":"snapshot","accepted":true,"baseline":null,"explanation":"No GA to compare with.","breaks":[]}"#;
    let (url, handle) = mock_server(vec![http_response("200 OK", "application/json", body)]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("report_no_baseline", ApiType::AsyncApi);
    let report = match client.compatibility_report("p", &entry, Stability::Snapshot) {
        Ok(Some(report)) => report,
        other => panic!("expected a report, got {other:?}"),
    };
    assert!(report.accepted);
    assert_eq!(report.baseline, None);
    assert_eq!(report.to_string(), "No GA to compare with.");
    assert_eq!(
        report.header(std::path::Path::new("specs/events.yaml")),
        "Compatibility of p 1.0.0 (asyncapi, snapshot) from specs/events.yaml: accepted"
    );
    assert_eq!(
        json_body(&joined_requests(handle)[0])["api_type"],
        "asyncapi"
    );
}

#[test]
fn an_older_service_has_no_compatibility_report() {
    let (url, handle) = mock_server(vec![http_response("404 Not Found", "text/plain", "")]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("report_old", ApiType::OpenApi);
    match client.compatibility_report("demo-service", &entry, Stability::Snapshot) {
        Ok(None) => {}
        other => panic!("expected no report, got {other:?}"),
    }
    joined_requests(handle);
}

#[test]
fn a_failed_compatibility_report_is_an_error() {
    let (url, handle) = mock_server(vec![
        http_response(
            "400 Bad Request",
            "application/json",
            r#"{"error":"document has no version"}"#,
        ),
        version_response("2.22.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("report_failed", ApiType::OpenApi);
    match client.compatibility_report("demo-service", &entry, Stability::Snapshot) {
        Err(err) => assert_eq!(
            err.to_string(),
            "No compatibility report: 400: document has no version"
        ),
        Ok(report) => panic!("expected an error, got {report:?}"),
    }
    joined_requests(handle);
}

#[test]
fn a_provide_refused_by_a_reported_rule_carries_the_report() {
    for rule in ["breaking_without_major", "immutable_ga"] {
        let (url, handle) = mock_server(vec![
            refused_by(rule),
            version_response("2.22.0"),
            http_response("200 OK", "application/json", REFUSED_REPORT),
        ]);
        let client = Client::new(url.as_str(), None);
        let entry = spec_entry("provide_reported", ApiType::OpenApi);
        let message = match client.provide("demo-service", &entry, Stability::Ga) {
            Err(err) => err.to_string(),
            Ok(_) => panic!("expected the provide to be rejected"),
        };
        assert!(
            message
                .starts_with("provide rejected (409): version 1.4.0 is breaking\nPublish as 2.0.0"),
            "{message}"
        );
        assert!(
            message.contains("openapi.yaml: refused (breaking_without_major)\nCompared with 1.3.0 (ga), impact major\n1 change breaks Consumers of GA 1.3.0.\npath_removed /orders: Path '/orders' was removed\nKeep GET /orders and add GET /v2/orders.\npaths:\n  /orders: {}"),
            "{message}"
        );
        let requests = joined_requests(handle);
        assert!(request_line(&requests[2]).starts_with("POST /compatibility-report "));
        assert_eq!(json_body(&requests[2])["stability"], "ga");
        assert_eq!(
            json_body(&requests[2])["content"],
            json_body(&requests[0])["openapi_yaml"]
        );
    }
}

#[test]
fn a_provide_refused_by_another_rule_asks_for_no_report() {
    let (url, handle) = mock_server(vec![
        refused_by("snapshot_owned"),
        version_response("2.22.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("provide_unreported", ApiType::OpenApi);
    let message = match client.provide("demo-service", &entry, Stability::Snapshot) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the provide to be rejected"),
    };
    assert!(!message.contains("Consumers"), "{message}");
    assert_eq!(joined_requests(handle).len(), 2);
}

#[test]
fn a_refused_provide_whose_report_fails_keeps_its_own_error() {
    let (url, handle) = mock_server(vec![
        refused_by("breaking_without_major"),
        version_response("2.22.0"),
        http_response("500 Internal Server Error", "text/plain", "boom"),
        version_response("2.22.0"),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("provide_report_failed", ApiType::OpenApi);
    let message = match client.provide("demo-service", &entry, Stability::Snapshot) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the provide to be rejected"),
    };
    assert!(message.starts_with("provide rejected (409)"), "{message}");
    assert!(!message.contains("boom"), "{message}");
    assert_eq!(joined_requests(handle).len(), 4);
}

#[test]
fn a_refused_provide_on_a_service_without_the_report_keeps_its_own_error() {
    let (url, handle) = mock_server(vec![
        refused_by("immutable_ga"),
        version_response("2.21.0"),
        http_response("404 Not Found", "text/plain", ""),
    ]);
    let client = Client::new(url.as_str(), None);
    let entry = spec_entry("provide_report_missing", ApiType::OpenApi);
    let message = match client.provide("demo-service", &entry, Stability::Ga) {
        Err(err) => err.to_string(),
        Ok(_) => panic!("expected the provide to be rejected"),
    };
    assert!(message.starts_with("provide rejected (409)"), "{message}");
    assert!(!message.contains("Consumers"), "{message}");
    assert_eq!(joined_requests(handle).len(), 3);
}
